//! Reusable settings persistence: a tolerant JSON config store under
//! `%APPDATA%\foreman`. Defaults-in-code, atomic writes, corruption-tolerant
//! loads. This is the canonical layer for persisted *settings* — reuse
//! `load_json`/`save_json` for any new flat config rather than hand-rolling the
//! dir-resolve + serde + fallback dance again.
//!
//! Keybindings use this layer before merging over their defaults. The
//! append-only chat log in `docs/chat-persistence.md` is a *different* problem —
//! a growing event log, not a settings bag — and intentionally does not use this.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::PathBuf;

#[derive(Default)]
struct LoadRecovery {
    warnings: Vec<String>,
    protected: std::collections::HashSet<PathBuf>,
}

static LOAD_RECOVERY: std::sync::LazyLock<std::sync::Mutex<LoadRecovery>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(LoadRecovery::default()));

/// Startup loads happen before the GUI exists; App drains these into toasts.
pub fn take_load_warnings() -> Vec<String> {
    std::mem::take(
        &mut LOAD_RECOVERY
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .warnings,
    )
}

fn load_warning(path: &std::path::Path, message: String, protect: bool) {
    eprintln!("foreman: {message}");
    let mut recovery = LOAD_RECOVERY.lock().unwrap_or_else(|e| e.into_inner());
    if protect {
        recovery.protected.insert(path.to_path_buf());
    }
    recovery.warnings.push(message);
}

fn backup_invalid(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(
        ".corrupt-{timestamp}-{}-{sequence}",
        std::process::id()
    ));
    let backup = PathBuf::from(name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(backup)
}

/// Default terminal text size, in egui points. The size every pane starts at and
/// what Ctrl+0 resets to.
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
/// The active theme a fresh install starts on. MUST equal `appearance::BUILTIN`
/// (the built-in theme's name) so a default `Settings` resolves to the built-in,
/// never a missing user-theme file.
pub const DEFAULT_THEME: &str = "Foreman Warm";
/// Clamp bounds for Ctrl+Scroll zoom — small enough to stay legible, large enough
/// to be useful, and bounded so a wild scroll can't make a pane unusable.
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 40.0;
/// Points added/removed per whole wheel notch while Ctrl is held.
pub const FONT_ZOOM_STEP: f32 = 1.0;

const SETTINGS_FILE: &str = "settings.json";

/// Resolve (creating if needed) the foreman config directory: `%APPDATA%\foreman`.
/// `None` when `APPDATA` is unset (extremely unusual on Windows) or the directory
/// can't be created — callers then fall back to in-code defaults.
pub fn config_dir() -> Option<PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    let dir = PathBuf::from(appdata).join("foreman");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Resolve (creating if needed) the per-name theme directory:
/// `%APPDATA%\foreman\themes`. User themes are stored one JSON file per name
/// here; the built-in is code-only and never written. Same `None`-on-failure
/// contract as [`config_dir`] — callers fall back to in-code defaults.
pub fn themes_dir() -> Option<PathBuf> {
    let dir = config_dir()?.join("themes");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Load a JSON config file from `dir`. Tolerant by design: a missing file, an
/// unreadable file, or invalid JSON all fall back to `T::default()`. Invalid
/// bytes are backed up before defaults may be saved; failed reads or backups
/// protect the original from writes. Warnings are queued for the GUI.
/// [`load_json`] is the `config_dir()` flavor.
pub fn load_json_from<T: DeserializeOwned + Default>(dir: &std::path::Path, file: &str) -> T {
    let path = dir.join(file);
    let text = match std::fs::read(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            load_warning(
                &path,
                format!(
                    "Could not read {}: {e}. Using defaults; saves to this file are disabled until it loads successfully.",
                    path.display()
                ),
                true,
            );
            return T::default();
        }
    };
    match serde_json::from_slice(&text) {
        Ok(v) => {
            LOAD_RECOVERY
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .protected
                .remove(&path);
            v
        }
        Err(e) => {
            match backup_invalid(&path, &text) {
                Ok(backup) => {
                    LOAD_RECOVERY
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .protected
                        .remove(&path);
                    load_warning(
                        &path,
                        format!(
                            "{} is invalid: {e}. Using defaults. Original saved to {}.",
                            path.display(),
                            backup.display()
                        ),
                        false,
                    );
                }
                Err(backup_error) => load_warning(
                    &path,
                    format!(
                        "{} is invalid: {e}. Using defaults, but backup failed: {backup_error}. Saves to this file are disabled until it loads successfully.",
                        path.display()
                    ),
                    true,
                ),
            }
            T::default()
        }
    }
}

/// Parse a JSON file from `dir` WITHOUT the recovery machinery of
/// [`load_json_from`]: no backup, no rename, no protected-path bookkeeping.
/// For readers that must leave a half-written file alone (the theme disk poll
/// sees editors that truncate-then-write) and report the error instead.
pub fn parse_json_from<T: DeserializeOwned>(
    dir: &std::path::Path,
    file: &str,
) -> Result<T, ParseError> {
    let path = dir.join(file);
    let text =
        std::fs::read(&path).map_err(|e| ParseError::Io(format!("{}: {e}", path.display())))?;
    // Editors on Windows like to prepend a UTF-8 BOM; serde_json rejects it.
    let text = text.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&text);
    serde_json::from_slice(text)
        .map_err(|e| ParseError::Invalid(format!("{}: {e}", path.display())))
}

/// Why [`parse_json_from`] could not produce a value. `Io` is usually
/// transient (an editor holding the file, a sharing violation mid-write) and
/// worth retrying; `Invalid` is the user's problem to fix and worth a toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    Io(String),
    Invalid(String),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Io(s) | ParseError::Invalid(s) => f.write_str(s),
        }
    }
}

/// Write a JSON file atomically into `dir`: serialize, write a sibling temp
/// file, then rename it over the target. A crash mid-write leaves the previous
/// good file intact (a bare `write` could truncate it). Errors are returned,
/// never panicked. [`save_json`] is the `config_dir()` flavor.
pub fn save_json_in<T: Serialize>(
    dir: &std::path::Path,
    file: &str,
    value: &T,
) -> Result<(), String> {
    let path = dir.join(file);
    if LOAD_RECOVERY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .protected
        .contains(&path)
    {
        return Err(format!(
            "refusing to overwrite unpreserved config {}",
            path.display()
        ));
    }
    let tmp = dir.join(tmp_name(file));
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| format!("could not serialize {file}: {e}"))?;
    std::fs::write(&tmp, json).map_err(|e| format!("could not write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not commit {}: {e}", path.display())
    })?;
    Ok(())
}

/// Staging name for one [`save_json_in`] call. Unique per process and per
/// call: the installed app and a dev build share `%APPDATA%\foreman`, and a
/// fixed `{file}.tmp` let one writer rename the other's half-written bytes.
fn tmp_name(file: &str) -> String {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{file}.{}-{sequence}.tmp", std::process::id())
}

/// Load a JSON config file from the foreman config dir. Tolerant by design:
/// a missing file, an unreadable file, or invalid JSON all fall back to
/// `T::default()`. Never panics — a bad config must not take the app down.
pub fn load_json<T: DeserializeOwned + Default>(file: &str) -> T {
    let Some(dir) = config_dir() else {
        return T::default();
    };
    load_json_from(&dir, file)
}

/// Write a JSON config file atomically into the foreman config dir. Errors are
/// returned, never panicked, so the caller can surface them.
pub fn save_json<T: Serialize>(file: &str, value: &T) -> Result<(), String> {
    let dir = config_dir()
        .ok_or_else(|| "APPDATA is not set; cannot locate the config directory".to_string())?;
    save_json_in(&dir, file, value)
}

/// What a bare "new terminal" runs. Custom command lines are a later phase
/// (Shell is a Copy enum; a String variant ripples through every spawn site).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultShell {
    PowerShell,
    Cmd,
    Sh,
}

impl DefaultShell {
    pub fn to_shell(self) -> crate::terminal::Shell {
        match self {
            DefaultShell::PowerShell => crate::terminal::Shell::PowerShell,
            DefaultShell::Cmd => crate::terminal::Shell::Cmd,
            DefaultShell::Sh => crate::terminal::Shell::Bash,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            DefaultShell::PowerShell => "PowerShell",
            DefaultShell::Cmd => "CMD",
            DefaultShell::Sh => "SH",
        }
    }
}

/// Installed agent CLI Foreman asks to generate a Session title. This is
/// independent of which agent owns the source Session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamingProvider {
    #[default]
    Codex,
    Claude,
    Grok,
}

impl NamingProvider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Grok => "Grok",
        }
    }

    /// Safe initial model when switching providers. Codex intentionally uses
    /// Luna; the other CLIs use their own configured default until the user
    /// enters an exact provider-specific model id.
    pub fn initial_model(self) -> &'static str {
        match self {
            Self::Codex => "gpt-5.6-luna",
            Self::Claude | Self::Grok => "",
        }
    }
}

/// Persisted app settings (`%APPDATA%\foreman\settings.json`). Flat by design:
/// `#[serde(default)]` means a missing file, a missing field, or extra fields
/// written by a newer foreman all load cleanly — so adding a setting later never
/// breaks an existing file. Add new fields here as more settings become persisted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Global terminal text size, shared by every pane.
    pub font_size: f32,
    /// Task-manager panel collapsed to the icon rail.
    pub panel_collapsed: bool,
    /// Task-manager panel width when expanded (px).
    pub panel_width: f32,
    /// Edge the task-manager panel is docked against. Survives minimize-all
    /// and restart; only changes when the user moves the panel in the tree.
    pub panel_dock: crate::wm::Dir,
    /// Which list the task-manager panel shows: projects or agents by state.
    pub panel_mode: crate::panel::PanelMode,
    /// What the panel's Agents list is sectioned by.
    pub panel_agent_sort: crate::panel::AgentSort,
    /// Master switch for Bell attention (the visual pulse; any later sound or
    /// push notification must honor the same key). Edited in the Bell pane
    /// (`Field::BellOn`). Missing key = on.
    pub bell: bool,
    // -- terminal --
    /// What a bare new terminal spawns.
    pub default_shell: DefaultShell,
    /// History kept per pane, in lines.
    pub scrollback_lines: u32,
    /// Lines scrolled per wheel notch.
    pub scroll_speed: f32,
    /// Font points added/removed per Ctrl+Scroll notch.
    pub zoom_step: f32,
    /// Selection lands on the clipboard immediately.
    pub copy_on_select: bool,
    /// Confirm before pasting text containing newlines.
    pub paste_warn_multiline: bool,
    // -- bell & alerts --
    /// Seconds for one full breathe of the amber bell pulse.
    pub bell_period: f32,
    /// How long a toast notification lingers, in seconds.
    pub toast_secs: f32,
    // -- window manager --
    /// New terminals open floating instead of joining the tiling tree.
    pub new_windows_float: bool,
    /// Hovering a pane focuses it without a click.
    pub focus_follows_mouse: bool,
    /// Slight darkening on everything but the focused terminal.
    pub dim_unfocused: bool,
    // -- agents --
    /// Write foreman-dispatch/foreman-chat skills into Claude & Codex dirs on launch.
    pub install_skills: bool,
    /// Dispatch each card into its own git worktree under
    /// `.foreman/worktrees/<id>` (spec: dispatch-worktrees). Off = dispatch
    /// in the project cwd as before. Silently skipped when the cwd is not
    /// inside a git repository.
    pub dispatch_worktrees: bool,
    /// Generate one title from the first meaningful prompt in each new agent
    /// Session. Off by default because the prompt crosses a provider boundary.
    pub auto_name_agent_sessions: bool,
    /// Show Working / Needs you / Idle on agent rows in the Sessions panel.
    /// Enabling installs guarded global lifecycle hooks; disabling removes them.
    pub agent_state_badges: bool,
    /// Installed CLI used for Session-title generation.
    pub title_provider: NamingProvider,
    /// Provider model id. Blank means that CLI's configured default.
    pub title_model: String,
    /// Seconds since last heard-from before a Crew member shows its age in amber.
    pub crew_stale_secs: u32,
    /// Default quiescence wait for `foreman send` when the caller omits one.
    pub send_settle_ms: u64,
    /// Accept chat/status/snapshot from the PCs in `remote_peers` over
    /// Tailscale (`control::serve_remote`). Off by default: a chat post lands
    /// in an agent's prompt, so this is who may instruct your agents.
    pub remote_listen: bool,
    /// Tailscale names or IPs allowed to connect. An entry is also that PC's
    /// label in chat (`desk/p2/t3`), so prefer the name `--host` would dial.
    /// No settings-menu row by choice: edited live with `foreman peers add|rm`.
    pub remote_peers: Vec<String>,
    /// PCs this foreman opens Remote Sessions on over SSH. Unrelated to
    /// `remote_peers` and Tailscale. An entry that does not parse is dropped
    /// alone, not the whole file.
    #[serde(deserialize_with = "crate::remote::deserialize_lenient")]
    pub remotes: Vec<crate::remote::Remote>,
    // -- startup --
    /// Reopen last session's projects and layout on launch.
    pub restore_workspace: bool,
    /// Where the directory picker starts browsing (blank = home).
    pub default_project_dir: String,
    /// Check GitHub releases for updates in the background on launch.
    pub update_check: bool,
    // -- appearance --
    /// Active color theme by name: the built-in `"Foreman Warm"` or a user
    /// theme file stem under `themes_dir()`. The Appearance pane sets this; the
    /// App resolves it to the live `Theme`.
    pub theme: String,
    // -- os window --
    /// Last OS main-window placement: outer position (physical px), inner
    /// size (points), the scale it was captured at, and whether it was
    /// maximized (the rect is then the normal rect un-maximize returns to).
    /// Captured per frame in `App::update` (never while minimized) and
    /// restored in `main`, after validating against the current monitors.
    /// File-only by choice: no settings-menu row — the window itself is the
    /// editor. `None` = default placement. See `src/window_placement.rs`.
    pub window: Option<crate::window_placement::WindowGeometry>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            font_size: DEFAULT_FONT_SIZE,
            panel_collapsed: false,
            panel_width: crate::panel::PANEL_W,
            panel_dock: crate::wm::Dir::Right,
            panel_mode: crate::panel::PanelMode::Projects,
            panel_agent_sort: crate::panel::AgentSort::Status,
            bell: true,
            default_shell: DefaultShell::PowerShell,
            scrollback_lines: 10_000,
            scroll_speed: crate::input::LINES_PER_NOTCH as f32,
            zoom_step: FONT_ZOOM_STEP,
            copy_on_select: false,
            paste_warn_multiline: true,
            bell_period: crate::theme::BELL_PERIOD as f32,
            toast_secs: 6.0,
            new_windows_float: false,
            focus_follows_mouse: false,
            dim_unfocused: false,
            install_skills: true,
            dispatch_worktrees: true,
            auto_name_agent_sessions: false,
            agent_state_badges: false,
            title_provider: NamingProvider::Codex,
            title_model: "gpt-5.6-luna".into(),
            crew_stale_secs: 300,
            send_settle_ms: 120,
            remote_listen: false,
            remote_peers: Vec::new(),
            remotes: Vec::new(),
            restore_workspace: true,
            default_project_dir: String::new(),
            update_check: true,
            theme: DEFAULT_THEME.into(),
            window: None,
        }
    }
}

impl Settings {
    /// Load from `settings.json`, falling back to defaults on any problem.
    pub fn load() -> Self {
        let mut s: Self = load_json(SETTINGS_FILE);
        s.sanitize();
        s
    }

    /// Persist atomically to `settings.json`.
    pub fn save(&self) -> Result<(), String> {
        save_json(SETTINGS_FILE, self)
    }

    /// Clamp every numeric field to its legal range. Runs on load so a
    /// hand-edited file can't violate invariants (notably: settle must stay
    /// far below control.rs REPLY_TIMEOUT via wm.rs MAX_SETTLE_MS).
    pub fn sanitize(&mut self) {
        self.font_size = self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        self.scrollback_lines = self.scrollback_lines.clamp(100, 1_000_000);
        self.scroll_speed = self.scroll_speed.clamp(1.0, 30.0);
        self.zoom_step = self.zoom_step.clamp(0.25, 5.0);
        self.bell_period = self.bell_period.clamp(0.4, 5.0);
        self.toast_secs = self.toast_secs.clamp(1.0, 30.0);
        self.crew_stale_secs = self.crew_stale_secs.clamp(30, 3600);
        self.send_settle_ms = self.send_settle_ms.min(2000);
        // A peer entry becomes a chat sender label and a `--host` argument:
        // keep only hostname/IPv4 characters (no `/`, no spaces).
        self.remote_peers = std::mem::take(&mut self.remote_peers)
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| valid_peer(p))
            .take(MAX_PEERS)
            .collect();
        self.remotes = crate::remote::sanitize(std::mem::take(&mut self.remotes));
        self.title_model = self
            .title_model
            .trim()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(128)
            .collect();
        // Empty theme name self-heals to the built-in. Unknown names are not
        // validated here; Duplicate creates a user theme, it does not check this.
        if self.theme.trim().is_empty() {
            self.theme = DEFAULT_THEME.into();
        }
        // Garbage geometry (0x0, 1e9, NaN, a bogus scale) means the default
        // placement, never a window you cannot see or grab.
        if self.window.is_some_and(|g| !g.is_sane()) {
            self.window = None;
        }
    }
}

/// Most entries `Settings::remote_peers` keeps.
pub const MAX_PEERS: usize = 32;

/// A `remote_peers` entry: hostname or IPv4 characters only. The entry is
/// shown to agents as a chat sender label and passed to `--host`, so no `/`,
/// no whitespace, nothing a shell or the `host/pN/tN` id could misread.
pub fn valid_peer(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 253
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Seed the frame's settings into egui context data so deep consumers
/// (terminal.rs, wm.rs, chat_view.rs) can read them without threading a
/// parameter through every call. Same pattern as terminal::font_size.
pub fn seed_live(ctx: &eframe::egui::Context, s: &Settings) {
    let arc = std::sync::Arc::new(s.clone());
    ctx.data_mut(|d| d.insert_temp(eframe::egui::Id::new("foreman::settings"), arc));
}

/// The settings seeded this frame (defaults before the app's first seed).
pub fn live(ctx: &eframe::egui::Context) -> std::sync::Arc<Settings> {
    ctx.data_mut(|d| d.get_temp(eframe::egui::Id::new("foreman::settings")))
        .unwrap_or_else(|| std::sync::Arc::new(Settings::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_backup_prevents_overwrite_until_a_valid_file_is_loaded() {
        let dir = tempfile::tempdir().unwrap();
        // The original fits a filesystem component; its backup suffix cannot.
        let filename = format!("{}.json", "a".repeat(230));
        let path = dir.path().join(&filename);
        let original = br#"{"font_size":"13"}"#;
        std::fs::write(&path, original).unwrap();
        let defaults: Settings = load_json_from(dir.path(), &filename);
        let error = save_json_in(dir.path(), &filename, &defaults).unwrap_err();
        assert!(error.contains("refusing to overwrite unpreserved config"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        // A deliberate external repair and reload lifts protection.
        std::fs::write(&path, br#"{"font_size":17}"#).unwrap();
        let repaired: Settings = load_json_from(dir.path(), &filename);
        assert_eq!(repaired.font_size, 17.0);
        save_json_in(dir.path(), &filename, &repaired).unwrap();
    }

    #[test]
    fn wrong_typed_settings_survive_a_default_save_in_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let original = br#"{"font_size":"13","bell":false}"#;
        std::fs::write(dir.path().join("settings.json"), original).unwrap();
        let settings: Settings = load_json_from(dir.path(), "settings.json");
        assert_eq!(settings.font_size, DEFAULT_FONT_SIZE);
        save_json_in(dir.path(), "settings.json", &settings).unwrap();
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("settings.json.corrupt-")
            })
            .expect("invalid settings must be preserved before defaults can replace them");
        assert_eq!(std::fs::read(backup.path()).unwrap(), original);
    }

    #[test]
    fn json_helpers_round_trip_in_an_arbitrary_dir() {
        // The dir-parameterized helpers write and read from any directory (used
        // for per-name theme files under themes_dir()), keeping the atomic
        // tmp+rename + tolerant-load contract of the config_dir() flavor.
        #[derive(Serialize, Deserialize, Default, PartialEq, Debug)]
        struct Sample {
            n: u32,
            s: String,
        }
        // Fixed unique subdir name — no time/random in the test body.
        let dir = std::env::temp_dir().join("foreman-test-json-helpers-16");
        std::fs::create_dir_all(&dir).unwrap();
        let file = "sample.json";
        let v = Sample {
            n: 42,
            s: "hi".into(),
        };
        save_json_in(&dir, file, &v).unwrap();
        let back: Sample = load_json_from(&dir, file);
        assert_eq!(back, v);
        // A missing file loads as the default (tolerant-load contract).
        let missing: Sample = load_json_from(&dir, "does-not-exist.json");
        assert_eq!(missing, Sample::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_names_are_unique_per_process_and_call() {
        let a = tmp_name("project-layouts.json");
        let b = tmp_name("project-layouts.json");
        assert_ne!(a, b);
        let pid = std::process::id().to_string();
        assert!(
            a.starts_with(&format!("project-layouts.json.{pid}-")),
            "{a}"
        );
        assert!(a.ends_with(".tmp"), "{a}");
    }

    #[test]
    fn save_leaves_no_staging_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        save_json_in(dir.path(), "a.json", &1u32).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.json"]);
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        // An empty object (or a file written before `font_size` existed) loads as
        // the full default — the forward/back-compat property the layer promises.
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.font_size, DEFAULT_FONT_SIZE);
        assert!(!s.panel_collapsed);
        assert_eq!(s.panel_width, crate::panel::PANEL_W);
        assert_eq!(s.panel_dock, crate::wm::Dir::Right);
    }

    #[test]
    fn known_field_round_trips() {
        let s: Settings = serde_json::from_str(r#"{"font_size": 20.0}"#).unwrap();
        assert_eq!(s.font_size, 20.0);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.font_size, 20.0);
    }

    #[test]
    fn bell_defaults_on_and_round_trips() {
        // Missing key = on (the #[serde(default)] contract for new fields).
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.bell, "missing bell key must mean on");
        // Explicit false parses and survives a round trip.
        let s: Settings = serde_json::from_str(r#"{"bell": false}"#).unwrap();
        assert!(!s.bell);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(!back.bell);
    }

    #[test]
    fn unknown_fields_are_ignored() {
        // A newer foreman's extra keys must not fail an older parse.
        let s: Settings =
            serde_json::from_str(r#"{"font_size": 15.0, "future_setting": true}"#).unwrap();
        assert_eq!(s.font_size, 15.0);
    }

    #[test]
    fn new_fields_default_when_missing_from_old_file() {
        // An old settings.json (font_size only) must load with every new field
        // at its default — the serde(default) contract.
        let s: Settings = serde_json::from_str(r#"{ "font_size": 15.0 }"#).unwrap();
        assert_eq!(s.default_shell, DefaultShell::PowerShell);
        assert_eq!(s.scrollback_lines, 10_000);
        assert_eq!(s.scroll_speed, 3.0);
        assert_eq!(s.zoom_step, 1.0);
        assert!(!s.copy_on_select);
        assert!(s.paste_warn_multiline);
        assert_eq!(s.bell_period, 1.2);
        assert_eq!(s.toast_secs, 6.0);
        assert!(!s.new_windows_float);
        assert!(!s.focus_follows_mouse);
        assert!(!s.dim_unfocused);
        assert!(s.install_skills);
        assert!(s.dispatch_worktrees);
        assert_eq!(s.crew_stale_secs, 300);
        assert_eq!(s.send_settle_ms, 120);
        assert!(!s.auto_name_agent_sessions);
        assert!(!s.agent_state_badges);
        assert_eq!(s.title_provider, NamingProvider::Codex);
        assert_eq!(s.title_model, "gpt-5.6-luna");
        assert!(s.restore_workspace);
        assert_eq!(s.default_project_dir, "");
        assert!(s.update_check);
        assert_eq!(s.theme, "Foreman Warm");
        assert_eq!(s.window, None);
    }

    #[test]
    fn window_geometry_round_trips_and_defaults_to_none() {
        // Old file without the field: default placement.
        let s: Settings = serde_json::from_str(r#"{"font_size": 13.0}"#).unwrap();
        assert_eq!(s.window, None);
        let json = r#"{"window": {"x": -1800, "y": 42, "w": 1280.0, "h": 800.0, "ppp": 1.25, "maximized": true}}"#;
        let s: Settings = serde_json::from_str(json).unwrap();
        let g = s.window.expect("field parses");
        assert_eq!(
            (g.x, g.y, g.w, g.h, g.ppp, g.maximized),
            (-1800, 42, 1280.0, 800.0, 1.25, true)
        );
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.window, Some(g));
        // Unknown keys inside the nested object are ignored too.
        let s: Settings = serde_json::from_str(
            r#"{"window": {"x": 1, "y": 2, "w": 800.0, "h": 600.0, "ppp": 1.0, "maximized": false, "future": 1}}"#,
        )
        .unwrap();
        assert_eq!(s.window.map(|g| g.x), Some(1));
    }

    #[test]
    fn sanitize_drops_garbage_window_geometry() {
        use crate::window_placement::WindowGeometry;
        let bad = [
            r#"{"x": 0, "y": 0, "w": 0.0, "h": 0.0, "ppp": 1.0, "maximized": false}"#,
            r#"{"x": 0, "y": 0, "w": 1e9, "h": 800.0, "ppp": 1.0, "maximized": false}"#,
            r#"{"x": 0, "y": 0, "w": -1280.0, "h": 800.0, "ppp": 1.0, "maximized": false}"#,
            r#"{"x": 0, "y": 0, "w": 1280.0, "h": 800.0, "ppp": 0.0, "maximized": false}"#,
            r#"{"x": 2000000000, "y": 0, "w": 1280.0, "h": 800.0, "ppp": 1.0, "maximized": false}"#,
        ];
        for b in bad {
            let mut s: Settings = serde_json::from_str(&format!(r#"{{"window": {b}}}"#)).unwrap();
            assert!(s.window.is_some(), "{b} should parse before sanitize");
            s.sanitize();
            assert_eq!(s.window, None, "{b} must sanitize to None");
        }
        // A fractional x fails to parse as i32 (NaN cannot even be encoded in
        // JSON); the whole file then falls back to defaults via load_json.
        assert!(
            serde_json::from_str::<Settings>(
                r#"{"window": {"x": 1.5, "y": 0, "w": 1280.0, "h": 800.0, "ppp": 1.0, "maximized": false}}"#
            )
            .is_err()
        );
        let mut ok = Settings::default();
        ok.window = Some(WindowGeometry {
            x: -5,
            y: 7,
            w: 1280.0,
            h: 800.0,
            ppp: 1.5,
            maximized: false,
        });
        ok.sanitize();
        assert!(ok.window.is_some(), "sane geometry survives sanitize");
    }

    #[test]
    fn dispatch_worktrees_defaults_on_for_old_settings_files() {
        let s: Settings = serde_json::from_str(r#"{"font_size":13.0}"#).unwrap();
        assert!(s.dispatch_worktrees);
        let off: Settings = serde_json::from_str(r#"{"dispatch_worktrees":false}"#).unwrap();
        assert!(!off.dispatch_worktrees);
    }

    #[test]
    fn theme_defaults_to_foreman_warm_and_sanitizes_empty() {
        assert_eq!(Settings::default().theme, "Foreman Warm");
        // The default name must match the built-in theme's name so a fresh
        // Settings resolves to the built-in (never a missing user file).
        assert_eq!(DEFAULT_THEME, crate::appearance::BUILTIN);
        let mut s = Settings::default();
        s.theme = String::new();
        s.sanitize();
        assert_eq!(s.theme, "Foreman Warm"); // empty self-heals
    }

    #[test]
    fn remote_is_off_by_default_and_peer_entries_are_sanitized() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(!s.remote_listen);
        assert!(s.remote_peers.is_empty());
        let mut s: Settings = serde_json::from_str(
            r#"{"remote_listen":true,"remote_peers":[" desk ","100.101.102.103","a/b","two words",""]}"#,
        )
        .unwrap();
        s.sanitize();
        assert!(s.remote_listen);
        assert_eq!(s.remote_peers, vec!["desk", "100.101.102.103"]);
    }

    #[test]
    fn remotes_round_trip_and_bad_entries_drop_alone() {
        let mut s: Settings = serde_json::from_str(
            r#"{"font_size":20.0,"remotes":[
                {"name":"desk","target":"andy@desk","shell":"Pwsh","dirs":{"H:\\src\\foreman":"C:\\src\\foreman"}},
                {"name":"desk","target":"dup"},
                {"name":"local","target":"x"},
                {"name":"evil","target":"-oProxyCommand=calc"},
                {"name":"typo","target":"x","shell":"Bash"},
                {"name":"linux","target":"box"}
            ]}"#,
        )
        .unwrap();
        s.sanitize();
        assert_eq!(
            s.font_size, 20.0,
            "a bad Remote must not reset other settings"
        );
        let names: Vec<_> = s.remotes.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["desk", "linux"]);
        assert_eq!(s.remotes[0].shell, crate::remote::RemoteShell::Pwsh);
        assert_eq!(s.remotes[0].dirs[r"H:\src\foreman"], r"C:\src\foreman");
        assert_eq!(s.remotes[1].shell, crate::remote::RemoteShell::Posix);
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn sanitize_clamps_hand_edited_values() {
        let mut s = Settings::default();
        s.send_settle_ms = 999_999; // must never approach MAX_SETTLE_MS (4000)
        s.scrollback_lines = 7;
        s.scroll_speed = 0.0;
        s.zoom_step = 100.0;
        s.bell_period = 0.0;
        s.toast_secs = 0.0;
        s.crew_stale_secs = 1;
        s.sanitize();
        assert_eq!(s.send_settle_ms, 2000);
        assert_eq!(s.scrollback_lines, 100);
        assert_eq!(s.scroll_speed, 1.0);
        assert_eq!(s.zoom_step, 5.0);
        assert_eq!(s.bell_period, 0.4);
        assert_eq!(s.toast_secs, 1.0);
        assert_eq!(s.crew_stale_secs, 30);
    }

    #[test]
    fn default_shell_maps_to_terminal_shell() {
        use crate::terminal::Shell;
        assert_eq!(DefaultShell::PowerShell.to_shell(), Shell::PowerShell);
        assert_eq!(DefaultShell::Cmd.to_shell(), Shell::Cmd);
        assert_eq!(DefaultShell::Sh.to_shell(), Shell::Bash);
    }

    #[test]
    fn settings_roundtrip_preserves_new_fields() {
        let mut s = Settings::default();
        s.default_shell = DefaultShell::Cmd;
        s.copy_on_select = true;
        s.default_project_dir = "H:\\claude code".into();
        s.auto_name_agent_sessions = true;
        s.agent_state_badges = true;
        s.title_provider = NamingProvider::Grok;
        s.title_model = "grok-code-fast-1".into();
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.default_shell, DefaultShell::Cmd);
        assert!(back.copy_on_select);
        assert_eq!(back.default_project_dir, "H:\\claude code");
        assert!(back.auto_name_agent_sessions);
        assert!(back.agent_state_badges);
        assert_eq!(back.title_provider, NamingProvider::Grok);
        assert_eq!(back.title_model, "grok-code-fast-1");
    }

    #[test]
    fn title_model_is_trimmed_and_bounded_on_load() {
        let mut s = Settings::default();
        s.title_model = format!("  {}\n{}  ", "x".repeat(100), "x".repeat(100));
        s.sanitize();
        assert_eq!(s.title_model.len(), 128);
        assert!(s.title_model.chars().all(|c| c == 'x'));
    }
}
