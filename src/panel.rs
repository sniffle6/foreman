//! Task-manager panel: plain-data model + shallow view.
//!
//! Read seam vocabulary (`TargetPath`, `PanelModel`) is built by
//! `WindowManager::panel_model()`. The view paints rows and records clicks into
//! fields drained after the draw pass (same deferred-Act pattern as chat).

use crate::geom::ScrollAxis;
use crate::theme::*;
use crate::wm::{Dir, WinId};
use eframe::egui;
use std::collections::HashSet;

/// Expanded panel width target (px).
pub const PANEL_W: f32 = 260.0;
/// Collapsed rail width (px).
pub const RAIL_W: f32 = 36.0;
/// Smallest useful expanded extent (px); below this, collapse to the rail.
pub const PANEL_MIN_EXPANDED: f32 = RAIL_W + 40.0;
/// Hard cap on expanded extent when side-docked (width), px.
pub const PANEL_MAX_SIDE: f32 = 420.0;
/// Hard cap on expanded extent when top/bottom-docked (height), px.
/// Header + ~8 rows — enough to browse sessions without crushing the landing
/// (or a sole project) when the panel is the only other leaf.
pub const PANEL_MAX_EDGE: f32 = 240.0;

/// Clamp for expanded panel extent along the dock axis.
/// Hard max depends on dock edge; also never more than half the available axis.
pub fn max_expanded(dock: Dir, axis_len: f32) -> f32 {
    let hard = match dock {
        Dir::Left | Dir::Right => PANEL_MAX_SIDE,
        Dir::Up | Dir::Down => PANEL_MAX_EDGE,
    };
    hard.min((axis_len * 0.5).max(RAIL_W))
        .max(PANEL_MIN_EXPANDED)
}

/// Rendered extent; fitting a smaller destination never changes the preference.
pub fn effective_extent(dock: Dir, preferred: f32, collapsed: bool, size: egui::Vec2) -> f32 {
    let available = match dock {
        Dir::Left | Dir::Right => size.x,
        Dir::Up | Dir::Down => size.y,
    }
    .max(0.0);
    let preferred = if preferred.is_finite() {
        preferred
    } else {
        PANEL_W
    };
    if collapsed {
        RAIL_W
    } else {
        preferred.clamp(PANEL_MIN_EXPANDED, max_expanded(dock, available))
    }
    .min(available)
}
/// Per-project column width in horizontal (columns) mode (px).
const GROUP_W: f32 = 200.0;
/// Horizontal body shorter than this (project row + one tab row) falls back
/// to the single-line chip strip.
const STRIP_H: f32 = 48.0;
/// Chip label truncation budget in strip mode (px).
const CHIP_LABEL_W: f32 = 90.0;

/// Address of a row in the panel / `surface_target` write seam.
///
/// Semantics depend on the manager that interprets the path:
/// - **Desktop:** `project` is a desktop window id. When `window` is `None`,
///   optional `tab` selects a project tab on that window. When `window` is
///   `Some`, it is a child window inside a nested project manager, `ptab` is
///   the project tab owning it, and `tab` is the child's tab index.
/// - **Project manager (crew board):** `project` is a local window id, `window`
///   is `None`, and `tab` selects a tab on that window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TargetPath {
    pub project: WinId,
    /// Owning project-tab index on `project` when `window` is `Some`. Nested
    /// managers number child windows independently (each starts at 1), so
    /// tabbed projects collide under a bare child-id scan — this pins the tab.
    pub ptab: Option<usize>,
    pub window: Option<WinId>,
    pub tab: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RowKind {
    Terminal(crate::icons::IconKind),
    Chat,
    Image,
}

#[derive(Clone, Debug)]
pub struct TabEntry {
    pub path: TargetPath,
    pub title: String,
    pub kind: RowKind,
    /// The child *window* holding this tab is minimized inside its project.
    pub minimized: bool,
    /// This tab is its window's active tab (background tabs render dimmer).
    pub active_tab: bool,
    /// This tab is the focused leaf of the focused project.
    pub focused: bool,
    /// Terminal child process has exited (chat rows: always false).
    pub exited: bool,
    /// Terminal has a latched Bell (rang, not yet focused). Chat rows: false.
    pub bell: bool,
    /// Hook-driven agent state; `None` = no badge (not an agent, no event yet,
    /// or exited). Not gated by the setting here: the panel gates at paint.
    pub agent: Option<crate::agent_state::AgentBadge>,
    /// The Remote a terminal row runs on: its icon wears the globe.
    pub remote: Option<String>,
    /// A Remote Session whose connection is down: its icon wears the
    /// danger dot, the cue that survives a cut title.
    pub disconnected: bool,
    /// Panel presentation rank (drives row order; `None` = unranked).
    pub rank: Option<u64>,
    /// Stable identity for drag-drop resolution across frames: the row's
    /// `Tab` uid (`src/wm.rs`), process-unique and travelling with the tab
    /// through merge/untab.
    pub uid: u64,
}

#[derive(Clone, Debug)]
pub struct ProjectEntry {
    pub collapsed: bool,
    pub path: TargetPath,
    pub title: String,
    pub minimized: bool,
    pub focused: bool,
    /// Any tab in this project has a latched Bell (drives the rail icons,
    /// where individual rows are not visible).
    pub bell: bool,
    pub tabs: Vec<TabEntry>,
    /// Panel presentation rank (drives row order; `None` = unranked).
    pub rank: Option<u64>,
    /// Stable identity for drag-drop resolution across frames: the row's
    /// `Tab` uid (`src/wm.rs`), process-unique and travelling with the tab
    /// through merge/untab.
    pub uid: u64,
    /// Singleton project tools currently present in the nested manager.
    pub open_tools: HashSet<crate::launcher::Tool>,
    /// The launcher's where-strip selection (a Remote name; `None` = Local).
    pub launch_on: Option<String>,
}

/// Display variant for the update chip; one per Phase-4 `update::State` case
/// (`Idle` maps to `None` in `PanelModel.update`, not a variant here).
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateChip {
    /// Phase 3 look: not writable, click opens the release notes page.
    Notify { version: String },
    /// Writable and both assets present: click starts the download.
    Apply { version: String },
    /// In-flight download; `progress` is 0..=1.
    Downloading { version: String, progress: f32 },
    /// Swap complete; `armed` is the arm-then-confirm gate on restart.
    Restart { armed: bool, version: String },
    /// Download/verify/swap failed; `retryable` picks retry vs. release notes.
    Failed { retryable: bool },
}

/// Chip label + danger flag for a given chip state. `sessions` is only read
/// by `Restart { armed: true }` (every open tab that a restart would close).
fn chip_text(chip: &UpdateChip, sessions: usize) -> (String, bool) {
    match chip {
        UpdateChip::Notify { version } => (format!("↓ {version} — click for release notes"), false),
        UpdateChip::Apply { version } => (format!("↓ {version} — click to update"), false),
        UpdateChip::Downloading { version, progress } => {
            let pct = (progress * 100.0) as u32;
            (format!("↓ {version} — {pct}%"), false)
        }
        UpdateChip::Restart {
            armed: false,
            version,
        } => (format!("↻ Restart to update → {version}"), false),
        UpdateChip::Restart { armed: true, .. } => {
            let clause = if sessions == 1 {
                "1 session closes"
            } else {
                &format!("{sessions} sessions close")
            };
            (format!("Restart? {clause}"), true)
        }
        UpdateChip::Failed { retryable: true } => ("Update failed — retry".to_string(), true),
        UpdateChip::Failed { retryable: false } => {
            ("Update failed — release notes".to_string(), true)
        }
    }
}

/// Rail-glyph counterpart of `chip_text`'s color grouping: `↓` while a
/// release is only known/downloading, `↻` once a restart would apply it,
/// `!` on failure.
fn chip_glyph(chip: &UpdateChip) -> &'static str {
    match chip {
        UpdateChip::Notify { .. } | UpdateChip::Apply { .. } | UpdateChip::Downloading { .. } => {
            "↓"
        }
        UpdateChip::Restart { .. } => "↻",
        UpdateChip::Failed { .. } => "!",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Placement {
    Before,
    After,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PanelRowRef {
    /// Frame-of-capture location. Presentation only (mid-drag scope
    /// filtering); drop-time resolution never trusts it.
    pub path: TargetPath,
    /// The row's `Tab` uid — the sole drop-time resolution key.
    pub uid: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PanelReorder {
    pub source: PanelRowRef,
    pub anchor: PanelRowRef,
    pub placement: Placement,
}

/// Insertion slot from same-scope row midpoints along the drag axis (midpoints
/// in display order): before the first row whose midpoint the pointer hasn't
/// passed, else after the last.
pub fn insertion_at(centers: &[f32], pointer: f32) -> Option<(usize, Placement)> {
    if centers.is_empty() {
        return None;
    }
    for (i, c) in centers.iter().enumerate() {
        if pointer < *c {
            return Some((i, Placement::Before));
        }
    }
    Some((centers.len() - 1, Placement::After))
}

/// Live drag-reorder gesture (expanded modes only). Runtime-only view state —
/// never persisted; cancelled on collapse or orientation change.
#[derive(Clone, Debug)]
pub struct PanelDrag {
    pub source: PanelRowRef,
    pub source_is_project: bool,
    /// Panel orientation at drag start; a mismatch on a later frame cancels.
    pub axis: ScrollAxis,
    /// Latest valid drop slot, recomputed each frame from same-scope rows.
    pub target: Option<(PanelRowRef, Placement)>,
    /// Insertion-marker segment to paint this frame (screen coords).
    pub marker: Option<(egui::Pos2, egui::Pos2)>,
}

/// Rank-splice: order `items` (given in structural order) by rank — unranked
/// last, stable — then move `src` to sit `placement` relative to `anchor`.
/// Returns the new key order, or `None` for a self-drop, an adjacent no-op,
/// or a missing key. Pure; the caller writes the dense ranks back.
pub fn splice_order<K: Copy + Eq>(
    items: &[(K, Option<u64>)],
    src: K,
    anchor: K,
    placement: Placement,
) -> Option<Vec<K>> {
    let mut order: Vec<(K, Option<u64>)> = items.to_vec();
    order.sort_by_key(|(_, r)| r.unwrap_or(u64::MAX)); // stable → structural ties
    let keys: Vec<K> = order.iter().map(|(k, _)| *k).collect();
    let si = keys.iter().position(|k| *k == src)?;
    let mut next = keys.clone();
    next.remove(si);
    let ai = next.iter().position(|k| *k == anchor)?; // anchor == src → None
    let at = match placement {
        Placement::Before => ai,
        Placement::After => ai + 1,
    };
    next.insert(at, src);
    (next != keys).then_some(next)
}

/// Toggle whether a project's nested session rows are hidden.
/// Returns the new collapsed state (`true` = children hidden).
pub fn toggle_folder(collapsed: &mut HashSet<u64>, uid: u64) -> bool {
    if collapsed.remove(&uid) {
        false
    } else {
        collapsed.insert(uid);
        true
    }
}

/// Vertical-list content height: each project contributes its header row,
/// its tab rows unless that folder is collapsed, and a 4px group gap.
pub fn vertical_content_height(
    projects: &[(u64, usize)],
    collapsed: &HashSet<u64>,
    row_h: f32,
) -> f32 {
    4.0 + projects
        .iter()
        .map(|(uid, n_tabs)| {
            let kids = if collapsed.contains(uid) { 0 } else { *n_tabs };
            row_h * (1.0 + kids as f32) + 4.0
        })
        .sum::<f32>()
}

#[derive(Clone, Debug, Default)]
pub struct PanelModel {
    pub projects: Vec<ProjectEntry>,
    /// Update chip to show in the panel (None = hidden, i.e. `update::State::Idle`).
    pub update: Option<UpdateChip>,
}

/// Which list the expanded side-docked panel shows. Top/bottom docks and the
/// collapsed rail always show projects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelMode {
    #[default]
    Projects,
    /// Every open agent Session across all projects, grouped by state.
    Agents,
}

/// Agents-view sections, declared in triage order (the derived `Ord` is the
/// paint order): what blocks on the human first, what they have not looked at
/// next, then what needs nothing from them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentGroup {
    NeedsYou,
    Done,
    Working,
    Idle,
    /// An agent with no badge: the setting is off, no hook event yet, or a
    /// launch that gets no hooks (`docs/agent-state.md`).
    NoState,
}

impl AgentGroup {
    pub fn of(badge: Option<crate::agent_state::AgentBadge>) -> Self {
        use crate::agent_state::AgentState;
        match badge.map(|b| (b.state, b.finished)) {
            Some((AgentState::NeedsYou, _)) => Self::NeedsYou,
            Some((AgentState::Working, _)) => Self::Working,
            Some((AgentState::Idle, true)) => Self::Done,
            Some((AgentState::Idle, false)) => Self::Idle,
            None => Self::NoState,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::NeedsYou => "NEEDS YOU",
            Self::Done => "DONE",
            Self::Working => "WORKING",
            Self::Idle => "IDLE",
            Self::NoState => "NO STATE",
        }
    }
}

/// The Agents view's rows: every live agent Session as `(project index, tab
/// index)` into `model.projects`, bucketed by state. Empty groups are left
/// out; rows keep panel order inside a group. `state_gate` is the
/// agent-state setting: off, every agent lands in `NoState`.
pub fn agent_groups(
    model: &PanelModel,
    state_gate: bool,
) -> Vec<(AgentGroup, Vec<(usize, usize)>)> {
    let mut rows: Vec<(AgentGroup, (usize, usize))> = Vec::new();
    for (pi, proj) in model.projects.iter().enumerate() {
        for (ti, t) in proj.tabs.iter().enumerate() {
            let RowKind::Terminal(icon) = t.kind else {
                continue;
            };
            if icon.agent_label().is_none() || t.exited {
                continue;
            }
            let badge = state_gate.then_some(t.agent).flatten();
            rows.push((AgentGroup::of(badge), (pi, ti)));
        }
    }
    rows.sort_by_key(|(group, _)| *group); // stable: panel order survives
    let mut groups: Vec<(AgentGroup, Vec<(usize, usize)>)> = Vec::new();
    for (group, at) in rows {
        match groups.last_mut() {
            Some((last, v)) if *last == group => v.push(at),
            _ => groups.push((group, vec![at])),
        }
    }
    groups
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PanelBtn {
    Min,
    Close,
    /// Project rows only: spawn a default-shell terminal into that project.
    AddTerm,
}

#[derive(Clone, Copy)]
struct PanelThumbDrag {
    axis: ScrollAxis,
    /// Pointer distance from the thumb's leading edge along `axis`.
    grab: f32,
}

struct PanelScrollbar {
    axis: ScrollAxis,
    bar: egui::Rect,
    band: egui::Rect,
    alpha: f32,
    hot: bool,
}

/// Per-window view state for the task-manager panel (shallow view).
/// `model` is stashed by the desktop each frame before the draw pass;
/// `click` / `hover_act` / `toggle_collapse` are drained after it.
pub struct PanelView {
    pub model: PanelModel,
    pub collapsed: bool,
    pub expanded_width: f32,
    /// Edge the panel is docked against (`Right` default). Chosen by explicit
    /// placement, with structural fallback; retained when it is the sole
    /// leaf (all projects minimized) so re-tile does not shove it back to the
    /// right rail. Only changes when the user moves the panel in the tree.
    pub dock: Dir,
    /// Projects tree or the status-grouped Agents list. Persisted in
    /// settings.json (`panel_mode`).
    pub mode: PanelMode,
    pub scroll: f32,
    thumb_drag: Option<PanelThumbDrag>,
    thumb_seen: Option<std::time::Instant>,
    thumb_last_scroll: f32,
    pub click: Option<TargetPath>,
    pub hover_act: Option<(TargetPath, PanelBtn)>,
    pub launch: Option<(TargetPath, crate::launcher::Launch)>,
    pub toggle_collapse: bool,
    /// Latched when the user clicks the update chip; wm drains it each frame.
    pub update_click: bool,
    /// Latched when the user drops a dragged row onto another; wm drains it
    /// each frame and resolves it against live structure.
    pub reorder: Option<PanelReorder>,
    /// Live drag-reorder gesture, while the pointer is down on a row in an
    /// expanded mode. Runtime-only — never persisted.
    pub drag: Option<PanelDrag>,
    /// Project-row `Tab` uids whose nested session/chat/image rows are hidden.
    /// Refreshed from the workspace-backed project tabs each frame.
    /// Keyed by uid so a fold follows the project through panel reorder and
    /// does not leak onto an unrelated project that later reuses a WinId.
    collapsed_folders: HashSet<u64>,
    /// Project tab whose folder was clicked; drained by the window manager.
    pub folder_toggle: Option<u64>,
}

impl PanelView {
    pub fn new(collapsed: bool, expanded_width: f32) -> Self {
        Self::with_dock(collapsed, expanded_width, Dir::Right)
    }

    pub fn with_dock(collapsed: bool, expanded_width: f32, dock: Dir) -> Self {
        let expanded_width = if expanded_width.is_finite() {
            expanded_width
        } else {
            PANEL_W
        };
        Self {
            model: PanelModel::default(),
            collapsed,
            expanded_width: expanded_width.clamp(PANEL_MIN_EXPANDED, PANEL_MAX_SIDE),
            dock,
            mode: PanelMode::default(),
            scroll: 0.0,
            thumb_drag: None,
            thumb_seen: None,
            thumb_last_scroll: 0.0,
            click: None,
            hover_act: None,
            launch: None,
            toggle_collapse: false,
            update_click: false,
            reorder: None,
            drag: None,
            collapsed_folders: HashSet::new(),
            folder_toggle: None,
        }
    }

    /// Paint the panel body (below the window title band). Records row
    /// interactions into `click` / `hover_act` / scroll; does not mutate the tree.
    pub fn show(&mut self, ui: &mut egui::Ui, rect: egui::Rect, base: egui::Id) {
        let th = crate::theme::live(ui.ctx());
        // Bell: the panel may be the only visible surface for a ringing
        // session (minimized window, collapsed rail), so it drives its own
        // breathe repaint. Gated here like every other Bell paint site.
        let bell_gate = crate::terminal::bell_enabled(ui.ctx());
        let state_gate = crate::config::live(ui.ctx()).agent_state_badges;
        if bell_gate && self.model.projects.iter().any(|pr| pr.bell) {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(30));
        }
        let p = ui.painter_at(rect);
        p.rect_filled(rect, 0.0, th.bg);

        self.collapsed_folders = self
            .model
            .projects
            .iter()
            .filter(|project| project.collapsed)
            .map(|project| project.uid)
            .collect();

        // Quiet update-available chip pinned to the bottom edge of every
        // expanded layout (rows, columns, strip); the collapsed rails get a
        // lone ↓ glyph instead (paint_rail / paint_rail_h). Shrinks `body` so
        // row layout never overlaps the chip — every expanded painter below
        // must take `body`, not `rect`.
        const UPDATE_CHIP_H: f32 = 26.0;
        let mut body = rect;
        if !self.collapsed && self.model.update.is_some() {
            let footer = egui::Rect::from_min_max(
                egui::pos2(rect.min.x, rect.max.y - UPDATE_CHIP_H),
                rect.max,
            );
            body.max.y -= UPDATE_CHIP_H;
            let chip = self.model.update.clone().unwrap();
            self.paint_update_chip(ui, footer, base, &chip);
        }

        // Flow follows the rect the leaf was given this frame: wider than tall
        // means the panel is bottom/top-docked and content runs left-to-right.
        // No stored state — move the leaf back to a tall slot and it flips back.
        let horizontal = rect.width() > rect.height();
        let axis = if horizontal {
            ScrollAxis::Horizontal
        } else {
            ScrollAxis::Vertical
        };
        if self.collapsed {
            self.thumb_drag = None;
            if horizontal {
                self.paint_rail_h(ui, rect, base);
            } else {
                self.paint_rail(ui, rect, base);
            }
        } else if horizontal {
            if rect.height() < STRIP_H {
                self.paint_strip(ui, body, base);
            } else {
                self.paint_columns(ui, body, base);
            }
        } else if self.mode == PanelMode::Agents {
            let body = self.paint_mode_switch(ui, body, base, state_gate);
            // Agent rows are a projection, not an order the user owns.
            self.drag = None;
            self.paint_agents(ui, body, base, state_gate);
        } else {
            let body = self.paint_mode_switch(ui, body, base, state_gate);
            let row_h = 22.0;
            // Entry clamp: `scroll` may carry a large x-offset back from a wide
            // horizontal dock; without it every row paints above the rect (panel
            // looks empty) until the first wheel tick re-clamps.
            let heights: Vec<(u64, usize)> = self
                .model
                .projects
                .iter()
                .map(|p| (p.uid, p.tabs.len()))
                .collect();
            let content_h = vertical_content_height(&heights, &self.collapsed_folders, row_h);
            let scrollbar = self.prepare_scrollbar(ui, body, base, ScrollAxis::Vertical, content_h);
            let mut rows_rect = body;
            if let Some(s) = &scrollbar {
                rows_rect.max.x = (s.band.min.x - 2.0).max(rows_rect.min.x);
            }
            let mut y = body.min.y + 4.0 - self.scroll;

            // Collect paint specs first so we can mutate self (click/hover) without
            // holding a borrow on model.
            let mut specs: Vec<(egui::Rect, egui::Id, RowPaintOwned)> = Vec::new();
            for (pi, proj) in self.model.projects.iter().enumerate() {
                let folded = self.collapsed_folders.contains(&proj.uid);
                let row = egui::Rect::from_min_size(
                    egui::pos2(rows_rect.min.x + 4.0, y),
                    egui::vec2((rows_rect.width() - 8.0).max(0.0), row_h),
                );
                if row_visible(row, rows_rect) {
                    specs.push((
                        row,
                        base.with(("prow", pi, proj.path.project)),
                        RowPaintOwned {
                            path: proj.path,
                            title: proj.title.clone(),
                            kind: None,
                            focused: proj.focused,
                            minimized: proj.minimized,
                            background_tab: false,
                            exited: false,
                            bell: folded && bell_gate && proj.bell,
                            agent: None,
                            remote: None,
                            disconnected: false,
                            project_row: true,
                            folder_collapsed: Some(folded),
                            drag_ref: Some(PanelRowRef {
                                path: proj.path,
                                uid: proj.uid,
                            }),
                            suffix: None,
                        },
                    ));
                }
                y += row_h;

                if folded {
                    y += 4.0;
                    continue;
                }

                for (ti, t) in proj.tabs.iter().enumerate() {
                    let row = egui::Rect::from_min_size(
                        egui::pos2(rows_rect.min.x + 16.0, y),
                        egui::vec2((rows_rect.width() - 20.0).max(0.0), row_h),
                    );
                    if row_visible(row, rows_rect) {
                        specs.push((
                            row,
                            base.with(("trow", pi, ti, t.path.window, t.path.tab)),
                            RowPaintOwned {
                                path: t.path,
                                title: t.title.clone(),
                                kind: Some(t.kind),
                                focused: t.focused,
                                minimized: t.minimized,
                                background_tab: !t.active_tab,
                                exited: t.exited,
                                bell: bell_gate && t.bell,
                                agent: state_gate.then_some(t.agent).flatten(),
                                remote: t.remote.clone(),
                                disconnected: t.disconnected,
                                project_row: false,
                                folder_collapsed: None,
                                drag_ref: Some(PanelRowRef {
                                    path: t.path,
                                    uid: t.uid,
                                }),
                                suffix: None,
                            },
                        ));
                    }
                    y += row_h;
                }
                y += 4.0;
            }

            // Drag target: same-scope rows only, resolved by Y midpoint.
            if let Some(d) = &mut self.drag {
                let scope_rows: Vec<(egui::Rect, PanelRowRef)> = specs
                    .iter()
                    .filter_map(|(rect, _, rp)| {
                        let r = rp.drag_ref.clone()?;
                        let same = if d.source_is_project {
                            rp.project_row
                        } else {
                            !rp.project_row
                                && r.path.project == d.source.path.project
                                && r.path.ptab == d.source.path.ptab
                        };
                        same.then_some((*rect, r))
                    })
                    .collect();
                d.target = None;
                d.marker = None;
                if let Some(ptr) = ui.ctx().pointer_latest_pos() {
                    let centers: Vec<f32> = scope_rows.iter().map(|(r, _)| r.center().y).collect();
                    if let Some((idx, placement)) = insertion_at(&centers, ptr.y) {
                        let (rect, anchor) = &scope_rows[idx];
                        let y = match placement {
                            Placement::Before => rect.min.y,
                            Placement::After => rect.max.y,
                        };
                        d.target = Some((anchor.clone(), placement));
                        d.marker = Some((egui::pos2(rect.min.x, y), egui::pos2(rect.max.x, y)));
                    }
                }
            }

            for (row, id, rp) in specs {
                self.paint_row(ui, row, id, rows_rect, rp, ScrollAxis::Vertical);
            }

            if let Some((a, b)) = self.drag.as_ref().and_then(|d| d.marker) {
                ui.painter()
                    .with_clip_rect(rows_rect)
                    .line_segment([a, b], egui::Stroke::new(2.0, th.text));
            }
            let vert_max_scroll = (content_h - body.height()).max(0.0);
            self.drag_autoscroll(ui, rows_rect, ScrollAxis::Vertical, vert_max_scroll);

            if let Some(scrollbar) = scrollbar {
                self.paint_scrollbar(ui, scrollbar);
            }
        }

        // Drag completion/cancellation — one place, after the mode painters
        // updated `target`. Collapse, orientation flip, or lost pointer state
        // cancels; a release over a valid slot records ONE reorder intent.
        if self.drag.is_some() {
            let (released, down) =
                ui.input(|i| (i.pointer.primary_released(), i.pointer.primary_down()));
            let flipped = self.drag.as_ref().is_some_and(|d| d.axis != axis);
            if self.collapsed || flipped || (!down && !released) {
                self.drag = None;
            } else if released {
                let d = self.drag.take().unwrap();
                if let Some((anchor, placement)) = d.target {
                    if anchor != d.source {
                        self.reorder = Some(PanelReorder {
                            source: d.source,
                            anchor,
                            placement,
                        });
                    }
                }
            }
        }
    }

    /// Handle wheel, track-click, and grab-point-preserving thumb drag before
    /// content placement. Painting stays deferred until after the rows/chips so
    /// the thin bar is always the topmost visual.
    fn prepare_scrollbar(
        &mut self,
        ui: &mut egui::Ui,
        track: egui::Rect,
        base: egui::Id,
        axis: ScrollAxis,
        content_extent: f32,
    ) -> Option<PanelScrollbar> {
        // The layout can flip axes when the panel is moved or resized. A drag
        // captured on the old edge must not spring back to life if that axis
        // becomes visible again before the button is released.
        if self.thumb_drag.is_some_and(|d| d.axis != axis) {
            self.thumb_drag = None;
        }
        let viewport_extent = axis.extent(track);
        let max_scroll = (content_extent - viewport_extent).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        if max_scroll <= 0.0 {
            self.thumb_drag = None;
            self.thumb_last_scroll = self.scroll;
            return None;
        }

        let wheel_resp = ui.interact(
            track,
            base.with(("panel-scroll", axis)),
            egui::Sense::hover(),
        );
        let wheel = ui.input(|i| panel_wheel_delta(axis, i.smooth_scroll_delta));
        // Rows and chips are registered after this pane-wide response. They
        // win `hovered()`, but the containing response still reports
        // `contains_pointer()` for its same-layer children.
        if (wheel_resp.hovered() || wheel_resp.contains_pointer()) && wheel != 0.0 {
            self.scroll = (self.scroll - wheel).clamp(0.0, max_scroll);
        }

        let mut bar = crate::geom::scrollbar_thumb_rect(
            track,
            viewport_extent,
            content_extent,
            self.scroll,
            axis,
        );
        let band = crate::geom::scrollbar_track_rect(track, axis);
        let hit = crate::geom::scrollbar_hit_rect(bar, axis);
        let band_resp = ui.interact(
            band,
            base.with(("panel-scrollbar", axis)),
            egui::Sense::click_and_drag(),
        );
        let pointer = ui.ctx().pointer_latest_pos();
        let pressed = ui.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary));
        if pressed
            && band_resp.hovered()
            && let Some(p) = pointer
        {
            let grab = if hit.contains(p) {
                axis.main_pos(p) - axis.main_min(bar)
            } else {
                axis.extent(bar) / 2.0
            };
            self.thumb_drag = Some(PanelThumbDrag { axis, grab });
        }

        let primary_down = ui.input(|i| i.pointer.primary_down());
        if let Some(drag) = self.thumb_drag
            && drag.axis == axis
        {
            if primary_down {
                if let Some(p) = pointer {
                    self.scroll = crate::geom::scrollbar_offset_for_thumb_start(
                        track,
                        viewport_extent,
                        content_extent,
                        axis.main_pos(p) - drag.grab,
                        axis,
                    );
                }
            } else {
                self.thumb_drag = None;
            }
        }

        bar = crate::geom::scrollbar_thumb_rect(
            track,
            viewport_extent,
            content_extent,
            self.scroll,
            axis,
        );
        let in_band = band_resp.hovered();
        let dragging = self.thumb_drag.is_some_and(|d| d.axis == axis);
        let scrolled = (self.scroll - self.thumb_last_scroll).abs() > f32::EPSILON;
        self.thumb_last_scroll = self.scroll;
        if in_band || dragging || scrolled {
            self.thumb_seen = Some(std::time::Instant::now());
        }

        let pointer_in_panel = pointer.is_some_and(|p| track.contains(p));
        let floor = if self.scroll > 0.0 || pointer_in_panel {
            THUMB_DIM_FLOOR
        } else {
            0.0
        };
        let idle = self
            .thumb_seen
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(f64::INFINITY);
        if self.thumb_seen.is_some() && !thumb_settled(idle) {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(30));
        }

        Some(PanelScrollbar {
            axis,
            bar,
            band,
            alpha: thumb_alpha(idle, floor),
            hot: in_band || dragging,
        })
    }

    fn paint_scrollbar(&self, ui: &egui::Ui, scrollbar: PanelScrollbar) {
        if scrollbar.alpha <= 0.0 {
            return;
        }
        let th = crate::theme::live(ui.ctx());
        let bar = if scrollbar.hot {
            crate::geom::scrollbar_hot_rect(scrollbar.bar, scrollbar.axis)
        } else {
            scrollbar.bar
        };
        ui.painter().with_clip_rect(scrollbar.band).rect_filled(
            bar,
            egui::CornerRadius::same(2),
            th.scroll_thumb.gamma_multiply(scrollbar.alpha),
        );
    }

    /// Quiet update chip pinned to the panel's bottom edge. Label and color
    /// vary by `chip` variant (see `chip_text`); click is recorded
    /// (deferred-Act, like `self.click`) and drained by wm regardless of
    /// variant — the state machine decides what a click means.
    fn paint_update_chip(
        &mut self,
        ui: &mut egui::Ui,
        footer: egui::Rect,
        base: egui::Id,
        chip: &UpdateChip,
    ) {
        let th = crate::theme::live(ui.ctx());
        let p = ui.painter();
        let rect = footer.shrink2(egui::vec2(6.0, 3.0));
        let id = base.with("update-chip");
        let resp = ui.interact(rect, id, egui::Sense::click());
        if resp.hovered() {
            p.rect_filled(rect, egui::CornerRadius::same(5), th.sel_bg);
        }
        let sessions = self
            .model
            .projects
            .iter()
            .map(|pr| pr.tabs.len())
            .sum::<usize>();
        let (text, danger) = chip_text(chip, sessions);
        let col = if danger {
            th.danger
        } else if resp.hovered() {
            th.snap_stroke
        } else {
            th.dim
        };
        let galley = p.layout_no_wrap(text, egui::FontId::proportional(12.0), col);
        let pos = egui::pos2(rect.min.x + 6.0, rect.center().y - galley.size().y / 2.0);
        p.galley(pos, galley, col);
        if resp.clicked() {
            self.update_click = true;
        }
    }

    /// Collapsed-rail counterpart of the footer chip: a lone glyph (see
    /// `chip_glyph`) carrying the same id, tooltip text as the expanded chip,
    /// and `update_click` latch, so an update is noticeable without expanding
    /// the panel. No pulse animation for `Restart`/`Failed` — Progress events
    /// already repaint per percent, and a rail user gets the tooltip; a
    /// steady glyph avoids a per-frame animation loop for a rarely-visible
    /// state. Fills BG behind itself so project icons cannot paint underneath
    /// the reserved update-glyph cell.
    fn paint_rail_update_glyph(
        &mut self,
        ui: &mut egui::Ui,
        cell: egui::Rect,
        base: egui::Id,
        chip: &UpdateChip,
    ) {
        let th = crate::theme::live(ui.ctx());
        let p = ui.painter();
        p.rect_filled(cell, egui::CornerRadius::same(5), th.bg);
        let sessions = self
            .model
            .projects
            .iter()
            .map(|pr| pr.tabs.len())
            .sum::<usize>();
        let (text, danger) = chip_text(chip, sessions);
        let resp = ui
            .interact(cell, base.with("update-chip"), egui::Sense::click())
            .on_hover_text(text);
        if resp.hovered() {
            p.rect_filled(cell, egui::CornerRadius::same(5), th.sel_bg);
        }
        let col = if danger {
            th.danger
        } else if resp.hovered() {
            th.text
        } else {
            th.snap_stroke
        };
        let galley = p.layout_no_wrap(
            chip_glyph(chip).into(),
            egui::FontId::proportional(14.0),
            col,
        );
        p.galley(
            egui::pos2(
                cell.center().x - galley.size().x / 2.0,
                cell.center().y - galley.size().y / 2.0,
            ),
            galley,
            col,
        );
        if resp.clicked() {
            self.update_click = true;
        }
    }

    fn paint_rail(&mut self, ui: &mut egui::Ui, rect: egui::Rect, base: egui::Id) {
        let th = crate::theme::live(ui.ctx());
        let bell_gate = crate::terminal::bell_enabled(ui.ctx());
        let mut body = rect;
        if self.model.update.is_some() {
            body.max.y = (body.max.y - 32.0).max(body.min.y);
        }
        let p = ui.painter().with_clip_rect(body);
        let rails: Vec<_> = self
            .model
            .projects
            .iter()
            .enumerate()
            .map(|(pi, proj)| {
                (
                    pi,
                    proj.path,
                    proj.title.clone(),
                    proj.focused,
                    proj.minimized,
                    proj.bell,
                )
            })
            .collect();
        let content_h = rails.len() as f32 * 32.0 + 12.0;
        let max_scroll = (content_h - body.height()).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        self.wheel_scroll(ui, body, base, ScrollAxis::Vertical, max_scroll);
        let mut y = body.min.y + 6.0 - self.scroll;
        for (pi, path, title, focused, minimized, bell) in rails {
            let cell = egui::Rect::from_center_size(
                egui::pos2(rect.center().x, y + 14.0),
                egui::vec2(28.0, 28.0),
            );
            if cell.max.y < body.min.y || cell.min.y > body.max.y {
                y += 32.0;
                continue;
            }
            let resp = ui
                .interact(
                    cell,
                    base.with(("rail", pi, path.project)),
                    egui::Sense::click(),
                )
                .on_hover_text(&title);
            if focused || resp.hovered() {
                p.rect_filled(cell, egui::CornerRadius::same(5), th.sel_bg);
            }
            if focused {
                p.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + 2.0, cell.min.y + 6.0),
                        egui::vec2(2.0, cell.height() - 12.0),
                    ),
                    0.0,
                    th.border_focus,
                );
            }
            let tint = if minimized {
                th.dim
            } else {
                crate::icons::IconKind::Folder.tint()
            };
            paint_icon(
                ui,
                &p,
                cell.center(),
                14.0,
                crate::icons::IconKind::Folder,
                tint,
            );
            // Collapsed rail is the only surface for this project's rows — a
            // ringing child shows as a pulsing dot on the project icon.
            if bell_gate && bell {
                p.circle_filled(
                    egui::pos2(cell.max.x - 3.0, cell.min.y + 3.0),
                    3.0,
                    bell_pulse(
                        ui.input(|i| i.time),
                        crate::config::live(ui.ctx()).bell_period as f64,
                        th.bell,
                    ),
                );
            }
            if resp.clicked() {
                self.click = Some(path);
            }
            y += 32.0;
        }
        if let Some(chip) = self.model.update.clone() {
            let cell = egui::Rect::from_center_size(
                egui::pos2(rect.center().x, rect.max.y - 16.0),
                egui::vec2(22.0, 22.0),
            );
            self.paint_rail_update_glyph(ui, cell, base, &chip);
        }
    }

    /// Horizontal columns mode: one fixed-width group per project (project row
    /// on top, its tab rows below), groups flowing left-to-right with a
    /// hairline between them. Rows reuse `paint_row` — only the cursor advance
    /// changes (y within a group, x between groups) and the truncation budget
    /// comes from the group width. Scroll is horizontal only; rows past the
    /// group height are clipped.
    fn paint_columns(&mut self, ui: &mut egui::Ui, rect: egui::Rect, base: egui::Id) {
        let th = crate::theme::live(ui.ctx());
        let bell_gate = crate::terminal::bell_enabled(ui.ctx());
        let state_gate = crate::config::live(ui.ctx()).agent_state_badges;
        let row_h = 22.0;
        let gap = 9.0; // pad + hairline + pad between groups
        let n = self.model.projects.len();
        let content_w = n as f32 * GROUP_W + n.saturating_sub(1) as f32 * gap + 8.0;
        let scrollbar = self.prepare_scrollbar(ui, rect, base, ScrollAxis::Horizontal, content_w);
        let mut content_rect = rect;
        if let Some(s) = &scrollbar {
            content_rect.max.y = (s.band.min.y - 2.0).max(content_rect.min.y);
        }

        let mut specs: Vec<(egui::Rect, egui::Rect, egui::Id, RowPaintOwned)> = Vec::new();
        let mut dividers: Vec<f32> = Vec::new();
        let mut x = rect.min.x + 4.0 - self.scroll;
        for (pi, proj) in self.model.projects.iter().enumerate() {
            let folded = self.collapsed_folders.contains(&proj.uid);
            let group = egui::Rect::from_min_size(
                egui::pos2(x, content_rect.min.y),
                egui::vec2(GROUP_W, content_rect.height()),
            );
            if pi + 1 < n {
                dividers.push(group.max.x + gap * 0.5);
            }
            x += GROUP_W + gap;
            if group.max.x < content_rect.min.x || group.min.x > content_rect.max.x {
                continue; // scrolled out of view: no paint, no interact
            }
            let clip = group.intersect(content_rect);
            let mut y = content_rect.min.y + 4.0;
            let row =
                egui::Rect::from_min_size(egui::pos2(group.min.x, y), egui::vec2(GROUP_W, row_h));
            specs.push((
                row,
                clip,
                base.with(("prow", pi, proj.path.project)),
                RowPaintOwned {
                    path: proj.path,
                    title: proj.title.clone(),
                    kind: None,
                    focused: proj.focused,
                    minimized: proj.minimized,
                    background_tab: false,
                    exited: false,
                    bell: folded && bell_gate && proj.bell,
                    agent: None,
                    remote: None,
                    disconnected: false,
                    project_row: true,
                    folder_collapsed: Some(folded),
                    drag_ref: Some(PanelRowRef {
                        path: proj.path,
                        uid: proj.uid,
                    }),
                    suffix: None,
                },
            ));
            y += row_h;
            if folded {
                continue;
            }
            for (ti, t) in proj.tabs.iter().enumerate() {
                if y >= content_rect.max.y {
                    break; // below the panel: clipped, never interactive
                }
                let row = egui::Rect::from_min_size(
                    egui::pos2(group.min.x + 12.0, y),
                    egui::vec2(GROUP_W - 12.0, row_h),
                );
                specs.push((
                    row,
                    clip,
                    base.with(("trow", pi, ti, t.path.window, t.path.tab)),
                    RowPaintOwned {
                        path: t.path,
                        title: t.title.clone(),
                        kind: Some(t.kind),
                        focused: t.focused,
                        minimized: t.minimized,
                        background_tab: !t.active_tab,
                        exited: t.exited,
                        bell: bell_gate && t.bell,
                        agent: state_gate.then_some(t.agent).flatten(),
                        remote: t.remote.clone(),
                        disconnected: t.disconnected,
                        project_row: false,
                        folder_collapsed: None,
                        drag_ref: Some(PanelRowRef {
                            path: t.path,
                            uid: t.uid,
                        }),
                        suffix: None,
                    },
                ));
                y += row_h;
            }
        }

        // Drag target: project-header rows resolve by X midpoint (columns run
        // left-to-right); session rows resolve by Y midpoint among same-project
        // rows, exactly as vertical mode.
        if let Some(d) = &mut self.drag {
            d.target = None;
            d.marker = None;
            if let Some(ptr) = ui.ctx().pointer_latest_pos() {
                if d.source_is_project {
                    let scope_rows: Vec<(egui::Rect, egui::Rect, PanelRowRef)> = specs
                        .iter()
                        .filter_map(|(rect, clip, _, rp)| {
                            if !rp.project_row {
                                return None;
                            }
                            rp.drag_ref.clone().map(|r| (*rect, *clip, r))
                        })
                        .collect();
                    let centers: Vec<f32> =
                        scope_rows.iter().map(|(r, _, _)| r.center().x).collect();
                    if let Some((idx, placement)) = insertion_at(&centers, ptr.x) {
                        let (rect, clip, anchor) = &scope_rows[idx];
                        let x = match placement {
                            Placement::Before => rect.min.x,
                            Placement::After => rect.max.x,
                        };
                        d.target = Some((anchor.clone(), placement));
                        d.marker = Some((egui::pos2(x, clip.min.y), egui::pos2(x, clip.max.y)));
                    }
                } else {
                    let scope_rows: Vec<(egui::Rect, PanelRowRef)> = specs
                        .iter()
                        .filter_map(|(rect, _, _, rp)| {
                            let r = rp.drag_ref.clone()?;
                            let same = !rp.project_row
                                && r.path.project == d.source.path.project
                                && r.path.ptab == d.source.path.ptab;
                            same.then_some((*rect, r))
                        })
                        .collect();
                    let centers: Vec<f32> = scope_rows.iter().map(|(r, _)| r.center().y).collect();
                    if let Some((idx, placement)) = insertion_at(&centers, ptr.y) {
                        let (rect, anchor) = &scope_rows[idx];
                        let y = match placement {
                            Placement::Before => rect.min.y,
                            Placement::After => rect.max.y,
                        };
                        d.target = Some((anchor.clone(), placement));
                        d.marker = Some((egui::pos2(rect.min.x, y), egui::pos2(rect.max.x, y)));
                    }
                }
            }
        }

        for (row, clip, id, rp) in specs {
            self.paint_row(ui, row, id, clip, rp, ScrollAxis::Horizontal);
        }
        if let Some((a, b)) = self.drag.as_ref().and_then(|d| d.marker) {
            ui.painter()
                .with_clip_rect(content_rect)
                .line_segment([a, b], egui::Stroke::new(2.0, th.text));
        }
        let cols_max_scroll = (content_w - rect.width()).max(0.0);
        self.drag_autoscroll(ui, rect, ScrollAxis::Horizontal, cols_max_scroll);
        let p = ui.painter_at(content_rect);
        for dx in dividers {
            p.line_segment(
                [
                    egui::pos2(dx, content_rect.min.y + 4.0),
                    egui::pos2(dx, content_rect.max.y - 4.0),
                ],
                egui::Stroke::new(1.0, th.border.gamma_multiply(0.6)),
            );
        }
        if let Some(scrollbar) = scrollbar {
            self.paint_scrollbar(ui, scrollbar);
        }
    }

    /// Strip mode: the body is too short for stacked rows, so projects and
    /// their tabs flow as one line of chips with a hairline divider between
    /// projects. Click = surface; no hover min/close here — management means
    /// expanding the panel first.
    fn paint_strip(&mut self, ui: &mut egui::Ui, rect: egui::Rect, base: egui::Id) {
        let th = crate::theme::live(ui.ctx());
        struct Chip {
            id: egui::Id,
            path: TargetPath,
            galley: std::sync::Arc<egui::Galley>,
            kind: Option<RowKind>, // None = project chip
            /// The Remote a terminal chip runs on (globe badge + tooltip).
            remote: Option<String>,
            /// Its connection is down (danger dot on the icon).
            disconnected: bool,
            focused: bool,
            dim: bool,
            bell: bool,
            div_before: bool,
            w: f32,
            /// Some = this chip is a drag-reorder source, exactly as
            /// `RowPaintOwned::drag_ref` in the other two modes.
            drag_ref: Option<PanelRowRef>,
            project_chip: bool,
            /// `Some` on project chips: whether nested session chips are hidden.
            folder_collapsed: Option<bool>,
        }
        let bell_gate = crate::terminal::bell_enabled(ui.ctx());
        let p = ui.painter_at(rect);
        let chip_h = 24.0;
        let pad = 10.0;
        let icon_w = 14.0;
        let text_gap = 6.0;
        let chip_gap = 4.0;

        // Pass 1: measure. Galleys use the placeholder color so hover can
        // recolor them at paint time.
        let layout = |title: &str| {
            let mut job = egui::text::LayoutJob::simple_singleline(
                title.to_string(),
                egui::FontId::proportional(12.0),
                egui::Color32::PLACEHOLDER,
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(CHIP_LABEL_W);
            p.layout_job(job)
        };
        let mut chips: Vec<Chip> = Vec::new();
        for (pi, proj) in self.model.projects.iter().enumerate() {
            let folded = self.collapsed_folders.contains(&proj.uid);
            let galley = layout(&proj.title);
            chips.push(Chip {
                id: base.with(("pchip", pi, proj.path.project)),
                path: proj.path,
                w: pad + icon_w + text_gap + galley.size().x + pad,
                galley,
                kind: None,
                remote: None,
                disconnected: false,
                focused: proj.focused,
                dim: proj.minimized,
                bell: folded && bell_gate && proj.bell,
                div_before: pi > 0,
                drag_ref: Some(PanelRowRef {
                    path: proj.path,
                    uid: proj.uid,
                }),
                project_chip: true,
                folder_collapsed: Some(folded),
            });
            if folded {
                continue;
            }
            for (ti, t) in proj.tabs.iter().enumerate() {
                let galley = layout(&t.title);
                chips.push(Chip {
                    id: base.with(("tchip", pi, ti, t.path.window, t.path.tab)),
                    path: t.path,
                    w: pad + icon_w + text_gap + galley.size().x + pad,
                    galley,
                    kind: Some(t.kind),
                    remote: t.remote.clone(),
                    disconnected: t.disconnected,
                    focused: t.focused,
                    dim: t.minimized || !t.active_tab || t.exited,
                    bell: bell_gate && t.bell,
                    div_before: false,
                    drag_ref: Some(PanelRowRef {
                        path: t.path,
                        uid: t.uid,
                    }),
                    project_chip: false,
                    folder_collapsed: None,
                });
            }
        }
        let content_w: f32 = 16.0
            + chips
                .iter()
                .map(|c| c.w + chip_gap + if c.div_before { 9.0 } else { 0.0 })
                .sum::<f32>();
        let scrollbar = self.prepare_scrollbar(ui, rect, base, ScrollAxis::Horizontal, content_w);
        let mut content_rect = rect;
        if let Some(s) = &scrollbar {
            content_rect.max.y = (s.band.min.y - 2.0).max(content_rect.min.y);
        }
        let p = ui.painter_at(content_rect);

        // Pass 2: place (rects only, dividers paint immediately since they
        // carry no interaction). Buffered into `placed` so the drag-target
        // pass below can resolve insertion against final X positions before
        // any chip is interacted with or painted.
        let cy = content_rect.center().y;
        let mut x = content_rect.min.x + 8.0 - self.scroll;
        let mut placed: Vec<(egui::Rect, Chip)> = Vec::new();
        for chip in chips {
            if chip.div_before {
                x += 4.0;
                p.line_segment(
                    [egui::pos2(x, cy - 8.0), egui::pos2(x, cy + 8.0)],
                    egui::Stroke::new(1.0, th.border.gamma_multiply(0.8)),
                );
                x += 5.0;
            }
            let chip_rect = egui::Rect::from_min_size(
                egui::pos2(x, cy - chip_h / 2.0),
                egui::vec2(chip.w, chip_h),
            );
            x += chip.w + chip_gap;
            if chip_rect.max.x < content_rect.min.x || chip_rect.min.x > content_rect.max.x {
                continue; // scrolled out of view: no paint, no interact, no drag slot
            }
            placed.push((chip_rect, chip));
        }

        // Drag target: chips within the drag's scope (Project-ownership
        // boundary — project chips for a project source, else only chips
        // whose path.project/path.ptab match the source's), resolved by X
        // midpoint. Cleared and recomputed every frame — a drag that started
        // in columns mode and survives a columns→strip flip (same Horizontal
        // axis, so the axis-cancel in `show` doesn't fire) would otherwise
        // commit a target computed against the old layout.
        if let Some(d) = &mut self.drag {
            d.target = None;
            d.marker = None;
            if let Some(ptr) = ui.ctx().pointer_latest_pos() {
                let scope: Vec<(egui::Rect, PanelRowRef)> = placed
                    .iter()
                    .filter_map(|(rect, chip)| {
                        let r = chip.drag_ref.clone()?;
                        let same = if d.source_is_project {
                            chip.project_chip
                        } else {
                            !chip.project_chip
                                && r.path.project == d.source.path.project
                                && r.path.ptab == d.source.path.ptab
                        };
                        same.then_some((*rect, r))
                    })
                    .collect();
                let centers: Vec<f32> = scope.iter().map(|(r, _)| r.center().x).collect();
                if let Some((idx, placement)) = insertion_at(&centers, ptr.x) {
                    let (rect, anchor) = &scope[idx];
                    let x = match placement {
                        Placement::Before => rect.min.x,
                        Placement::After => rect.max.x,
                    };
                    d.target = Some((anchor.clone(), placement));
                    d.marker = Some((
                        egui::pos2(x, content_rect.min.y),
                        egui::pos2(x, content_rect.max.y),
                    ));
                }
            }
        }

        // Pass 3: interact + paint, in final position order.
        for (chip_rect, chip) in placed {
            let sense = if chip.drag_ref.is_some() {
                egui::Sense::click_and_drag()
            } else {
                egui::Sense::click()
            };
            let resp = ui.interact(chip_rect.intersect(content_rect), chip.id, sense);
            let icon_c = egui::pos2(chip_rect.min.x + pad + icon_w / 2.0, cy);
            if let Some(dr) = &chip.drag_ref
                && resp.drag_started()
            {
                let folder_r = egui::Rect::from_center_size(icon_c, egui::vec2(16.0, 16.0));
                let from_folder = chip.folder_collapsed.is_some()
                    && ui
                        .ctx()
                        .pointer_latest_pos()
                        .is_some_and(|p| folder_r.contains(p));
                if !from_folder {
                    self.drag = Some(PanelDrag {
                        source: dr.clone(),
                        source_is_project: chip.project_chip,
                        axis: ScrollAxis::Horizontal,
                        target: None,
                        marker: None,
                    });
                }
            }
            let over = resp.hovered() || resp.contains_pointer();
            if chip.focused || over {
                p.rect_filled(chip_rect, egui::CornerRadius::same(5), th.sel_bg);
            }
            if chip.focused {
                p.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(chip_rect.min.x, chip_rect.min.y + 4.0),
                        egui::vec2(2.0, chip_h - 8.0),
                    ),
                    0.0,
                    th.border_focus,
                );
            }
            let col = if over || chip.focused {
                th.text
            } else if chip.dim {
                th.dim
            } else if chip.kind.is_none() {
                th.text // project chips read brighter, like project rows
            } else {
                th.dim
            };
            let mut folder_hit = false;
            let mut globe_tip = None;
            match chip.kind {
                None => {
                    let tint = if chip.dim {
                        th.dim
                    } else {
                        crate::icons::IconKind::Folder.tint()
                    };
                    paint_icon(ui, &p, icon_c, 12.0, crate::icons::IconKind::Folder, tint);
                    if let Some(folded) = chip.folder_collapsed {
                        paint_folder_disclosure(&p, icon_c, folded, tint);
                        let icon_r = egui::Rect::from_center_size(icon_c, egui::vec2(16.0, 16.0));
                        let folder_resp = ui
                            .interact(
                                icon_r.intersect(content_rect),
                                chip.id.with("folder"),
                                egui::Sense::click(),
                            )
                            .on_hover_text(if folded {
                                "Expand sessions"
                            } else {
                                "Collapse sessions"
                            });
                        if folder_resp.clicked() {
                            if let Some(uid) = chip.drag_ref.as_ref().map(|r| r.uid) {
                                toggle_folder(&mut self.collapsed_folders, uid);
                                self.folder_toggle = Some(uid);
                            }
                            folder_hit = true;
                        }
                    }
                }
                Some(RowKind::Terminal(k)) => {
                    let tint = if chip.dim { th.dim } else { k.tint() };
                    paint_icon(ui, &p, icon_c, 12.0, k, tint);
                    let backing = if chip.focused || over {
                        th.sel_bg
                    } else {
                        th.bg
                    };
                    if let Some(remote) = &chip.remote {
                        let globe = if chip.dim { th.dim } else { th.text };
                        globe_tip = Some((
                            paint_globe(ui, &p, icon_c, 12.0, globe, backing),
                            remote.clone(),
                            chip.disconnected,
                        ));
                    }
                    if chip.disconnected {
                        paint_down(ui, &p, icon_c, 12.0, th.danger, backing);
                    }
                }
                Some(RowKind::Chat) => {
                    p.text(
                        icon_c,
                        egui::Align2::CENTER_CENTER,
                        "§",
                        egui::FontId::proportional(12.0),
                        col,
                    );
                }
                Some(RowKind::Image) => paint_image_glyph(&p, icon_c, col),
            }
            // Full-title tooltip when the chip label was … truncated
            // (suppressed while a reorder drag is live). The layout job keeps
            // the untruncated string, so no extra title field is needed.
            let elided =
                (chip.galley.elided && self.drag.is_none()).then(|| chip.galley.job.text.clone());
            let resp = row_tooltip(resp, globe_tip, elided);
            let tp = egui::pos2(
                chip_rect.min.x + pad + icon_w + text_gap,
                cy - chip.galley.size().y / 2.0,
            );
            p.galley(tp, chip.galley, col);
            // Pulsing bell dot on the ringing terminal's chip corner.
            if chip.bell {
                p.circle_filled(
                    egui::pos2(chip_rect.max.x - 4.0, chip_rect.min.y + 4.0),
                    3.0,
                    bell_pulse(
                        ui.input(|i| i.time),
                        crate::config::live(ui.ctx()).bell_period as f64,
                        th.bell,
                    ),
                );
            }
            if resp.clicked() && !folder_hit {
                self.click = Some(chip.path);
            }
        }
        if let Some((a, b)) = self.drag.as_ref().and_then(|d| d.marker) {
            ui.painter()
                .with_clip_rect(content_rect)
                .line_segment([a, b], egui::Stroke::new(2.0, th.text));
        }
        let strip_max_scroll = (content_w - rect.width()).max(0.0);
        self.drag_autoscroll(ui, content_rect, ScrollAxis::Horizontal, strip_max_scroll);
        if let Some(scrollbar) = scrollbar {
            self.paint_scrollbar(ui, scrollbar);
        }
    }

    /// Collapsed horizontal rail: a 36px-tall strip with project icons flowing
    /// left-to-right and the expand toggle riding the right end *inside* the
    /// strip — the wm suppresses the header band entirely for a collapsed
    /// horizontal panel, so this toggle is the only mouse path back out.
    fn paint_rail_h(&mut self, ui: &mut egui::Ui, rect: egui::Rect, base: egui::Id) {
        let th = crate::theme::live(ui.ctx());
        // The expand glyph points along the grow axis: a bottom-docked panel
        // expands upward (⌃), a top-docked one downward (⌄). Same side test as
        // the expanded header's collapse glyph in wm.rs, mirrored.
        let up = rect.center().y >= ui.max_rect().center().y;
        let p = ui.painter_at(rect);
        // Icons clip against the reserved expand-toggle zone at the right end
        // (widened when the update glyph rides beside it).
        let update_chip = self.model.update.clone();
        let icons_max_x = rect.max.x - 28.0 - if update_chip.is_some() { 26.0 } else { 0.0 };
        let ip = ui.painter_at(egui::Rect::from_min_max(
            rect.min,
            egui::pos2(icons_max_x, rect.max.y),
        ));
        let bell_gate = crate::terminal::bell_enabled(ui.ctx());
        let rails: Vec<_> = self
            .model
            .projects
            .iter()
            .enumerate()
            .map(|(pi, proj)| {
                (
                    pi,
                    proj.path,
                    proj.title.clone(),
                    proj.focused,
                    proj.minimized,
                    proj.bell,
                )
            })
            .collect();
        let content_w = rails.len() as f32 * 32.0 + 12.0;
        let max_scroll = (content_w - (icons_max_x - rect.min.x)).max(0.0);
        self.scroll = self.scroll.clamp(0.0, max_scroll);
        let mut x = rect.min.x + 6.0 - self.scroll;
        for (pi, path, title, focused, minimized, bell) in rails {
            let cell = egui::Rect::from_center_size(
                egui::pos2(x + 14.0, rect.center().y),
                egui::vec2(28.0, 28.0),
            );
            x += 32.0;
            if cell.max.x < rect.min.x || cell.min.x > icons_max_x {
                continue; // out of view / under the expand toggle
            }
            let resp = ui
                .interact(
                    cell,
                    base.with(("rail", pi, path.project)),
                    egui::Sense::click(),
                )
                .on_hover_text(&title);
            if focused || resp.hovered() {
                ip.rect_filled(cell, egui::CornerRadius::same(5), th.sel_bg);
            }
            if focused {
                // Horizontal rail: the focus stripe is an underline.
                ip.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(cell.min.x + 4.0, cell.max.y - 4.0),
                        egui::vec2(cell.width() - 8.0, 2.0),
                    ),
                    0.0,
                    th.border_focus,
                );
            }
            let tint = if minimized {
                th.dim
            } else {
                crate::icons::IconKind::Folder.tint()
            };
            paint_icon(
                ui,
                &ip,
                cell.center(),
                14.0,
                crate::icons::IconKind::Folder,
                tint,
            );
            // Same pulsing-dot rule as the vertical rail.
            if bell_gate && bell {
                ip.circle_filled(
                    egui::pos2(cell.max.x - 3.0, cell.min.y + 3.0),
                    3.0,
                    bell_pulse(
                        ui.input(|i| i.time),
                        crate::config::live(ui.ctx()).bell_period as f64,
                        th.bell,
                    ),
                );
            }
            if resp.clicked() {
                self.click = Some(path);
            }
        }
        let br = egui::Rect::from_center_size(
            egui::pos2(rect.max.x - 14.0, rect.center().y),
            egui::vec2(22.0, 22.0),
        );
        let resp = ui.interact(br, base.with("rail-expand"), egui::Sense::click());
        if resp.hovered() {
            p.rect_filled(br, egui::CornerRadius::same(4), th.sel_bg);
        }
        paint_chevron(
            &p,
            br.center(),
            up,
            if resp.hovered() { th.text } else { th.dim },
        );
        if resp.clicked() {
            self.toggle_collapse = true;
        }
        if let Some(chip) = update_chip {
            let cell = egui::Rect::from_center_size(
                egui::pos2(rect.max.x - 40.0, rect.center().y),
                egui::vec2(22.0, 22.0),
            );
            self.paint_rail_update_glyph(ui, cell, base, &chip);
        }
        self.wheel_scroll(ui, rect, base, ScrollAxis::Horizontal, max_scroll);
    }

    /// Wheel-only scrolling for collapsed rails. Expanded modes use
    /// `prepare_scrollbar`, which handles the same wheel policy plus the thumb.
    fn wheel_scroll(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        base: egui::Id,
        axis: ScrollAxis,
        max_scroll: f32,
    ) {
        let resp = ui.interact(
            rect,
            base.with(("panel-scroll", axis)),
            egui::Sense::hover(),
        );
        let scroll = ui.input(|i| panel_wheel_delta(axis, i.smooth_scroll_delta));
        if (resp.hovered() || resp.contains_pointer()) && scroll != 0.0 {
            self.scroll = (self.scroll - scroll).clamp(0.0, max_scroll);
        }
    }

    /// The Projects / Agents switch across the top of the expanded side-docked
    /// panel. Returns `body` with the switch's band removed. While the Agents
    /// list is hidden, a dot beside its label says an agent needs you.
    fn paint_mode_switch(
        &mut self,
        ui: &mut egui::Ui,
        body: egui::Rect,
        base: egui::Id,
        state_gate: bool,
    ) -> egui::Rect {
        const SWITCH_H: f32 = 22.0;
        let th = crate::theme::live(ui.ctx());
        let band = egui::Rect::from_min_max(
            body.min,
            egui::pos2(body.max.x, (body.min.y + SWITCH_H).min(body.max.y)),
        );
        let p = ui.painter_at(band);
        let font = egui::FontId::proportional(11.0);
        let needs_you = state_gate
            && self.mode != PanelMode::Agents
            && agent_groups(&self.model, true)
                .first()
                .is_some_and(|(group, _)| *group == AgentGroup::NeedsYou);
        let mut x = band.min.x + 8.0;
        for (mode, label) in [
            (PanelMode::Projects, "Projects"),
            (PanelMode::Agents, "Agents"),
        ] {
            let w = p
                .layout_no_wrap(label.to_owned(), font.clone(), th.dim)
                .size()
                .x;
            let hit = egui::Rect::from_min_size(
                egui::pos2(x - 4.0, band.min.y),
                egui::vec2(w + 8.0, band.height()),
            );
            let resp = ui.interact(
                hit.intersect(band),
                base.with(("panel-mode", label)),
                egui::Sense::click(),
            );
            let on = self.mode == mode;
            p.text(
                egui::pos2(x, band.center().y),
                egui::Align2::LEFT_CENTER,
                label,
                font.clone(),
                if on || resp.hovered() {
                    th.text
                } else {
                    th.dim
                },
            );
            if on {
                p.line_segment(
                    [
                        egui::pos2(x, band.max.y - 1.5),
                        egui::pos2(x + w, band.max.y - 1.5),
                    ],
                    egui::Stroke::new(1.5, th.border_focus),
                );
            }
            if resp.clicked() && !on {
                self.mode = mode;
                self.scroll = 0.0;
            }
            x += w + 14.0;
            if mode == PanelMode::Agents && needs_you {
                p.circle_filled(egui::pos2(x - 8.0, band.center().y), 2.5, th.bell);
            }
        }
        p.line_segment(
            [band.left_bottom(), band.right_bottom()],
            egui::Stroke::new(1.0, th.border.gamma_multiply(0.6)),
        );
        let mut rest = body;
        rest.min.y = band.max.y;
        rest
    }

    /// Agents view: every open agent Session across all projects, one section
    /// per state in triage order. Rows are ordinary session rows (click
    /// focuses, hover shows min/close) with the project's name in the
    /// right-edge slot; they are not draggable.
    fn paint_agents(
        &mut self,
        ui: &mut egui::Ui,
        body: egui::Rect,
        base: egui::Id,
        state_gate: bool,
    ) {
        const HEAD_H: f32 = 20.0;
        let th = crate::theme::live(ui.ctx());
        let row_h = 22.0;
        let groups = agent_groups(&self.model, state_gate);
        let hint_h = if state_gate { 0.0 } else { HEAD_H };
        let content_h = 4.0
            + hint_h
            + groups
                .iter()
                .map(|(_, rows)| HEAD_H + rows.len() as f32 * row_h + 4.0)
                .sum::<f32>();
        let scrollbar = self.prepare_scrollbar(ui, body, base, ScrollAxis::Vertical, content_h);
        let mut rows_rect = body;
        if let Some(s) = &scrollbar {
            rows_rect.max.x = (s.band.min.x - 2.0).max(rows_rect.min.x);
        }
        let p = ui.painter().with_clip_rect(rows_rect);
        let small = egui::FontId::proportional(10.0);
        let mut y = body.min.y + 4.0 - self.scroll;
        if !state_gate {
            p.text(
                egui::pos2(rows_rect.min.x + 8.0, y + HEAD_H / 2.0),
                egui::Align2::LEFT_CENTER,
                "Agent state is off (Settings → Agents)",
                small.clone(),
                th.dim,
            );
            y += hint_h;
        }
        if groups.is_empty() {
            p.text(
                egui::pos2(rows_rect.min.x + 8.0, y + HEAD_H / 2.0),
                egui::Align2::LEFT_CENTER,
                "No agents open",
                small.clone(),
                th.dim,
            );
        }

        let mut specs: Vec<(egui::Rect, egui::Id, RowPaintOwned)> = Vec::new();
        for (group, rows) in &groups {
            let color = if *group == AgentGroup::NeedsYou {
                th.bell
            } else {
                th.dim
            };
            p.text(
                egui::pos2(rows_rect.min.x + 8.0, y + HEAD_H / 2.0),
                egui::Align2::LEFT_CENTER,
                format!("{}  {}", group.label(), rows.len()),
                small.clone(),
                color,
            );
            y += HEAD_H;
            for &(pi, ti) in rows {
                let proj = &self.model.projects[pi];
                let t = &proj.tabs[ti];
                let row = egui::Rect::from_min_size(
                    egui::pos2(rows_rect.min.x + 4.0, y),
                    egui::vec2((rows_rect.width() - 8.0).max(0.0), row_h),
                );
                if row_visible(row, rows_rect) {
                    specs.push((
                        row,
                        // The uid, not the position: a row keeps its identity
                        // when a state change moves it to another section.
                        base.with(("arow", t.uid)),
                        RowPaintOwned {
                            path: t.path,
                            title: t.title.clone(),
                            kind: Some(t.kind),
                            focused: t.focused,
                            minimized: t.minimized,
                            background_tab: false,
                            exited: false,
                            bell: false,
                            agent: None,
                            remote: t.remote.clone(),
                            disconnected: t.disconnected,
                            project_row: false,
                            folder_collapsed: None,
                            drag_ref: None,
                            suffix: Some(proj.title.clone()),
                        },
                    ));
                }
                y += row_h;
            }
            y += 4.0;
        }
        for (row, id, rp) in specs {
            self.paint_row(ui, row, id, rows_rect, rp, ScrollAxis::Vertical);
        }
        if let Some(scrollbar) = scrollbar {
            self.paint_scrollbar(ui, scrollbar);
        }
    }

    /// While dragging near a clip edge, advance the existing scroll offset on
    /// the current axis and request a repaint (egui only repaints on input
    /// otherwise, and a held-still pointer generates none).
    fn drag_autoscroll(
        &mut self,
        ui: &egui::Ui,
        clip: egui::Rect,
        axis: ScrollAxis,
        max_scroll: f32,
    ) {
        const ZONE: f32 = 24.0;
        const SPEED: f32 = 420.0; // px/s
        if self.drag.is_none() {
            return;
        }
        let Some(p) = ui.ctx().pointer_latest_pos() else {
            return;
        };
        let dt = ui.input(|i| i.stable_dt).min(0.05);
        let (pos, lo, hi) = match axis {
            ScrollAxis::Vertical => (p.y, clip.min.y, clip.max.y),
            ScrollAxis::Horizontal => (p.x, clip.min.x, clip.max.x),
        };
        let delta = if pos < lo + ZONE {
            -SPEED * dt
        } else if pos > hi - ZONE {
            SPEED * dt
        } else {
            0.0
        };
        if delta != 0.0 {
            self.scroll = (self.scroll + delta).clamp(0.0, max_scroll);
            ui.ctx().request_repaint();
        }
    }

    fn paint_row(
        &mut self,
        ui: &mut egui::Ui,
        row: egui::Rect,
        id: egui::Id,
        clip: egui::Rect,
        rp: RowPaintOwned,
        axis: ScrollAxis,
    ) {
        let th = crate::theme::live(ui.ctx());
        let p = ui.painter().with_clip_rect(clip);
        // Paint may use the full row and rely on the painter clip, but input
        // must use the clipped rect too. Horizontal columns can end on a
        // partial row immediately above the scrollbar band.
        let sense = if rp.drag_ref.is_some() {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::click()
        };
        let resp = ui.interact(row.intersect(clip), id, sense);
        let icon_c = egui::pos2(row.min.x + 9.0, row.center().y);
        let folder_hit_rect = egui::Rect::from_center_size(icon_c, egui::vec2(16.0, 16.0));
        if let Some(dr) = &rp.drag_ref
            && resp.drag_started()
        {
            // Folder icon is the fold toggle; a drag starting there is a
            // click that overshot, not a reorder.
            let from_folder = rp.folder_collapsed.is_some()
                && ui
                    .ctx()
                    .pointer_latest_pos()
                    .is_some_and(|p| folder_hit_rect.contains(p));
            if !from_folder {
                self.drag = Some(PanelDrag {
                    source: dr.clone(),
                    source_is_project: rp.project_row,
                    axis,
                    target: None,
                    marker: None,
                });
            }
        }
        // Geometric containment, not `hovered()`: the min/close buttons below
        // are registered on top of this row, so hovering them un-hovers the
        // row — gating on `hovered()` made the buttons flicker in and out of
        // existence and drop their clicks (they only existed on frames the
        // row itself was topmost).
        let over = resp.hovered() || resp.contains_pointer();
        if rp.focused || over {
            p.rect_filled(row, egui::CornerRadius::same(4), th.sel_bg);
        }
        if rp.focused {
            p.rect_filled(
                egui::Rect::from_min_size(
                    egui::pos2(row.min.x, row.min.y + 4.0),
                    egui::vec2(2.0, row.height() - 8.0),
                ),
                0.0,
                th.border_focus,
            );
        }

        let col = if rp.exited {
            th.dim
        } else if rp.focused {
            th.text
        } else if rp.minimized || rp.background_tab {
            th.dim
        } else {
            th.text
        };

        // Icon
        let mut folder_hit = false;
        let mut globe_tip = None;
        match rp.kind {
            None => {
                let tint = if rp.minimized {
                    th.dim
                } else {
                    crate::icons::IconKind::Folder.tint()
                };
                paint_icon(ui, &p, icon_c, 12.0, crate::icons::IconKind::Folder, tint);
                if let Some(folded) = rp.folder_collapsed {
                    paint_folder_disclosure(&p, icon_c, folded, tint);
                    let folder_resp = ui
                        .interact(
                            folder_hit_rect.intersect(clip),
                            id.with("folder"),
                            egui::Sense::click(),
                        )
                        .on_hover_text(if folded {
                            "Expand sessions"
                        } else {
                            "Collapse sessions"
                        });
                    if folder_resp.clicked() {
                        if let Some(uid) = rp.drag_ref.as_ref().map(|r| r.uid) {
                            toggle_folder(&mut self.collapsed_folders, uid);
                            self.folder_toggle = Some(uid);
                        }
                        folder_hit = true;
                    }
                }
            }
            Some(RowKind::Terminal(k)) => {
                let dim = rp.minimized || rp.background_tab || rp.exited;
                let tint = if dim { th.dim } else { k.tint() };
                paint_icon(ui, &p, icon_c, 12.0, k, tint);
                let backing = if rp.focused || over { th.sel_bg } else { th.bg };
                if let Some(remote) = &rp.remote {
                    let globe = if dim { th.dim } else { th.text };
                    globe_tip = Some((
                        paint_globe(ui, &p, icon_c, 12.0, globe, backing),
                        remote.clone(),
                        rp.disconnected,
                    ));
                }
                if rp.disconnected {
                    paint_down(ui, &p, icon_c, 12.0, th.danger, backing);
                }
            }
            Some(RowKind::Chat) => {
                p.text(
                    icon_c,
                    egui::Align2::CENTER_CENTER,
                    "§",
                    egui::FontId::proportional(12.0),
                    col,
                );
            }
            Some(RowKind::Image) => paint_image_glyph(&p, icon_c, col),
        }

        // Title, truncated with … to the space left of the buttons/labels.
        let font = egui::FontId::proportional(if rp.project_row { 12.5 } else { 12.0 });
        let text_x = row.min.x + 20.0;
        let badge_w = attention_badge_w(rp.agent, rp.bell);
        let suffix = rp.suffix.as_ref().filter(|_| !over).map(|s| {
            let mut job = egui::text::LayoutJob::simple_singleline(
                s.clone(),
                egui::FontId::proportional(10.0),
                th.dim,
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(row.width() * 0.4);
            p.layout_job(job)
        });
        let reserve = if over && rp.project_row {
            54.0 // add + min + close buttons
        } else if over {
            38.0 // min + close buttons
        } else if let Some(g) = &suffix {
            g.size().x + 14.0
        } else if badge_w > 0.0 {
            badge_w
        } else if rp.minimized || rp.background_tab {
            26.0 // "min"/"tab" label
        } else {
            6.0
        };
        let avail = (row.max.x - reserve - text_x).max(0.0);
        let mut job = egui::text::LayoutJob::simple_singleline(rp.title.clone(), font, col);
        job.wrap = egui::text::TextWrapping::truncate_at_width(avail);
        let galley = p.layout_job(job);
        let text_size = galley.size();
        // Full-title tooltip when the … truncation kicked in (suppressed
        // while a reorder drag is live — a popup mid-drag is noise).
        let elided = (galley.elided && self.drag.is_none()).then(|| rp.title.clone());
        let resp = row_tooltip(resp, globe_tip, elided);
        p.galley(
            egui::pos2(text_x, row.center().y - text_size.y / 2.0),
            galley,
            col,
        );
        if rp.exited {
            let y = row.center().y;
            p.line_segment(
                [egui::pos2(text_x, y), egui::pos2(text_x + text_size.x, y)],
                egui::Stroke::new(1.0, th.dim),
            );
        }

        let mut btn_hit = false;
        let mut plus_clicked = false;
        if over {
            let btn_y = row.center().y;
            let min_c = egui::pos2(row.max.x - 26.0, btn_y);
            let close_c = egui::pos2(row.max.x - 10.0, btn_y);
            let min_r = egui::Rect::from_center_size(min_c, egui::vec2(16.0, 16.0));
            let close_r = egui::Rect::from_center_size(close_c, egui::vec2(16.0, 16.0));
            let min_resp = ui.interact(min_r.intersect(clip), id.with("min"), egui::Sense::click());
            let close_resp = ui.interact(
                close_r.intersect(clip),
                id.with("close"),
                egui::Sense::click(),
            );
            p.text(
                min_c,
                egui::Align2::CENTER_CENTER,
                if rp.minimized { "□" } else { "–" },
                egui::FontId::proportional(11.0),
                if min_resp.hovered() { th.text } else { th.dim },
            );
            if close_resp.hovered() {
                p.rect_filled(close_r, egui::CornerRadius::same(3), th.danger);
            }
            p.text(
                close_c,
                egui::Align2::CENTER_CENTER,
                "×",
                egui::FontId::proportional(12.0),
                if close_resp.hovered() {
                    th.text
                } else {
                    th.dim
                },
            );
            if min_resp.clicked() {
                if rp.minimized {
                    // □ on a minimized row restores; MinPath would re-minimize.
                    self.click = Some(rp.path);
                } else {
                    self.hover_act = Some((rp.path, PanelBtn::Min));
                }
                btn_hit = true;
            }
            if close_resp.clicked() {
                self.hover_act = Some((rp.path, PanelBtn::Close));
                btn_hit = true;
            }
            // Project rows get a `+` left of min/close: spawn a terminal into
            // this project without going through its titlebar. Drawn as
            // strokes like the wm header `+` (same glyph, smaller).
            if rp.project_row {
                let add_c = egui::pos2(row.max.x - 42.0, btn_y);
                let add_r = egui::Rect::from_center_size(add_c, egui::vec2(16.0, 16.0));
                let add_resp =
                    ui.interact(add_r.intersect(clip), id.with("add"), egui::Sense::click());
                let s = 3.5;
                let stroke =
                    egui::Stroke::new(1.3, if add_resp.hovered() { th.text } else { th.dim });
                p.line_segment(
                    [
                        egui::pos2(add_c.x - s, add_c.y),
                        egui::pos2(add_c.x + s, add_c.y),
                    ],
                    stroke,
                );
                p.line_segment(
                    [
                        egui::pos2(add_c.x, add_c.y - s),
                        egui::pos2(add_c.x, add_c.y + s),
                    ],
                    stroke,
                );
                if add_resp.clicked() {
                    self.hover_act = Some((rp.path, PanelBtn::AddTerm));
                    btn_hit = true;
                    plus_clicked = true;
                }
            }
        } else if let Some(g) = suffix {
            let at = egui::pos2(
                row.max.x - 8.0 - g.size().x,
                row.center().y - g.size().y / 2.0,
            );
            p.galley(at, g, th.dim);
        } else if paint_attention_badge(ui, &p, row, rp.agent, rp.bell) {
            // The attention cue outranks the "min"/"tab" state labels.
        } else if rp.minimized {
            p.text(
                egui::pos2(row.max.x - 8.0, row.center().y),
                egui::Align2::RIGHT_CENTER,
                "min",
                egui::FontId::proportional(10.0),
                th.dim,
            );
        } else if rp.background_tab {
            p.text(
                egui::pos2(row.max.x - 8.0, row.center().y),
                egui::Align2::RIGHT_CENTER,
                "tab",
                egui::FontId::proportional(10.0),
                th.dim,
            );
        }

        // Keep describing the popup while the pointer is on the popup itself:
        // the row is no longer hovered in that frame.
        if rp.project_row {
            let anchor = egui::Rect::from_center_size(
                egui::pos2(row.max.x - 42.0, row.center().y),
                egui::vec2(16.0, 16.0),
            )
            .intersect(clip);
            let ctx = ui.ctx().clone();
            if let Some(launch) = crate::hover_menu::show(
                ui,
                id.with("add-menu"),
                anchor,
                ctx.content_rect(),
                || {
                    let project = self
                        .model
                        .projects
                        .iter()
                        .find(|project| project.path == rp.path);
                    crate::launcher::menu(
                        &ctx,
                        project.map_or(&HashSet::new(), |p| &p.open_tools),
                        project.and_then(|p| p.launch_on.as_deref()),
                    )
                },
                false,
                plus_clicked,
            ) {
                self.launch = Some((rp.path, launch));
                btn_hit = true;
            }
        }

        if resp.clicked() && !btn_hit && !folder_hit {
            self.click = Some(rp.path);
        }
    }
}

struct RowPaintOwned {
    path: TargetPath,
    title: String,
    kind: Option<RowKind>,
    focused: bool,
    minimized: bool,
    background_tab: bool,
    exited: bool,
    /// Latched Bell on this terminal row (already gated by the master switch).
    bell: bool,
    /// Agent state label for this terminal row (already gated by the setting).
    agent: Option<crate::agent_state::AgentBadge>,
    /// The Remote this terminal row runs on (globe badge + tooltip).
    remote: Option<String>,
    /// Its connection is down (danger dot on the icon).
    disconnected: bool,
    project_row: bool,
    /// `Some` on project rows: whether nested session rows are hidden.
    folder_collapsed: Option<bool>,
    /// Some = this row is a drag-reorder source (expanded modes). Rail rows
    /// stay None/non-draggable.
    drag_ref: Option<PanelRowRef>,
    /// Agents view: the owning project's title, painted dim in the right-edge
    /// slot in place of the attention badge (the section says the state).
    suffix: Option<String>,
}

/// Width [`paint_attention_badge`] needs at a row's right edge; 0 when it
/// paints nothing.
pub(crate) fn attention_badge_w(agent: Option<crate::agent_state::AgentBadge>, bell: bool) -> f32 {
    if agent.is_some_and(|b| b.state == crate::agent_state::AgentState::NeedsYou) {
        58.0 // "needs you" label outranks the bell dot
    } else if bell {
        20.0 // pulsing bell dot
    } else if agent.is_some() {
        50.0 // "working" / "idle" / "done" label
    } else {
        0.0
    }
}

/// A Session's attention cue in a row's right-edge slot, shared by the
/// Sessions panel and the tab-overflow list (`src/wm.rs`) so both read the
/// same: Needs you blocks work, so it outranks the latched Bell (a pulsing
/// dot), which outranks the other agent states. `agent` and `bell` arrive
/// already gated by their settings. False when there is nothing to paint.
pub(crate) fn paint_attention_badge(
    ui: &egui::Ui,
    p: &egui::Painter,
    row: egui::Rect,
    agent: Option<crate::agent_state::AgentBadge>,
    bell: bool,
) -> bool {
    let th = crate::theme::live(ui.ctx());
    if let Some(badge) = agent.filter(|b| b.state == crate::agent_state::AgentState::NeedsYou) {
        paint_state_label(p, row, badge, th.bell);
    } else if bell {
        p.circle_filled(
            egui::pos2(row.max.x - 12.0, row.center().y),
            3.5,
            bell_pulse(
                ui.input(|i| i.time),
                crate::config::live(ui.ctx()).bell_period as f64,
                th.bell,
            ),
        );
    } else if let Some(badge) = agent {
        let color = if badge.finished { th.text } else { th.dim };
        paint_state_label(p, row, badge, color);
    } else {
        return false;
    }
    true
}

/// Agent state in the right-edge slot. Read-only: the draw pass never
/// mutates state (focus clears the done marker in `Session::show`).
fn paint_state_label(
    p: &egui::Painter,
    row: egui::Rect,
    badge: crate::agent_state::AgentBadge,
    color: egui::Color32,
) {
    p.text(
        egui::pos2(row.max.x - 8.0, row.center().y),
        egui::Align2::RIGHT_CENTER,
        crate::agent_state::badge_label(badge),
        egui::FontId::proportional(10.0),
        color,
    );
}

/// An up/down chevron as two line segments. The default egui fonts have no
/// glyph for U+2303/U+2304 (they render as tofu), so the expand/collapse
/// arrows are drawn as vector strokes — same policy as the wm control icons.
/// Tiny filled disclosure triangle overlaid on a project folder icon.
/// Points right when collapsed (children hidden), down when expanded.
fn paint_folder_disclosure(
    p: &egui::Painter,
    icon_c: egui::Pos2,
    collapsed: bool,
    color: egui::Color32,
) {
    let c = egui::pos2(icon_c.x + 5.4, icon_c.y + 5.0);
    let s = 2.5;
    let pts = if collapsed {
        [
            egui::pos2(c.x - s * 0.55, c.y - s),
            egui::pos2(c.x + s * 0.85, c.y),
            egui::pos2(c.x - s * 0.55, c.y + s),
        ]
    } else {
        [
            egui::pos2(c.x - s, c.y - s * 0.55),
            egui::pos2(c.x + s, c.y - s * 0.55),
            egui::pos2(c.x, c.y + s * 0.85),
        ]
    };
    p.add(egui::Shape::convex_polygon(
        pts.to_vec(),
        color,
        egui::Stroke::NONE,
    ));
}

pub(crate) fn paint_chevron(p: &egui::Painter, c: egui::Pos2, up: bool, color: egui::Color32) {
    let (hw, hh) = (4.0, 2.2);
    let dy = if up { hh } else { -hh };
    let stroke = egui::Stroke::new(1.4, color);
    p.line_segment(
        [egui::pos2(c.x - hw, c.y + dy), egui::pos2(c.x, c.y - dy)],
        stroke,
    );
    p.line_segment(
        [egui::pos2(c.x, c.y - dy), egui::pos2(c.x + hw, c.y + dy)],
        stroke,
    );
}

/// A tiny framed-mountain glyph for `RowKind::Image` rows. Same tofu-avoidance
/// policy as `paint_chevron`: no confidence a picture-ish symbol codepoint is
/// covered by every fallback font, so it's drawn as vector strokes instead of
/// a text glyph (Chat's `§` is Latin-1 and known-safe; this isn't).
pub(crate) fn paint_image_glyph(p: &egui::Painter, c: egui::Pos2, color: egui::Color32) {
    let half = 4.4;
    let frame = egui::Rect::from_center_size(c, egui::vec2(half * 2.0, half * 2.0));
    let stroke = egui::Stroke::new(1.1, color);
    p.rect_stroke(
        frame,
        egui::CornerRadius::same(1),
        stroke,
        egui::StrokeKind::Inside,
    );
    p.circle_filled(egui::pos2(frame.min.x + 2.2, frame.min.y + 2.2), 1.0, color);
    let ridge = [
        egui::pos2(frame.min.x + 1.0, frame.max.y - 1.2),
        egui::pos2(c.x - 0.6, c.y + 0.6),
        egui::pos2(c.x + 1.4, c.y - 1.2),
        egui::pos2(frame.max.x - 1.0, frame.max.y - 1.2),
    ];
    p.line_segment([ridge[0], ridge[1]], stroke);
    p.line_segment([ridge[1], ridge[2]], stroke);
    p.line_segment([ridge[2], ridge[3]], stroke);
}

fn row_visible(row: egui::Rect, clip: egui::Rect) -> bool {
    row.max.y >= clip.min.y && row.min.y <= clip.max.y
}

fn panel_wheel_delta(axis: ScrollAxis, delta: egui::Vec2) -> f32 {
    match axis {
        ScrollAxis::Vertical => delta.y,
        // Mouse wheels commonly have no x axis, so vertical motion drives a
        // horizontal panel too; real trackpad x motion adds naturally.
        ScrollAxis::Horizontal => delta.x + delta.y,
    }
}

fn paint_icon(
    ui: &mut egui::Ui,
    p: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    kind: crate::icons::IconKind,
    tint: egui::Color32,
) {
    let rect = egui::Rect::from_center_size(center, egui::vec2(size, size));
    let px = (size * ui.ctx().pixels_per_point()).round().max(1.0) as u32;
    let tex = crate::icons::texture(ui.ctx(), kind, px);
    p.image(
        tex.id(),
        rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        tint,
    );
}

/// [`crate::icons::paint_globe_badge`] over a [`paint_icon`] of the same
/// `center`/`size`. Returns the icon and badge together, the tooltip's
/// hover area.
fn paint_globe(
    ui: &egui::Ui,
    p: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    tint: egui::Color32,
    backing: egui::Color32,
) -> egui::Rect {
    let icon = egui::Rect::from_center_size(center, egui::vec2(size, size));
    icon.union(crate::icons::paint_globe_badge(
        p,
        ui.ctx(),
        icon,
        tint,
        backing,
    ))
}

/// [`crate::icons::paint_down_dot`] over a [`paint_icon`] of the same
/// `center`/`size`.
fn paint_down(
    ui: &egui::Ui,
    p: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
    backing: egui::Color32,
) {
    let icon = egui::Rect::from_center_size(center, egui::vec2(size, size));
    crate::icons::paint_down_dot(p, ui.ctx(), icon, color, backing);
}

/// A row/chip's one tooltip: the globe's (the Remote, its target, and
/// whether it is disconnected) while the pointer is on the icon, else the
/// full title of an elided label.
fn row_tooltip(
    resp: egui::Response,
    globe: Option<(egui::Rect, String, bool)>,
    elided: Option<String>,
) -> egui::Response {
    match (globe, elided) {
        (Some((hit, remote, down)), _)
            if resp
                .ctx
                .pointer_hover_pos()
                .is_some_and(|p| hit.contains(p)) =>
        {
            let text = {
                let live = crate::config::live(&resp.ctx);
                crate::remote::badge_tooltip(&live.remotes, &remote, down)
            };
            resp.on_hover_text(text)
        }
        (_, Some(title)) => resp.on_hover_text(title),
        _ => resp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_order_moves_before_and_after() {
        let items = [("a", Some(0)), ("b", Some(1)), ("c", Some(2))];
        assert_eq!(
            splice_order(&items, "c", "a", Placement::Before).unwrap(),
            vec!["c", "a", "b"]
        );
        assert_eq!(
            splice_order(&items, "a", "c", Placement::After).unwrap(),
            vec!["b", "c", "a"]
        );
    }

    #[test]
    fn splice_order_rejects_noops_and_missing_keys() {
        let items = [("a", Some(0)), ("b", Some(1))];
        assert!(splice_order(&items, "a", "a", Placement::Before).is_none()); // self-drop
        assert!(splice_order(&items, "a", "b", Placement::Before).is_none()); // adjacent no-op
        assert!(splice_order(&items, "b", "a", Placement::After).is_none()); // adjacent no-op
        assert!(splice_order(&items, "x", "a", Placement::Before).is_none()); // stale source
        assert!(splice_order(&items, "a", "x", Placement::After).is_none()); // stale anchor
    }

    #[test]
    fn splice_order_folds_unranked_after_ranked() {
        // Display order is b (ranked) then a (unranked); moving a before b is real.
        let items = [("a", None), ("b", Some(5))];
        assert_eq!(
            splice_order(&items, "a", "b", Placement::Before).unwrap(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn insertion_at_resolves_slots_by_midpoint() {
        let centers = [10.0, 30.0, 50.0];
        assert_eq!(insertion_at(&centers, 5.0), Some((0, Placement::Before)));
        assert_eq!(insertion_at(&centers, 25.0), Some((1, Placement::Before)));
        assert_eq!(insertion_at(&centers, 40.0), Some((2, Placement::Before)));
        assert_eq!(insertion_at(&centers, 60.0), Some((2, Placement::After)));
        assert_eq!(insertion_at(&[], 10.0), None);
    }

    #[test]
    fn chip_text_names_the_staged_version_and_flags_danger_right() {
        let (t, danger) = chip_text(
            &UpdateChip::Restart {
                armed: false,
                version: "v0.3.1".into(),
            },
            4,
        );
        assert_eq!(t, "↻ Restart to update → v0.3.1");
        assert!(!danger);
        let (t, danger) = chip_text(
            &UpdateChip::Restart {
                armed: true,
                version: "v0.3.1".into(),
            },
            4,
        );
        assert_eq!(t, "Restart? 4 sessions close");
        assert!(danger);
        let (t, _) = chip_text(
            &UpdateChip::Restart {
                armed: true,
                version: "v0.3.1".into(),
            },
            1,
        );
        assert_eq!(t, "Restart? 1 session closes");
    }

    #[test]
    fn panel_wheel_follows_the_visible_scroll_axis() {
        let delta = egui::vec2(3.0, 7.0);
        assert_eq!(panel_wheel_delta(ScrollAxis::Vertical, delta), 7.0);
        assert_eq!(panel_wheel_delta(ScrollAxis::Horizontal, delta), 10.0);
    }

    #[test]
    fn toggle_folder_collapses_then_expands() {
        let mut folded = HashSet::new();
        assert!(toggle_folder(&mut folded, 7));
        assert!(folded.contains(&7));
        assert!(!toggle_folder(&mut folded, 7));
        assert!(folded.is_empty());
    }

    #[test]
    fn toggle_folder_does_not_affect_other_projects() {
        let mut folded = HashSet::new();
        toggle_folder(&mut folded, 1);
        toggle_folder(&mut folded, 2);
        assert!(folded.contains(&1));
        assert!(folded.contains(&2));
        toggle_folder(&mut folded, 1);
        assert!(!folded.contains(&1));
        assert!(folded.contains(&2));
    }

    #[test]
    fn vertical_content_height_shrinks_only_the_folded_project() {
        let projects = [(1, 3usize), (2, 2usize)];
        let row_h = 22.0;
        let open = vertical_content_height(&projects, &HashSet::new(), row_h);
        let mut folded = HashSet::new();
        folded.insert(1);
        let shut = vertical_content_height(&projects, &folded, row_h);
        // Project 1 drops 3 tab rows; project 2 is unchanged.
        assert_eq!(open - shut, row_h * 3.0);
        folded.insert(2);
        let both = vertical_content_height(&projects, &folded, row_h);
        assert_eq!(open - both, row_h * 5.0);
    }

    fn path() -> TargetPath {
        TargetPath {
            project: 1,
            ptab: None,
            window: None,
            tab: None,
        }
    }

    fn tab(kind: RowKind, agent: Option<(AgentState, bool)>) -> TabEntry {
        TabEntry {
            path: path(),
            title: String::new(),
            kind,
            minimized: false,
            active_tab: true,
            focused: false,
            exited: false,
            bell: false,
            agent: agent.map(|(state, finished)| AgentBadge { state, finished }),
            remote: None,
            disconnected: false,
            rank: None,
            uid: 0,
        }
    }

    fn project(tabs: Vec<TabEntry>) -> ProjectEntry {
        ProjectEntry {
            collapsed: false,
            path: path(),
            title: String::new(),
            minimized: false,
            focused: false,
            bell: false,
            tabs,
            rank: None,
            uid: 0,
            open_tools: HashSet::new(),
            launch_on: None,
        }
    }

    use crate::agent_state::{AgentBadge, AgentState};
    use crate::icons::IconKind;

    #[test]
    fn agent_groups_bucket_agents_across_projects_in_triage_order() {
        let claude = RowKind::Terminal(IconKind::Claude);
        let codex = RowKind::Terminal(IconKind::Codex);
        let model = PanelModel {
            projects: vec![
                project(vec![
                    tab(claude, Some((AgentState::Idle, false))),
                    tab(claude, Some((AgentState::Working, false))),
                    tab(RowKind::Terminal(IconKind::PowerShell), None),
                    tab(RowKind::Chat, None),
                    tab(codex, None),
                ]),
                project(vec![
                    tab(codex, Some((AgentState::Working, false))),
                    tab(claude, Some((AgentState::Idle, true))),
                    tab(claude, Some((AgentState::NeedsYou, true))),
                ]),
            ],
            update: None,
        };
        assert_eq!(
            agent_groups(&model, true),
            vec![
                (AgentGroup::NeedsYou, vec![(1, 2)]),
                (AgentGroup::Done, vec![(1, 1)]),
                (AgentGroup::Working, vec![(0, 1), (1, 0)]),
                (AgentGroup::Idle, vec![(0, 0)]),
                (AgentGroup::NoState, vec![(0, 4)]),
            ]
        );
    }

    #[test]
    fn agent_groups_hide_state_when_the_setting_is_off_and_skip_exited_agents() {
        let claude = RowKind::Terminal(IconKind::Claude);
        let mut gone = tab(claude, None);
        gone.exited = true;
        let model = PanelModel {
            projects: vec![project(vec![
                tab(claude, Some((AgentState::NeedsYou, false))),
                gone,
                tab(claude, Some((AgentState::Working, false))),
            ])],
            update: None,
        };
        assert_eq!(
            agent_groups(&model, false),
            vec![(AgentGroup::NoState, vec![(0, 0), (0, 2)])]
        );
    }
}
