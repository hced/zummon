// src/traits.rs - Window system abstraction layer
use crate::cli::WindowStateFlag;
use anyhow::Result;
use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq)]
pub enum WindowState {
    Fullscreen,
    MaximizeEdges,
    Floating,
}

/// Canonical window kinds. Only window systems that report a window type can
/// tell these apart (KWin's NETWM types); everything else reports `Normal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Normal,
    Dialog,
    Popup,
    Tooltip,
    Notification,
    Dock,
    Desktop,
    Splash,
    Other,
}

/// How an adapter supplements a failed app-id match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heuristics {
    /// Never guess: a failed match means "launch it".
    None,
    /// Fuzzy match over window ids, plus titles of class-less windows.
    Fuzzy,
    /// Match the owning process (and its children) first, then fall back to
    /// fuzzy matching.
    PidThenFuzzy,
}

/// What a window system supports. Declared once per adapter; it drives
/// `validate_states` (which now says out loud when a flag is ignored) and the
/// platform matrix in SPECS.md/README.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub fullscreen: bool,
    pub maximize_edges: bool,
    pub floating: bool,
    pub window_kinds: bool,
    pub heuristics: Heuristics,
}

/// What to look for. `app_id` is the canonical application id (Niri `app_id`,
/// KWin window class, Hyprland `class`, ...); `title` is an optional extra
/// constraint from `--title`, ANDed with the app id.
#[derive(Debug, Clone, Copy)]
pub struct MatchSpec<'a> {
    pub app_id: &'a str,
    pub title: Option<&'a str>,
}

impl<'a> MatchSpec<'a> {
    /// Match on the app id alone (the pre-`--title` behaviour).
    pub fn app(app_id: &'a str) -> Self {
        Self {
            app_id,
            title: None,
        }
    }
}

/// Case-insensitive title filter. An exact title always matches; a substring
/// match needs at least three characters so short patterns do not match
/// everything.
pub fn title_allows(pattern: Option<&str>, title: &str) -> bool {
    match pattern {
        None => true,
        Some(pattern) => {
            let title = title.to_lowercase();
            let pattern = pattern.to_lowercase();
            title == pattern || (pattern.chars().count() >= 3 && title.contains(&pattern))
        }
    }
}

/// Exact-title test, used to prefer an exact title over a substring match.
pub fn title_is_exact(pattern: Option<&str>, title: &str) -> bool {
    pattern.is_some_and(|pattern| title.eq_ignore_ascii_case(pattern))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Platform {
    Linux(LinuxWindowSystem),
    MacOS,
    Windows,
    Unknown,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinuxWindowSystem {
    Niri,
    Umbriel,
    Hyprland,
    Kwin,
    Mutter,
    Sway,
    Unknown,
}

impl Platform {
    pub fn detect() -> Self {
        match std::env::consts::OS {
            "linux" => Platform::Linux(LinuxWindowSystem::detect()),
            "macos" => Platform::MacOS,
            "windows" => Platform::Windows,
            _ => Platform::Unknown,
        }
    }
}

impl LinuxWindowSystem {
    pub fn detect() -> Self {
        // Niri
        if std::env::var("NIRI_SOCKET").is_ok() {
            return LinuxWindowSystem::Niri;
        }

        // Umbriel (noctalia-dev). The CLI resolves its socket itself, so this
        // only needs to recognise the session; XDG_CURRENT_DESKTOP is the
        // fallback below for launchers and units that drop the environment.
        if std::env::var("UMBRIEL_SOCKET").is_ok() {
            return LinuxWindowSystem::Umbriel;
        }

        // Hyprland
        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
            return LinuxWindowSystem::Hyprland;
        }

        // Sway
        if std::env::var("SWAYSOCK").is_ok() {
            return LinuxWindowSystem::Sway;
        }

        // Check XDG_CURRENT_DESKTOP (plus KDE's own session markers, which
        // survive launchers and units that drop XDG_CURRENT_DESKTOP) for
        // KDE/GNOME. KWin is driven over D-Bus, so this also covers a Plasma
        // X11 session.
        let desktop = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase();
        if desktop.contains("umbriel")
            || std::env::var("XDG_SESSION_DESKTOP")
                .is_ok_and(|value| value.eq_ignore_ascii_case("umbriel"))
        {
            return LinuxWindowSystem::Umbriel;
        }
        let kde_session = std::env::var("KDE_FULL_SESSION").is_ok_and(|v| v == "true")
            || std::env::var("KDE_SESSION_VERSION").is_ok();
        if desktop.contains("kde") || kde_session {
            return LinuxWindowSystem::Kwin;
        }
        if desktop.contains("gnome") && std::env::var("WAYLAND_DISPLAY").is_ok() {
            return LinuxWindowSystem::Mutter;
        }

        LinuxWindowSystem::Unknown
    }

    pub fn name(&self) -> &'static str {
        match self {
            LinuxWindowSystem::Niri => "Niri",
            LinuxWindowSystem::Umbriel => "Umbriel",
            LinuxWindowSystem::Hyprland => "Hyprland",
            LinuxWindowSystem::Kwin => "KWin (KDE Plasma)",
            LinuxWindowSystem::Mutter => "Mutter (GNOME)",
            LinuxWindowSystem::Sway => "Sway",
            LinuxWindowSystem::Unknown => "Unknown",
        }
    }
}

#[async_trait]
pub trait Adapter: Send + Sync {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;

    /// Human-readable platform name, used in user-facing warnings.
    fn platform_name(&self) -> &'static str;

    /// What this window system can do.
    fn capabilities(&self) -> Capabilities;

    async fn find_window(&self, spec: &MatchSpec<'_>) -> Result<Option<String>>;
    async fn get_focused_window(&self) -> Result<Option<String>>;
    async fn focus_window(&self, window_id: &str) -> Result<()>;
    async fn close_window(&self, _window_id: &str) -> Result<()> {
        Err(anyhow::anyhow!(
            "Closing windows is not supported on this platform."
        ))
    }
    async fn spawn_command_string(&mut self, cmd_str: &str) -> Result<()>;
    async fn get_window_ids(&self) -> Result<Vec<String>>;

    /// Keep the states this window system supports and report the rest.
    ///
    /// Unsupported flags used to be filtered out silently, which looks exactly
    /// like success; now each one gets a note on stderr (tracing is silent
    /// unless `--debug` is given) while the exit status stays 0.
    async fn validate_states(&self, states: Vec<WindowStateFlag>) -> Result<Vec<WindowState>> {
        let capabilities = self.capabilities();
        let mut accepted = Vec::new();

        for flag in &states {
            let supported = match flag.to_abstract_state() {
                "fullscreen" => capabilities.fullscreen,
                "maximize-edges" => capabilities.maximize_edges,
                "floating" => capabilities.floating,
                _ => false,
            };
            if !supported {
                eprintln!(
                    "[zummon] {}: {} is not supported here{}; ignoring.",
                    self.platform_name(),
                    flag_label(flag),
                    unsupported_reason(flag)
                );
                continue;
            }
            accepted.push(match flag.to_abstract_state() {
                "fullscreen" => WindowState::Fullscreen,
                "maximize-edges" => WindowState::MaximizeEdges,
                _ => WindowState::Floating,
            });
        }

        Ok(accepted)
    }

    async fn apply_states_to_window(&self, window_id: &str, states: &[WindowState]) -> Result<()>;
    async fn apply_window_state(
        &self,
        pre_spawn_ids: &[String],
        states: &[WindowState],
    ) -> Result<()>;
}

fn flag_label(flag: &WindowStateFlag) -> &'static str {
    match flag {
        WindowStateFlag::Fullscreen => "--fullscreen",
        WindowStateFlag::Maximized => "--maximized",
        WindowStateFlag::MaximizedToEdges => "--maximized-to-edges",
        WindowStateFlag::Floating => "--floating",
    }
}

fn unsupported_reason(flag: &WindowStateFlag) -> &'static str {
    match flag {
        WindowStateFlag::Floating => " (no tiled/floating mode)",
        _ => "",
    }
}
