# Zummon Specification

Status: maintained by Sarah (Compliance Auditor). Source of truth for project behavior; README.md mirrors the user-facing parts.

## Project Overview

Zummon is a cross-platform Rust CLI that summons an application to the foreground, or launches it if it is not running. It performs heuristic window matching when the window class/ID differs from the binary name, and can resolve the latest version from a versioned directory tree.

## Core Behavior

- **Summon (default):** If the target app is running, focus its window. Otherwise, launch it.
- **New instance:** `--new-instance` always launches, skipping window lookup.
- **If-focused command:** `--if-focused <CMD>` runs `<CMD>` when the target window is already focused (used for "open new window", app toggles, and toggle chains).
- **Window states:** `--fullscreen`, `--maximized`, `--maximized-to-edges`, `--floating` apply at launch; `--override` applies them to an existing window on focus.
- **TUI:** `--tui` launches the app inside a terminal emulator (`$TERMINAL` or built-in detection).
- **Version resolution:** `--latest[=<PATH>]` resolves the latest version from a versioned directory tree via a 4-phase cascading search; implied when APP is a directory.

## Toggle Mode (`--toggle`)

**Flag:** `--toggle` (long-only; no short form — `-t` is reserved for `--terminal`).

**Semantics:** Flips the target application's running state.

- App is **running** (window or process found) → quit it (graceful window close where the platform supports it; SIGTERM escalation if the process survives).
- App is **not running** → launch it (and focus, per the standard launch path).

**Exit status:** 0 on success, including the no-op case where the app is not running (nothing to quit). 1 on error (unsupported platform, conflicting flags, failed quit/launch).

**Flag conflicts (error out):**
- `--toggle` + `--new-instance` — contradictory (always-launch vs quit-if-running).
- `--toggle` + `--if-focused` — ambiguous (the quit path does not consult focus state).

**Platform support:**

| Platform/Compositor | Quit mechanism | Supported |
|---|---|---|
| Niri | `niri msg action close-window --id <id>` | Yes |
| Umbriel | `umbriel msg window-close <id>` | Yes (verified) |
| Hyprland | `hyprctl dispatch closewindow address:<addr>` (legacy) / Lua `hl.dsp.window.close` (≥ 0.55) | Yes (untested) |
| Sway | `swaymsg '[con_id=<id>] kill'` | Yes (untested) |
| KWin | KWin scripting `window.closeWindow()` | Yes (verified on Plasma 6.8) |
| Mutter (GNOME) | none (launch-only) | No — clear error |
| macOS | osascript `quit app "<name>"` | Yes (untested) |
| Windows | `PostMessage(hwnd, WM_CLOSE)` | Yes (untested) |

**Process fallback (all platforms):** if no window is found but the process is running, or the process survives the window close (e.g. tray apps), terminate it: SIGTERM on Unix; forced termination on Windows (the only available mechanism — sysinfo `kill_with` maps to `taskkill /F` there).

**Implementation notes (architecture):**
- New `Adapter` trait method `close_window(window_id)` with a default "unsupported" implementation (Mutter keeps launch-only).
- Orchestration (main.rs) owns the escalation: window close → poll for process exit → SIGTERM fallback.
- `focus.rs` exposes process PID lookup and a `terminate_process` helper (reuses the existing sysinfo process-matching heuristics).

## Platform Terminology & Capabilities

Zummon owns the cross-platform vocabulary. A concept gets a Zummon term when at
least two window systems expose it; a capability that exists in only one
environment keeps that environment's own name (KWin's "quick tile", "keep
above", "activities"), so no invented alias is needed for it.

### Glossary and native equivalents

| Zummon term | Meaning | Niri | Umbriel | KWin (Plasma 6) | Hyprland | Sway |
|---|---|---|---|---|---|---|
| app id | identity matched by `--app-id` (defaults to APP's basename) | `app_id` | `app_id` (may be empty; then matched by title) | window class (`resourceClass`; `resourceName` and `desktopFileName` also match) | `class` | `app_id`, else WM_CLASS `class`/`instance` |
| title | window title, matched by `--title` | `title` | `title` | `caption` | `title` | `name` |
| window id | opaque per-session handle | u64 | 32-hex-digit `id` | `internalId` UUID | address | con_id |
| fullscreen | covers the whole screen | `fullscreen-window` | `window-toggle-fullscreen` (`fullscreen`) | `window.fullScreen` | `fullscreen_state 2` | `fullscreen_mode 1` |
| maximized-to-edges | fills the screen or work area | `maximize-window-to-edges` | `window-toggle-maximize-to-edges` (`maximized`/`maximized_to_edges`) | `window.setMaximize(true, true)` (`maximizeMode` 3) | `fullscreen_state 1` | none (no native maximize) |
| floating | outside the tiling layout | `move-window-to-floating` | `window-toggle-floating` (`floating`; also a whole stacking layout) | none: KWin has no tiled/floating toggle | `togglefloating` | `floating toggle` |
| window kind | normal / dialog / popup / tooltip / notification / dock / desktop / splash | not reported | not reported | NETWM `windowType` + `specialWindow` | `modal` only | not reported |

### Capability-driven behaviour

Each adapter declares a `Capabilities` value (`src/traits.rs`). It drives two
things:

- **State flags.** `--fullscreen`, `--maximized`/`--maximized-to-edges` and
  `--floating` are filtered against it. A requested-but-unsupported flag prints
  a note to stderr and is ignored, with exit status 0 — previously it was
  dropped silently, which looked like success. On KWin, `--floating` therefore
  prints `[zummon] KWin (KDE Plasma): --floating is not supported here (no
  tiled/floating mode); ignoring.`
- **Heuristics.** `PidThenFuzzy` (KWin, Umbriel) matches the window's owning process —
  including child processes such as Electron/Java/AppImage helpers — before
  falling back to fuzzy matching. `Fuzzy` (Niri, Hyprland, Sway, macOS,
  Windows) uses fuzzy matching alone. `None` (Mutter) never guesses.

### Title matching

`--title <PATTERN>` is a case-insensitive extra constraint, ANDed with the app
id (explicit `--app-id`, `--class`, or APP's basename): a window must match
both. Exact titles are preferred over substring matches, and patterns shorter
than three characters only match exactly. With `--title`, implicit heuristics
are skipped — the user named the target, so no match means "launch a new
instance" as usual.

Implicit title matching (no flag) stays deliberately narrow: only windows that
report an empty app id (WebKitGTK/Tauri clients on Wayland) can be matched by
title, so `zummon firefox` cannot steal a terminal whose title mentions
firefox.

### KWin matching

KWin windows carry more metadata than any other backend, and matching uses it:
an exact class/id match beats a suffix match; app windows beat dialogs, dialogs
beat popups/tooltips/panels; among equals the focused window wins, then the
highest stacking order. The last two rules are what make `--if-focused`
reliable when an app has several windows open (KWin's `windowList()` is in
creation order, not stacking order).

### Umbriel matching

Umbriel (noctalia-dev) is driven through its own JSON IPC. The `umbriel` CLI
resolves the socket itself (`$UMBRIEL_SOCKET`, else
`$XDG_RUNTIME_DIR/umbriel-$WAYLAND_DISPLAY.sock`), so zummon runs
`umbriel windows --json` for the window list and `umbriel msg <action> [args...]`
for everything else. Detection uses `$UMBRIEL_SOCKET`, falling back to
`XDG_CURRENT_DESKTOP`/`XDG_SESSION_DESKTOP` for launchers that drop the
environment.

The seat's focused window comes from `umbriel focused-window --json`, not from
the `focused` member of the window list: that member is the workspace-local
remembered focus, so one window per output can carry it. An
`{"err":"no focused window"}` reply means "nothing focused" (overview or a
scratchpad owning the seat), not a failure.

Matching prefers an exact `app_id`, then a suffix match. Among equals an exact
title wins, then the remembered focus, then visible windows, then windows
outside a scratchpad, then the furthest-right column: Umbriel lists windows in
layout order and reports neither stacking order nor creation time, and a new
window is inserted next to the focused column.

`--floating` uses `window-toggle-floating <id>` and is skipped when the window is
already floating (a stacking layout already is). Fullscreen and
maximize-to-edges take no window argument, so zummon focuses the target first
and toggles only when the window is not already in that state — both actions
toggle, and `window-toggle-maximize-to-edges` sets `maximized` as well as
`maximized_to_edges`. `--toggle` uses `window-close <id>`, which asks the client
to close, rather than `window-kill`, which SIGKILLs the owning process.

Heuristics run PID first: window entries carry the owning `pid` (`-1` for X11
windows without `_NET_WM_PID`, which are skipped), matched against the running
process and its descendants, then fuzzy matching on the app id — or the title for
clients that map without one.

TUI launches go through `umbriel msg spawn <cmd>`, so the new window carries a
launch activation token and opens on the pointer-preferred output and workspace;
a plain `sh -c` spawn is the fallback when the IPC call fails.

## Debugging & Logging

- `--debug` (stdout), `--log[=<FILE>]` (file, rotated at 10 MB up to 5 files), combined.
- Default log locations: Linux `~/.local/state/zummon/zummon.log`; macOS `~/Library/Logs/zummon/zummon.log`; Windows `%LOCALAPPDATA%\zummon\logs\zummon.log`.
