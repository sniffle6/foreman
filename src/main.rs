// Release builds are GUI-subsystem so launching foreman.exe from Explorer, a
// shortcut, or a taskbar pin never opens a console window. Debug builds stay
// console-subsystem so eprintln/panic output lands somewhere during
// development. Shells reach the CLI through the console-subsystem foreman.com
// shim (src/bin/foreman-cli.rs), which PowerShell and cmd waits on.
// Never the test binary: with no console of its own, every console program a
// test starts (git, a shell) opens a visible window. `cargo test --release`
// opened hundreds.
#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod agent_command;
mod agent_hooks;
mod agent_state;
mod ai_oneshot;
mod appearance;
mod assignment_hook;
mod assignments;
mod board;
mod caret;
mod chat;
mod chat_view;
mod config;
mod confirm;
mod conpty_install;
mod contrast;
mod control;
mod dirpicker;
mod emoji_raster;
mod frame;
mod geom;
mod git_history;
mod graphics;
mod hover_menu;
mod hyperlink;
mod icat;
mod icons;
mod imageview;
mod input;
mod inspect;
mod integrate;
mod job;
mod kanban;
mod keymap;
mod landing;
mod launcher;
mod layout;
mod layout_library;
mod layout_prompt;
mod notify;
mod panel;
mod plan_view;
mod proc;
mod project_layout;
mod psreadline;
mod ready;
mod recents;
mod release;
mod remote;
mod remote_browse;
mod remote_browse_ui;
mod remote_git;
mod remote_install;
mod remote_probe;
mod remotes_pane;
mod search;
mod settings;
mod settings_menu;
mod skills_install;
mod terminal;
mod terminal_font;
mod terminal_titles;
mod theme;
mod theme_expert;
mod title_notify;
mod update;
mod view_scale;
mod window_placement;
mod wm;
mod workspace;

use eframe::egui;
use wm::WindowManager;

/// The complete background I/O lane for automatic agent-session naming.
/// Keeping it as one value prevents App construction from exposing each
/// internal channel as an unrelated dependency.
struct TitleRuntime {
    events: std::sync::mpsc::Receiver<title_notify::TitlePromptEvent>,
    requests: std::sync::mpsc::SyncSender<terminal_titles::TitleRequest>,
    results: std::sync::mpsc::Receiver<terminal_titles::TitleResult>,
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    hook_install: Option<std::sync::mpsc::Receiver<agent_hooks::InstallReport>>,
}

struct App {
    desktop: WindowManager,
    started: bool,
    /// Target state for the hover-revealed OS title bar (drives the slide).
    chrome_open: bool,
    /// When the pointer entered the reveal zone while fully closed (dwell
    /// timer: open only after this ages past `CHROME_OPEN_DWELL`).
    chrome_enter_since: Option<f64>,
    /// When the pointer left the keep-open zone while the bar was open
    /// (coyote timer: close only after this ages past `CHROME_COYOTE`).
    chrome_leave_since: Option<f64>,
    /// Last frame's slide progress (0 closed → 1 open). Used so a mid-close
    /// re-hover over the still-visible bar can re-expand before `t` hits 0.
    chrome_t: f32,
    /// Agent-dispatch requests from the control pipe thread.
    ctrl: std::sync::mpsc::Receiver<control::CtrlMsg>,
    /// Passive first-prompt notices from per-agent hooks.
    title_events: std::sync::mpsc::Receiver<title_notify::TitlePromptEvent>,
    /// Bounded submission side of the one global provider worker.
    title_requests: std::sync::mpsc::SyncSender<terminal_titles::TitleRequest>,
    /// Completed (or safely failed) provider requests.
    title_results: std::sync::mpsc::Receiver<terminal_titles::TitleResult>,
    /// Invalidates queued/in-flight results when naming settings change.
    title_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// At most one background hook installation/update at a time.
    hook_install: Option<std::sync::mpsc::Receiver<agent_hooks::InstallReport>>,
    /// A hook install was requested while one was running; rerun when it ends.
    hook_reinstall: bool,
    /// Content-free, rate-limited GUI diagnostic for the title lane. Release
    /// builds have no useful stderr surface, so provider failures must not be
    /// invisible to the user.
    last_title_error: Option<(terminal_titles::TitleError, std::time::Instant)>,
    /// Update-check events from the worker (update::spawn); drained per-frame.
    update_rx: std::sync::mpsc::Receiver<update::Event>,
    /// Effects for the worker to execute (fetch now / open releases page).
    update_fx: std::sync::mpsc::Sender<update::Effect>,
    /// Current updater state; rendered by the panel chip (a later task).
    update_state: update::State,
    /// Deadline for the armed restart chip to auto-disarm (5s after the first
    /// click), or `None` when not armed. Cleared on any state other than
    /// `ReadyToRestart { armed: true }`.
    arm_deadline: Option<std::time::Instant>,
    /// Persisted app settings. Seeded into egui's per-context data each frame and
    /// read back to capture edits from any channel: Ctrl+Scroll/Ctrl+0 zoom, panel
    /// collapse/dock, and the settings menu.
    settings: config::Settings,
    /// Set when the live settings diverged from `settings` (font zoom, panel prefs,
    /// or a settings-menu edit); the change is written to disk only after a short
    /// debounce so a whole scroll gesture or a burst of edits persists once.
    font_dirty_at: Option<std::time::Instant>,
    /// A saved OS-window placement still being nudged into place after launch
    /// (`window_placement::Restore`). Geometry capture is suspended until it
    /// finishes so a pre-correction frame never overwrites the saved rect.
    window_restore: Option<window_placement::Restore>,
    /// Set when the desktop workspace layout changed; written after debounce.
    workspace_dirty_at: Option<std::time::Instant>,
    /// The active color theme, resolved from `settings.theme` (the name) and
    /// seeded into ctx data each frame like `settings`. The Appearance pane edits
    /// it live through the ctx seam; the App reads the edit back here.
    active_theme: std::sync::Arc<crate::theme::Theme>,
    /// The name `active_theme` was resolved from. When `settings.theme` diverges
    /// (a preset switch / Duplicate), the App reloads `active_theme` from the new
    /// name — this tracks the last-loaded name so a reload fires exactly once.
    active_theme_name: String,
    /// Set when a live theme edit diverged from `active_theme`; the edit is
    /// written to the user theme file only after a debounce (mirrors
    /// `font_dirty_at`). The built-in is never written.
    theme_dirty_at: Option<std::time::Instant>,
    /// The active theme file's mtime as of our last load or save. The disk poll
    /// compares against it so a hand edit applies live and our own write is
    /// never mistaken for one (`THEME_POLL_EVERY`).
    theme_file_mtime: Option<std::time::SystemTime>,
    /// An mtime that failed to parse — toasted once, then ignored until the
    /// file changes again.
    theme_bad_mtime: Option<std::time::SystemTime>,
    theme_poll_at: std::time::Instant,
    /// Last time anything happened (input, PTY output, control msg). Drives the
    /// adaptive repaint cadence: fast while recently active, slow when idle.
    last_activity: Option<std::time::Instant>,
    /// Set once the quit confirm was accepted, so the next viewport Close isn't
    /// intercepted again.
    force_quit: bool,
    /// The empty-state landing screen (wordmark + inline picker + session
    /// icons), shown when no project is visible (`should_show_landing`) and
    /// `landing_enabled` — including when every project is merely minimized.
    landing: landing::Landing,
    /// Default-on: an empty *visible* desktop shows the landing beside the
    /// Sessions panel. `FOREMAN_NO_LANDING=1` restores the old behavior
    /// (startup auto-opens a project in cwd, closing the last project quits).
    landing_enabled: bool,
    /// Whether the landing rendered last frame. Its false→true edge re-opens and
    /// re-focuses the landing's picker (whose one-shot focus flag is otherwise
    /// spent after the first appearance).
    landing_shown: bool,
    /// App-global transient notifications (toasts), drawn on top of everything.
    notify: notify::Notifications,
    /// Recent-project MRU (recents.json), fed by the desktop's open drain.
    recents: recents::Recents,
}

/// Wait this long after the last settings change (zoom, panel prefs, or a menu
/// edit) before writing `settings.json`.
const FONT_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(400);
/// How often the active user theme's file is stat'ed for a hand edit. One
/// `metadata` call a second is noise; it only runs while no save is pending.
const THEME_POLL_EVERY: std::time::Duration = std::time::Duration::from_secs(1);
/// Wait this long after the last structural workspace change before writing
/// `workspace.json` (slightly longer than font — capture walks the full tree).
const WORKSPACE_SAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(600);

impl App {
    fn new(
        ctrl: std::sync::mpsc::Receiver<control::CtrlMsg>,
        update_rx: std::sync::mpsc::Receiver<update::Event>,
        update_fx: std::sync::mpsc::Sender<update::Effect>,
        title: TitleRuntime,
        window_restore: Option<window_placement::WindowGeometry>,
    ) -> Self {
        // Debug-only preview: FOREMAN_UPDATE_TEST picks an initial update::State
        // so every chip variant can be seen/screenshotted without a real newer
        // release. Unknown non-empty values fall back to the plain Notify look
        // (backward compatible with the old `=1` toggle).
        fn fake_offer() -> update::Offer {
            update::Offer {
                version: "v9.9.9".into(),
                html_url: update::RELEASES_URL.into(),
                // Real assets (not None) so the offer looks realistic. The URL is
                // unroutable, but that's moot in debug: the update worker is never
                // spawned here (see the `cfg!(debug_assertions)` gate below), so
                // clicking `apply` just stalls in `Downloading — 0%` rather than
                // actually hitting the network.
                zip: Some(update::Asset {
                    name: "foreman-v9.9.9-x86_64-windows.zip".into(),
                    browser_download_url: "http://127.0.0.1:9/x".into(),
                }),
                sums: Some(update::Asset {
                    name: "SHA256SUMS.txt".into(),
                    browser_download_url: "http://127.0.0.1:9/x".into(),
                }),
            }
        }
        let update_state = if cfg!(debug_assertions) {
            match std::env::var("FOREMAN_UPDATE_TEST").ok().as_deref() {
                None | Some("") => update::State::Idle,
                Some("apply") => update::State::UpdateAvailable {
                    offer: fake_offer(),
                    can_apply: true,
                },
                Some("down") => update::State::Downloading {
                    offer: fake_offer(),
                    progress: 0.43,
                },
                Some("ready") => update::State::ReadyToRestart {
                    armed: false,
                    version: "v9.9.9".into(),
                },
                Some("armed") => update::State::ReadyToRestart {
                    armed: true,
                    version: "v9.9.9".into(),
                },
                Some("err") => update::State::Error {
                    offer: fake_offer(),
                    retryable: true,
                },
                Some("errswap") => update::State::Error {
                    offer: fake_offer(),
                    retryable: false,
                },
                Some(_) => update::State::UpdateAvailable {
                    offer: fake_offer(),
                    can_apply: false,
                },
            }
        } else {
            update::State::Idle
        };
        // Resolve the active theme from the persisted setting up front (the name
        // may reference a user theme file); both feed the struct literal below.
        let settings = config::Settings::load();
        let active_theme = std::sync::Arc::new(crate::theme::Theme::load(&settings.theme));
        let active_theme_name = settings.theme.clone();
        let theme_file_mtime = crate::theme::Theme::file_mtime(&settings.theme);
        Self {
            desktop: WindowManager::new().as_desktop(),
            started: false,
            chrome_open: false,
            chrome_enter_since: None,
            chrome_leave_since: None,
            chrome_t: 0.0,
            ctrl,
            title_events: title.events,
            title_requests: title.requests,
            title_results: title.results,
            title_epoch: title.epoch,
            hook_install: title.hook_install,
            hook_reinstall: false,
            last_title_error: None,
            update_rx,
            update_fx,
            update_state,
            arm_deadline: None,
            settings,
            font_dirty_at: None,
            window_restore: window_restore.map(window_placement::Restore::new),
            workspace_dirty_at: None,
            active_theme,
            active_theme_name,
            theme_dirty_at: None,
            theme_file_mtime,
            theme_bad_mtime: None,
            theme_poll_at: std::time::Instant::now(),
            last_activity: None,
            force_quit: false,
            landing: landing::Landing::new(
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            ),
            landing_enabled: std::env::var_os("FOREMAN_NO_LANDING").is_none(),
            landing_shown: false,
            notify: notify::Notifications::new(),
            recents: recents::Recents::load(),
        }
    }

    /// Capture the live desktop tree and write `workspace.json` immediately.
    /// Clears any pending debounce so a later frame does not double-write.
    fn flush_workspace(&mut self) {
        let snap = self.desktop.capture_workspace();
        if let Err(e) = snap.save() {
            eprintln!("foreman: could not save workspace: {e}");
        }
        self.workspace_dirty_at = None;
    }

    fn flush_all(&mut self) {
        let (settings, theme) = pending_preferences(
            self.font_dirty_at,
            self.theme_dirty_at,
            &self.active_theme_name,
        );
        if settings {
            if let Err(e) = self.settings.save() {
                eprintln!("foreman: could not save settings: {e}");
            }
            self.font_dirty_at = None;
        }
        if theme {
            if let Err(e) = self.active_theme.save(&self.active_theme_name) {
                eprintln!("foreman: could not save theme: {e}");
            }
            self.theme_file_mtime = crate::theme::Theme::file_mtime(&self.active_theme_name);
        }
        self.theme_dirty_at = None;
        self.flush_workspace();
    }

    fn drain_title_events(&mut self) -> bool {
        let mut activity = false;
        while let Ok(event) = self.title_events.try_recv() {
            activity = true;
            // State applies even while badges are hidden; the slots are reset
            // when the setting flips (see the settings-change block), so a
            // state frozen while the state hooks were absent is never shown.
            self.desktop.apply_hook_event(&event);
            if event.prompt.is_none() || !self.settings.auto_name_agent_sessions {
                continue;
            }
            let epoch = self.title_epoch.load(std::sync::atomic::Ordering::Acquire);
            let Some(request) = self.desktop.prepare_title_request(
                &event,
                self.settings.title_provider,
                &self.settings.title_model,
                epoch,
            ) else {
                continue;
            };
            if let Err(error) = self.title_requests.try_send(request) {
                let request = match error {
                    std::sync::mpsc::TrySendError::Full(request)
                    | std::sync::mpsc::TrySendError::Disconnected(request) => request,
                };
                self.desktop
                    .apply_title_result(terminal_titles::TitleResult {
                        identity: request.identity,
                        title: Err(terminal_titles::TitleError::Stale),
                    });
            }
        }
        while let Ok(result) = self.title_results.try_recv() {
            activity = true;
            if let Err(error) = &result.title {
                self.report_title_error(*error);
            }
            self.desktop.apply_title_result(result);
        }
        activity
    }

    fn report_title_error(&mut self, error: terminal_titles::TitleError) {
        if error == terminal_titles::TitleError::Stale {
            return;
        }
        let now = std::time::Instant::now();
        let should_report = self.last_title_error.is_none_or(|(prior, at)| {
            prior != error || at.elapsed() > std::time::Duration::from_secs(60)
        });
        if should_report {
            self.notify.push(
                notify::Level::Warning,
                format!("Session naming failed: {}", error.label()),
            );
            self.last_title_error = Some((error, now));
        }
    }

    /// At most one installer runs at a time; a request during a run is kept
    /// and replayed when it finishes, so a quick on-off-on never loses the
    /// final state.
    fn request_hook_install(&mut self, ctx: &egui::Context) {
        if self.hook_install.is_some() {
            self.hook_reinstall = true;
            return;
        }
        let wants = agent_hooks::HookWants::from_settings(&self.settings);
        self.hook_install = Some(agent_hooks::spawn_install(ctx.clone(), wants));
    }

    fn poll_hook_install(&mut self, ctx: &egui::Context) {
        let Some(receiver) = &self.hook_install else {
            return;
        };
        let Ok(report) = receiver.try_recv() else {
            return;
        };
        self.hook_install = None;
        if report.errors.is_empty() {
            let detail = if report.changed == 0 {
                "Agent hooks are up to date".to_string()
            } else {
                format!("Agent hooks installed ({})", report.changed)
            };
            self.notify.push(notify::Level::Success, detail);
        } else {
            self.notify.push(
                notify::Level::Error,
                format!("Agent hook install failed: {}", report.errors.join("; ")),
            );
        }
        for notice in report.notices {
            self.notify.push(notify::Level::Warning, notice);
        }
        if self.hook_reinstall {
            self.hook_reinstall = false;
            self.request_hook_install(ctx);
        }
    }

    /// Drain background-to-GUI channels without painting. `eframe` calls
    /// [`eframe::App::logic`] instead of [`eframe::App::ui`] while the native
    /// window is minimized or fully occluded, so this path must stay usable by
    /// both lifecycle callbacks.
    /// Answer one `foreman peers` request against the live settings.
    fn peers_ctrl(
        &mut self,
        req: &control::PeersRequest,
        ctx: &egui::Context,
    ) -> control::OpenReply {
        match control::apply_peers(&mut self.settings, req) {
            Err(e) => return control::OpenReply::err(e),
            Ok(false) => {}
            Ok(true) => {
                // Re-seed now: this can run after the frame's seed, and the
                // frame-end read-back would adopt the stale copy and undo it.
                config::seed_live(ctx, &self.settings);
                if let Err(e) = self.settings.save() {
                    return control::OpenReply::err(format!(
                        "changed for this run, but settings.json was not saved: {e}"
                    ));
                }
            }
        }
        control::OpenReply {
            ok: true,
            history: Some(control::peers_lines(
                &self.settings,
                control::tailscale_ip(),
            )),
            ..Default::default()
        }
    }

    fn service_background(&mut self, ctx: &egui::Context) -> bool {
        let mut ctrl_activity = false;
        while let Ok(msg) = self.ctrl.try_recv() {
            // `peers` edits settings, which the App owns, not the window manager.
            let msg = match msg {
                control::CtrlMsg::Peers(req, reply, sent) => {
                    if sent.elapsed() < control::REPLY_TIMEOUT {
                        let _ = reply.send(self.peers_ctrl(&req, ctx));
                    }
                    ctrl_activity = true;
                    continue;
                }
                other => other,
            };
            // Drops server-abandoned requests and undoes orphaned spawns; see
            // WindowManager::handle_ctrl for the reply-timeout contract.
            self.desktop.handle_ctrl(msg, ctx);
            ctrl_activity = true;
        }
        // `kanban dispatch` replies held on a worktree bring-up thread.
        self.desktop.poll_card_dispatches(ctx);

        while let Ok(ev) = self.update_rx.try_recv() {
            self.drive_update(ev, ctx);
        }
        if self.drain_title_events() {
            ctrl_activity = true;
        }
        self.poll_hook_install(ctx);
        // Apply what nested managers queued for the notification center. Only
        // `ui` paints it, and a hidden window still runs the integration poll,
        // which clears its hold toast every 2 s: undrained, those ops pile up
        // until the window shows. A toast's TTL starts when it is first
        // painted, so applying them early changes nothing a restore shows.
        self.notify.drain_pending(ctx);
        ctrl_activity
    }

    /// Feed one event through the state machine and dispatch its effects.
    /// SaveWorkspaceAndRestart is App's own (needs the live tree + viewport);
    /// everything else goes to the worker.
    fn drive_update(&mut self, ev: update::Event, ctx: &egui::Context) {
        let state = std::mem::replace(&mut self.update_state, update::State::Idle);
        let (state, effects) = update::step(state, ev, env!("CARGO_PKG_VERSION"));
        self.update_state = state;
        for fx in effects {
            match fx {
                update::Effect::SaveWorkspaceAndRestart => self.restart_for_update(ctx),
                other => {
                    let _ = self.update_fx.send(other);
                }
            }
        }
    }

    /// Flush the workspace, spawn the freshly-swapped exe with our pid so it
    /// can wait us out, then close. Spawn failure leaves the app running —
    /// the swap already happened, so a manual restart still updates.
    fn restart_for_update(&mut self, ctx: &egui::Context) {
        if self.force_quit {
            return;
        }
        self.flush_all();
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        match std::process::Command::new(&exe)
            .env("FOREMAN_WAIT_PID", std::process::id().to_string())
            .spawn()
        {
            Ok(_) => {
                self.force_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                self.notify
                    .push(notify::Level::Error, format!("update restart failed: {e}"));
            }
        }
    }
}

// ---- OS chrome -------------------------------------------------------------
// Native decorations are off (`with_decorations(false)` in `main`); we draw our
// own title bar, revealed after a short dwell on the top-edge border, held open
// by a longer coyote timer after leave, plus an invisible perimeter rim that
// restores edge-resize.
const CHROME_H: f32 = 30.0; // revealed bar height
/// Vertical depth of the top-edge open zone (from the window top). A few px
/// past the painted border so the strip is easier to hit, but short of the
/// project/terminal titleband so the in-app ✕ isn't stolen.
const CHROME_REVEAL: f32 = 10.0;
const CHROME_KEEP: f32 = CHROME_H + 4.0; // depth that keeps/reopens the bar
const CHROME_COYOTE: f64 = 0.25; // seconds after leave before close starts
/// Dwell before first reveal — 150ms so a pass-through doesn't pop the bar;
/// mid-close re-hover still opens immediately (see state machine).
const CHROME_OPEN_DWELL: f64 = 0.15;
const CHROME_GRAB: f32 = 5.0; // outer rim that acts as the OS resize handle
const CHROME_BTN_W: f32 = 42.0;
const APP_BORDER_W: f32 = 7.0; // visible frame around the undecorated window

impl App {
    /// Hover-revealed replacement for the native title bar. Opens after a short
    /// dwell on the top painted border (skips pass-throughs); stays up for a
    /// coyote grace after leave so a brief miss doesn't retract it; re-hover
    /// mid-close reverses the slide smoothly with no extra dwell.
    fn show_os_chrome(&mut self, ctx: &egui::Context) {
        let th = crate::theme::live(ctx);
        let screen = ctx.screen_rect();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if !maximized {
            Self::os_resize_rim(ctx, screen);
            // Visible frame replacing the native border lost with decorations.
            // A layer painter only paints — it registers no widget, so unlike
            // an Area it can span the whole screen without blocking input.
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("app_border"),
            ))
            .rect_stroke(
                screen,
                0.0,
                egui::Stroke::new(APP_BORDER_W, th.app_border()),
                egui::StrokeKind::Inside,
            );
        }

        let (pointer, any_down, now) =
            ctx.input(|i| (i.pointer.latest_pos(), i.pointer.any_down(), i.time));
        // Prior-frame slide progress: while the bar is still visible mid-close,
        // the full keep zone (not just the thin reveal strip) counts as hot so
        // re-entering reverse-opens the animation.
        let anim_t = self.chrome_t;
        let in_zone = |p: egui::Pos2, depth: f32| p.y <= screen.min.y + depth;
        let hot = match pointer {
            Some(p) if self.chrome_open => in_zone(p, CHROME_KEEP),
            // `!any_down` keeps the bar away while an in-app window is dragged
            // to the top edge (snap/maximize gestures).
            Some(p) if anim_t > 0.0 => in_zone(p, CHROME_KEEP) && !any_down,
            Some(p) => in_zone(p, CHROME_REVEAL) && !any_down,
            None => false,
        };
        if hot {
            self.chrome_leave_since = None;
            // Already open, or still sliding closed: open immediately so the
            // retracting bar is catchable. Only the fully-closed first reveal
            // pays the open dwell.
            if self.chrome_open || anim_t > 0.0 {
                self.chrome_open = true;
                self.chrome_enter_since = None;
            } else {
                let since = *self.chrome_enter_since.get_or_insert(now);
                if now - since >= CHROME_OPEN_DWELL {
                    self.chrome_open = true;
                    self.chrome_enter_since = None;
                } else {
                    // Idle frames would otherwise stall the dwell clock.
                    ctx.request_repaint();
                }
            }
        } else if self.chrome_open {
            self.chrome_enter_since = None;
            let since = *self.chrome_leave_since.get_or_insert(now);
            if now - since >= CHROME_COYOTE {
                self.chrome_open = false;
                self.chrome_leave_since = None;
            } else {
                // Idle frames would otherwise stall the coyote clock.
                ctx.request_repaint();
            }
        } else {
            self.chrome_enter_since = None;
            self.chrome_leave_since = None;
        }

        let t = ctx.animate_bool(egui::Id::new("os_chrome_slide"), self.chrome_open);
        self.chrome_t = t;
        if t <= 0.0 {
            return;
        }

        egui::Area::new(egui::Id::new("os_chrome"))
            .order(egui::Order::Foreground)
            .movable(false)
            .fixed_pos(screen.min)
            .constrain(false) // content rides above the top edge mid-slide
            .interactable(self.chrome_open)
            .show(ctx, |ui| {
                // Slide in from the top edge: the bar parks above the window
                // and drops down as t goes 0 -> 1 (retracts on close).
                let bar = egui::Rect::from_min_size(
                    egui::pos2(screen.min.x, screen.min.y - (1.0 - t) * CHROME_H),
                    egui::vec2(screen.width(), CHROME_H),
                );
                // When windowed, the topmost rim belongs to the resize handle —
                // keep the bar's interactive rects out of it.
                let rim = if maximized { 0.0 } else { CHROME_GRAB };

                let close_r = egui::Rect::from_min_max(
                    egui::pos2(bar.max.x - CHROME_BTN_W, bar.min.y + rim),
                    egui::pos2(bar.max.x, bar.max.y),
                );
                let max_r = close_r.translate(egui::vec2(-CHROME_BTN_W, 0.0));
                let min_r = max_r.translate(egui::vec2(-CHROME_BTN_W, 0.0));
                let drag_r = egui::Rect::from_min_max(
                    egui::pos2(bar.min.x, bar.min.y + rim),
                    egui::pos2(min_r.min.x, bar.max.y),
                );

                let drag = ui.allocate_rect(drag_r, egui::Sense::click_and_drag());
                let close = ui.allocate_rect(close_r, egui::Sense::click());
                let maxb = ui.allocate_rect(max_r, egui::Sense::click());
                let minb = ui.allocate_rect(min_r, egui::Sense::click());

                if drag.drag_started() && !maximized {
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                if drag.double_clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if minb.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                if maxb.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }
                if close.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                let p = ui.painter();
                p.rect_filled(bar, 0.0, th.chrome_bg);
                p.line_segment(
                    [bar.left_bottom(), bar.right_bottom()],
                    egui::Stroke::new(1.0, th.chrome_border),
                );
                p.text(
                    egui::pos2(bar.min.x + 12.0, bar.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Foreman",
                    egui::FontId::proportional(13.0),
                    th.dim,
                );

                for (resp, glyph) in [
                    (&minb, Glyph::Min),
                    (&maxb, Glyph::Max),
                    (&close, Glyph::Close),
                ] {
                    let hovered = resp.hovered();
                    let mut bg = th.chrome_bg;
                    if hovered {
                        bg = if glyph == Glyph::Close {
                            th.chrome_close_hover
                        } else {
                            th.chrome_btn_hover
                        };
                        p.rect_filled(resp.rect, 0.0, bg);
                    }
                    let col = if hovered { th.text } else { th.dim };
                    chrome_glyph(p, glyph, resp.rect.center(), maximized, col, bg);
                }
            });
    }

    /// Invisible perimeter rim standing in for the resize borders lost with
    /// native decorations. Hover shows the resize cursor; a drag hands the
    /// gesture to the OS via `BeginResize`. The rim claims input, so in-app
    /// windows flush against the app edge don't fight it for the same pixels.
    fn os_resize_rim(ctx: &egui::Context, screen: egui::Rect) {
        use egui::ResizeDirection as Rd;
        let g = CHROME_GRAB;
        let strips = [
            egui::Rect::from_min_max(screen.min, egui::pos2(screen.max.x, screen.min.y + g)),
            egui::Rect::from_min_max(egui::pos2(screen.min.x, screen.max.y - g), screen.max),
            egui::Rect::from_min_max(
                egui::pos2(screen.min.x, screen.min.y + g),
                egui::pos2(screen.min.x + g, screen.max.y - g),
            ),
            egui::Rect::from_min_max(
                egui::pos2(screen.max.x - g, screen.min.y + g),
                egui::pos2(screen.max.x, screen.max.y - g),
            ),
        ];
        // One Area PER strip. An egui Area registers an invisible widget over its
        // whole bounding rect, and any widget covering the pointer's hit area
        // blocks every layer below it — a single Area spanning all four strips
        // has a full-screen bounding rect and swallows all input in the app.
        let names = ["os_rim_top", "os_rim_bottom", "os_rim_left", "os_rim_right"];
        for (i, rect) in strips.iter().enumerate() {
            egui::Area::new(egui::Id::new(names[i]))
                .order(egui::Order::Foreground)
                .movable(false)
                .fixed_pos(rect.min)
                // On an Area's first frame egui assumes a default size and
                // `constrain` (on by default) shoves the origin up/left to fit
                // it on screen. With absolute-rect content that inflates the
                // recorded bounds to origin..strip — for the bottom strip that
                // was the whole bottom half, registering an invisible
                // Foreground widget that swallowed all input under it.
                .constrain(false)
                .default_size(rect.size())
                .show(ctx, |ui| {
                    let resp = ui.allocate_rect(*rect, egui::Sense::drag());
                    let Some(p) = resp.interact_pointer_pos().or_else(|| resp.hover_pos()) else {
                        return;
                    };
                    let dir = match i {
                        0 if p.x <= screen.min.x + g => Rd::NorthWest,
                        0 if p.x >= screen.max.x - g => Rd::NorthEast,
                        0 => Rd::North,
                        1 if p.x <= screen.min.x + g => Rd::SouthWest,
                        1 if p.x >= screen.max.x - g => Rd::SouthEast,
                        1 => Rd::South,
                        2 => Rd::West,
                        _ => Rd::East,
                    };
                    if resp.hovered() || resp.dragged() {
                        ctx.set_cursor_icon(match dir {
                            Rd::North | Rd::South => egui::CursorIcon::ResizeVertical,
                            Rd::East | Rd::West => egui::CursorIcon::ResizeHorizontal,
                            Rd::NorthEast | Rd::SouthWest => egui::CursorIcon::ResizeNeSw,
                            Rd::NorthWest | Rd::SouthEast => egui::CursorIcon::ResizeNwSe,
                        });
                    }
                    if resp.drag_started() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
                    }
                });
        }
    }
}

/// Which caption button a glyph is painted for.
#[derive(Clone, Copy, PartialEq)]
enum Glyph {
    Min,
    Max,
    Close,
}

/// Paints a Windows-style caption glyph with primitives (no font-glyph
/// dependency). `Max` draws restore (two offset squares) when maximized.
fn chrome_glyph(
    p: &egui::Painter,
    glyph: Glyph,
    c: egui::Pos2,
    maximized: bool,
    col: egui::Color32,
    bg: egui::Color32,
) {
    let s = egui::Stroke::new(1.2, col);
    match glyph {
        Glyph::Min => {
            p.line_segment([c - egui::vec2(4.5, 0.0), c + egui::vec2(4.5, 0.0)], s);
        }
        Glyph::Max if maximized => {
            let back =
                egui::Rect::from_center_size(c + egui::vec2(1.5, -1.5), egui::vec2(7.0, 7.0));
            p.rect_stroke(back, 1.0, s, egui::StrokeKind::Inside);
            let front =
                egui::Rect::from_center_size(c + egui::vec2(-1.5, 1.5), egui::vec2(7.0, 7.0));
            p.rect_filled(front, 1.0, bg);
            p.rect_stroke(front, 1.0, s, egui::StrokeKind::Inside);
        }
        Glyph::Max => {
            p.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(9.0, 9.0)),
                1.0,
                s,
                egui::StrokeKind::Inside,
            );
        }
        Glyph::Close => {
            let d = 4.5;
            p.line_segment([c - egui::vec2(d, d), c + egui::vec2(d, d)], s);
            p.line_segment([c - egui::vec2(d, -d), c + egui::vec2(d, -d)], s);
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe always calls `logic`, including immediately before visible
        // `ui`. Only do the headless work when it will skip `ui`; otherwise the
        // normal frame below remains the single pump/delivery pass.
        if ctx.input(|i| i.viewport().visible()) != Some(false) {
            return;
        }

        self.service_background(ctx);
        // A hidden viewport is not painted, but its terminals are still live.
        // Pump every Session so PTY output cannot build an unbounded restore
        // backlog and device/status replies, chat delivery, and send settles
        // keep advancing while the window is away.
        self.desktop.keepalive();
        self.desktop.chat_tick(self.settings.agent_state_badges);
        self.desktop.kanban_tick(ctx);
        self.desktop.advance_settles(std::time::Instant::now());
        // Reader/control/title threads wake us immediately. This is the quiet
        // backstop for deferred submits and settles when no new bytes arrive.
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.started {
            // Opt out of egui's built-in zoom so the terminal owns Ctrl+Scroll
            // and Ctrl+0: otherwise egui diverts Ctrl+wheel into a whole-UI zoom
            // (zeroing `smooth_scroll_delta`, so our handler sees nothing) and
            // consumes Ctrl+0/Ctrl+± to scale all chrome. We want only the
            // terminal *text* to resize, handled in `terminal.rs`.
            ctx.options_mut(|o| {
                o.zoom_with_keyboard = false;
                o.input_options.zoom_modifier = egui::Modifiers::NONE;
            });
            // Restore prior layout when possible; otherwise auto-open cwd project
            // unless the landing screen owns the empty desktop. Gated on the
            // Startup pane's "Restore workspace on launch" toggle — when it's
            // off, `restored` stays false so the fallback below still runs.
            let mut restored = false;
            if self.settings.restore_workspace {
                // Restore reads config::live (a saved Remote tab looks its
                // Remote up there), and the frame's own seed comes later.
                // Unseeded, every Remote tab restored as "gone", a local shell.
                config::seed_live(&ctx, &self.settings);
                let snap = workspace::WorkspaceSnapshot::load();
                if !snap.is_empty() {
                    let rep = self.desktop.apply_workspace(&snap, &ctx);
                    restored = rep.projects_restored > 0;
                    if rep.projects_skipped > 0 {
                        eprintln!(
                            "foreman: restored {} project(s), skipped {}",
                            rep.projects_restored, rep.projects_skipped
                        );
                    }
                }
            }
            // Task-manager panel is always present (docked leaf); not in the
            // workspace snapshot — prefs come from settings.json.
            self.desktop.ensure_panel(
                self.settings.panel_collapsed,
                self.settings.panel_width,
                self.settings.panel_dock,
            );
            self.desktop
                .set_panel_mode(self.settings.panel_mode, self.settings.panel_agent_sort);
            if !restored && !self.landing_enabled {
                let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                // self.settings, not config::live: this startup block runs
                // before the frame's seed_live, where live() is still default.
                let nid =
                    self.desktop
                        .add_project(self.settings.default_shell.to_shell(), dir, &ctx);
                self.desktop.tile_new(nid, None);
            }
            // Auto-project / restore must not pollute recents (spec).
            let _ = self.desktop.take_opened();
            // Do not leave restore-induced dirty true on first frame.
            let _ = self.desktop.poll_workspace_dirty();
            self.started = true;

            // Debug-only preview: FOREMAN_VIEW_TEST=<path.png> opens an image
            // window at startup, so `foreman view`'s happy-path GUI behavior
            // can be screenshotted without reaching this instance's own
            // control pipe (unreachable from outside when the user's real
            // foreman already holds \\.\pipe\foreman — see docs/image-viewer.md).
            #[cfg(debug_assertions)]
            if let Ok(path) = std::env::var("FOREMAN_VIEW_TEST") {
                let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                self.desktop.debug_open_image(
                    std::path::PathBuf::from(path),
                    cwd,
                    self.settings.default_shell.to_shell(),
                    &ctx,
                );
            }
            // Debug-only preview for a settings pane. This avoids
            // synthetic mouse/keyboard input during native screenshot QA.
            #[cfg(debug_assertions)]
            if let Ok(pane) = std::env::var("FOREMAN_SETTINGS_TEST") {
                self.desktop.debug_open_settings(&pane);
            }
            #[cfg(debug_assertions)]
            if std::env::var_os("FOREMAN_LAYOUT_MENU_TEST").is_some() {
                self.desktop.debug_open_layout_menu(&ctx);
            }
        }

        let ctrl_activity = self.service_background(&ctx);

        // Auto-disarm the restart chip 5s after it's first armed, so a stray
        // click doesn't leave a live restart primed indefinitely.
        match (&self.update_state, self.arm_deadline) {
            (update::State::ReadyToRestart { armed: true, .. }, None) => {
                let d = std::time::Instant::now() + std::time::Duration::from_secs(5);
                self.arm_deadline = Some(d);
                ctx.request_repaint_after(std::time::Duration::from_secs(5));
            }
            (update::State::ReadyToRestart { armed: true, .. }, Some(d))
                if std::time::Instant::now() >= d =>
            {
                self.arm_deadline = None;
                self.drive_update(update::Event::ArmTimeout, &ctx);
            }
            (update::State::ReadyToRestart { armed: true, .. }, Some(_)) => {}
            _ => self.arm_deadline = None,
        }

        self.desktop.set_update_chip(match &self.update_state {
            update::State::UpdateAvailable {
                offer,
                can_apply: false,
            } => Some(panel::UpdateChip::Notify {
                version: offer.version.clone(),
            }),
            update::State::UpdateAvailable {
                offer,
                can_apply: true,
            } => Some(panel::UpdateChip::Apply {
                version: offer.version.clone(),
            }),
            update::State::Downloading { offer, progress } => {
                Some(panel::UpdateChip::Downloading {
                    version: offer.version.clone(),
                    progress: *progress,
                })
            }
            update::State::ReadyToRestart { armed, version } => Some(panel::UpdateChip::Restart {
                armed: *armed,
                version: version.clone(),
            }),
            update::State::Error { retryable, .. } => Some(panel::UpdateChip::Failed {
                retryable: *retryable,
            }),
            update::State::Idle => None,
        });

        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let mut area = ui.available_rect_before_wrap();
        if !maximized {
            // The painted frame strokes the outer APP_BORDER_W inside the
            // window edge; keep the desktop inside it, not under it.
            area = area.shrink(APP_BORDER_W);
        }
        // Make the persisted font size the live value every pane reads this frame.
        terminal::set_font_size(&ctx, self.settings.font_size);
        terminal::set_bell_enabled(&ctx, self.settings.bell);
        self.notify
            .set_ttl(std::time::Duration::from_secs_f32(self.settings.toast_secs));
        // Publish the whole settings struct into ctx data so the settings menu
        // (in wm) can read + edit it this frame; its edits come back via config::live.
        config::seed_live(&ctx, &self.settings);
        crate::theme::seed_live(&ctx, &self.active_theme);
        // Install the active theme as egui's widget palette so egui-native controls
        // (the settings menu's combo/text/buttons/color pickers/scrollbar, the
        // close-confirm modal) match the hand-painted rest of the app instead of
        // egui's stock grey dark theme. Cheap per-frame; the chrome tracks a live
        // color edit one frame behind, the same lag every terminal repaint already has.
        ctx.set_visuals(self.active_theme.visuals());
        // Landing when nothing is *visible* (closed or all minimized). Always
        // still run the desktop so the Sessions panel stays docked at its
        // remembered size and minimized PTYs keep pumping; the landing paints
        // in the content rect beside/above that strip.
        let show_landing = self.landing_enabled && self.desktop.should_show_landing();
        if show_landing {
            if !self.landing_shown {
                self.landing.reopen(); // re-focus the field each time we land here
                self.landing_shown = true;
            }
        } else {
            self.landing_shown = false;
        }
        // Skip the desktop only when quitting on a truly empty desktop (no
        // landing gate) — otherwise the panel / minimized keepalive must run.
        let quitting_empty = self.started && !self.landing_enabled && self.desktop.deserted();
        if !quitting_empty {
            self.desktop
                .show(ui, area, true, egui::Id::new("desktop"), false);
        }
        if self.desktop.take_update_click() {
            self.drive_update(update::Event::ClickChip, &ctx);
        }
        // "Check for updates now" (Startup pane): fires the same fetch the
        // launch check and periodic re-check use, regardless of `update_check`
        // or the state machine's current state.
        if self.desktop.take_check_updates_requested() {
            let _ = self.update_fx.send(update::Effect::FetchLatest);
        }
        if show_landing {
            let content = self.desktop.landing_content_rect(area);
            if let Some(act) = self.landing.show(ui, content, self.recents.entries()) {
                match act.kind.launch_command() {
                    // Terminal: a plain shell, as before.
                    None => {
                        let nid = self.desktop.add_project(
                            self.settings.default_shell.to_shell(),
                            act.path,
                            &ctx,
                        );
                        self.desktop.tile_new(nid, None);
                    }
                    // Agent (Claude/Codex/Grok), installed: a normal shell that runs it.
                    Some(cmd) if act.kind.installed() => {
                        let nid = self.desktop.add_project_with_command(act.path, cmd, &ctx);
                        self.desktop.tile_new(nid, None);
                    }
                    // Agent missing: an error toast; stay on the landing.
                    Some(_) => self.notify.push(
                        notify::Level::Error,
                        format!("{} isn't installed", act.kind.label()),
                    ),
                }
            }
        }
        // Quit guard: the window's title-bar X and Alt+F4 send
        // ViewportCommand::Close straight to the viewport, bypassing every WM
        // close funnel. Intercept while any subprocess is running and confirm
        // first; the modal renders next frame via the desktop's show_modals.
        if self.started
            && !self.force_quit
            && ctx.input(|i| i.viewport().close_requested())
            && self.desktop.begin_quit_confirm()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        // Capture any zoom a pane applied this frame (Ctrl+Scroll / Ctrl+0) and
        // panel collapse/width, persist after a debounce so a scroll/drag
        // gesture writes the file once.
        let mut settings_dirty = false;
        // Adopt any settings-menu edits published this frame (config::seed_live in
        // wm). Do this first, then let the font-zoom and panel channels override
        // their own fields below — the menu never touches those, so live_cfg's
        // copies of them equal this frame's seed and won't stomp a live zoom.
        let live_cfg = config::live(&ctx);
        let wants_before = agent_hooks::HookWants::from_settings(&self.settings);
        let naming_changed = self.settings.auto_name_agent_sessions
            != live_cfg.auto_name_agent_sessions
            || self.settings.title_provider != live_cfg.title_provider
            || self.settings.title_model != live_cfg.title_model;
        if *live_cfg != self.settings {
            self.settings = (*live_cfg).clone();
            settings_dirty = true;
        }
        if naming_changed {
            self.title_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.desktop.invalidate_title_requests();
        }
        if agent_hooks::HookWants::from_settings(&self.settings) != wants_before {
            self.request_hook_install(&ctx);
        }
        if self.settings.agent_state_badges != wants_before.state {
            // With only the naming hook installed, every prompt left a slot
            // at Working with no Stop to follow. Start clean instead of
            // painting that on every named Session the moment badges turn on.
            self.desktop.reset_agent_state();
        }
        let live = terminal::font_size(&ctx);
        if live != self.settings.font_size {
            self.settings.font_size = live;
            settings_dirty = true;
        }
        if let Some((collapsed, width, dock)) = self.desktop.panel_prefs() {
            if collapsed != self.settings.panel_collapsed
                || (width - self.settings.panel_width).abs() > 0.5
                || dock != self.settings.panel_dock
            {
                self.settings.panel_collapsed = collapsed;
                self.settings.panel_width = width;
                self.settings.panel_dock = dock;
                settings_dirty = true;
            }
        }
        if let Some((mode, sort)) = self.desktop.panel_mode()
            && (mode, sort) != (self.settings.panel_mode, self.settings.panel_agent_sort)
        {
            self.settings.panel_mode = mode;
            self.settings.panel_agent_sort = sort;
            settings_dirty = true;
        }
        // OS window geometry. A pending restore is finished first: the builder's
        // with_position is scaled by the DPI of wherever Windows first placed the
        // window, so the exact physical rect is re-asserted here. Then the live
        // placement is captured (never while minimized; only the flag while
        // maximized) into the same debounced settings write as the zoom above.
        // Decide inside the input lock (no per-frame ViewportInfo clone), act
        // outside it: send_viewport_cmd takes the context's write side.
        enum Geometry {
            Nothing,
            Step(window_placement::Step),
            Capture(window_placement::WindowGeometry),
        }
        let prev = self.settings.window;
        let decision = ctx.input(|i| {
            let viewport = i.viewport();
            match self.window_restore.as_mut() {
                Some(restore) => Geometry::Step(restore.step(viewport)),
                None => match window_placement::capture(viewport, prev.as_ref()) {
                    Some(g) if window_placement::changed(prev.as_ref(), &g) => Geometry::Capture(g),
                    _ => Geometry::Nothing,
                },
            }
        });
        match decision {
            Geometry::Nothing | Geometry::Step(window_placement::Step::Wait) => {}
            Geometry::Step(window_placement::Step::Correct {
                outer_pos,
                inner_size,
            }) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(outer_pos));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(inner_size));
            }
            Geometry::Step(window_placement::Step::Maximize) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
            }
            Geometry::Step(window_placement::Step::Done) => self.window_restore = None,
            Geometry::Capture(g) => {
                self.settings.window = Some(g);
                settings_dirty = true;
            }
        }
        if settings_dirty {
            self.font_dirty_at = Some(std::time::Instant::now());
        }
        if let Some(t) = self.font_dirty_at {
            if t.elapsed() >= FONT_SAVE_DEBOUNCE {
                if let Err(e) = self.settings.save() {
                    eprintln!("foreman: could not save settings: {e}");
                }
                self.font_dirty_at = None;
            }
        }
        // Reload the theme when the active name changes (a preset switch or
        // Duplicate updated settings.theme). Do this before the live read-back and
        // re-seed the ctx so the read-back sees the reloaded theme (equal → not
        // marked dirty — a reload must not masquerade as an edit to persist).
        if self.settings.theme != self.active_theme_name {
            // A name change is a preset switch / rename / duplicate / delete. An
            // edit still inside the save debounce is flushed to the OUTGOING file
            // first — but only when that file still exists: after a rename or
            // delete it is gone and writing would resurrect it. The App is the only
            // writer, so a clean theme is never touched (a hand edit survives).
            let old = std::mem::replace(&mut self.active_theme_name, self.settings.theme.clone());
            let old_exists = crate::theme::Theme::file_path(&old).is_some_and(|p| p.exists());
            if flush_outgoing(
                self.theme_dirty_at.is_some(),
                crate::theme::Theme::is_builtin(&old),
                old_exists,
            ) {
                if let Err(e) = self.active_theme.save(&old) {
                    eprintln!("foreman: could not save theme: {e}");
                }
            }
            self.theme_dirty_at = None;
            self.active_theme =
                std::sync::Arc::new(crate::theme::Theme::load(&self.settings.theme));
            self.theme_file_mtime = crate::theme::Theme::file_mtime(&self.settings.theme);
            self.theme_bad_mtime = None;
            crate::theme::seed_live(&ctx, &self.active_theme);
        }
        // Adopt any Appearance-pane theme edit published this frame (theme::seed_live
        // in wm) so the preview and every real terminal repaint live, and mark it
        // dirty for the debounced write below.
        let live_th = crate::theme::live(&ctx);
        if *live_th != *self.active_theme {
            self.active_theme = live_th;
            self.theme_dirty_at = Some(std::time::Instant::now());
        }
        // Debounced persistence to the user theme file (mirrors the settings
        // debounce). The built-in is never written — editing it live-applies but
        // Duplicate is what creates a user theme.
        if let Some(t) = self.theme_dirty_at {
            if t.elapsed() >= FONT_SAVE_DEBOUNCE {
                if !crate::theme::Theme::is_builtin(&self.settings.theme) {
                    if let Err(e) = self.active_theme.save(&self.settings.theme) {
                        eprintln!("foreman: could not save theme: {e}");
                    }
                    self.theme_file_mtime = crate::theme::Theme::file_mtime(&self.settings.theme);
                }
                self.theme_dirty_at = None;
            }
        }
        // Disk poll: a hand-edited theme file applies within a second. Runs AFTER
        // the live read-back and the debounced save so a pane edit published this
        // frame has already closed the `theme_dirty_at` gate, and our own write
        // (whose mtime is re-recorded right after it lands) is never mistaken for
        // a foreign edit. The strict loader never renames an invalid file — an
        // editor mid-write toasts once and the current theme stays; a transient
        // read error (sharing violation) is retried silently next tick.
        if self.theme_dirty_at.is_none()
            && !crate::theme::Theme::is_builtin(&self.settings.theme)
            && self.theme_poll_at.elapsed() >= THEME_POLL_EVERY
        {
            self.theme_poll_at = std::time::Instant::now();
            let now_mtime = crate::theme::Theme::file_mtime(&self.settings.theme);
            if theme_disk_action(self.theme_file_mtime, now_mtime, self.theme_bad_mtime)
                == DiskAction::Reload
            {
                match crate::theme::Theme::try_load(&self.settings.theme) {
                    Ok(t) => {
                        self.theme_file_mtime = now_mtime;
                        self.theme_bad_mtime = None;
                        if t != *self.active_theme {
                            self.active_theme = std::sync::Arc::new(t);
                            crate::theme::seed_live(&ctx, &self.active_theme);
                            // The desktop already drew this frame; show it now.
                            ctx.request_repaint();
                            self.notify.push(
                                notify::Level::Info,
                                format!("Reloaded theme \"{}\" from disk", self.settings.theme),
                            );
                        }
                    }
                    Err(config::ParseError::Io(_)) => {}
                    Err(config::ParseError::Invalid(e)) => {
                        self.theme_bad_mtime = now_mtime;
                        self.notify.push(
                            notify::Level::Warning,
                            format!("Theme file not applied: {e}"),
                        );
                    }
                }
            }
            ctx.request_repaint_after(THEME_POLL_EVERY);
        }
        // Workspace layout: poll structural dirty, debounce write to workspace.json.
        if self.desktop.poll_workspace_dirty() {
            self.workspace_dirty_at = Some(std::time::Instant::now());
        }
        if let Some(t) = self.workspace_dirty_at {
            if t.elapsed() >= WORKSPACE_SAVE_DEBOUNCE {
                self.flush_workspace();
            }
        }
        // Read back this frame's preferences before any explicit quit flush.
        if self.desktop.take_quit_confirmed() {
            self.flush_all();
            self.force_quit = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // `deserted` stays false while a project picker or settings is open.
        if self.started && !self.landing_enabled && self.desktop.deserted() {
            self.flush_all();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        // Deliver chat now that every Session has pumped this frame: the room
        // reconciles presence and injects each ready member's missed posts (a
        // just-spawned member that wasn't ready when a post arrived gets it on
        // this frame).
        self.desktop.chat_tick(self.settings.agent_state_badges);
        self.desktop.kanban_tick(&ctx);
        // Drive cross-frame `foreman send` settles now that every Session has
        // pumped this frame; pending entries reply when their terminal quiets.
        self.desktop.advance_settles(std::time::Instant::now());

        self.show_os_chrome(&ctx);

        // Transient toasts, on top of everything (chrome included).
        for warning in config::take_load_warnings() {
            self.notify.push(notify::Level::Warning, warning);
        }
        self.notify.show(&ctx, std::time::Instant::now());

        // Adaptive repaint cadence. The real fast paths are all event-driven and
        // immediate (~0.2ms): reader threads request_repaint() on every PTY chunk,
        // serve() does the same on every dispatch, and winit wakes us on input.
        // The timer below is only an idle backstop. Windows' ~15.6ms default timer
        // granularity floors any request_repaint_after under it, so a tight value
        // here just means "as soon as the OS allows"; we stay hot for a short tail
        // after activity, then idle slowly to avoid pinning 60fps across many
        // terminals.
        let pty = terminal::take_pty_output();
        let input = ctx.input(|i| !i.events.is_empty());
        if pty || input || ctrl_activity {
            self.last_activity = Some(std::time::Instant::now());
        }
        let hot = self
            .last_activity
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(250));
        let cadence = if hot { 4 } else { 100 };
        ctx.request_repaint_after(std::time::Duration::from_millis(cadence));

        // Record deliberate project opens (landing, leader picker) into recents.
        // CLI `foreman open` never creates projects, so it never appears here.
        for (path, cmd) in self.desktop.take_opened() {
            self.recents
                .record(path, recents::kind_of_command(cmd.as_deref()));
        }
    }

    /// The `_gl` parameter is not optional styling — `eframe::App::on_exit` is
    /// `cfg`'d on the renderer feature (eframe `src/epi.rs:231-238`), so the
    /// glow build's trait method takes the context and the wgpu build's does
    /// not. This is the only foreman signature the backend switch touches.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_all();
    }
}

/// File name of the crash log, kept in the same `%APPDATA%\foreman` directory
/// that holds `settings.json`.
const PANIC_LOG_FILE: &str = "foreman_panic.log";

/// Absolute path to the crash log. Falls back to a CWD-relative file when
/// `APPDATA` cannot be resolved — a log in an awkward place beats no log.
fn crash_log_path() -> std::path::PathBuf {
    crash_log_path_in(config::config_dir())
}

/// Pure seam for [`crash_log_path`], so the fallback is testable without
/// mutating the process environment (`set_var` is `unsafe` in edition 2024 and
/// races every other test in the binary).
fn crash_log_path_in(dir: Option<std::path::PathBuf>) -> std::path::PathBuf {
    dir.map(|d| d.join(PANIC_LOG_FILE))
        .unwrap_or_else(|| std::path::PathBuf::from(PANIC_LOG_FILE))
}

/// Log any panic (message + location + backtrace) to
/// `%APPDATA%\foreman\foreman_panic.log` before the default hook runs. A panic
/// inside the egui/winit callback unwinds across the platform event loop and
/// aborts the process with an opaque exit code, so without this the cause is
/// invisible. Safe to keep; it only writes on a panic.
///
/// Two properties this file is useless without, both learned while diagnosing a
/// GPU device-loss crash (GH #2, #3):
///
/// - **Absolute path.** Opening a bare relative name puts the log in whatever
///   CWD the process inherited, so it lands somewhere different depending on
///   whether foreman started from the Start Menu, a shell, or an installer
///   shim — and a bug report saying "the log is at X" is then true only for the
///   reporter.
/// - **A timestamp per entry.** The file is append-only, so without one you can
///   date exactly one panic (the last, via file mtime) however many it holds.
///   Correlating panics against Windows Kernel-Power sleep/resume events is what
///   identified GH #2, and 8 of its 10 recorded panics were undateable.
fn install_panic_logger() {
    let default = std::panic::take_hook();
    // Resolve ONCE, out here: `config_dir` does a `create_dir_all`, which must
    // not run on an already-unwinding thread.
    let path = crash_log_path();
    std::panic::set_hook(Box::new(move |info| {
        // Local time, matching how Kernel-Power events read in Event Viewer.
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z");
        let bt = std::backtrace::Backtrace::force_capture();
        let line = format!("=== foreman panic {ts} ===\n{info}\nbacktrace:\n{bt}\n\n");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
        default(info);
    }));
}

/// Decode an embedded app-icon PNG to unpremultiplied RGBA. Separate from the
/// terminal graphics decoder: no MAX_PIXELS gate, soft-fail at launch only.
fn decode_app_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>), &'static str> {
    let mut dec = png::Decoder::new(data);
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().map_err(|_| "bad png")?;
    let (w, h) = {
        let info = reader.info();
        (info.width, info.height)
    };
    if w == 0 || h == 0 {
        return Err("empty png");
    }
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|_| "bad png")?;
    buf.truncate(info.buffer_size());
    match info.color_type {
        png::ColorType::Rgba => Ok((w, h, buf)),
        png::ColorType::Rgb => {
            let mut rgba = Vec::with_capacity(buf.len() / 3 * 4);
            for p in buf.chunks_exact(3) {
                rgba.extend_from_slice(p);
                rgba.push(255);
            }
            Ok((w, h, rgba))
        }
        png::ColorType::GrayscaleAlpha => {
            let mut rgba = Vec::with_capacity(buf.len() * 2);
            for p in buf.chunks_exact(2) {
                rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
            Ok((w, h, rgba))
        }
        png::ColorType::Grayscale => {
            let mut rgba = Vec::with_capacity(buf.len() * 4);
            for &v in &buf {
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
            Ok((w, h, rgba))
        }
        _ => Err("bad png"),
    }
}

/// Center `rgba` (w×h) on a transparent square whose side is a multiple of 4
/// (egui IconData guidance). Does not stretch.
fn pad_to_square_rgba(w: u32, h: u32, rgba: &[u8]) -> (u32, u32, Vec<u8>) {
    let side = w.max(h).div_ceil(4) * 4;
    let mut out = vec![0u8; (side as usize) * (side as usize) * 4];
    let ox = ((side - w) / 2) as usize;
    let oy = ((side - h) / 2) as usize;
    let src_stride = (w as usize) * 4;
    let dst_stride = (side as usize) * 4;
    for row in 0..(h as usize) {
        let src = row * src_stride;
        let dst = (oy + row) * dst_stride + ox * 4;
        out[dst..dst + src_stride].copy_from_slice(&rgba[src..src + src_stride]);
    }
    (side, side, out)
}

/// Taskbar / Alt-Tab icon from the embedded PNG. Soft-fails (None) so a bad
/// asset never blocks launch.
fn load_app_icon() -> Option<egui::IconData> {
    const BYTES: &[u8] = include_bytes!("../assets/icons/app-icon.png");
    let (w, h, rgba) = match decode_app_png(BYTES) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("foreman: app icon decode failed: {e}");
            return None;
        }
    };
    if rgba.len() != (w as usize) * (h as usize) * 4 {
        eprintln!("foreman: app icon size mismatch");
        return None;
    }
    let (sw, sh, square) = pad_to_square_rgba(w, h, &rgba);
    Some(egui::IconData {
        rgba: square,
        width: sw,
        height: sh,
    })
}

/// GUI-subsystem processes start with no console, so the CLI path must adopt
/// the parent shell's console before printing or `foreman status` etc. would
/// write into the void. Std handles the caller already redirected (pipes,
/// files) are valid and left untouched; only null handles are bound to the
/// attached console. No-op when a console is already attached (debug builds)
/// or when there is no parent console (double-click launch).
fn attach_parent_console() {
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    unsafe {
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let bind = |slot: u32, name: &[u16], access: u32| {
            let cur = GetStdHandle(slot);
            if !cur.is_null() && cur != INVALID_HANDLE_VALUE {
                return; // caller-redirected pipe/file: keep it
            }
            let h = CreateFileW(
                name.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if h != INVALID_HANDLE_VALUE {
                SetStdHandle(slot, h);
            }
        };
        // "CONOUT$" / "CONIN$" as UTF-16, NUL-terminated.
        let conout: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let conin: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        bind(STD_OUTPUT_HANDLE, &conout, GENERIC_WRITE);
        bind(STD_ERROR_HANDLE, &conout, GENERIC_WRITE);
        bind(STD_INPUT_HANDLE, &conin, GENERIC_READ);
    }
}

/// Block until `pid` exits or `timeout` passes. Best effort: open failure
/// (already gone, or access denied) returns immediately.
fn wait_for_exit(pid: u32, timeout: std::time::Duration) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return;
        }
        WaitForSingleObject(h, timeout.as_millis() as u32);
        CloseHandle(h);
    }
}

fn main() -> eframe::Result {
    // Update-restart handshake: the old instance spawned us with its pid.
    // Wait (bounded) for it to fully exit so we don't race its control pipe
    // or paint two desktops at once, then keep the var out of terminals' env.
    if let Some(pid) = std::env::var("FOREMAN_WAIT_PID")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
    {
        unsafe { std::env::remove_var("FOREMAN_WAIT_PID") };
        wait_for_exit(pid, std::time::Duration::from_secs(10));
    }
    // Subcommand = thin pipe client (`foreman open ...`), no GUI.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "assignment-context") {
        std::process::exit(assignment_hook::client_main(&args[2..]));
    }
    if args.get(1).is_some_and(|arg| arg == "title-event") {
        std::process::exit(title_notify::client_main(&args[2..]));
    }
    if args.len() > 1 {
        attach_parent_console();
        if args[1] == "shell-codex" {
            // Ctrl+C belongs to Codex. Keep this console helper alive to
            // relay its exit status when the TUI actually exits.
            unsafe extern "system" fn ignore_ctrl(_: u32) -> i32 {
                1
            }
            unsafe {
                windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(ignore_ctrl), 1);
            }
            match agent_command::cmd_codex(&args[2..]) {
                Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                Err(e) => {
                    eprintln!("foreman: cannot launch codex: {e}");
                    std::process::exit(1);
                }
            }
        }
        std::process::exit(control::client_main(&args[1..]));
    }
    // Only the GUI process cleans up swap leftovers — every `foreman open/chat/
    // status/...` CLI invocation above exits before this line, so a `.old`/
    // staging-dir delete here can't race a concurrent update download (agents
    // dispatch these constantly from inside terminals while the app updates).
    update::cleanup_leftovers();
    update::restore_start_menu_shortcut();
    install_panic_logger();
    // Gate on `Settings::install_skills` / `Settings::update_check` — both take
    // effect next launch (their menu rows already say "on launch"). Loaded once
    // here, ahead of the App's own `Settings::load()`, since this runs before
    // any frame exists.
    let startup_settings = config::Settings::load();
    if startup_settings.install_skills {
        skills_install::install();
    }
    let title_pipe = title_notify::new_pipe_name();
    if let Err(error) = title_notify::set_pipe_name(title_pipe.clone()) {
        eprintln!("foreman: {error}");
    }
    conpty_install::ensure_conpty().map_err(|e| eframe::Error::AppCreation(Box::new(e)))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(window_placement::DEFAULT_INNER_SIZE)
        .with_decorations(false);
    match load_app_icon() {
        Some(icon) => viewport = viewport.with_icon(icon),
        None => eprintln!("foreman: using default window icon"),
    }
    // Remembered OS-window placement. Decided inside eframe's window_builder
    // hook, not here: the monitor rects must be read AFTER winit has made the
    // process per-monitor-DPI aware (EventLoop::new), or Windows hands back
    // 96-DPI-virtualized rects that never match the saved physical position.
    // The hook runs before the app creator, so the decision is parked in a
    // slot the App reads for its first-frame correction.
    let saved_window = startup_settings.window;
    let restore_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let hook_slot = restore_slot.clone();
    let window_builder: eframe::WindowBuilderHook = Box::new(move |mut builder| {
        let placement =
            window_placement::placement(saved_window.as_ref(), &window_placement::monitors());
        if let Some(g) = placement {
            // winit applies with_maximized after CreateWindowExW, so the
            // position/size below become the normal rect un-maximize returns to.
            builder = builder
                .with_inner_size(g.inner_size_points())
                .with_position(g.position_points())
                .with_maximized(g.maximized);
        }
        *hook_slot.lock().unwrap_or_else(|e| e.into_inner()) = placement;
        builder
    });
    let opts = eframe::NativeOptions {
        viewport,
        window_builder: Some(window_builder),
        ..Default::default()
    };
    eframe::run_native(
        "Foreman",
        opts,
        Box::new(move |cc| {
            // Terminal Hack faces + CJK/emoji fallbacks. Best-effort system
            // fonts; missing files leave defaults alone. Once per process.
            cc.egui_ctx
                .set_fonts(terminal_font::load_font_definitions(&|p| std::fs::read(p)));
            // The app is always the dark warm theme; pin it so a system light-mode
            // preference can't swap in egui's unstyled light visuals. The per-frame
            // `set_visuals` in `App::ui` then paints the active theme over it.
            cc.egui_ctx.set_theme(egui::ThemePreference::Dark);

            // Spawn the control server here (not before run_native) so it can hold
            // the egui Context and wake the render loop the instant a dispatch
            // arrives, rather than waiting on the idle repaint tick.
            let ctx = cc.egui_ctx.clone();
            let inst_tx = tx.clone();
            let inst_ctx = cc.egui_ctx.clone();
            // Tailscale peers: idle until Settings::remote_listen is on.
            let (remote_tx, remote_ctx) = (tx.clone(), cc.egui_ctx.clone());
            // Tool-heavy turns across several panes send more than one hook
            // event between frames.
            let (title_event_tx, title_event_rx) = std::sync::mpsc::sync_channel(64);
            // Remote Sessions' way back: binds on the first Remote Session.
            // Its hook events join the local hook lane.
            control::tunnel::install(&cc.egui_ctx, tx.clone(), title_event_tx.clone());
            std::thread::spawn(move || control::serve_remote(remote_tx, remote_ctx));
            std::thread::spawn(move || control::serve(control::PIPE, tx, ctx));
            // Second listener on this instance's own pipe: terminals we spawn
            // carry FOREMAN_PIPE pointing here, so their CLI calls reach THIS
            // host even when another foreman also serves the well-known name.
            std::thread::spawn(move || control::serve(control::instance_pipe(), inst_tx, inst_ctx));
            let title_ctx = cc.egui_ctx.clone();
            let title_pipe = title_pipe.clone();
            std::thread::spawn(move || title_notify::serve(&title_pipe, title_event_tx, title_ctx));
            let title_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
            let (title_request_tx, title_result_rx) =
                terminal_titles::spawn_worker(title_epoch.clone(), cc.egui_ctx.clone());
            let wants = agent_hooks::HookWants::from_settings(&startup_settings);
            let hook_install = Some(agent_hooks::spawn_install(cc.egui_ctx.clone(), wants));
            let (upd_event_tx, upd_event_rx) = std::sync::mpsc::channel();
            let (upd_effect_tx, upd_effect_rx) = std::sync::mpsc::channel();
            // Release builds only; FOREMAN_NO_UPDATE=1 is the escape hatch
            // (spec section 3 gating). Debug builds never phone home. The
            // Startup pane's "Check for updates on launch" toggle gates the
            // launch check itself — "Check now" in the menu bypasses this by
            // sending an Effect straight to the App, which works even when the
            // worker was never spawned (the send just no-ops).
            if !cfg!(debug_assertions)
                && std::env::var_os("FOREMAN_NO_UPDATE").is_none()
                && startup_settings.update_check
            {
                update::spawn(cc.egui_ctx.clone(), upd_event_tx, upd_effect_rx);
            }
            let window_restore = restore_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            Ok(Box::new(App::new(
                rx,
                upd_event_rx,
                upd_effect_tx,
                TitleRuntime {
                    events: title_event_rx,
                    requests: title_request_tx,
                    results: title_result_rx,
                    epoch: title_epoch,
                    hook_install,
                },
                window_restore,
            )))
        }),
    )
}

#[cfg(test)]
mod crash_log_tests {
    use super::*;

    #[test]
    fn crash_log_lands_next_to_settings_when_appdata_resolves() {
        let dir = std::path::PathBuf::from(r"C:\Users\someone\AppData\Roaming\foreman");
        assert_eq!(
            crash_log_path_in(Some(dir.clone())),
            dir.join("foreman_panic.log")
        );
    }

    #[test]
    fn crash_log_falls_back_to_a_bare_name_when_appdata_is_unresolvable() {
        // Not a silent no-op: losing the record entirely is strictly worse than
        // writing it to the CWD, which is what every build did before GH #3.
        assert_eq!(
            crash_log_path_in(None),
            std::path::PathBuf::from("foreman_panic.log")
        );
    }
}

/// What the theme disk poll should do this tick, from mtimes alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DiskAction {
    Nothing,
    Reload,
}

/// `seen` is the mtime as of our last load/save, `now` the current stat, and
/// `last_bad` an mtime that already failed to parse (toasted once). Reload only
/// on a file that exists, differs from what we last touched, and is not the
/// known-bad one — a deleted file keeps the current theme.
fn theme_disk_action(
    seen: Option<std::time::SystemTime>,
    now: Option<std::time::SystemTime>,
    last_bad: Option<std::time::SystemTime>,
) -> DiskAction {
    match now {
        Some(m) if Some(m) != seen && Some(m) != last_bad => DiskAction::Reload,
        _ => DiskAction::Nothing,
    }
}

/// On an active-theme name change, should the pending edit be written to the
/// OUTGOING theme first? Only when there is one (`dirty`), the outgoing theme
/// is a user theme, and its file still exists (after a rename or delete it is
/// gone and a write would resurrect it). A clean theme is never written, so a
/// hand edit made on disk since it was loaded survives the switch.
fn flush_outgoing(dirty: bool, old_is_builtin: bool, old_file_exists: bool) -> bool {
    dirty && !old_is_builtin && old_file_exists
}

fn pending_preferences(
    settings_dirty: Option<std::time::Instant>,
    theme_dirty: Option<std::time::Instant>,
    theme_name: &str,
) -> (bool, bool) {
    (
        settings_dirty.is_some(),
        theme_dirty.is_some() && !theme::Theme::is_builtin(theme_name),
    )
}

#[cfg(test)]
mod app_logic_tests {
    use super::*;

    #[test]
    fn theme_disk_poll_reloads_once_per_foreign_mtime() {
        use std::time::{Duration, UNIX_EPOCH};
        let t0 = UNIX_EPOCH + Duration::from_secs(10);
        let t1 = UNIX_EPOCH + Duration::from_secs(20);
        assert_eq!(
            theme_disk_action(Some(t0), Some(t0), None),
            DiskAction::Nothing
        );
        assert_eq!(
            theme_disk_action(Some(t0), Some(t1), None),
            DiskAction::Reload
        );
        assert_eq!(
            theme_disk_action(Some(t0), Some(t1), Some(t1)),
            DiskAction::Nothing,
            "a bad mtime toasts once, then is ignored until the file changes"
        );
        assert_eq!(
            theme_disk_action(None, Some(t1), None),
            DiskAction::Reload,
            "first sighting of a file counts"
        );
        assert_eq!(
            theme_disk_action(Some(t0), None, None),
            DiskAction::Nothing,
            "deleted file: keep the current theme"
        );
    }

    #[test]
    fn outgoing_theme_is_flushed_only_when_dirty_user_and_still_on_disk() {
        assert!(
            flush_outgoing(true, false, true),
            "preset switch mid-debounce"
        );
        assert!(
            !flush_outgoing(false, false, true),
            "clean: never clobber a hand edit"
        );
        assert!(
            !flush_outgoing(true, true, true),
            "built-in is never written"
        );
        assert!(
            !flush_outgoing(true, false, false),
            "renamed/deleted: don't resurrect"
        );
    }

    #[test]
    fn quitting_flushes_recent_preferences_without_waiting_for_debounce() {
        let just_edited = Some(std::time::Instant::now());
        assert_eq!(
            pending_preferences(just_edited, just_edited, "My theme"),
            (true, true)
        );
        assert_eq!(
            pending_preferences(None, just_edited, config::DEFAULT_THEME),
            (false, false)
        );
        assert_eq!(pending_preferences(None, None, "My theme"), (false, false));
        assert_eq!(
            pending_preferences(just_edited, None, config::DEFAULT_THEME),
            (true, false)
        );
    }

    #[test]
    fn background_service_answers_control_requests_without_a_ui_pass() {
        let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel();
        let (_update_tx, update_rx) = std::sync::mpsc::channel();
        let (update_fx, _update_fx_rx) = std::sync::mpsc::channel();
        let (_title_event_tx, title_event_rx) = std::sync::mpsc::sync_channel(1);
        let (title_request_tx, _title_request_rx) = std::sync::mpsc::sync_channel(1);
        let (_title_result_tx, title_result_rx) = std::sync::mpsc::channel();
        let title_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let mut app = App::new(
            ctrl_rx,
            update_rx,
            update_fx,
            TitleRuntime {
                events: title_event_rx,
                requests: title_request_tx,
                results: title_result_rx,
                epoch: title_epoch,
                hook_install: None,
            },
            None,
        );
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        ctrl_tx
            .send(control::CtrlMsg::Status(
                control::StatusRequest {
                    cmd: "status".into(),
                    project: None,
                    json: false,
                    no_cwd: false,
                },
                reply_tx,
                std::time::Instant::now(),
            ))
            .unwrap();

        assert!(app.service_background(&egui::Context::default()));
        let reply = reply_rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("background service should answer the control request");
        assert!(reply.ok);
        assert_eq!(reply.history, Some(vec!["no projects".to_string()]));
    }

    #[test]
    fn background_service_applies_queued_notifications_without_a_ui_pass() {
        let (_ctrl_tx, ctrl_rx) = std::sync::mpsc::channel();
        let (_update_tx, update_rx) = std::sync::mpsc::channel();
        let (update_fx, _update_fx_rx) = std::sync::mpsc::channel();
        let (_title_event_tx, title_event_rx) = std::sync::mpsc::sync_channel(1);
        let (title_request_tx, _title_request_rx) = std::sync::mpsc::sync_channel(1);
        let (_title_result_tx, title_result_rx) = std::sync::mpsc::channel();
        let title_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let mut app = App::new(
            ctrl_rx,
            update_rx,
            update_fx,
            TitleRuntime {
                events: title_event_rx,
                requests: title_request_tx,
                results: title_result_rx,
                epoch: title_epoch,
                hook_install: None,
            },
            None,
        );
        let ctx = egui::Context::default();
        let key = "integration-hold:C:/repo/.git";
        // An idle queue's poll clears the hold toast whether or not one is up.
        for _ in 0..100 {
            notify::queue_clear_sticky(&ctx, key);
        }
        app.service_background(&ctx);
        assert_eq!(
            notify::pending_ops(&ctx),
            0,
            "a hidden window's polls leave nothing behind"
        );

        notify::queue_sticky(
            &ctx,
            key,
            notify::Level::Warning,
            "Integration queue waiting",
        );
        app.service_background(&ctx);
        assert!(
            app.notify.contains_text("Integration queue waiting"),
            "a hold raised while hidden is up when the window shows"
        );
    }

    #[test]
    fn background_service_surfaces_content_free_title_failures() {
        let (_ctrl_tx, ctrl_rx) = std::sync::mpsc::channel();
        let (_update_tx, update_rx) = std::sync::mpsc::channel();
        let (update_fx, _update_fx_rx) = std::sync::mpsc::channel();
        let (_title_event_tx, title_event_rx) = std::sync::mpsc::sync_channel(1);
        let (title_request_tx, _title_request_rx) = std::sync::mpsc::sync_channel(1);
        let (title_result_tx, title_result_rx) = std::sync::mpsc::channel();
        let title_epoch = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
        let mut app = App::new(
            ctrl_rx,
            update_rx,
            update_fx,
            TitleRuntime {
                events: title_event_rx,
                requests: title_request_tx,
                results: title_result_rx,
                epoch: title_epoch,
                hook_install: None,
            },
            None,
        );
        title_result_tx
            .send(terminal_titles::TitleResult {
                identity: terminal_titles::TitleIdentity {
                    project_id: Some("p1".into()),
                    terminal_id: "t1".into(),
                    vendor_session_id: "session-1".into(),
                    generation: 1,
                    epoch: 1,
                },
                title: Err(terminal_titles::TitleError::Timeout),
            })
            .unwrap();

        assert!(app.service_background(&egui::Context::default()));
        assert!(app.notify.contains_text("provider CLI timed out"));
        assert_eq!(
            app.last_title_error.map(|(error, _)| error),
            Some(terminal_titles::TitleError::Timeout)
        );
    }
}

#[cfg(test)]
mod app_icon_tests {
    use super::*;

    #[test]
    fn pad_to_square_centers_and_rounds_side_to_multiple_of_4() {
        // 3×5 red pixel field → side max(3,5)=5 → round up to 8.
        let mut src = vec![0u8; 3 * 5 * 4];
        for px in src.chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]);
        }
        let (sw, sh, out) = pad_to_square_rgba(3, 5, &src);
        assert_eq!((sw, sh), (8, 8));
        assert_eq!(out.len(), 8 * 8 * 4);
        // Center offset: ((8-3)/2, (8-5)/2) = (2, 1).
        let at = |x: usize, y: usize| {
            let i = (y * 8 + x) * 4;
            [out[i], out[i + 1], out[i + 2], out[i + 3]]
        };
        assert_eq!(at(2, 1), [255, 0, 0, 255]); // top-left of blit
        assert_eq!(at(4, 5), [255, 0, 0, 255]); // bottom-right of blit
        assert_eq!(at(0, 0), [0, 0, 0, 0]); // padding
        assert_eq!(at(7, 7), [0, 0, 0, 0]);
    }

    #[test]
    fn embedded_app_icon_loads_as_square_icon_data() {
        let icon = load_app_icon().expect("app-icon.png should decode");
        assert_eq!(icon.width, icon.height);
        assert_eq!(icon.width % 4, 0);
        assert_eq!(
            icon.rgba.len(),
            (icon.width as usize) * (icon.height as usize) * 4
        );
        // Asset is non-trivial art; must not be an empty transparent square.
        assert!(icon.rgba.iter().any(|&b| b != 0));
    }
}
