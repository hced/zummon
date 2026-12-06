// src/adapters/kwin.rs - KDE/KWin (Plasma 6) window system implementation
//
// KWin has no D-Bus API for listing or activating windows, so this adapter drives
// KWin's scripting engine: a small JavaScript program is written to a temp file,
// loaded through org.kde.kwin.Scripting and run. Scripts cannot return values,
// so anything zummon needs back (the window list) is sent over the session bus
// with callDBus() and picked up by a `busctl monitor` watching the private
// se.zummon.KwinBridge interface.
use crate::focus;
use crate::traits::{
    Adapter, Capabilities, Heuristics, MatchSpec, WindowKind, WindowState, title_allows,
    title_is_exact,
};
use crate::zummon_debug;
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command as StdCommand;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};

/// Private D-Bus interface a KWin script uses to hand its results back.
const BRIDGE_SERVICE: &str = "se.zummon.KwinBridge";
const BRIDGE_PATH: &str = "/se/zummon/KwinBridge";
const BRIDGE_INTERFACE: &str = "se.zummon.KwinBridge";

/// How long to wait for a script's result before giving up on that attempt.
const BRIDGE_TIMEOUT: Duration = Duration::from_millis(1500);

/// `busctl monitor` installs its match rule asynchronously, so give it a moment
/// before the script (which spawns two more processes first) can possibly emit.
const MONITOR_READY_DELAY: Duration = Duration::from_millis(40);

/// Shared prologue for every generated script. `__NONCE__` tags each invocation
/// so concurrent zummon processes can't pick up each other's results; the body
/// runs inside a try/catch so JavaScript errors are reported instead of timing
/// out.
const SCRIPT_TEMPLATE: &str = r#"
(function () {
    var __zummon_nonce = "__NONCE__";
    function __zummon_emit(kind, payload) {
        callDBus("__SERVICE__", "__PATH__", "__INTERFACE__", kind, __zummon_nonce, payload);
    }
    function __zummon_win(windowId) {
        var windows = workspace.windowList();
        for (var i = 0; i < windows.length; i++) {
            if (String(windows[i].internalId) === windowId) {
                return windows[i];
            }
        }
        return null;
    }
    try {
__BODY__
    } catch (error) {
        __zummon_emit("Error", String(error));
    }
})();
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KdeWindow {
    /// KWin `internalId` (a UUID string with braces).
    pub id: String,
    /// Best application id: window class (`resourceClass`), else the desktop
    /// file name. This is KWin's equivalent of Niri's `app_id`.
    pub app_id: String,
    /// WM_CLASS instance (X11) / extra Wayland hint. Often the binary name.
    pub resource_name: String,
    /// `.desktop` file name, e.g. `org.mozilla.firefox`.
    pub desktop_file_name: String,
    pub title: String,
    pub is_focused: bool,
    pub is_fullscreen: bool,
    pub is_maximized: bool,
    /// KWin's `specialWindow`: panels, desktops, splash screens, ...
    pub is_special: bool,
    /// NETWM window type (0 = normal, 5 = dialog, 11 = popup menu, ...).
    pub window_type: i32,
    /// Position in the window stack; higher means closer to the top.
    pub stacking_order: i32,
    pub workspace: i32,
    pub pid: u32,
}

impl KdeWindow {
    fn kind(&self) -> WindowKind {
        match self.window_type {
            0 => WindowKind::Normal,
            1 => WindowKind::Desktop,
            2 => WindowKind::Dock,
            4 | 10 | 11 | 14 => WindowKind::Popup,
            5 => WindowKind::Dialog,
            9 => WindowKind::Splash,
            12 => WindowKind::Tooltip,
            13 | 17 => WindowKind::Notification,
            _ => WindowKind::Other,
        }
    }
}

pub struct KwinAdapter {
    qdbus: String,
    /// Plugin name the generated script is loaded under. Unique per process so
    /// concurrent zummon invocations don't unload each other's scripts.
    script_name: String,
    counter: AtomicU64,
}

impl KwinAdapter {
    pub async fn new() -> Result<Self> {
        let qdbus = Self::find_qdbus()?;

        // `isScriptLoaded` is the cheapest call that proves KWin's scripting
        // interface is reachable (KWin running, session bus available, ...).
        let output = Command::new(&qdbus)
            .args([
                "org.kde.KWin",
                "/Scripting",
                "org.kde.kwin.Scripting.isScriptLoaded",
                "zummon-probe",
            ])
            .output()
            .await
            .with_context(|| format!("Failed to run {}", qdbus))?;
        if !output.status.success() {
            return Err(anyhow!(
                "KWin's scripting D-Bus interface is not available: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }

        Ok(Self {
            qdbus,
            script_name: format!("zummon-bridge-{}", std::process::id()),
            counter: AtomicU64::new(0),
        })
    }

    /// Qt's D-Bus client is packaged under different names: Qt 6 distributions
    /// such as Fedora ship `qdbus6`/`qdbus-qt6`, others still provide `qdbus`.
    /// Only `qdbus` used to be probed, which made zummon fail outright on a
    /// stock Fedora KDE Plasma 6 install.
    fn find_qdbus() -> Result<String> {
        ["qdbus6", "qdbus-qt6", "qdbus"]
            .into_iter()
            .find(|cmd| which::which(cmd).is_ok())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow!(
                    "No qdbus command found (tried qdbus6, qdbus-qt6, qdbus). \
                     Install Qt's D-Bus tools, e.g. 'sudo dnf install qt6-qttools' \
                     or 'sudo pacman -S qt6-tools'."
                )
            })
    }

    async fn dbus_call(&self, path: &str, method: &str, args: &[&str]) -> Result<String> {
        let output = Command::new(&self.qdbus)
            .arg("org.kde.KWin")
            .arg(path)
            .arg(method)
            .args(args)
            .output()
            .await
            .with_context(|| format!("Failed to run {}", self.qdbus))?;
        if !output.status.success() {
            return Err(anyhow!(
                "{} {} failed: {}",
                method,
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Run `body` inside KWin. With `expect_result`, waits for the script to
    /// send its payload back over the bridge; otherwise the script is
    /// fire-and-forget (used for actions).
    async fn execute_script(&self, body: &str, expect_result: bool) -> Result<Option<String>> {
        match self.execute_script_once(body, expect_result).await {
            Ok(value) => Ok(value),
            // The result channel races with `busctl monitor` startup; a miss
            // shows up as a timeout, and a single retry settles it.
            Err(err) if expect_result => {
                zummon_debug!("KWin bridge: {}; retrying once", err);
                self.execute_script_once(body, expect_result).await
            }
            Err(err) => Err(err),
        }
    }

    async fn execute_script_once(&self, body: &str, expect_result: bool) -> Result<Option<String>> {
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            self.counter.fetch_add(1, Ordering::Relaxed)
        );

        let mut monitor = if expect_result {
            let monitor = BridgeMonitor::spawn().await?;
            tokio::time::sleep(MONITOR_READY_DELAY).await;
            Some(monitor)
        } else {
            None
        };

        let script_path = std::env::temp_dir().join(format!("zummon-kwin-{}.js", nonce));
        tokio::fs::write(&script_path, self.build_script(body, &nonce))
            .await
            .with_context(|| format!("Failed to write KWin script to {}", script_path.display()))?;

        let result = self
            .run_script_file(&script_path, monitor.as_mut(), &nonce)
            .await;

        // KWin keeps every loaded script (and its JS engine) alive until it is
        // unloaded, so clean up even when the script failed.
        let _ = self
            .dbus_call(
                "/Scripting",
                "org.kde.kwin.Scripting.unloadScript",
                &[&self.script_name],
            )
            .await;
        let _ = tokio::fs::remove_file(&script_path).await;

        result
    }

    async fn run_script_file(
        &self,
        script_path: &Path,
        mut monitor: Option<&mut BridgeMonitor>,
        nonce: &str,
    ) -> Result<Option<String>> {
        // Drop a leftover script from an interrupted run so loadScript can
        // always succeed under our fixed plugin name.
        let _ = self
            .dbus_call(
                "/Scripting",
                "org.kde.kwin.Scripting.unloadScript",
                &[&self.script_name],
            )
            .await;

        let path = script_path
            .to_str()
            .context("KWin script path is not valid UTF-8")?;
        let script_id = self
            .dbus_call(
                "/Scripting",
                "org.kde.kwin.Scripting.loadScript",
                &[path, &self.script_name],
            )
            .await?;
        let script_id: u32 = script_id.trim().parse().with_context(|| {
            format!(
                "KWin refused to load the zummon window script: {}",
                script_id.trim()
            )
        })?;

        self.dbus_call(
            &format!("/Scripting/Script{}", script_id),
            "org.kde.kwin.Script.run",
            &[],
        )
        .await?;

        let Some(monitor) = monitor.as_mut() else {
            return Ok(None);
        };
        let message = monitor.next_message(nonce).await?;
        if message.error {
            return Err(anyhow!("KWin script error: {}", message.payload));
        }
        Ok(Some(message.payload))
    }

    fn build_script(&self, body: &str, nonce: &str) -> String {
        SCRIPT_TEMPLATE
            .replace("__NONCE__", nonce)
            .replace("__SERVICE__", BRIDGE_SERVICE)
            .replace("__PATH__", BRIDGE_PATH)
            .replace("__INTERFACE__", BRIDGE_INTERFACE)
            .replace("__BODY__", body)
    }

    async fn get_windows(&self) -> Result<Vec<KdeWindow>> {
        let body = r#"
        var windows = workspace.windowList().map(function (window) {
            return {
                id: String(window.internalId),
                app_id: window.resourceClass || window.desktopFileName || "",
                resource_name: window.resourceName || "",
                desktop_file_name: window.desktopFileName || "",
                title: window.caption || "",
                is_focused: window === workspace.activeWindow,
                is_fullscreen: !!window.fullScreen,
                is_maximized: window.maximizeMode === 3,
                is_special: !!window.specialWindow,
                window_type: window.windowType | 0,
                stacking_order: window.stackingOrder | 0,
                workspace: (window.desktops && window.desktops.length > 0)
                    ? (window.desktops[0].x11DesktopNumber || 0)
                    : 0,
                pid: window.pid || 0
            };
        });
        __zummon_emit("Result", JSON.stringify(windows));
"#;
        let payload = self
            .execute_script(body, true)
            .await?
            .ok_or_else(|| anyhow!("KWin returned no window list"))?;
        serde_json::from_str(&payload).context("Failed to read the KWin window list")
    }

    fn get_window_state_category(&self, window: &KdeWindow) -> WindowState {
        if window.is_fullscreen {
            return WindowState::Fullscreen;
        }
        if window.is_maximized {
            return WindowState::MaximizeEdges;
        }
        // KWin has no explicit tiled/floating state: anything that is neither
        // fullscreen nor maximized counts as "Floating" here.
        WindowState::Floating
    }

    /// The three id fields KWin can match on: Wayland `app_id`/window class,
    /// the X11 instance name, and the desktop file name.
    fn id_fields(window: &KdeWindow) -> [&str; 3] {
        [
            &window.app_id,
            &window.resource_name,
            &window.desktop_file_name,
        ]
    }

    fn matches_app_id(window: &KdeWindow, query_lower: &str) -> bool {
        Self::id_fields(window).iter().any(|field| {
            let field = field.trim();
            !field.is_empty() && field.to_lowercase().ends_with(query_lower)
        })
    }

    fn matches_app_id_exactly(window: &KdeWindow, query_lower: &str) -> bool {
        Self::id_fields(window).iter().any(|field| {
            let field = field.trim();
            !field.is_empty() && field.to_lowercase() == query_lower
        })
    }

    /// Pick the best window among the matches: exact title first, then the
    /// focused window, then real app windows over dialogs over popups/panels,
    /// then the highest stacking order.
    ///
    /// KWin's `windowList()` is in creation order, not stacking order, so
    /// ranking on `stackingOrder` (and focus) is what makes `--if-focused`
    /// reliable when an app has more than one window open.
    fn select_best<'a>(
        windows: &'a [KdeWindow],
        spec: &MatchSpec<'_>,
        predicate: impl Fn(&KdeWindow) -> bool,
    ) -> Option<&'a KdeWindow> {
        windows
            .iter()
            .filter(|window| predicate(window))
            .filter(|window| title_allows(spec.title, &window.title))
            .max_by_key(|window| {
                (
                    title_is_exact(spec.title, &window.title) as u8,
                    window.is_focused as u8,
                    Self::kind_rank(window),
                    window.stacking_order,
                )
            })
    }

    fn kind_rank(window: &KdeWindow) -> i32 {
        if window.is_special {
            return -5;
        }
        match window.kind() {
            WindowKind::Normal => 30,
            WindowKind::Dialog => 20,
            WindowKind::Splash => 15,
            WindowKind::Other => 10,
            WindowKind::Popup | WindowKind::Tooltip | WindowKind::Notification => 0,
            WindowKind::Dock => -10,
            WindowKind::Desktop => -20,
        }
    }

    /// Fallback used when the process is running but no window id matched:
    /// match the owning process (including its children, which covers
    /// Electron/Java/AppImage helpers), then fall back to fuzzy matching.
    pub async fn find_window_with_heuristics(&self, binary: &str) -> Result<Option<String>> {
        let windows = self.get_windows().await?;

        let pids: Vec<u32> = focus::find_processes(binary)?
            .into_iter()
            .map(|pid| pid.as_u32())
            .collect();

        if !pids.is_empty() {
            let by_pid = windows
                .iter()
                .filter(|window| window.pid != 0 && focus::pid_in_ancestry(window.pid, &pids))
                .max_by_key(|window| {
                    (
                        window.is_focused as u8,
                        Self::kind_rank(window),
                        window.stacking_order,
                    )
                });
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

        let mut best: Option<(&KdeWindow, f32)> = None;
        for window in &windows {
            let mut candidates: Vec<&str> = Self::id_fields(window)
                .into_iter()
                .filter(|field| !field.trim().is_empty())
                .collect();
            // Class-less clients (WebKitGTK/Tauri on Wayland) only have a title
            // to match on; other titles are deliberately left out so a stray
            // "firefox" title can't steal an unrelated window.
            if window.app_id.trim().is_empty() {
                candidates.push(&window.title);
            }

            for candidate in candidates {
                for variant in &variants {
                    let score =
                        pas_fuzzy_search::PasFuzzySearch::new(variant.to_lowercase()).score(candidate);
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

    #[allow(dead_code)]
    pub async fn spawn_and_discover_app_id(&mut self, cmd_str: &str) -> Result<Option<String>> {
        let pre_windows = self.get_windows().await?;
        let pre_ids: Vec<String> = pre_windows.iter().map(|w| w.id.clone()).collect();

        zummon_debug!("Pre-spawn windows: {}", pre_ids.len());

        self.spawn_command_string(cmd_str).await?;

        let timeout_ms = 5000;
        let interval_ms = 100;
        let max_attempts = timeout_ms / interval_ms;

        for attempt in 0..max_attempts {
            tokio::time::sleep(tokio::time::Duration::from_millis(interval_ms)).await;

            let post_windows = self.get_windows().await?;

            for window in &post_windows {
                if !pre_ids.contains(&window.id) {
                    zummon_debug!(
                        "New window detected after {}ms: id={}, app_id={}",
                        attempt * interval_ms,
                        window.id,
                        window.app_id
                    );

                    return Ok(Some(window.app_id.clone()));
                }
            }
        }

        zummon_debug!("Timeout waiting for new window to appear");
        Ok(None)
    }
}

#[async_trait]
impl Adapter for KwinAdapter {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn platform_name(&self) -> &'static str {
        "KWin (KDE Plasma)"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            fullscreen: true,
            maximize_edges: true,
            // KWin has no tiled/floating toggle, so --floating is reported as
            // unsupported rather than silently dropped.
            floating: false,
            window_kinds: true,
            heuristics: Heuristics::PidThenFuzzy,
        }
    }

    async fn find_window(&self, spec: &MatchSpec<'_>) -> Result<Option<String>> {
        let windows = self.get_windows().await?;
        let query = spec.app_id.to_lowercase();

        if tracing::enabled!(tracing::Level::DEBUG) {
            let available: Vec<String> = windows
                .iter()
                .map(|w| {
                    format!(
                        "{}({:?}, stacking={}, focused={})",
                        w.app_id,
                        w.kind(),
                        w.stacking_order,
                        w.is_focused
                    )
                })
                .collect();
            zummon_debug!("Available windows: {:?}", available);
        }

        if let Some(window) = Self::select_best(&windows, spec, |w| {
            Self::matches_app_id_exactly(w, &query)
        }) {
            zummon_debug!(
                "Matched '{}' exactly ({:?}, stacking {}, focused {})",
                window.app_id,
                window.kind(),
                window.stacking_order,
                window.is_focused
            );
            return Ok(Some(window.id.clone()));
        }

        if let Some(window) =
            Self::select_best(&windows, spec, |w| Self::matches_app_id(w, &query))
        {
            zummon_debug!(
                "Matched '{}' by suffix ({:?}, stacking {}, focused {})",
                window.app_id,
                window.kind(),
                window.stacking_order,
                window.is_focused
            );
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
        let windows = self.get_windows().await?;
        Ok(windows.iter().find(|w| w.is_focused).map(|w| w.id.clone()))
    }

    async fn focus_window(&self, window_id: &str) -> Result<()> {
        // Setting `workspace.activeWindow` goes through KWin's
        // Workspace::activateWindow(), which raises the window, unminimizes it,
        // and switches virtual desktop and activity when the window lives
        // elsewhere (the default activation policy is SwitchToOtherDesktop).
        let body = format!(
            "var window = __zummon_win({});\n\
             if (window) {{\n\
                 if (window.minimized) {{ window.minimized = false; }}\n\
                 workspace.activeWindow = window;\n\
             }}",
            js_string(window_id)
        );
        self.execute_script(&body, false).await?;
        Ok(())
    }

    async fn close_window(&self, window_id: &str) -> Result<()> {
        let body = format!(
            "var window = __zummon_win({});\n\
             if (window) {{ window.closeWindow(); }}",
            js_string(window_id)
        );
        self.execute_script(&body, false).await?;
        Ok(())
    }

    async fn spawn_command_string(&mut self, cmd_str: &str) -> Result<()> {
        zummon_debug!("Executing: {}", cmd_str);

        let child = StdCommand::new("sh")
            .arg("-c")
            .arg(cmd_str)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to spawn command")?;

        let pid = child.id();
        zummon_debug!("Spawned with PID: {}", pid);

        std::mem::forget(child);
        Ok(())
    }

    async fn get_window_ids(&self) -> Result<Vec<String>> {
        let windows = self.get_windows().await?;
        Ok(windows.iter().map(|w| w.id.clone()).collect())
    }

    async fn apply_states_to_window(&self, window_id: &str, states: &[WindowState]) -> Result<()> {
        let windows = self.get_windows().await?;
        let window = windows
            .iter()
            .find(|w| w.id == window_id)
            .context(format!("Window not found: {}", window_id))?;

        let current_category = self.get_window_state_category(window);

        let mut actions: Vec<&str> = Vec::new();
        for state in states {
            let should_apply = match state {
                WindowState::Fullscreen => current_category != WindowState::Fullscreen,
                WindowState::MaximizeEdges => {
                    current_category != WindowState::MaximizeEdges
                        && current_category != WindowState::Fullscreen
                }
                WindowState::Floating => current_category != WindowState::Floating,
            };

            zummon_debug!("State {:?}: should_apply={}", state, should_apply);

            if should_apply {
                match state {
                    WindowState::Fullscreen => actions.push("window.fullScreen = true;"),
                    // KWin's argument order is (vertically, horizontally).
                    WindowState::MaximizeEdges => actions.push("window.setMaximize(true, true);"),
                    // Unreachable: --floating is reported unsupported by
                    // capabilities() and filtered out by validate_states().
                    WindowState::Floating => {}
                }
            }
        }

        if actions.is_empty() {
            return Ok(());
        }

        let body = format!(
            "var window = __zummon_win({});\n\
             if (window) {{ {} }}",
            js_string(window_id),
            actions.join(" ")
        );
        self.execute_script(&body, false).await?;
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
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

/// Receive bridge messages from `busctl monitor`, which observes the session bus
/// without needing zummon to own a D-Bus service.
struct BridgeMonitor {
    _child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl BridgeMonitor {
    async fn spawn() -> Result<Self> {
        // systemd's busctl is the only D-Bus monitor zummon relies on; the
        // window list cannot be read without it.
        if which::which("busctl").is_err() {
            return Err(anyhow!(
                "busctl not found: zummon needs systemd's busctl to read window \
                 information from KWin."
            ));
        }

        let mut child = Command::new("busctl")
            .args([
                "--user",
                "monitor",
                "--json=short",
                "--match",
                &format!("interface={}", BRIDGE_INTERFACE),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Failed to start busctl monitor")?;
        let stdout = child
            .stdout
            .take()
            .context("busctl monitor produced no stdout")?;

        Ok(Self {
            _child: child,
            lines: BufReader::new(stdout).lines(),
        })
    }

    /// Wait for a bridge message tagged with `nonce`.
    async fn next_message(&mut self, nonce: &str) -> Result<BridgeMessage> {
        let nonce = nonce.to_string();
        tokio::time::timeout(BRIDGE_TIMEOUT, async move {
            while let Some(line) = self.lines.next_line().await? {
                let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(member) = message.get("member").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Some(data) = message.pointer("/payload/data").and_then(|v| v.as_array()) else {
                    continue;
                };
                if data.first().and_then(|v| v.as_str()) != Some(nonce.as_str()) {
                    continue;
                }
                return Ok(BridgeMessage {
                    error: member == "Error",
                    payload: data
                        .get(1)
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                });
            }
            Err(anyhow!("busctl monitor stopped before KWin replied"))
        })
        .await
        .map_err(|_| anyhow!("Timed out waiting for KWin to reply"))?
    }
}

struct BridgeMessage {
    error: bool,
    payload: String,
}

/// Encode a string as a JavaScript (and JSON) string literal.
fn js_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}
