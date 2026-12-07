// src/adapters/umbriel.rs - Umbriel (noctalia-dev) window system implementation
//
// Umbriel has no D-Bus object for windows; it exposes a line-delimited JSON
// socket and the `umbriel` CLI that speaks it. The CLI resolves the socket
// itself ($UMBRIEL_SOCKET, else $XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock),
// so zummon never builds that path: queries are `umbriel windows --json` /
// `umbriel focused-window --json` and actions are `umbriel msg <action>
// [args...]` (see docs/user/ipc.md and docs/user/actions.md upstream).
use crate::focus;
use crate::traits::{
    Adapter, Capabilities, Heuristics, MatchSpec, WindowState, title_allows, title_is_exact,
};
use crate::zummon_debug;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use std::path::Path;
use std::process::Command as StdCommand;
use std::process::Stdio;
use tokio::process::Command;

/// One entry of `umbriel windows --json`. Only the members zummon reads are
/// listed; the payload also carries geometry, effect slots and tab details.
#[derive(Debug, Clone, Deserialize)]
pub struct UmbrielWindow {
    /// Opaque 32-hex-digit handle used by every window action.
    pub id: String,
    /// Application identity (`app_id`; for X11 clients the WM_CLASS class).
    /// May be empty for clients that map without one.
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub title: String,
    /// Workspace-local remembered focus. This is why the seat's focus comes
    /// from `focused-window`, not from this flag: one window per output can
    /// carry it at the same time.
    #[serde(default)]
    pub focused: bool,
    /// Outside the tiled layout (stacking layout, or toggled out of it).
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub fullscreen: bool,
    /// Maximized, either as a full-width column or by maximize-to-edges.
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub maximized_to_edges: bool,
    /// On its output's active workspace, not a hidden tab, not minimized and
    /// not in a hidden scratchpad.
    #[serde(default)]
    pub visible: bool,
    /// Owning process; `-1` for an X11 window that publishes no `_NET_WM_PID`.
    #[serde(default)]
    pub pid: i64,
    /// Place in the scrolling strip, `-1` for floating windows and layouts
    /// that have no columns.
    #[serde(default)]
    pub column: i32,
    /// Scratchpad holding the window, empty when it is not in one.
    #[serde(default)]
    pub scratchpad: String,
}

impl UmbrielWindow {
    /// Owning process id, or `None` for the `-1` placeholder Umbriel reports
    /// for X11 windows without `_NET_WM_PID`.
    fn owning_pid(&self) -> Option<u32> {
        u32::try_from(self.pid).ok().filter(|pid| *pid != 0)
    }
}

pub struct UmbrielAdapter;

impl UmbrielAdapter {
    pub async fn new() -> Result<Self> {
        if which::which("umbriel").is_err() {
            return Err(anyhow!("umbriel command not found in PATH"));
        }
        Ok(Self)
    }

    async fn umbriel(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("umbriel")
            .args(args)
            .output()
            .await
            .context("Failed to run `umbriel` (is the compositor's IPC socket reachable?)")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            return Err(anyhow!(
                "`umbriel {}` failed: {}",
                args.join(" "),
                detail
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Send an action: `umbriel msg <args...>`.
    async fn umbriel_msg(&self, args: &[&str]) -> Result<String> {
        let mut full = Vec::with_capacity(args.len() + 1);
        full.push("msg");
        full.extend_from_slice(args);
        self.umbriel(&full).await
    }

    pub(crate) async fn get_windows_json(&self) -> Result<Vec<UmbrielWindow>> {
        let body = self.umbriel(&["windows", "--json"]).await?;
        let body = body.trim();
        if body.is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(body)
            .with_context(|| format!("Failed to parse `umbriel windows --json`: {}", body))
    }

    fn matches_app_id(window: &UmbrielWindow, query_lower: &str) -> bool {
        let app_id = window.app_id.trim();
        !app_id.is_empty() && app_id.to_lowercase().ends_with(query_lower)
    }

    fn matches_app_id_exactly(window: &UmbrielWindow, query_lower: &str) -> bool {
        let app_id = window.app_id.trim();
        !app_id.is_empty() && app_id.to_lowercase() == query_lower
    }

    /// Pick the best window among the matches: exact title first, then the
    /// remembered focus, then visible windows, then windows outside a
    /// scratchpad, then the furthest-right column.
    ///
    /// Umbriel lists windows in layout order and reports no creation time or
    /// stacking order; the column index is the closest stand-in, because a new
    /// window is inserted next to the focused column.
    fn select_best<'a>(
        windows: &'a [UmbrielWindow],
        spec: &MatchSpec<'_>,
        predicate: impl Fn(&UmbrielWindow) -> bool,
    ) -> Option<&'a UmbrielWindow> {
        windows
            .iter()
            .filter(|window| predicate(window))
            .filter(|window| title_allows(spec.title, &window.title))
            .max_by_key(|window| Self::rank(window, spec))
    }

    fn rank(window: &UmbrielWindow, spec: &MatchSpec<'_>) -> (u8, u8, u8, u8, i32) {
        (
            title_is_exact(spec.title, &window.title) as u8,
            window.focused as u8,
            window.visible as u8,
            window.scratchpad.is_empty() as u8,
            window.column,
        )
    }

    /// Fallback used when the process is running but no window id matched:
    /// match the owning process (including its children, which covers
    /// Electron/Java/AppImage helpers), then fall back to fuzzy matching.
    pub async fn find_window_with_heuristics(&self, binary: &str) -> Result<Option<String>> {
        let windows = self.get_windows_json().await?;

        let pids: Vec<u32> = focus::find_processes(binary)?
            .into_iter()
            .map(|pid| pid.as_u32())
            .collect();

        if !pids.is_empty() {
            let by_pid = windows
                .iter()
                .filter(|window| {
                    window
                        .owning_pid()
                        .is_some_and(|pid| focus::pid_in_ancestry(pid, &pids))
                })
                .max_by_key(|window| (window.focused as u8, window.visible as u8, window.column));
            if let Some(window) = by_pid {
                zummon_debug!(
                    "Heuristic PID match: '{}' (pid {}) for '{}'",
                    window.app_id,
                    window.pid,
                    binary
                );
                return Ok(Some(window.id.clone()));
            }
        }

        let binary_name = Path::new(binary)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let variants = focus::generate_variants(&binary_name);
        zummon_debug!("Testing variants: {:?}", variants);

        let mut best: Option<(&UmbrielWindow, f32)> = None;
        for window in &windows {
            // Class-less clients (WebKitGTK/Tauri on Wayland) only have a title
            // to match on; other titles are left out so a stray title cannot
            // steal an unrelated window.
            let candidates: Vec<&str> = if window.app_id.trim().is_empty() {
                vec![window.title.as_str()]
            } else {
                vec![window.app_id.as_str()]
            };

            for candidate in candidates {
                for variant in &variants {
                    let score = pas_fuzzy_search::PasFuzzySearch::new(variant.to_lowercase())
                        .score(candidate);
                    let is_better = match best {
                        Some((_, best_score)) => score > best_score,
                        None => true,
                    };
                    if is_better {
                        best = Some((window, score));
                    }
                }
            }
        }

        if let Some((window, score)) = best {
            zummon_debug!(
                "Best fuzzy match: '{}' with score {:.3}",
                window.app_id,
                score
            );
            if score >= 0.6 {
                return Ok(Some(window.id.clone()));
            }
            zummon_debug!("Score too low ({:.3} < 0.6), rejecting", score);
        }

        Ok(None)
    }
}

#[async_trait]
impl Adapter for UmbrielAdapter {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn platform_name(&self) -> &'static str {
        "Umbriel"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fullscreen: true,
            maximize_edges: true,
            // Unlike KWin, Umbriel has a real floating state: windows outside
            // the tiled layout, and a whole stacking layout.
            floating: true,
            window_kinds: false,
            heuristics: Heuristics::PidThenFuzzy,
        }
    }

    async fn find_window(&self, spec: &MatchSpec<'_>) -> Result<Option<String>> {
        let windows = self.get_windows_json().await?;
        let query = spec.app_id.to_lowercase();

        if tracing::enabled!(tracing::Level::DEBUG) {
            let available: Vec<String> = windows
                .iter()
                .map(|w| {
                    format!(
                        "{}(column={}, focused={}, visible={})",
                        w.app_id, w.column, w.focused, w.visible
                    )
                })
                .collect();
            zummon_debug!("Available app_ids: {:?}", available);
        }

        if let Some(window) =
            Self::select_best(&windows, spec, |w| Self::matches_app_id_exactly(w, &query))
        {
            zummon_debug!("Matched '{}' exactly", window.app_id);
            return Ok(Some(window.id.clone()));
        }

        if let Some(window) =
            Self::select_best(&windows, spec, |w| Self::matches_app_id(w, &query))
        {
            zummon_debug!("Matched '{}' by app_id suffix", window.app_id);
            return Ok(Some(window.id.clone()));
        }

        // Like Niri: some Wayland apps (WebKitGTK/Tauri) map windows with an
        // empty app_id, so fall back to matching those by title.
        if spec.title.is_none() {
            let by_title = Self::select_best(&windows, spec, |w| {
                w.app_id.trim().is_empty() && title_allows(Some(query.as_str()), &w.title)
            });
            if let Some(window) = by_title {
                zummon_debug!(
                    "No app_id match for '{}', matched empty-app_id window by title",
                    spec.app_id
                );
                return Ok(Some(window.id.clone()));
            }
        }

        Ok(None)
    }

    async fn get_focused_window(&self) -> Result<Option<String>> {
        // Not derived from the window list: its `focused` member is the
        // workspace-local remembered focus, so several outputs can report one.
        // `focused-window` answers for the seat, i.e. the window an action
        // would act on, and replies `{"err":"no focused window"}` when there is
        // none (for example while the overview or a scratchpad owns the seat).
        let body = match self.umbriel(&["focused-window", "--json"]).await {
            Ok(body) => body,
            Err(err) => {
                if err.to_string().contains("no focused window") {
                    return Ok(None);
                }
                return Err(err);
            }
        };

        let body = body.trim();
        if body.is_empty() {
            return Ok(None);
        }
        let value: serde_json::Value = serde_json::from_str(body)
            .with_context(|| format!("Failed to parse `umbriel focused-window --json`: {}", body))?;
        if value.get("err").is_some() {
            zummon_debug!("No focused window: {}", body);
            return Ok(None);
        }
        Ok(value
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string))
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        // Also reveals the window from a hidden scratchpad and switches to the
        // workspace holding it.
        self.umbriel_msg(&["window-focus", window_id]).await?;
        Ok(())
    }

    async fn close_window(&self, window_id: &str) -> Result<()> {
        // `window-close` asks the client to close (not `window-kill`, which
        // SIGKILLs the owning process).
        self.umbriel_msg(&["window-close", window_id]).await?;
        Ok(())
    }

    async fn spawn_command_string(&mut self, cmd_str: &str) -> Result<()> {
        // Prefer Umbriel's own `spawn`: it carries a launch activation token
        // and records the pointer-preferred output and its active workspace, so
        // the new window opens focused where the user is looking. The CLI runs
        // the remaining words as one shell command, and passing cmd_str as a
        // single argument keeps the user's quoting intact.
        zummon_debug!("Spawning through Umbriel's IPC: {}", cmd_str);
        match self.umbriel_msg(&["spawn", cmd_str]).await {
            Ok(_) => return Ok(()),
            Err(err) => {
                zummon_debug!(
                    "`umbriel msg spawn` failed ({}); falling back to a plain shell spawn",
                    err
                );
            }
        }

        let child = StdCommand::new("sh")
            .arg("-c")
            .arg(cmd_str)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to spawn command")?;
        zummon_debug!("Spawned with PID: {}", child.id());
        std::mem::forget(child);
        Ok(())
    }

    async fn get_window_ids(&self) -> Result<Vec<String>> {
        let windows = self.get_windows_json().await?;
        Ok(windows.iter().map(|w| w.id.clone()).collect())
    }

    async fn apply_states_to_window(&self, window_id: &str, states: &[WindowState]) -> Result<()> {
        let windows = self.get_windows_json().await?;
        let window = windows
            .iter()
            .find(|w| w.id == window_id)
            .context(format!("Window not found: {}", window_id))?;

        let fullscreen = window.fullscreen;
        // `window-toggle-maximize-to-edges` sets both flags, so either one
        // means the window already fills its area.
        let maximized = window.maximized || window.maximized_to_edges;
        let floating = window.floating;

        zummon_debug!(
            "Window {} current: fullscreen={}, maximized={}, floating={}, column={}",
            window_id,
            fullscreen,
            maximized,
            floating,
            window.column
        );

        let mut actions: Vec<Vec<String>> = Vec::new();
        for state in states {
            match state {
                WindowState::Fullscreen => {
                    if !fullscreen {
                        actions.push(vec!["window-toggle-fullscreen".to_string()]);
                    }
                }
                WindowState::MaximizeEdges => {
                    if !maximized && !fullscreen {
                        actions.push(vec!["window-toggle-maximize-to-edges".to_string()]);
                    }
                }
                WindowState::Floating => {
                    if !floating {
                        actions.push(vec![
                            "window-toggle-floating".to_string(),
                            window_id.to_string(),
                        ]);
                    }
                }
            }
        }

        if actions.is_empty() {
            return Ok(());
        }

        // The fullscreen and maximize toggles act on the focused window (they
        // take no window argument), so focus the target first.
        self.umbriel_msg(&["window-focus", window_id]).await?;
        for action in actions {
            let args: Vec<&str> = action.iter().map(String::as_str).collect();
            zummon_debug!("Applying `umbriel msg {}` to {}", args.join(" "), window_id);
            self.umbriel_msg(&args).await?;
            tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
        }
        Ok(())
    }

    async fn apply_window_state(
        &self,
        pre_spawn_ids: &[String],
        states: &[WindowState],
    ) -> Result<()> {
        let timeout_ms = 3000;
        let interval_ms = 100;
        let max_attempts = timeout_ms / interval_ms;
        for _ in 0..max_attempts {
            tokio::time::sleep(tokio::time::Duration::from_millis(interval_ms)).await;
            let post_ids = self.get_window_ids().await?;
            let new_window = post_ids
                .iter()
                .find(|id| !pre_spawn_ids.contains(id))
                .cloned();
            if let Some(window_id) = new_window {
                self.apply_states_to_window(&window_id, states).await?;
                return Ok(());
            }
        }
        tracing::warn!(
            "[zummon {}] Timed out waiting for new window after {}ms",
            env!("CARGO_PKG_VERSION"),
            timeout_ms
        );
        Ok(())
    }
}
