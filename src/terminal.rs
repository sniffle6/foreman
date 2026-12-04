use eframe::egui;
use eframe::egui::text::LayoutJob;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionRange, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode, viewport_to_point};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Processor};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

/// Coarse "some terminal produced output recently" signal for the render loop's
/// adaptive cadence. Private — poke it only through [`note_pty_output`] /
/// [`take_pty_output`]. Drives frame scheduling, never correctness.
static PTY_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reader threads call this after delivering a PTY chunk.
pub fn note_pty_output() {
    PTY_OUTPUT.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Render loop: whether any terminal produced output since the last call, clearing
/// the flag so the next idle stretch can fall back to the slow tick.
pub fn take_pty_output() -> bool {
    PTY_OUTPUT.swap(false, std::sync::atomic::Ordering::Relaxed)
}

// Per-thread count of text layout calls during terminal paint. Thread-local so
// parallel `cargo test` workers cannot clobber each other (unlike a process-wide
// atomic). Cheap enough to leave on in normal builds so Session paint can call
// `note_layout_call` without cfg gymnastics.
thread_local! {
    static LAYOUT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times this thread has noted a layout call since the last reset.
pub(crate) fn layout_call_count() -> u64 {
    LAYOUT_CALLS.with(|c| c.get())
}

/// Zero the per-thread layout-call counter (test seam / frame gate).
pub(crate) fn reset_layout_call_count() {
    LAYOUT_CALLS.with(|c| c.set(0));
}

/// Record one Galley/layout creation on the Session paint path.
pub(crate) fn note_layout_call() {
    LAYOUT_CALLS.with(|c| c.set(c.get().saturating_add(1)));
}

/// The theme colors the grid resolver needs, as a plain value so the pure
/// resolvers work off the egui thread (OSC answers) and headless (`--attrs`).
/// Render paths build it from the live theme; ctx-less paths use the default.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct GridColors {
    pub(crate) fg: egui::Color32,
    pub(crate) bg: egui::Color32,
    pub(crate) palette: [egui::Color32; 16],
}
impl GridColors {
    pub(crate) fn from_theme(t: &crate::theme::Theme) -> Self {
        Self {
            fg: t.fg,
            bg: t.bg,
            palette: t.palette,
        }
    }
    pub(crate) fn default_warm() -> Self {
        Self::from_theme(&crate::theme::Theme::foreman_warm())
    }
}

fn indexed_rgb(i: u8, gc: &GridColors) -> egui::Color32 {
    if (i as usize) < 16 {
        return gc.palette[i as usize];
    }
    if i >= 232 {
        let v = 8 + 10 * (i as u16 - 232);
        return egui::Color32::from_gray(v as u8);
    }
    let i = i - 16;
    let comp = |v: u8| -> u8 {
        if v == 0 {
            0
        } else {
            (55 + 40 * v as u16) as u8
        }
    };
    egui::Color32::from_rgb(comp(i / 36), comp((i / 6) % 6), comp(i % 6))
}

pub(crate) fn resolve(c: AnsiColor, gc: &GridColors) -> Option<egui::Color32> {
    match c {
        AnsiColor::Spec(rgb) => Some(egui::Color32::from_rgb(rgb.r, rgb.g, rgb.b)),
        AnsiColor::Indexed(i) => Some(indexed_rgb(i, gc)),
        AnsiColor::Named(n) => match n {
            NamedColor::Foreground | NamedColor::BrightForeground => Some(gc.fg),
            NamedColor::Background => None,
            NamedColor::Cursor => Some(gc.fg),
            NamedColor::Black => Some(gc.palette[0]),
            NamedColor::Red => Some(gc.palette[1]),
            NamedColor::Green => Some(gc.palette[2]),
            NamedColor::Yellow => Some(gc.palette[3]),
            NamedColor::Blue => Some(gc.palette[4]),
            NamedColor::Magenta => Some(gc.palette[5]),
            NamedColor::Cyan => Some(gc.palette[6]),
            NamedColor::White => Some(gc.palette[7]),
            NamedColor::BrightBlack => Some(gc.palette[8]),
            NamedColor::BrightRed => Some(gc.palette[9]),
            NamedColor::BrightGreen => Some(gc.palette[10]),
            NamedColor::BrightYellow => Some(gc.palette[11]),
            NamedColor::BrightBlue => Some(gc.palette[12]),
            NamedColor::BrightMagenta => Some(gc.palette[13]),
            NamedColor::BrightCyan => Some(gc.palette[14]),
            NamedColor::BrightWhite => Some(gc.palette[15]),
            _ => Some(gc.fg),
        },
    }
}

/// Answer an OSC color query (`ColorRequest`): map alacritty's color-table index
/// to the RGB foreman actually paints. `index < 256` is a palette entry; the
/// named slots `Foreground`/`Background`/`Cursor` sit at 256/257/258. Apps query
/// these (OSC 10/11/12, OSC 4;N) to detect a light/dark background and theme
/// themselves — without an answer they fall back to a guess.
fn query_color(index: usize) -> alacritty_terminal::vte::ansi::Rgb {
    // Off the egui thread (the Listener answers OSC queries from the reader),
    // so there is no ctx to read the live theme — report the built-in default
    // palette. (Documented phase-3b gap: OSC 10/11/12 & OSC 4;N answers do not
    // follow a live theme edit.)
    let gc = GridColors::default_warm();
    let c = if index < 256 {
        indexed_rgb(index as u8, &gc)
    } else if index == NamedColor::Background as usize {
        gc.bg
    } else {
        // Foreground, Cursor, and the rarer named slots all use our foreground.
        gc.fg
    };
    alacritty_terminal::vte::ansi::Rgb {
        r: c.r(),
        g: c.g(),
        b: c.b(),
    }
}

/// Resolved per-cell display style: foreground/background after the inverse swap
/// and dim, plus the line decorations and weight/slant. Pure, so the inverse/
/// dim/flag logic is unit-tested apart from the egui painter; `show` turns this
/// into a `TextFormat` + terminal font face. `Hash`/`Eq` so mono-paint can
/// dedupe galleys by `(char, GlyphStyle)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct GlyphStyle {
    pub(crate) fg: egui::Color32,
    pub(crate) bg: Option<egui::Color32>,
    pub(crate) underline: bool,
    pub(crate) strikethrough: bool,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
}

pub(crate) fn glyph_style(
    flags: Flags,
    fg: AnsiColor,
    bg: AnsiColor,
    gc: &GridColors,
) -> GlyphStyle {
    let mut fg = resolve(fg, gc).unwrap_or(gc.fg);
    let mut bg = resolve(bg, gc);
    if flags.contains(Flags::INVERSE) {
        let old_fg = fg;
        fg = bg.unwrap_or(gc.bg);
        bg = Some(old_fg);
    }
    if flags.contains(Flags::DIM) {
        // Dim darkens color only — bold still selects the bold face.
        fg = fg.gamma_multiply(0.7);
    }
    GlyphStyle {
        fg,
        bg,
        underline: flags.contains(Flags::UNDERLINE),
        strikethrough: flags.contains(Flags::STRIKEOUT),
        bold: flags.contains(Flags::BOLD),
        italic: flags.contains(Flags::ITALIC),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shell {
    Cmd,
    PowerShell,
    Bash,
}
/// Pure: pick the PowerShell binary given a PATH value and an existence probe.
/// PowerShell 7 (`pwsh.exe`) ships PSReadLine 2.1+ with inline predictions;
/// Windows PowerShell 5.1 (`powershell.exe`) does not, so prefer pwsh when
/// installed. Returns the bare exe name — CreateProcess resolves it through
/// the same PATH this scanned.
fn preferred_powershell(
    path: Option<&std::ffi::OsStr>,
    exists: &dyn Fn(&Path) -> bool,
) -> &'static str {
    let Some(path) = path else {
        return "powershell.exe";
    };
    if std::env::split_paths(path).any(|dir| exists(&dir.join("pwsh.exe"))) {
        "pwsh.exe"
    } else {
        "powershell.exe"
    }
}

impl Shell {
    fn program(self) -> &'static str {
        match self {
            Shell::Cmd => "cmd.exe",
            Shell::PowerShell => {
                // Probe PATH once per run; installing pwsh mid-run needs a restart.
                static PWSH: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
                *PWSH.get_or_init(|| {
                    preferred_powershell(std::env::var_os("PATH").as_deref(), &|p| p.is_file())
                })
            }
            Shell::Bash => "wsl.exe",
        }
    }
    fn configure_prompt(self, cmd: &mut CommandBuilder) {
        match self {
            Shell::PowerShell => {
                cmd.args(crate::psreadline::prompt_init_args());
            }
            Shell::Cmd => {
                if let Some(exe) = cmd.get_env("FOREMAN_EXE") {
                    // Keep a quoted path (including spaces) in the DOSKEY
                    // expansion. Only interactive prompt input uses the macro.
                    let launch = format!(r#"codex="{}" shell-codex $*"#, exe.to_string_lossy());
                    cmd.env("FOREMAN_PROMPT_MACRO", launch);
                    cmd.args([
                        "/K",
                        r"%SystemRoot%\System32\doskey.exe",
                        "%FOREMAN_PROMPT_MACRO%",
                    ]);
                }
            }
            Shell::Bash => {
                const FUNC: &str = "BASH_FUNC_codex%%";
                let mut pass = cmd.get_env("WSLENV").unwrap_or_default().to_os_string();
                if !pass.is_empty() {
                    pass.push(":");
                }
                pass.push(format!("{FUNC}/u"));
                cmd.env("WSLENV", pass);
                cmd.env(FUNC, crate::agent_command::bash_codex_function());
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Shell::Cmd => "cmd",
            Shell::PowerShell => "powershell",
            Shell::Bash => "bash",
        }
    }
}

#[derive(Clone)]
struct Listener {
    out: Arc<Mutex<Vec<u8>>>,
    /// Latest OSC window title the program set (`ESC ] 0/2 ; … ST`). Used to tell
    /// what's running in a *hand-launched* shell (e.g. `claude` typed at a prompt)
    /// so the tab icon can follow it. `None` = no title / reset to default.
    title: Arc<Mutex<Option<String>>>,
    /// Visual Bell (`\a`): `Some(t)` = ringing since `t`, sticky until the
    /// session gains keyboard focus. Shared with the Session, which paints
    /// the pulse and clears it while attended.
    bell: Arc<Mutex<Option<std::time::Instant>>>,
}
impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) => {
                if let Ok(mut b) = self.out.lock() {
                    b.extend_from_slice(text.as_bytes());
                }
            }
            Event::Title(t) => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = Some(t);
                }
            }
            Event::ResetTitle => {
                if let Ok(mut slot) = self.title.lock() {
                    *slot = None;
                }
            }
            // An app asked for one of our colors (OSC 10/11/12, OSC 4;N). Reply
            // with the real RGB via the PTY-write path, same as a device query.
            Event::ColorRequest(index, format) => {
                let reply = format(query_color(index));
                if let Ok(mut b) = self.out.lock() {
                    b.extend_from_slice(reply.as_bytes());
                }
            }
            // BEL: latch the attention pulse on the Session (sticky until the
            // user focuses the pane; re-rings just refresh the timestamp).
            // Sibling of title/color handling — never the PtyWrite/Ready path.
            Event::Bell => {
                if let Ok(mut b) = self.bell.lock() {
                    *b = Some(std::time::Instant::now());
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Size {
    cols: usize,
    rows: usize,
}
impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Advance the parser over `bytes`, splitting at graphics cuts so each command
/// samples the cursor exactly where it completed in the stream (spec WS3).
/// alacritty sees byte-identical input — only the advance() boundaries move,
/// and chunk boundaries already occur anywhere. Zero cuts = today's code path.
fn advance_scanned<L: EventListener>(
    parser: &mut Processor,
    term: &mut Term<L>,
    graphics: &mut crate::graphics::Graphics,
    bytes: &[u8],
    replies: &mut Vec<u8>,
) {
    let cuts = graphics.feed(bytes);
    let mut at = 0;
    for cut in cuts {
        parser.advance(term, &bytes[at..cut.offset]);
        at = cut.offset;
        // A synchronized update (?2026h) buffers everything inside the parser,
        // so the Term would still show the PREVIOUS frame's cursor — codex
        // parks it at the composer caret, then emits the pet CUP inside the
        // sync block. Force-flush the buffered prefix so the sample reflects
        // the stream exactly up to this cut. The block's remainder still
        // applies within this pump pass, so no torn frame reaches the painter.
        if parser.sync_bytes_count() > 0 {
            parser.stop_sync(term);
        }
        graphics.apply(term_view(term), replies);
    }
    parser.advance(term, &bytes[at..]);
}

fn term_view<L: EventListener>(term: &Term<L>) -> crate::graphics::TermView {
    let g = term.grid();
    crate::graphics::TermView {
        cursor_col: g.cursor.point.column.0,
        cursor_line: g.cursor.point.line.0.max(0) as usize,
        alt_screen: term.mode().contains(TermMode::ALT_SCREEN),
        history_size: g.history_size(),
    }
}

/// Resize the grid to `size`, keeping content anchored on a height grow.
///
/// ConPTY emits no repaint when a pane grows taller: it anchors existing
/// content (blank rows appear below) and keeps addressing the cursor by the
/// same absolute rows. `alacritty_terminal` instead pulls lines back from
/// scrollback, shifting content down — so the child's next absolute repaint
/// (e.g. PSReadLine echoing a keystroke via CUP) lands mid-scrollback, rows
/// above the prompt. Cancel the pull so both layouts agree. Shrinks and pure
/// width changes are untouched: shrink was probed clean, and width is the
/// separate wrapped-reflow divergence. See docs/conpty-resize-reflow.md.
fn resize_anchored<L: EventListener>(term: &mut Term<L>, size: Size) -> usize {
    let old_rows = term.screen_lines();
    if size.rows <= old_rows {
        term.resize(size);
        return 0;
    }
    // Apply the column step on its own first — a deliberate reordering
    // (native alacritty reflows lines before columns) so the cursor delta
    // below measures only the height step's history pull, unpolluted by
    // rewrap moving the cursor.
    if size.cols != term.columns() {
        term.resize(Size {
            cols: size.cols,
            rows: old_rows,
        });
    }
    let before = term.grid().cursor.point.line.0;
    term.resize(size);
    let pulled = (term.grid().cursor.point.line.0 - before).max(0) as usize;
    if pulled > 0 {
        let region = Line(0)..Line(size.rows as i32);
        // Term::resize rotated any live selection to track the pull; rotate
        // it back alongside the content (mirrors Term::scroll_up_relative).
        let rotated = term
            .selection
            .take()
            .and_then(|s| s.rotate(term, &region, pulled as i32));
        term.selection = rotated;
        let grid = term.grid_mut();
        grid.scroll_up(&region, pulled);
        // grow_lines moved both cursors down by exactly `pulled`; undo it.
        grid.cursor.point.line -= pulled;
        grid.saved_cursor.point.line -= pulled;
    }
    pulled
}

/// What `Session::link_hover` depends on: any change in content, scroll,
/// grid size (a height-only shrink can scroll rows into history without
/// bumping content_gen), or the hovered buffer cell invalidates it.
type LinkHoverKey = (u64, usize, usize, usize, Point);

/// Cache key for a pane's grid-locked mono paint. All five inputs fully determine
/// the laid-out glyphs: content version, scroll position, grid dims, and font
/// size. Selection/caret are NOT here — they paint as separate overlays.
#[derive(Clone, Copy, PartialEq, Eq)]
struct MonoPaintKey {
    content_gen: u64,
    off: usize,
    cols: usize,
    rows: usize,
    font_bits: u32,
    /// Live palette/fg/bg. Keying on it busts the galley cache the instant a
    /// theme edit changes colors, so cached terminal text repaints live rather
    /// than waiting for the grid content to change.
    colors: GridColors,
}

/// One grid-locked glyph ready to blit: grid identity + shared galley.
/// Blit position is recomputed every frame from current `CellMetrics` so a
/// cache hit after a pane move still paints at the live origin.
struct MonoGlyph {
    row: usize,
    col: usize,
    galley: std::sync::Arc<egui::Galley>,
}

/// Non-default SGR cell background (including blank/space cells). Stored as
/// grid identity + color + cell span; painted via `rect_filled(span_rect)` with
/// live metrics so width-2 CJK/mono-emoji covers both cells (spacers emit no bg).
struct MonoBg {
    row: usize,
    col: usize,
    /// Grid cells this bg covers (1 for ASCII, 2 for wide glyphs).
    width_cells: u8,
    color: egui::Color32,
}

/// Memoized per-placement galleys + bg rects + emoji stamp sites for a pane.
/// On key hit, show() re-blits only (0 layout_*). Rebuild skips blank galleys
/// and dedupes via [`MonoGalleyAtlas`], which survives scroll (`off` in the
/// key) so a miss only layouts unseen `(char, style)` pairs. Absolute pixel
/// positions are never cached. `emoji_sites` ride the same mono key so cache
/// hits still have stamp targets without re-running `plan_paint` or busting
/// mono memo when the emoji atlas fills.
struct MonoPaintCache {
    key: MonoPaintKey,
    items: std::sync::Arc<Vec<MonoGlyph>>,
    bgs: std::sync::Arc<Vec<MonoBg>>,
    emoji_sites: std::sync::Arc<Vec<crate::frame::EmojiSite>>,
    atlas: MonoGalleyAtlas,
}

impl MonoPaintCache {
    fn empty() -> Self {
        Self {
            // Impossible key so the first get_or_rebuild always rebuilds.
            key: MonoPaintKey {
                content_gen: u64::MAX,
                off: usize::MAX,
                cols: 0,
                rows: 0,
                font_bits: 0,
                colors: GridColors::default_warm(),
            },
            items: std::sync::Arc::new(Vec::new()),
            bgs: std::sync::Arc::new(Vec::new()),
            emoji_sites: std::sync::Arc::new(Vec::new()),
            atlas: MonoGalleyAtlas::new(),
        }
    }

    /// On key match: return cached items/bgs/sites (rebuild not called — 0 layouts).
    /// On miss: call `rebuild` with the session-lived galley atlas, store, return.
    /// Production and tests share this path.
    fn get_or_rebuild(
        &mut self,
        key: MonoPaintKey,
        rebuild: impl FnOnce(
            &mut MonoGalleyAtlas,
        ) -> (Vec<MonoGlyph>, Vec<MonoBg>, Vec<crate::frame::EmojiSite>),
    ) -> (
        std::sync::Arc<Vec<MonoGlyph>>,
        std::sync::Arc<Vec<MonoBg>>,
        std::sync::Arc<Vec<crate::frame::EmojiSite>>,
    ) {
        if self.key == key {
            return (
                self.items.clone(),
                self.bgs.clone(),
                self.emoji_sites.clone(),
            );
        }
        let (items, bgs, emoji_sites) = rebuild(&mut self.atlas);
        self.key = key;
        self.items = std::sync::Arc::new(items);
        self.bgs = std::sync::Arc::new(bgs);
        self.emoji_sites = std::sync::Arc::new(emoji_sites);
        (
            self.items.clone(),
            self.bgs.clone(),
            self.emoji_sites.clone(),
        )
    }
}

/// Drop emoji textures whose px size no longer matches the live font-derived
/// size (zoom churn). Pure so unit tests can cover the eviction policy.
fn retain_emoji_textures_at_px<T>(map: &mut std::collections::HashMap<(char, u32), T>, px: u32) {
    map.retain(|(_, entry_px), _| *entry_px == px);
}

/// Center `tex_w × tex_h` inside `span` preserving aspect ratio (letterbox).
fn emoji_stamp_fit_rect(span: egui::Rect, tex_w: f32, tex_h: f32) -> egui::Rect {
    let tw = tex_w.max(1.0);
    let th = tex_h.max(1.0);
    let scale = (span.width() / tw).min(span.height() / th);
    let w = tw * scale;
    let h = th * scale;
    let min = egui::pos2(
        span.min.x + (span.width() - w) * 0.5,
        span.min.y + (span.height() - h) * 0.5,
    );
    egui::Rect::from_min_size(min, egui::vec2(w, h))
}

/// Entries the atlas may carry into a rebuild before it is dumped wholesale.
///
/// `GlyphStyle` holds *resolved* 24-bit fg/bg, so truecolor output (image cells,
/// gradients, a theme switch) mints a near-unique key per cell and nothing but a
/// zoom ever evicted. Normal use sits around 2k entries and never trips this.
/// Dumping beats an LRU here: tracking recency would cost bookkeeping on every
/// lookup in the exact hot path this atlas exists to speed up, and the worst case
/// of a dump — reshape the visible screen once — is what this code did on *every*
/// scroll before the atlas existed.
const MAX_ATLAS_GALLEYS: usize = 8192;

/// Session-lived `(char, GlyphStyle)` → galley map. Survives `display_offset`
/// changes so scroll rebuilds hash-lookup instead of reshaping the same alphabet.
/// Evicted by `font_bits` (zoom) or by exceeding [`MAX_ATLAS_GALLEYS`].
struct MonoGalleyAtlas {
    font_bits: u32,
    galleys: std::collections::HashMap<(char, GlyphStyle), std::sync::Arc<egui::Galley>>,
}

impl MonoGalleyAtlas {
    fn new() -> Self {
        Self {
            font_bits: 0,
            galleys: std::collections::HashMap::new(),
        }
    }

    /// Called once per rebuild, never mid-insert: a rebuild that needs more than
    /// the cap must still finish with every galley it asked for, so residency
    /// peaks at cap + one screen of cells (bounded) rather than thrashing the
    /// map several times inside a single frame.
    fn prepare(&mut self, font_bits: u32) {
        if self.font_bits != font_bits {
            self.dump();
            self.font_bits = font_bits;
            return;
        }
        if self.galleys.len() > MAX_ATLAS_GALLEYS {
            self.dump();
        }
    }

    /// Replace rather than `clear()` — `clear` keeps the spike's capacity
    /// allocated, and handing that memory back is the point.
    fn dump(&mut self) {
        self.galleys = std::collections::HashMap::new();
    }

    fn get_or_insert(
        &mut self,
        ch: char,
        style: GlyphStyle,
        layout: &mut dyn FnMut(char, GlyphStyle) -> std::sync::Arc<egui::Galley>,
    ) -> std::sync::Arc<egui::Galley> {
        if let Some(g) = self.galleys.get(&(ch, style)) {
            return g.clone();
        }
        let g = layout(ch, style);
        self.galleys.insert((ch, style), g.clone());
        g
    }
}

/// Rebuild content-only mono galleys + SGR bg cells from a paint plan.
///
/// Calls the injected `layout` once per **distinct** `(char, GlyphStyle)`
/// not already in `atlas` — callers should invoke [`note_layout_call`] inside
/// that closure when doing a real `layout_no_wrap` / `layout_job`. Skips
/// space/`'\0'` for galleys (blank cells); non-default `style.bg` is collected
/// for every cell including spaces so inverse/colored empties still paint.
/// Positions are grid identity only — blit uses live metrics every frame
/// (`cell_rect` for glyphs, `span_rect` for bgs).
fn mono_paint_items(
    plan: &crate::frame::PaintPlan,
    atlas: &mut MonoGalleyAtlas,
    font_bits: u32,
    layout: &mut dyn FnMut(char, GlyphStyle) -> std::sync::Arc<egui::Galley>,
) -> (Vec<MonoGlyph>, Vec<MonoBg>) {
    atlas.prepare(font_bits);
    let mut items = Vec::new();
    let mut bgs = Vec::new();
    for g in &plan.glyphs {
        if let Some(color) = g.style.bg {
            bgs.push(MonoBg {
                row: g.row,
                col: g.col,
                width_cells: g.width_cells.max(1),
                color,
            });
        }
        if g.ch == ' ' || g.ch == '\0' {
            continue;
        }
        // Default-emoji-presentation scalars stay in items: the paint loop
        // suppresses their mono blit only when a color stamp actually resolved
        // (`stamped.contains`). Dropping them here painted NOTHING whenever the
        // raster failed (NullEmojiRaster) — tofu is the fail-open, not blank.
        let galley = atlas.get_or_insert(g.ch, g.style, layout);
        items.push(MonoGlyph {
            row: g.row,
            col: g.col,
            galley,
        });
    }
    (items, bgs)
}

/// Test/production seam alias: same as [`mono_paint_items`].
#[cfg(test)]
fn mono_paint_items_for_test(
    plan: &crate::frame::PaintPlan,
    layout: &mut dyn FnMut(char, GlyphStyle) -> std::sync::Arc<egui::Galley>,
) -> (Vec<MonoGlyph>, Vec<MonoBg>) {
    let mut atlas = MonoGalleyAtlas::new();
    mono_paint_items(plan, &mut atlas, 0, layout)
}

/// The disconnect bar's line. One line at any width: the Win elides it.
/// `ran` = a connection existed and dropped (a restored Session that never
/// connected reads "Not connected"); `code` is ssh's exit code, shown when it
/// is neither 0 (a clean logout) nor 255 (ssh's own "connection failed",
/// whose message is already on the grid above).
pub fn disconnect_bar_text(
    remote: &str,
    ran: bool,
    code: u32,
    next: &crate::remote::Relaunch,
) -> String {
    // An install Session's end is the install's result, and Enter opens a
    // shell there: the installer runs again only from its named action.
    if let Some(p) = next.install {
        return match (ran, code) {
            (false, _) => format!("Not connected to {remote} — Enter for a shell there"),
            (true, 0) => {
                format!("{p} install finished on {remote} — Enter for a shell there to log in")
            }
            (true, 255) => format!(
                "Disconnected from {remote} during the {p} install — Enter for a shell there"
            ),
            (true, c) => {
                format!("{p} install on {remote} exited {c} — Enter for a shell there")
            }
        };
    }
    let lead = match (ran, code) {
        (false, _) => format!("Not connected to {remote}"),
        (true, 0 | 255) => format!("Disconnected from {remote}"),
        (true, c) => format!("Disconnected from {remote} (ssh exit {c})"),
    };
    // A command that names an agent foreman cannot vouch for comes back as a
    // shell, and the bar says so before Enter: the human expected it rerun.
    let to = if next.withheld { " to a shell" } else { "" };
    // An agent that ran through npx or wsl runs through it again, and the
    // bar names it: `wsl` especially, where the agent is not the host's.
    let through = next
        .via
        .map(|w| format!(" through {}", w.name()))
        .unwrap_or_default();
    let verb = match (next.agent, next.resumes, ran) {
        (Some(a), true, _) => format!("resume {a}{through}"),
        (Some(a), false, _) => format!("start {a} fresh{through}"),
        (None, _, true) => format!("reconnect{to}"),
        (None, _, false) => format!("connect{to}"),
    };
    format!("{lead} — Enter to {verb}")
}

/// `text` with every control character (newline included) as U+FFFD, so
/// text from an argv can never drive the emulator or break a row.
pub fn note_safe(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// A one-row note ([`Session::inject_note`]) as written to a `cols`-wide
/// grid: control characters as U+FFFD ([`note_safe`]), so a banner carrying
/// an argv (`dispatch_banner`, the reconnect banners) is inert text, and
/// elided by display columns so it can never wrap.
pub fn fit_note(note: &str, cols: usize) -> String {
    // Fit by display columns, not chars: CJK chars in a task prompt
    // occupy two cells each, and a char-count fit would still wrap.
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    let note = note_safe(note);
    if note.width() <= cols {
        return note;
    }
    let budget = cols.saturating_sub(4);
    let mut used = 0;
    let head: String = note
        .chars()
        .take_while(|c| {
            used += c.width().unwrap_or(0);
            used <= budget
        })
        .collect();
    format!("{head}… ──")
}

/// `text` as grid rows no wider than `cols` display columns, for
/// [`Session::inject_note_full`]. A newline starts a row; any other control
/// character becomes U+FFFD, so the text can never drive the emulator. No
/// row soft-wraps, so a later resize cannot strand part of one.
pub fn full_note_rows(text: &str, cols: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let cols = cols.max(2);
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for c in line.chars() {
            let c = if c.is_control() { '\u{FFFD}' } else { c };
            let w = c.width().unwrap_or(0);
            if used + w > cols {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            row.push(c);
            used += w;
        }
        rows.push(row);
    }
    rows
}

/// The held cue's line in its three pieces: what waits, a separator, and its
/// one action. The separator is its own piece so it survives when a narrow
/// Win truncates the lead. The action is a click target and never a key
/// ([`HELD_CUE_SENSE`]): every key in a held pane goes to the agent, whose
/// first keys answer its folder-trust dialog.
pub fn held_cue_text(agent: Option<&str>) -> (String, &'static str, &'static str) {
    (
        format!(
            "Chat waiting until {} is ready",
            agent.unwrap_or("the agent")
        ),
        " — ",
        "deliver now",
    )
}

/// The held cue action's tooltip.
pub fn held_cue_tooltip(agent: Option<&str>) -> String {
    format!(
        "Types the waiting chat into this pane now. If {} is showing a prompt, answer it first.",
        agent.unwrap_or("the agent")
    )
}

/// The held cue action's sense: a click and nothing else. Not focusable, so
/// no Tab can reach it and no Enter or Space can press it. That keeps "no key
/// opens a hold" structural rather than a side effect of focus clearing.
const HELD_CUE_SENSE: egui::Sense = egui::Sense::CLICK;

/// The held cue laid out in its strip: the line's galleys and where the
/// action sits, so the click can be read before the frame decides the grid.
struct HeldCue {
    bar: egui::Rect,
    lead: std::sync::Arc<egui::Galley>,
    sep: std::sync::Arc<egui::Galley>,
    sep_pos: egui::Pos2,
    action: std::sync::Arc<egui::Galley>,
    /// Where the action's text is drawn.
    action_rect: egui::Rect,
    /// Where a click hits the action: the full strip height, 6 px wider on
    /// each side than its text.
    hit_rect: egui::Rect,
}

impl HeldCue {
    /// The cue in `bar`, the lead truncated first when the Win is narrow.
    fn layout(
        ui: &egui::Ui,
        bar: egui::Rect,
        agent: Option<&str>,
        th: &crate::theme::Theme,
    ) -> Self {
        let (lead, sep, action) = held_cue_text(agent);
        let galley = |text: String, color, width: f32| {
            let mut job = egui::text::LayoutJob::single_section(
                text,
                egui::TextFormat {
                    font_id: egui::TextStyle::Body.resolve(ui.style()),
                    color,
                    ..Default::default()
                },
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
            ui.fonts_mut(|f| f.layout_job(job))
        };
        let room = bar.width() - 12.0;
        let action = galley(action.to_string(), th.text, room);
        let sep = galley(sep.to_string(), th.dim, room - action.size().x);
        let lead = galley(lead, th.dim, room - action.size().x - sep.size().x);
        let y = |g: &egui::Galley| bar.center().y - g.size().y / 2.0;
        let sep_pos = egui::pos2(bar.min.x + 6.0 + lead.size().x, y(&sep));
        let pos = egui::pos2(sep_pos.x + sep.size().x, y(&action));
        let action_rect = egui::Rect::from_min_size(pos, action.size());
        Self {
            bar,
            lead,
            sep,
            sep_pos,
            hit_rect: egui::Rect::from_x_y_ranges(
                action_rect.min.x - 6.0..=action_rect.max.x + 6.0,
                bar.y_range(),
            ),
            action_rect,
            action,
        }
    }

    /// Same strip as the disconnect bar (search-bar tokens, top rule). The
    /// lead and separator are dim; the action is plain text, underlined in
    /// dim at rest and in text colour while hovered, so it reads as a link by
    /// more than its lightness.
    fn paint(&self, ui: &egui::Ui, hovered: bool, th: &crate::theme::Theme) {
        let painter = ui.painter_at(self.bar);
        painter.rect_filled(self.bar, egui::CornerRadius::ZERO, th.search_bar_bg);
        painter.hline(
            self.bar.x_range(),
            self.bar.min.y,
            egui::Stroke::new(1.0, th.search_bar_border),
        );
        let y = self.bar.center().y - self.lead.size().y / 2.0;
        painter.galley(
            egui::pos2(self.bar.min.x + 6.0, y),
            self.lead.clone(),
            th.dim,
        );
        painter.galley(self.sep_pos, self.sep.clone(), th.dim);
        painter.galley(self.action_rect.min, self.action.clone(), th.text);
        painter.hline(
            self.action_rect.x_range(),
            self.action_rect.max.y - 1.0,
            egui::Stroke::new(1.0, if hovered { th.text } else { th.dim }),
        );
    }
}

/// A bare Enter press this frame that is not key repeat: the disconnect
/// bar's reconnect key.
fn bare_enter_pressed(events: &[egui::Event]) -> bool {
    events.iter().any(|e| {
        matches!(e, egui::Event::Key {
            key: egui::Key::Enter,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } if modifiers.is_none())
    })
}

/// The disconnect bar's height: one line of UI text, fixed like the search
/// bar's, so it does not grow and shrink with terminal zoom.
fn disconnect_bar_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body) + 8.0
}

/// One line across the bottom of a dead Remote Session; dimmed when the Win
/// is not focused, since Enter only reaches the focused one. `hovered` lights
/// it as the click target it is.
fn paint_disconnect_bar(
    ui: &egui::Ui,
    bar: egui::Rect,
    text: String,
    active: bool,
    hovered: bool,
    th: &crate::theme::Theme,
) {
    let painter = ui.painter_at(bar);
    // Borrowed search-bar tokens: no theme token exists for in-pane chrome
    // bars, and the search bar is the one other bar a pane paints.
    let fill = if hovered { th.sel_bg } else { th.search_bar_bg };
    painter.rect_filled(bar, egui::CornerRadius::ZERO, fill);
    painter.hline(
        bar.x_range(),
        bar.min.y,
        egui::Stroke::new(1.0, th.search_bar_border),
    );
    let mut job = egui::text::LayoutJob::single_section(
        text,
        egui::TextFormat {
            font_id: egui::TextStyle::Body.resolve(ui.style()),
            color: if active || hovered { th.text } else { th.dim },
            ..Default::default()
        },
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width((bar.width() - 12.0).max(0.0));
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let pos = egui::pos2(bar.min.x + 6.0, bar.center().y - galley.size().y / 2.0);
    painter.galley(pos, galley, th.text);
}

pub struct Session {
    term: Term<Listener>,
    parser: Processor,
    rx: Receiver<Vec<u8>>,
    resp: Arc<Mutex<Vec<u8>>>,
    /// Latest OSC title the running program set (shared with the `Listener`).
    osc_title: Arc<Mutex<Option<String>>>,
    /// Visual Bell latch (shared with the `Listener`).
    bell: Arc<Mutex<Option<std::time::Instant>>>,
    writer: Box<dyn Write + Send>,
    /// `None` only for a restored Remote Session that has not connected yet
    /// ([`Session::disconnected_remote`]): there is no process behind it.
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    /// Kill-on-close job the child lives in: dropping the Session kills the
    /// whole process tree (see src/job.rs). None = assignment failed; the
    /// session still works, its tree just isn't reaped (old behavior).
    job: Option<crate::job::Job>,
    exit: Option<u32>,
    exit_noted: bool,
    pub shell: Shell,
    /// The argv this terminal was dispatched with (agent commands spawned via
    /// `spawn_argv`); `None` for a plain interactive shell. Drives the tab's
    /// agent logo (claude/codex) — see `icon_kind`.
    dispatch_argv: Option<Vec<String>>,
    /// The Remote this Session runs on (its process is `ssh`); `None` = local.
    /// A copy of the name, so deleting the Remote leaves live Sessions alone.
    remote: Option<String>,
    /// The ssh target this connection was opened with, for the close confirm.
    /// `None` until a connection is made.
    remote_target: Option<String>,
    /// The directory on the Remote this connection launched in, so a
    /// reconnect lands in the same place. `None` = resolve it from the
    /// Project's mapping at reconnect (a restored Session).
    remote_dir: Option<String>,
    /// Enter was pressed on the disconnect bar; the window manager takes it
    /// (`take_reconnect`) and swaps in a fresh connection.
    reconnect_requested: bool,
    /// A Remote Session's Tunnel token. Dropped (revoked) the frame its `ssh`
    /// is seen to exit, so a dead connection's token stops working.
    tunnel_token: Option<crate::control::tunnel::Token>,
    /// The reply command for this connection's agent, sent once: at launch
    /// or with its first chat delivery (`inject_chat`).
    reply_note: crate::control::tunnel::ReplyNote,
    /// What opens this connection's chat hold, while one is on.
    chat_hold: Option<crate::remote::ChatHold>,
    /// When this connection's hold began: the held cue waits
    /// [`crate::remote::HELD_CUE_AFTER`] from here.
    chat_held_since: Option<std::time::Instant>,
    /// Hook-driven agent state for the Sessions panel badge. Pure; fed by
    /// `WindowManager::apply_hook_event`, never by the PTY.
    agent_state: crate::agent_state::AgentStateSlot,
    /// PID of the process we spawned into the PTY (the shell, or a dispatched
    /// command). Root for the process-tree agent scan that catches a hand-typed
    /// `claude`/`codex` — see `icon_kind`.
    root_pid: Option<u32>,
    // The Session's stable Member id, stamped by the window manager at spawn
    // (== the `t{id}` it injects as FOREMAN_TERMINAL_ID). Unlike a Win id it
    // never changes — tabbing, untabbing, and moving leave it alone — so the
    // chat room and the agent always agree on "who". 0 until stamped.
    term_id: u64,
    cols: usize,
    rows: usize,
    // Dispatch banner queued by inject_note(); flushed (fitted to the real
    // width) by the first resize(). See inject_note for why it is deferred.
    pending_note: Option<String>,
    // Text written right after the note, wrapped rather than elided
    // (inject_note_full).
    pending_full: Option<String>,
    // Ready latch + chat inject queue + deferred submit (pure gate; Session
    // applies Action::Write). See crate::ready and CONTEXT.md "Ready gate".
    ready_gate: crate::ready::ReadyGate,
    // Bumped in pump() each time a batch of new PTY bytes arrives. A cheap
    // freshness signal the settle machinery polls to detect terminal activity.
    output_gen: u64,
    // Grid-content version for the render galley cache. Distinct from
    // output_gen (which means "child produced PTY bytes" and drives settle
    // quiescence): content_gen bumps on EVERY grid-content mutation, including
    // the inject_note banner that never rides pump(). Single source of truth
    // for "the galley is stale" — bump it wherever self.term's grid changes.
    content_gen: u64,
    // Memoized grid-locked mono paint + the key it was built for. On a key hit
    // show() re-blits Arc clones (0 layout_*). Invalidated by any key change.
    mono_paint: Option<MonoPaintCache>,
    /// Live scrollback-thumb drag: pixels from the pointer to the thumb's TOP at
    /// grab time. Kept so grabbing the middle of the thumb doesn't snap the view
    /// to put the thumb's top under the cursor. `None` when not dragging — which
    /// is also what tells `show` to leave the thumb painted while the pointer
    /// wanders off the pane mid-drag.
    thumb_drag: Option<f32>,
    /// The primary press that is down, or came up this frame, began on the
    /// search bar or the held cue. egui clears `press_origin` on the release
    /// event itself, so the release frame of a drag that left the bar would
    /// otherwise look like the grid's and copy-on-select a stale selection.
    press_on_bar: bool,
    /// When the thumb was last "held" (band hover, drag, or the offset moving).
    /// `None` means never — an untouched pane starts already faded.
    thumb_seen: Option<std::time::Instant>,
    /// Previous frame's `display_offset`, only so "the user scrolled" can be
    /// spotted as a change. Scrolling arrives by wheel, keys, search jumps and
    /// the drag itself; watching the result catches all of them at one place.
    thumb_last_off: i32,
    /// Link under the hover pointer, memoized on `LinkHoverKey` so a still
    /// pointer over a quiet pane rescans nothing.
    link_hover: Option<(LinkHoverKey, Option<crate::hyperlink::Link>)>,
    /// A Ctrl+Click opened a link and its button is still down: suppress local
    /// selection until the release so the click can't also start/clear one.
    link_press: bool,
    /// Color-emoji rasterizer (DirectWrite on Windows, null elsewhere). Fail-open:
    /// `None` from `color_glyph` leaves the mono glyph alone.
    emoji_raster: Box<dyn crate::emoji_raster::EmojiRaster>,
    /// Separate emoji stamp texture cache. Key is `(char, font-derived px)` so
    /// zoom changes miss rather than stretching stale bitmaps. Evicted by px on
    /// paint — never invalidates the mono paint memo.
    emoji_textures: std::collections::HashMap<(char, u32), egui::TextureHandle>,
    /// Kitty graphics state: overlay images only — the grid stays pure text.
    /// See src/graphics.rs and the spec.
    graphics: crate::graphics::Graphics,
    /// egui textures for graphics images, keyed by image id → (data generation,
    /// handle). The egui adapter stays here so `graphics` remains egui-free.
    textures: std::collections::HashMap<u32, (u64, egui::TextureHandle)>,
    /// Sub-notch remainder of wheel scrolling. Accumulated against
    /// `input::WHEEL_NOTCH_PX` (not row height) so one physical notch is one
    /// logical step independent of font zoom (issue #8).
    scroll_accum: f32,
    /// Sub-notch remainder of Ctrl+Scroll zooming. Same unit as `scroll_accum`
    /// (`WHEEL_NOTCH_PX`) so a gentle Ctrl+wheel still eventually steps the font
    /// and a fast flick doesn't lurch.
    zoom_accum: f32,
    /// Per-button mouse captures (left/middle/right). A second button must not
    /// overwrite the first — each needs its own matching release.
    mouse_captures: [Option<crate::input::MouseCapture>; 3],
    /// Last hover cell for 1003 no-button motion dedupe.
    mouse_hover_last: Option<(u16, u16, u16)>,
    /// Scrollback search model (Ctrl+F). Closed by default.
    search: crate::search::SearchState,
    /// Request TextEdit focus on the next search-bar paint (open / re-edit).
    search_focus_request: bool,
    /// Diagnostic trace (FOREMAN_RX_DUMP=<file>): raw PTY chunks plus resize and
    /// host-reply markers. None (zero-cost) when the variable is unset.
    rx_dump: Option<std::fs::File>,
    /// A paste awaiting the multi-line confirm dialog (see `request_paste`).
    /// Owned per-Session so it never leaks across terminals; drained by
    /// `show` when the dialog resolves.
    pending_paste: Option<String>,
}

fn read_clipboard() -> Option<String> {
    arboard::Clipboard::new().ok()?.get_text().ok()
}

fn clipboard_has_image() -> bool {
    arboard::Clipboard::new().is_ok_and(|mut c| c.get_image().is_ok())
}

/// The toast for an image paste on a Remote Session. Foreman pastes an image
/// by sending Ctrl+V for the agent to read the clipboard itself, and that
/// agent runs on the Remote.
fn image_paste_refusal(remote: &str) -> String {
    format!(
        "Image paste can't reach {remote}: the agent reads {remote}'s clipboard. \
         Save the image on {remote} and give the agent its path."
    )
}

/// Pure gate for the multi-line paste confirm: true when the setting is on
/// and `text` spans more than one line (either newline style, since a raw
/// clipboard may carry either).
fn paste_needs_warning(text: &str, warn: bool) -> bool {
    warn && text.contains(['\n', '\r'])
}

/// The live global terminal font size, parked in egui's per-context data so every
/// `Session::show` reads the same value and any pane's Ctrl+Scroll handler can
/// update it without threading a param through the recursive window managers. The
/// app seeds it from `settings.json` each frame and reads it back to persist.
#[derive(Clone, Copy)]
struct FontSizeState(f32);

fn font_size_id() -> egui::Id {
    egui::Id::new("foreman::terminal_font_size")
}

/// Current global terminal font size (points), defaulting before the app seeds it.
pub fn font_size(ctx: &egui::Context) -> f32 {
    ctx.data_mut(|d| d.get_temp::<FontSizeState>(font_size_id()))
        .map(|s| s.0)
        .unwrap_or(crate::config::DEFAULT_FONT_SIZE)
}

/// Set the global terminal font size, clamped to the legible range.
pub fn set_font_size(ctx: &egui::Context, px: f32) {
    let px = px.clamp(crate::config::MIN_FONT_SIZE, crate::config::MAX_FONT_SIZE);
    ctx.data_mut(|d| d.insert_temp(font_size_id(), FontSizeState(px)));
}

#[derive(Clone, Copy)]
struct BellEnabledState(bool);

fn bell_enabled_id() -> egui::Id {
    egui::Id::new("foreman-bell-enabled")
}

/// Master Bell switch (settings.json `bell`), published per-frame by App.
/// Unset (tests, headless) = on — matching the settings default.
pub fn bell_enabled(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.get_temp::<BellEnabledState>(bell_enabled_id()))
        .map(|s| s.0)
        .unwrap_or(true)
}

/// Publish the persisted Bell switch as the live value paint paths read.
pub fn set_bell_enabled(ctx: &egui::Context, on: bool) {
    ctx.data_mut(|d| d.insert_temp(bell_enabled_id(), BellEnabledState(on)));
}

fn sel_viewport_range(
    range: SelectionRange,
    display_offset: usize,
    screen_lines: usize,
    columns: usize,
) -> Option<crate::frame::SelRange> {
    let off = display_offset as i32;
    let start_row = range.start.line.0 + off;
    let end_row = range.end.line.0 + off;
    if end_row < 0 || start_row >= screen_lines as i32 {
        return None;
    }
    let start = if start_row < 0 {
        (0, 0)
    } else {
        (start_row as usize, range.start.column.0)
    };
    let end = if end_row >= screen_lines as i32 {
        (screen_lines.saturating_sub(1), columns.saturating_sub(1))
    } else {
        (end_row as usize, range.end.column.0)
    };
    Some(crate::frame::SelRange { start, end })
}

impl Session {
    pub fn spawn(
        shell: Shell,
        cwd: Option<&Path>,
        env: &[(String, String)],
        ctx: egui::Context,
    ) -> std::io::Result<Session> {
        let mut cmd = CommandBuilder::new(shell.program());
        if let Some(dir) = cwd {
            cmd.cwd(dir);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        shell.configure_prompt(&mut cmd);
        Self::spawn_with(cmd, shell, ctx)
    }

    /// Spawn an explicit argv (an agent command, not a shell).
    /// npm Codex is resolved through Node before spawning; otherwise, if a
    /// direct spawn fails, retry through `cmd /c` only for shell-safe arguments.
    pub fn spawn_argv(
        argv: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
        ctx: egui::Context,
    ) -> std::io::Result<Session> {
        if argv.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "argv is empty",
            ));
        }
        // The tab icon reads what was dispatched, not the flags added here.
        let dispatched = argv;
        let in_process = crate::agent_command::codex_in_process(argv);
        let argv = in_process.as_deref().unwrap_or(argv);
        let build = |words: &[String]| {
            let mut c = CommandBuilder::new(&words[0]);
            for a in &words[1..] {
                c.arg(a);
            }
            if let Some(dir) = cwd {
                c.cwd(dir);
            }
            for (k, v) in env {
                c.env(k, v);
            }
            c
        };
        // Anything that routes through cmd.exe re-parses the whole command
        // line: a newline ENDS the command (the rest would execute as
        // follow-up cmd commands) and an embedded `"` flips its quote state.
        // Batch shims can never receive such args — refuse loudly instead of
        // silently truncating/injecting. Two routes hit cmd: CreateProcess
        // silently wraps an explicit .cmd/.bat target, and the bare-name npm
        // shim falls back to `cmd /c` below.
        let unsafe_for_cmd = argv.iter().any(|a| a.contains(['\n', '\r', '"']));
        let refuse = |e: String| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "{} runs via a cmd-shim ({e}) which cannot carry newlines or \" in \
                     arguments — flatten the prompt to one quote-free line or install \
                     the tool as a native exe",
                    argv[0]
                ),
            )
        };
        let is_batch = std::path::Path::new(&argv[0])
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("cmd") || x.eq_ignore_ascii_case("bat"));
        let npm_codex = || {
            let cwd = cwd
                .map(Path::to_path_buf)
                .or_else(|| std::env::current_dir().ok())?;
            let path = env
                .iter()
                .rev()
                .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                .map(|(_, v)| std::ffi::OsString::from(v))
                .or_else(|| std::env::var_os("PATH"))?;
            crate::agent_command::npm_codex(argv, &cwd, &path)
        };
        if let Some(resolved) = npm_codex() {
            let mut session = Self::spawn_with(build(&resolved), Shell::Cmd, ctx)?;
            session.dispatch_argv = Some(dispatched.to_vec());
            return Ok(session);
        }
        if unsafe_for_cmd && is_batch {
            return Err(refuse("batch file".into()));
        }
        let mut cmd = build(argv);
        if let [program] = argv {
            // `foreman open -- pwsh` is also a plain shell pane. Explicit
            // shell commands and scripts must retain their original argv.
            let shell = Path::new(program)
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| match s.to_ascii_lowercase().as_str() {
                    "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => {
                        Some(Shell::PowerShell)
                    }
                    "cmd" | "cmd.exe" => Some(Shell::Cmd),
                    "wsl" | "wsl.exe" | "bash" | "bash.exe" => Some(Shell::Bash),
                    _ => None,
                });
            if let Some(shell) = shell {
                shell.configure_prompt(&mut cmd);
            }
        }
        let mut session = Self::spawn_with(cmd, Shell::Cmd, ctx.clone()).or_else(|e| {
            if unsafe_for_cmd {
                return Err(refuse(format!("not directly spawnable: {e}")));
            }
            let mut wrapped = vec!["cmd.exe".to_string(), "/c".to_string()];
            wrapped.extend_from_slice(argv);
            Self::spawn_with(build(&wrapped), Shell::Cmd, ctx)
        })?;
        // Remember what we dispatched so the tab can show the agent's logo.
        session.dispatch_argv = Some(dispatched.to_vec());
        Ok(session)
    }

    /// A Remote Session: run the builder's local `ssh` argv directly (never
    /// through `cmd /c`, which would re-parse the remote line) and keep the
    /// logical argv for the tab icon, since the wrapped line hides the agent.
    pub fn spawn_remote(
        built: crate::remote::Built,
        remote: &crate::remote::Remote,
        dir: &str,
        env: &[(String, String)],
        ctx: egui::Context,
    ) -> std::io::Result<Session> {
        let Some((program, args)) = built.ssh.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "ssh argv is empty",
            ));
        };
        let mut c = CommandBuilder::new(program);
        for a in args {
            c.arg(a);
        }
        for (k, v) in env {
            c.env(k, v);
        }
        let mut session = Self::spawn_with(c, Shell::Cmd, ctx).map_err(|e| {
            std::io::Error::new(e.kind(), format!("could not start {program}: {e}"))
        })?;
        session.dispatch_argv = Some(built.dispatched);
        session.remote = Some(remote.name.clone());
        session.remote_target = Some(remote.target.clone());
        session.remote_dir = Some(dir.to_string());
        Ok(session)
    }

    /// A restored Remote Session: the Win and its disconnect bar, with no
    /// process and no connection until Enter. Restore must not open a batch
    /// of SSH connections at launch, some to PCs that are off. `argv` is
    /// the saved provider, alone or as its wrapper command (never a prompt),
    /// so Enter resumes it through [`crate::remote::relaunch`] and the tab
    /// keeps its icon; empty for a shell. `dir` is the saved
    /// Remote directory (`None` = the Project's mapping decides at Enter).
    pub fn disconnected_remote(
        remote: &str,
        argv: Vec<String>,
        dir: Option<&str>,
        ctx: egui::Context,
    ) -> Session {
        // A closed channel: pump() reads nothing from it.
        let (_, rx) = channel::<Vec<u8>>();
        let mut session = Self::assemble(
            Box::new(std::io::sink()),
            None,
            None,
            rx,
            None,
            Shell::Cmd,
            &ctx,
        );
        session.exit = Some(0);
        // No exit to announce: it never ran.
        session.exit_noted = true;
        session.dispatch_argv = Some(argv);
        session.remote = Some(remote.to_string());
        session.remote_dir = dir.map(str::to_string);
        session
    }

    /// Test hook: the logical argv a Session was dispatched with, without
    /// spawning it (an install argv must never reach a real `ssh` in tests).
    #[cfg(test)]
    pub fn set_dispatched_for_test(&mut self, argv: Vec<String>) {
        self.dispatch_argv = Some(argv);
    }

    /// True while a Remote Session's `ssh` is gone: the disconnect bar shows
    /// and nothing reaches the PTY; Enter (or a click on the bar) reconnects.
    pub fn disconnected(&self) -> bool {
        self.remote.is_some() && self.exit.is_some()
    }

    /// Whether this Session ever had a connection: false for a restored one
    /// still waiting for its first Enter.
    pub fn ever_connected(&self) -> bool {
        self.child.is_some()
    }

    /// The disconnect bar's line for this Session's state.
    pub fn disconnect_text(&self) -> String {
        disconnect_bar_text(
            self.remote.as_deref().unwrap_or_default(),
            self.child.is_some(),
            self.exit.unwrap_or(0),
            &crate::remote::relaunch(self.dispatched()),
        )
    }

    /// Chat input queued here and not yet written, handed over on reconnect
    /// so it reaches the fresh connection instead of dying with this one.
    /// This connection's reply note is left behind: its token is dead.
    pub fn take_pending_injects(&mut self) -> Vec<String> {
        self.reply_note
            .strip(std::mem::take(&mut self.ready_gate.pending_inject))
    }

    /// Test hook: the input waiting for Ready.
    #[cfg(test)]
    pub fn pending_injects(&self) -> &[String] {
        &self.ready_gate.pending_inject
    }

    /// Test hook: whether a chat delivery would still carry the reply note.
    #[cfg(test)]
    pub fn reply_note_waits(&self) -> bool {
        self.reply_note.waits()
    }

    /// Take over input a dead connection never wrote ([`Self::take_pending_injects`]),
    /// in its order. A reconnect calls this on the fresh connection before any
    /// chat reaches it, so the only thing already queued is this connection's
    /// typed reply note, and the carried input goes after it. When the note
    /// waits for a delivery instead, the first carried input carries it. Either
    /// way the agent learns the fresh token before, or with, the first thing it
    /// is asked to answer, once.
    pub fn carry_injects(&mut self, texts: Vec<String>) {
        let mut texts = texts.into_iter();
        if let Some(first) = texts.next() {
            let first = self.reply_note.on_delivery(&first).into_owned();
            self.ready_gate.pending_inject.push(first);
        }
        self.ready_gate.pending_inject.extend(texts);
    }

    /// The Remote directory this connection used; `None` = use the mapping.
    pub fn remote_dir(&self) -> Option<&str> {
        self.remote_dir.as_deref()
    }

    /// The logical argv this Session was launched with (empty for a shell).
    pub fn dispatched(&self) -> &[String] {
        self.dispatch_argv.as_deref().unwrap_or_default()
    }

    /// Whether Enter was pressed on the disconnect bar since the last call.
    pub fn take_reconnect(&mut self) -> bool {
        std::mem::take(&mut self.reconnect_requested)
    }

    /// Test hook: one pump at `now`, so a test can step past a timed release.
    #[cfg(test)]
    pub fn pump_at_for_test(&mut self, now: std::time::Instant) {
        self.pump_at(now);
    }

    #[cfg(test)]
    pub fn request_reconnect_for_test(&mut self) {
        self.reconnect_requested = true;
    }

    /// Test hook: make an unspawned Session look connected (`connected`) or
    /// local (`remote: false`), with no process behind it.
    #[cfg(test)]
    pub fn reshape_for_test(&mut self, remote: bool, connected: bool) {
        if !remote {
            self.remote = None;
        }
        self.exit = (!connected).then_some(0);
    }

    /// Test hook: end the child and wait until `exited` has seen it, so a
    /// test does not depend on how fast (or whether) a real ssh fails.
    #[cfg(test)]
    pub fn kill_for_test(&mut self) {
        if let Some(c) = self.child.as_mut() {
            let _ = c.kill();
        }
        let t0 = std::time::Instant::now();
        while self.exited().is_none() {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(10),
                "child never exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Give a Remote Session its way back: the token that names it to the
    /// Tunnel listener, and the note teaching its agent to use it, going
    /// `how`. `AtLaunch` injects it now (Ready-gated like any chat post).
    pub fn attach_tunnel(
        &mut self,
        token: crate::control::tunnel::Token,
        note: String,
        how: crate::control::tunnel::NoteGoes,
    ) {
        self.tunnel_token = Some(token);
        if let Some(note) = self.reply_note.arm(note, how) {
            self.inject_input(&note);
        }
    }

    #[cfg(test)]
    pub fn tunnel_token(&self) -> Option<&str> {
        self.tunnel_token.as_ref().map(|t| t.value())
    }

    /// The Remote this Session runs on; `None` for a local Session.
    pub fn remote(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// The ssh target its connection was opened with; `None` for a local
    /// Session or a restored one not yet reconnected.
    pub fn remote_target(&self) -> Option<&str> {
        self.remote_target.as_deref()
    }

    /// The latest OSC window title the running program set, if any.
    pub fn osc_title(&self) -> Option<String> {
        self.osc_title.lock().ok().and_then(|t| t.clone())
    }

    /// Test hook: force the OSC title used by [`Self::icon_kind`]'s hand-launched
    /// agent path (wm auto-title tests). Production code never needs this —
    /// titles arrive via the PTY `Listener`.
    #[cfg(test)]
    pub fn set_osc_title_for_test(&self, title: Option<String>) {
        if let Ok(mut g) = self.osc_title.lock() {
            *g = title;
        }
    }

    /// Whether the Bell is latched (ringing, unattended since the last BEL).
    pub fn bell_active(&self) -> bool {
        self.bell.lock().ok().is_some_and(|b| b.is_some())
    }

    /// End the Bell (keyboard focus is on this session — attention delivered).
    pub fn clear_bell(&self) {
        if let Ok(mut b) = self.bell.lock() {
            *b = None;
        }
    }

    pub fn agent_state(&self) -> &crate::agent_state::AgentStateSlot {
        &self.agent_state
    }

    pub fn agent_state_mut(&mut self) -> &mut crate::agent_state::AgentStateSlot {
        &mut self.agent_state
    }

    /// This pane's Codex shares an app-server daemon with another TUI, so a
    /// hook event carrying this pane's IDs may be another pane's.
    pub fn codex_shares_daemon(&self) -> bool {
        self.root_pid.is_some_and(crate::proc::codex_shares_daemon)
    }

    /// The state badge for this Session, before the `agent_state_badges`
    /// setting gates it.
    pub fn agent_badge(&self) -> Option<crate::agent_state::AgentBadge> {
        self.agent_state.badge(
            self.icon_kind(),
            self.has_exited(),
            self.codex_shares_daemon(),
        )
    }

    /// Test hook: latch the Bell without parsing a real BEL (wm paint
    /// helpers). Production rings only via the `Listener`.
    #[cfg(test)]
    pub fn ring_bell_for_test(&self) {
        if let Ok(mut b) = self.bell.lock() {
            *b = Some(std::time::Instant::now());
        }
    }

    /// The icon for this terminal's tab, resolved in priority order:
    /// 1. the dispatched agent's argv (instant, `foreman open claude …`),
    /// 2. the latest process scan under the shell (also works for username titles),
    /// 3. an executable OSC title if the scan has no agent (e.g. inside WSL),
    /// 4. otherwise the shell's glyph.
    pub fn icon_kind(&self) -> crate::icons::IconKind {
        if let Some(k) = self
            .dispatch_argv
            .as_deref()
            .and_then(crate::icons::IconKind::from_argv)
        {
            return k;
        }
        if let Some(k) = self.root_pid.and_then(crate::proc::agent_for) {
            return k;
        }
        if let Some(k) = self
            .osc_title()
            .and_then(|t| crate::icons::IconKind::from_title(&t))
        {
            return k;
        }
        crate::icons::IconKind::for_shell(self.shell)
    }

    fn spawn_with(
        cmd: CommandBuilder,
        shell: Shell,
        ctx: egui::Context,
    ) -> std::io::Result<Session> {
        #[cfg(test)]
        crate::conpty_install::prepare_test_host()?;
        let (cols, rows) = (80usize, 24usize);
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows: rows as u16,
                cols: cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let root_pid = child.process_id();
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let (tx, rx) = channel::<Vec<u8>>();
        let reader_ctx = ctx.clone();
        std::thread::spawn(move || {
            let ctx = reader_ctx;
            // 64 KiB: read() returns whatever is already available (never waits
            // to fill), so this only cuts chunk count under flood — fewer
            // to_vec()/channel/repaint/parse-setup ops per MiB. No latency or
            // ordering change for small output.
            let mut buf = [0u8; 65536];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                        note_pty_output();
                        ctx.request_repaint();
                    }
                }
            }
        });
        Ok(Self::assemble(
            writer,
            Some(pair.master),
            Some(child),
            rx,
            root_pid,
            shell,
            &ctx,
        ))
    }

    /// A Session around already-opened PTY parts (none for a restored,
    /// never-connected Remote Session). The grid starts at the 80x24
    /// placeholder; the first `show` resizes it.
    fn assemble(
        writer: Box<dyn Write + Send>,
        master: Option<Box<dyn portable_pty::MasterPty + Send>>,
        child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
        rx: Receiver<Vec<u8>>,
        root_pid: Option<u32>,
        shell: Shell,
        ctx: &egui::Context,
    ) -> Session {
        let (cols, rows) = (80usize, 24usize);
        let scrollback_lines = crate::config::live(ctx).scrollback_lines as usize;
        let resp = Arc::new(Mutex::new(Vec::new()));
        let osc_title = Arc::new(Mutex::new(None));
        let bell = Arc::new(Mutex::new(None));
        let term = Term::new(
            Config {
                scrolling_history: scrollback_lines,
                ..Config::default()
            },
            &Size { cols, rows },
            Listener {
                out: resp.clone(),
                title: osc_title.clone(),
                bell: bell.clone(),
            },
        );
        Session {
            term,
            parser: Processor::new(),
            rx,
            resp,
            osc_title,
            bell,
            writer,
            master,
            child,
            job: root_pid.and_then(crate::job::Job::assign),
            exit: None,
            exit_noted: false,
            shell,
            dispatch_argv: None,
            remote: None,
            remote_target: None,
            remote_dir: None,
            reconnect_requested: false,
            tunnel_token: None,
            reply_note: Default::default(),
            chat_hold: None,
            chat_held_since: None,
            agent_state: Default::default(),
            root_pid,
            term_id: 0,
            cols,
            rows,
            pending_note: None,
            pending_full: None,
            ready_gate: crate::ready::ReadyGate::new(),
            output_gen: 0,
            content_gen: 0,
            mono_paint: None,
            thumb_drag: None,
            press_on_bar: false,
            thumb_seen: None,
            thumb_last_off: 0,
            link_hover: None,
            link_press: false,
            emoji_raster: crate::emoji_raster::system_emoji_raster(),
            emoji_textures: std::collections::HashMap::new(),
            graphics: crate::graphics::Graphics::default(),
            textures: std::collections::HashMap::new(),
            scroll_accum: 0.0,
            zoom_accum: 0.0,
            mouse_captures: [None, None, None],
            mouse_hover_last: None,
            search: crate::search::SearchState::default(),
            search_focus_request: false,
            rx_dump: std::env::var_os("FOREMAN_RX_DUMP").and_then(|p| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .ok()
            }),
            pending_paste: None,
        }
    }

    /// The Session's stable Member id (see the `term_id` field). 0 until the
    /// window manager stamps it at spawn.
    pub fn term_id(&self) -> u64 {
        self.term_id
    }

    /// The shell's own process id, if the spawn reported one. Root of the
    /// descendant scan the close-confirm walks.
    pub fn root_pid(&self) -> Option<u32> {
        self.root_pid
    }

    /// Stamp the stable Member id. The window manager calls this once, right
    /// after spawn, with the same id it baked into FOREMAN_TERMINAL_ID.
    pub fn set_term_id(&mut self, id: u64) {
        self.term_id = id;
    }

    /// Is injected input safe to send? True once the startup DSR exchange has
    /// resolved AND the child has painted its first visible output. Either
    /// alone is insufficient — a passthrough ConPTY host answers the DSR
    /// microseconds after spawn, seconds before the child's input path opens,
    /// and bytes injected in that window are eaten. Owned by the Ready gate;
    /// latched during [`Session::pump`].
    pub fn ready(&self) -> bool {
        self.ready_gate.ready()
    }

    /// Hold every chat input and typed note for this connection until a
    /// hook event `until` names ([`Self::hook_arrived`]). For a Remote
    /// Claude launched with hooks: it reports nothing while its folder-trust
    /// dialog waits, and any Enter typed there quits it.
    pub fn hold_chat_until_hook(&mut self, until: crate::remote::ChatHold) {
        self.chat_hold = Some(until);
        self.chat_held_since = Some(std::time::Instant::now());
        self.ready_gate.hold();
    }

    /// A hook event named this Session. If it opens the hold, held input
    /// goes out in order, now or [`crate::remote::START_SETTLE`] after a
    /// `SessionStart` (whichever event comes first wins).
    pub fn hook_arrived(&mut self, event: crate::agent_state::HookEvent) {
        self.hook_arrived_at(event, std::time::Instant::now());
    }

    /// [`Self::hook_arrived`] at `now`, for tests.
    pub(crate) fn hook_arrived_at(
        &mut self,
        event: crate::agent_state::HookEvent,
        now: std::time::Instant,
    ) {
        use crate::remote::Opens;
        match self.chat_hold.map(|h| h.on_event(event)) {
            Some(Opens::Now) => {
                self.chat_hold = None;
                self.ready_gate.release();
            }
            Some(Opens::AfterSettle) => {
                self.ready_gate
                    .release_at(now + crate::remote::START_SETTLE);
            }
            Some(Opens::No) | None => {}
        }
    }

    /// Is chat waiting for this connection's first hook event? A settle that
    /// has run out counts as open, even before the next pump lets it go. A
    /// dead connection holds nothing: a reconnect carries its input to a
    /// fresh connection with its own hold.
    pub fn chat_held(&self) -> bool {
        self.chat_held_at(std::time::Instant::now())
    }

    fn chat_held_at(&self, now: std::time::Instant) -> bool {
        !self.disconnected() && self.ready_gate.held_at(now)
    }

    /// How long until the held cue shows: `Some(ZERO)` once the hold has
    /// lasted [`crate::remote::HELD_CUE_AFTER`], `None` while nothing is held.
    /// [`Self::chat_held`] is true from the start; only the cue waits.
    fn held_cue_in(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        if !self.chat_held_at(now) {
            return None;
        }
        let held_for = now.saturating_duration_since(self.chat_held_since?);
        Some(crate::remote::HELD_CUE_AFTER.saturating_sub(held_for))
    }

    /// Open the hold now, by the human's hand (the held cue's action, or
    /// `foreman deliver`): held input goes out in order once Ready, exactly
    /// as if its hook event had come. Only these call it. A keystroke in the
    /// pane never does: the first keys a human presses at a held Claude
    /// answer its folder-trust dialog, and releasing then would type into
    /// it. Returns whether anything was held.
    pub fn release_chat_hold(&mut self) -> bool {
        let held = self.chat_held();
        self.chat_hold = None;
        self.ready_gate.release();
        held
    }

    /// The chat outbox retains held posts until the previous paste is submitted.
    pub fn chat_input_available(&self) -> bool {
        self.ready() && self.ready_gate.chat_input_available()
    }

    /// Exit code of the child process, once it has ended. Cached — `try_wait`
    /// is a cheap non-blocking poll until then.
    pub fn exited(&mut self) -> Option<u32> {
        if self.exit.is_none() {
            self.exit = self
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
                .map(|s| s.exit_code());
            if self.exit.is_some() {
                self.tunnel_token = None;
            }
        }
        self.exit
    }

    /// Cheap `&self` read of the exit latch (set by `exited`/`exit_to_note`,
    /// which the window manager polls every frame). True once the shell has been
    /// observed to exit — used to skip the close-confirm process scan for a dead
    /// terminal whose `root_pid` the OS may since have recycled.
    pub fn has_exited(&self) -> bool {
        self.exit.is_some()
    }

    /// Like `exited`, but reports the exit exactly once — for one-shot
    /// reactions like stamping the window title.
    pub fn exit_to_note(&mut self) -> Option<u32> {
        let code = self.exited()?;
        if self.exit_noted {
            return None;
        }
        self.exit_noted = true;
        Some(code)
    }

    /// Queue a synthetic note for the emulator (NOT the PTY): renders as a
    /// dim line in the pane. Used to announce a dispatched command before the
    /// child produces output — a `claude -p` worker is silent until done, and
    /// an empty pane reads as hung.
    ///
    /// Deferred, not written immediately: at spawn the grid is a placeholder
    /// 80x24, and writing a wide note there reflows on the first-frame shrink
    /// to the real pane size, stranding the note's head in scrollback (only an
    /// "…──" tail stays visible). The first resize() flushes it, fitted to the
    /// real width.
    pub fn inject_note(&mut self, text: &str) {
        self.pending_note = Some(text.to_string());
    }

    /// Like [`Session::inject_note`], but every word of `text` stays on the
    /// screen: it is written after the note, broken into rows that fit the
    /// real width ([`full_note_rows`]) instead of elided to one. For text the
    /// human must be able to read whole, such as a command a reconnect did
    /// not rerun.
    pub fn inject_note_full(&mut self, text: &str) {
        self.pending_full = Some(text.to_string());
    }

    /// Deliver chat text into this session's stdin: bracketed paste, then a
    /// separate `\r` to submit (spec: agent-group-chat §3).
    /// Empty text is a no-op — a bare `\r` would submit the target's
    /// half-typed input. Live-verified on ConPTY (2026-06-10): claude
    /// sessions honor the bracketed-paste markers (multi-line lands as one
    /// input block), so the wrap stays unconditional in v1; gating on
    /// TermMode::BRACKETED_PASTE remains a possible hardening if non-claude
    /// members ever matter.
    /// The submit is DEFERRED by [`crate::ready::SUBMIT_DELAY`], not written
    /// with the paste: a back-to-back `\r` gets folded into the paste by
    /// Claude Code's burst detection and lands as a literal newline (live
    /// failure 2026-06-10 — message sat unsubmitted in the input box).
    /// pump() fires it once the deadline passes; the frame loop pumps every
    /// session every ~16ms, so no extra repaint plumbing is needed. Each post
    /// is its own paste+submit turn: a second post inside the window queues in
    /// the gate and goes out after the first one's submit.
    pub fn inject_input(&mut self, text: &str) {
        if self.disconnected() {
            // Held, not dropped: a reconnect hands the queue to the fresh
            // connection (`take_pending_injects`).
            if !text.is_empty() {
                self.ready_gate.pending_inject.push(text.to_string());
            }
            return;
        }
        let now = std::time::Instant::now();
        if let Some(crate::ready::Action::Write(bytes)) = self.ready_gate.try_inject(text, now) {
            self.send_external_input(&bytes);
        }
    }

    /// [`Self::inject_input`] for a chat delivery: a Remote Session's first
    /// one on this connection also carries the reply note.
    pub fn inject_chat(&mut self, line: &str) {
        let line = self.reply_note.on_delivery(line);
        self.inject_input(&line);
    }

    /// Raw PTY write — bypasses bracketed-paste and the submit delay. Used by
    /// `foreman send` to deliver pre-encoded bytes (text + key sequences).
    pub fn feed(&mut self, bytes: &[u8]) {
        self.send_external_input(bytes);
    }

    /// Text half of `foreman send`: the literal characters, written straight to
    /// the PTY (key sequences go through [`Self::feed`]).
    pub fn feed_text(&mut self, text: &str) {
        self.send_external_input(text.as_bytes());
    }

    /// The terminal's current mode flags — used by `foreman send` to encode
    /// named keys through the same path the live keyboard uses.
    pub fn term_mode(&self) -> alacritty_terminal::term::TermMode {
        *self.term.mode()
    }

    /// Counter bumped every time new PTY bytes arrive in `pump()`. The settle
    /// machinery polls this to detect whether a terminal is still producing output.
    pub fn output_gen(&self) -> u64 {
        self.output_gen
    }

    /// Pump pending PTY output into the grid, then return the rendered viewport
    /// as plain text rows (trailing spaces trimmed). Test / inspection helper;
    /// production `foreman snapshot` goes through [`Self::snapshot_all`].
    ///
    /// Each call pumps. For a consistent multi-field read (text + attrs and/or
    /// cursor) use [`Self::snapshot_all`] — chaining this with
    /// [`Self::snapshot_cells`] / [`Self::cursor_info`] can stitch fields from
    /// different PTY generations under active output.
    pub fn snapshot_text(&mut self, region: Option<crate::inspect::Region>) -> Vec<String> {
        self.pump();
        crate::inspect::snapshot_text(&self.term, region)
    }

    /// Pump pending PTY output, then return per-cell attribute data (`--attrs`).
    ///
    /// Each call pumps. For a consistent multi-field read use [`snapshot_all`].
    pub fn snapshot_cells(
        &mut self,
        region: Option<crate::inspect::Region>,
    ) -> Vec<Vec<crate::inspect::CellData>> {
        self.pump();
        crate::inspect::snapshot_cells(&self.term, region)
    }

    /// Pump pending PTY output, then return the cursor position + shape (`--cursor`).
    ///
    /// Each call pumps. For a consistent multi-field read use [`snapshot_all`].
    pub fn cursor_info(&mut self) -> crate::inspect::CursorInfo {
        self.pump();
        crate::inspect::cursor_info(&self.term)
    }

    /// One pump, then the requested Inspection fields from that grid state.
    /// Prefer this over chaining [`snapshot_text`] / [`snapshot_cells`] /
    /// [`cursor_info`] when more than one field is needed — each of those
    /// pumps independently, so concurrent PTY output can tear the reply.
    ///
    /// `tail` of `Some(n)` reads the last n buffer lines (scrollback included)
    /// instead of the currently displayed viewport.
    pub fn snapshot_all(
        &mut self,
        attrs: bool,
        cursor: bool,
        tail: Option<usize>,
    ) -> (
        Vec<String>,
        Option<Vec<Vec<crate::inspect::CellData>>>,
        Option<crate::inspect::CursorInfo>,
    ) {
        self.pump();
        let text = match tail {
            Some(n) => crate::inspect::snapshot_tail(&self.term, n),
            None => crate::inspect::snapshot_text(&self.term, None),
        };
        let cells = attrs.then(|| match tail {
            Some(n) => crate::inspect::snapshot_cells_tail(&self.term, n),
            None => crate::inspect::snapshot_cells(&self.term, None),
        });
        let cursor = cursor.then(|| crate::inspect::cursor_info(&self.term));
        (text, cells, cursor)
    }

    fn pump(&mut self) {
        self.pump_at(std::time::Instant::now());
    }

    /// Drain PTY output and advance the Ready gate at `now` (injected so tests
    /// can drive submit delay without real sleep).
    fn pump_at(&mut self, now: std::time::Instant) {
        let mut greplies = Vec::new();
        while let Ok(bytes) = self.rx.try_recv() {
            if let Some(f) = self.rx_dump.as_mut() {
                let _ = f.write_all(&bytes);
            }
            self.ready_gate.on_rx_chunk(&bytes);
            advance_scanned(
                &mut self.parser,
                &mut self.term,
                &mut self.graphics,
                &bytes,
                &mut greplies,
            );
            self.output_gen = self.output_gen.wrapping_add(1);
            self.content_gen = self.content_gen.wrapping_add(1);
            // A DSR can block the child inside GetConsoleScreenBufferInfo. Do
            // not leave its CPR behind later queued output; flush after the
            // exact chunk that completed the query.
            self.flush_graphics_replies(&mut greplies);
            self.flush_pty_replies();
        }
        // Defensive drains for replies already queued when pump() was entered.
        self.flush_graphics_replies(&mut greplies);
        self.flush_pty_replies();
        // Ready gate: flush queued injects + deferred submit (pure; we write).
        // Not while disconnected: the queue waits for the reconnect.
        if self.disconnected() {
            return;
        }
        for action in self.ready_gate.poll(now) {
            match action {
                crate::ready::Action::Write(bytes) => self.send_external_input(&bytes),
            }
        }
    }

    fn flush_graphics_replies(&mut self, replies: &mut Vec<u8>) {
        // Graphics replies (a=q probes etc.) go straight back to the app — NOT
        // via `resp` and NOT through the Ready gate: that buffer's flush is
        // what latches DSR readiness, and a graphics reply must never fake it.
        if !replies.is_empty() {
            let replies = std::mem::take(replies);
            let _ = self.writer.write_all(&replies);
            let _ = self.writer.flush();
        }
    }

    fn flush_pty_replies(&mut self) {
        let reply = std::mem::take(&mut *self.resp.lock().unwrap());
        if !reply.is_empty() {
            let sent = self
                .writer
                .write_all(&reply)
                .and_then(|()| self.writer.flush())
                .is_ok();
            if let Some(f) = self.rx_dump.as_mut() {
                let _ = write!(f, "\n<<PTY_REPLY{}", if sent { "" } else { "_ERR" });
                for byte in &reply {
                    let _ = write!(f, " {byte:02x}");
                }
                let _ = writeln!(f, ">>");
            }
            // First device-status reply flushed back = the startup DSR scan is
            // done — half the readiness contract. Session decides "this was a
            // resp flush" and tells the gate; graphics never takes this path.
            self.ready_gate.on_dsr_reply_flushed(sent);
            if !sent {
                // Deliberate no-retry: the reply bytes are dropped. Writer
                // failures track pipe/child death, where the blocked query no
                // longer matters; re-queueing would risk duplicate CPRs. Log
                // so a wedged live session is at least observable.
                eprintln!(
                    "terminal: failed to write a {}-byte PTY reply; the child's \
                     pending console query may stay blocked",
                    reply.len()
                );
            }
        }
    }

    fn resize(&mut self, cols: usize, rows: usize) {
        // Known limitation: ConPTY's reflow still diverges from our grid. The
        // bundled #19535 lineage lazily asks us for the post-resize cursor before
        // a later screen-buffer query, but it cannot restore rows ConPTY dropped
        // or clear stale PSReadLine text. This is NOT a double reflow here, and
        // letting ConPTY own redraw was already disproven. Ctrl+L remains the
        // residual repair; full parity still requires conhost's reflow algorithm.
        // See docs/conpty-resize-reflow.md before touching this.
        if cols < 2 || rows < 1 {
            return;
        }
        if cols != self.cols || rows != self.rows {
            let (oldc, oldr) = (self.cols, self.rows);
            self.cols = cols;
            self.rows = rows;
            // Reflow invalidates placement anchors; drop images rather than
            // let them drift (graphics.rs::on_resize).
            self.graphics.on_resize();
            let pulled = resize_anchored(&mut self.term, Size { cols, rows });
            // Reflow under a preserved scroll offset points the viewport at stale
            // content; snap back to the live prompt like a normal terminal.
            self.term.scroll_display(Scroll::Bottom);
            let pty_ok = self.master.as_ref().is_some_and(|m| {
                m.resize(PtySize {
                    rows: rows as u16,
                    cols: cols as u16,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .is_ok()
            });
            // Diagnostic marker in the FOREMAN_RX_DUMP stream: interleaves the
            // resize (and what the anchor compensation did) with the raw ConPTY
            // bytes, so a live repro attributes divergence without guesswork.
            if let Some(f) = self.rx_dump.as_mut() {
                use std::io::Write;
                let cur = self.term.grid().cursor.point;
                let _ = writeln!(
                    f,
                    "\n<<RESIZE {oldc}x{oldr}->{cols}x{rows} pulled={pulled} cursor={},{} pty={}>>",
                    cur.line.0,
                    cur.column.0,
                    if pty_ok { "ok" } else { "ERR" }
                );
            }
        }
        // First resize() = first time the grid has its real render-time width
        // (show() calls this every frame). Flush the deferred note now, fitted
        // so it can never wrap — a wrapped note reflows its head into
        // scrollback on the spawn-time shrink (see inject_note).
        if let Some(note) = self.pending_note.take() {
            let fitted = fit_note(&note, cols);
            let bytes = format!("\x1b[2m{fitted}\x1b[0m\r\n").into_bytes();
            self.parser.advance(&mut self.term, &bytes);
            self.content_gen = self.content_gen.wrapping_add(1);
        }
        if let Some(full) = self.pending_full.take() {
            for row in full_note_rows(&full, cols) {
                let bytes = format!("\x1b[2m{row}\x1b[0m\r\n").into_bytes();
                self.parser.advance(&mut self.term, &bytes);
            }
            self.content_gen = self.content_gen.wrapping_add(1);
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        // The one choke point for input to the PTY (keys, paste, mouse
        // reports, wheel, injects): a disconnected Session writes nothing.
        if self.disconnected() {
            return;
        }
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    /// The one paste-injection path: honors bracketed-paste mode and strips
    /// payload ESC. Every paste entry point (`Event::Paste`, Ctrl+Shift+V,
    /// right-click) reaches this only through `request_paste`'s gate — never
    /// call it directly on live text, or a malicious/huge clipboard skips the
    /// multi-line confirm.
    fn feed_paste(&mut self, txt: &str) {
        if txt.is_empty() {
            return;
        }
        let seq = crate::input::paste_seq(*self.term.mode(), txt);
        self.term.scroll_display(Scroll::Bottom);
        self.send_external_input(&seq);
    }

    /// The single gate every paste entry point funnels through. When
    /// `paste_warn_multiline` is on and `text` spans more than one line, the
    /// paste is held in `pending_paste` for the confirm dialog (rendered by
    /// `show`) instead of being injected immediately.
    fn request_paste(&mut self, text: String, ui: &egui::Ui) {
        if text.is_empty() {
            return;
        }
        let warn = crate::config::live(ui.ctx()).paste_warn_multiline;
        if paste_needs_warning(&text, warn) {
            self.pending_paste = Some(text);
        } else {
            self.feed_paste(&text);
        }
    }

    /// Render the multi-line-paste confirm, scoped to this pane's own `rect`
    /// (mirrors `wm.rs`'s close-confirm caller, at Session scope instead of
    /// the window manager's). Resolves `pending_paste` on Cancel/Confirm.
    fn show_paste_confirm(&mut self, ui: &mut egui::Ui, rect: egui::Rect, text: String) {
        let lines = text.matches('\n').count() + 1;
        let first_line = text.lines().next().unwrap_or("");
        let body = if first_line.chars().count() > 60 {
            let truncated: String = first_line.chars().take(60).collect();
            format!("{truncated}\u{2026}")
        } else {
            first_line.to_string()
        };
        let mut view = crate::confirm::ConfirmClose::new(
            format!("Paste {lines} lines?"),
            body,
            "Paste",
            Vec::new(),
        );
        match view.show(ui, rect) {
            crate::confirm::ConfirmOutcome::Pending => {}
            crate::confirm::ConfirmOutcome::Cancelled => self.pending_paste = None,
            crate::confirm::ConfirmOutcome::Confirmed => {
                self.pending_paste = None;
                self.feed_paste(&text);
            }
        }
    }

    /// Copy the current selection to the clipboard, if any. Shared by the
    /// explicit copy path (Ctrl+C / `Event::Copy`) and copy-on-select.
    /// Returns whether there was a selection to copy.
    fn copy_selection(&mut self, ui: &egui::Ui) -> bool {
        if let Some(txt) = self.term.selection_to_string() {
            ui.ctx().copy_text(txt);
            true
        } else {
            false
        }
    }

    /// Pointer → buffer-coord selection point + cell side: the viewport cell
    /// under the pixel, shifted into buffer space by the scrollback offset.
    fn sel_point(&self, metrics: &crate::geom::CellMetrics, p: egui::Pos2) -> (Point, Side) {
        let (row, col) = metrics.cell_at(p);
        let point = viewport_to_point(
            self.term.grid().display_offset(),
            Point::new(row, Column(col)),
        );
        let side = if metrics.cell_right_half(p) {
            Side::Right
        } else {
            Side::Left
        };
        (point, side)
    }

    /// The openable link under pixel `p` (OSC 8 or plain URL), memoized.
    fn link_under(
        &mut self,
        metrics: &crate::geom::CellMetrics,
        p: egui::Pos2,
    ) -> Option<crate::hyperlink::Link> {
        let (point, _) = self.sel_point(metrics, p);
        let g = self.term.grid();
        let off = g.display_offset();
        let key = (self.content_gen, off, g.columns(), g.screen_lines(), point);
        match &self.link_hover {
            Some((k, link)) if *k == key => link.clone(),
            _ => {
                let link = crate::hyperlink::link_at(&self.term, point);
                self.link_hover = Some((key, link.clone()));
                link
            }
        }
    }

    /// Input written outside the live-key path (chat injects, `foreman send`,
    /// right-click paste). Protocol replies deliberately use `send`/the writer
    /// directly: they are not user input.
    fn send_external_input(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.send(bytes);
    }

    /// Read this frame's keyboard input and apply it. The pure encoding lives in
    /// `crate::input::process_input` (terminal-completeness epic, Phase 2); this is
    /// the thin shell that supplies live state (term mode, selection), performs the
    /// side effects (clipboard read, copy, interrupt, scroll), and writes the bytes
    /// to the PTY.
    fn read_input(&mut self, ui: &egui::Ui) {
        let mode = *self.term.mode();
        let has_selection = self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term))
            .is_some();
        let mut outcome =
            ui.input(|i| crate::input::process_input(&i.events, i.modifiers, mode, has_selection));
        if self.disconnected() {
            // Nothing is behind the PTY: keep the local side (copy, search,
            // scrollback keys, zoom) and drop everything bound for the child,
            // so a paste cannot sit in a confirm dialog for a dead connection.
            outcome.pty_bytes.clear();
            outcome.paste_clipboard = false;
            outcome.paste_text = None;
            outcome.interrupt = false;
        }
        if let Some(s) = outcome.scroll {
            self.term.scroll_display(s);
        }

        // Ctrl+0 resets the global terminal zoom to the default size.
        if outcome.zoom_reset {
            set_font_size(ui.ctx(), crate::config::DEFAULT_FONT_SIZE);
        }

        let bytes = std::mem::take(&mut outcome.pty_bytes);
        if !bytes.is_empty() {
            self.term.scroll_display(Scroll::Bottom);
            self.send(&bytes);
        }

        // Ctrl+Shift+V: the pure pass can't read the clipboard, so it flags the
        // request; the text (once read) goes through the same paste gate as
        // Event::Paste below.
        if outcome.paste_clipboard {
            if let Some(txt) = read_clipboard().filter(|txt| !txt.is_empty()) {
                self.request_paste(txt, ui);
            } else if let Some(remote) = self.remote.as_deref()
                && clipboard_has_image()
            {
                // The agent would read the Remote's clipboard, not this one.
                crate::notify::queue(
                    ui.ctx(),
                    crate::notify::Level::Warning,
                    image_paste_refusal(remote),
                );
            } else if clipboard_has_image() {
                // Image-only clipboard: forward raw Ctrl+V so agents (Claude,
                // Codex) run their native clipboard-image paste. Plain shells
                // see readline quoted-insert — harmless. (spec WS2)
                self.term.scroll_display(Scroll::Bottom);
                self.send(&[0x16]);
            }
        }
        // Event::Paste (Ctrl+V / Shift+Insert) — routed through the same gate.
        if let Some(txt) = outcome.paste_text.take() {
            self.request_paste(txt, ui);
        }

        if outcome.open_search {
            // Opening search cancels any app-owned mouse gestures first.
            self.cancel_all_mouse_captures();
            self.search.apply(crate::search::SearchCmd::Open);
            self.search_focus_request = true;
            return;
        }
        if outcome.copy {
            let copied = self.copy_selection(ui);
            if copied && outcome.copy_clears {
                self.term.selection = None;
            }
        } else if outcome.interrupt {
            self.send(&[0x03]); // Ctrl+C with no selection = interrupt
        }
    }

    fn mouse_slot(btn: crate::input::MouseBtn) -> usize {
        btn.code() as usize
    }

    /// Synthesize matching releases for every app-owned capture and clear all.
    fn cancel_all_mouse_captures(&mut self) {
        let mut releases = Vec::new();
        for slot in self.mouse_captures.iter_mut() {
            if let Some(cap) = slot.take() {
                if cap.owner == crate::input::MouseOwner::Application {
                    if let Some(b) = crate::input::mouse_cancel_release(&cap) {
                        releases.push(b);
                    }
                }
            }
        }
        self.mouse_hover_last = None;
        for b in releases {
            self.send(&b);
        }
    }

    /// True when any app-owned button is currently captured.
    fn has_app_mouse_capture(&self) -> bool {
        self.mouse_captures.iter().any(|c| {
            c.as_ref()
                .is_some_and(|c| c.owner == crate::input::MouseOwner::Application)
        })
    }

    /// True when any button (local or app) is held.
    fn has_any_mouse_capture(&self) -> bool {
        self.mouse_captures.iter().any(|c| c.is_some())
    }

    /// Whether the content response owns the topmost layer under `pos`.
    fn content_is_topmost_at(ui: &egui::Ui, resp: &egui::Response, pos: egui::Pos2) -> bool {
        match ui.ctx().layer_id_at(pos) {
            Some(layer) => layer == resp.layer_id,
            // No layer claimed — allow if inside content (fallback).
            None => resp.rect.contains(pos),
        }
    }

    /// Raw pointer → app mouse reporting or local gesture. Returns true when
    /// local selection/paste must be suppressed this frame.
    ///
    /// `search_bar` excludes the overlay hit area from all terminal mouse
    /// actions (app reporting, selection, paste). `block_new_presses` is set
    /// after OS-focus loss so raw events later in the same frame cannot
    /// recreate a capture.
    fn handle_mouse(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        metrics: &crate::geom::CellMetrics,
        search_open: bool,
        bars: &[Option<egui::Rect>],
        block_new_presses: bool,
    ) -> bool {
        if search_open {
            // Suspend app mouse reporting while search owns input; local
            // selection outside the bar remains available (caller allows it).
            self.cancel_all_mouse_captures();
            // Still process nothing for app; selection path uses search_bar.
            return false;
        }

        let events: Vec<egui::Event> = ui.input(|i| i.events.clone());
        let mut suppress_local = false;
        let content_rect = resp.rect;
        // The search bar and the held cue are not terminal content.
        let over_bar = |pos: egui::Pos2| bars.iter().flatten().any(|b| b.contains(pos));

        for ev in &events {
            match ev {
                egui::Event::PointerButton {
                    button,
                    pressed,
                    pos,
                    modifiers,
                } => {
                    let Some(btn) = crate::input::MouseBtn::from_pointer(*button) else {
                        continue;
                    };
                    let slot = Self::mouse_slot(btn);
                    let mod_bits = crate::input::mouse_mod_bits(*modifiers);
                    if *pressed {
                        if block_new_presses {
                            continue;
                        }
                        if over_bar(*pos) {
                            continue;
                        }
                        // Topmost content ownership (not titlebar / menu / overlay).
                        let in_content = content_rect.contains(*pos);
                        let topmost = Self::content_is_topmost_at(ui, resp, *pos);
                        if !crate::input::mouse_press_topmost_ok(in_content, topmost) {
                            continue;
                        }
                        // Ctrl+Click on a link opens it — ahead of app mouse
                        // ownership, so links work inside mouse-mode TUIs too.
                        // No capture is stored: the release finds an empty slot.
                        if btn == crate::input::MouseBtn::Left
                            && (modifiers.ctrl || modifiers.command)
                            && let Some(link) = self.link_under(metrics, *pos)
                        {
                            ui.ctx().open_url(egui::OpenUrl::new_tab(link.uri));
                            self.link_press = true;
                            suppress_local = true;
                            continue;
                        }
                        let (col, row) = metrics.mouse_cell(*pos);
                        let mode = *self.term.mode();
                        let off = self.term.grid().display_offset();
                        let owner = crate::input::mouse_press_owner(modifiers.shift, off, mode);
                        let cap = crate::input::MouseCapture {
                            button: btn,
                            owner,
                            mode: crate::input::freeze_mouse_mode(mode),
                            button_code: btn.code(),
                            last_col: col,
                            last_row: row,
                            last_mods: mod_bits,
                            press_sent: false,
                        };
                        if owner == crate::input::MouseOwner::Application {
                            suppress_local = true;
                            let mut c = cap;
                            if let Some(b) = crate::input::mouse_app_event(
                                &mut c,
                                crate::input::MouseEventKind::Press,
                                col,
                                row,
                                mod_bits,
                            ) {
                                self.send(&b);
                            }
                            // Store even when press_sent is false so release
                            // clears the slot without fabricating a button-up.
                            self.mouse_captures[slot] = Some(c);
                        } else {
                            self.mouse_captures[slot] = Some(cap);
                        }
                    } else {
                        // Release: complete matching capture (even outside pane).
                        if let Some(mut cap) = self.mouse_captures[slot].take() {
                            let (col, row) = metrics.mouse_cell(*pos);
                            if cap.owner == crate::input::MouseOwner::Application {
                                suppress_local = true;
                                if let Some(b) = crate::input::mouse_app_event(
                                    &mut cap,
                                    crate::input::MouseEventKind::Release,
                                    col,
                                    row,
                                    mod_bits,
                                ) {
                                    self.send(&b);
                                }
                            }
                        }
                    }
                }
                egui::Event::PointerMoved(pos) => {
                    let live_mods = ui.input(|i| i.modifiers);
                    let mod_bits = crate::input::mouse_mod_bits(live_mods);
                    // Held-button motion for every captured app button.
                    for slot in 0..3 {
                        if let Some(cap) = self.mouse_captures[slot].as_mut() {
                            if cap.owner == crate::input::MouseOwner::Application {
                                suppress_local = true;
                                let (col, row) = metrics.mouse_cell(*pos);
                                if let Some(b) = crate::input::mouse_app_event(
                                    cap,
                                    crate::input::MouseEventKind::Motion,
                                    col,
                                    row,
                                    mod_bits,
                                ) {
                                    self.send(&b);
                                }
                            }
                        }
                    }
                    // 1003 hover: suppress with any capture, history scroll, or
                    // when not over topmost content.
                    let off = self.term.grid().display_offset();
                    let any_cap = self.has_any_mouse_capture();
                    let in_content = content_rect.contains(*pos) && !over_bar(*pos);
                    if crate::input::mouse_hover_allowed(any_cap, off, in_content)
                        && Self::content_is_topmost_at(ui, resp, *pos)
                    {
                        let mode = *self.term.mode();
                        let (col, row) = metrics.mouse_cell(*pos);
                        if let Some(b) = crate::input::mouse_hover_motion(
                            mode,
                            col,
                            row,
                            mod_bits,
                            &mut self.mouse_hover_last,
                        ) {
                            self.send(&b);
                        }
                    }
                }
                egui::Event::PointerGone => {
                    self.mouse_hover_last = None;
                }
                _ => {}
            }
        }

        if self.has_app_mouse_capture() {
            suppress_local = true;
        }
        // A link-opening Ctrl+Click owns the button through its release frame
        // (so the click can't also start or clear a selection). Keyed on the
        // physical button, so a release missed while unfocused still clears it.
        if self.link_press {
            suppress_local = true;
            if !ui.input(|i| i.pointer.primary_down()) {
                self.link_press = false;
            }
        }
        suppress_local
    }

    /// Ctrl+Click opens the link under the pointer — the one piece of
    /// [`Self::handle_mouse`] a disconnected Session keeps, since the hover
    /// still paints the hand cursor and tooltip. Returns true while the link
    /// press owns the button (through its release frame), like there.
    fn ctrl_click_link(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        metrics: &crate::geom::CellMetrics,
        search_bar: Option<egui::Rect>,
    ) -> bool {
        let presses: Vec<egui::Pos2> = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::PointerButton {
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        pos,
                        modifiers,
                    } if modifiers.ctrl || modifiers.command => Some(*pos),
                    _ => None,
                })
                .collect()
        });
        for pos in presses {
            if resp.rect.contains(pos)
                && search_bar.is_none_or(|b| !b.contains(pos))
                && Self::content_is_topmost_at(ui, resp, pos)
                && let Some(link) = self.link_under(metrics, pos)
            {
                ui.ctx().open_url(egui::OpenUrl::new_tab(link.uri));
                self.link_press = true;
            }
        }
        if !self.link_press {
            return false;
        }
        if !ui.input(|i| i.pointer.primary_down()) {
            self.link_press = false;
        }
        true
    }

    /// Navigation / Esc / Ctrl+F while search is open. Text editing is owned by
    /// the focused TextEdit in `paint_search_bar` (so WM leader stays dormant).
    /// Does **not** tick the search model — one shared tick runs in `show`.
    fn handle_search_keys(&mut self, ui: &mut egui::Ui) {
        let mut close = false;
        let mut confirm = false;
        let mut reedit = false;

        let events: Vec<egui::Event> = ui.input(|i| i.events.clone());
        let phase = self.search.phase();

        for ev in &events {
            match ev {
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                } => close = true,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if phase == crate::search::SearchPhase::Editing {
                        confirm = true;
                    } else if modifiers.shift {
                        self.search.apply(crate::search::SearchCmd::Prev);
                    } else {
                        self.search.apply(crate::search::SearchCmd::Next);
                    }
                }
                egui::Event::Key {
                    key: egui::Key::N,
                    pressed: true,
                    modifiers,
                    ..
                } if phase == crate::search::SearchPhase::Navigating
                    && !modifiers.ctrl
                    && !modifiers.command
                    && !modifiers.alt =>
                {
                    if modifiers.shift {
                        self.search.apply(crate::search::SearchCmd::Prev);
                    } else {
                        self.search.apply(crate::search::SearchCmd::Next);
                    }
                }
                egui::Event::Key {
                    key: egui::Key::F,
                    pressed: true,
                    modifiers,
                    ..
                } if (modifiers.ctrl || modifiers.command)
                    && !modifiers.shift
                    && !modifiers.alt =>
                {
                    reedit = true;
                }
                _ => {}
            }
        }

        if close {
            self.search.apply(crate::search::SearchCmd::Close);
            return;
        }
        if reedit {
            self.search.apply(crate::search::SearchCmd::Open);
            self.search.apply(crate::search::SearchCmd::Edit);
            self.search_focus_request = true;
        }
        if confirm {
            self.search.apply(crate::search::SearchCmd::Confirm);
        }
    }

    /// Render the terminal into `rect`. Reads keyboard if `active`.
    /// `resp` is the content-area interaction from the window manager (used for
    /// mouse text selection and right-click paste).
    /// Keep an *inactive* (un-rendered) tab's PTY alive: drain the reader channel
    /// into the grid and answer any pending device queries (e.g. the startup DSR
    /// `ESC[6n`). The reader thread runs independently of rendering, so this only
    /// needs to advance the parser — without resizing, drawing, or reading input.
    /// Called every frame for tabs that are not the active tab so a backgrounded
    /// shell never hangs on a query and keeps producing output.
    pub fn keepalive(&mut self) {
        // Hidden/minimized tabs never run `show`, so cancel any stuck button here.
        self.cancel_all_mouse_captures();
        self.pump();
    }

    /// Whether scrollback search is open on this session (for WM focus checks).
    pub fn search_is_open(&self) -> bool {
        self.search.is_open()
    }

    /// Whether keys belong to the child process rather than a local UI overlay.
    pub fn owns_terminal_keyboard(&self) -> bool {
        !self.search.is_open() && self.pending_paste.is_none()
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        active: bool,
        resp: &egui::Response,
    ) {
        // Live theme for this pane's own color refs (`th`) and the grid-resolver
        // palette (`gc`). Owned values, so holding them across `ui`/`self`
        // mutable borrows below is fine.
        let th = crate::theme::live(ui.ctx());
        let gc = GridColors::from_theme(&th);
        let font_px = font_size(ui.ctx());
        // Metrics probe must use the same regular terminal face as painted glyphs.
        let font = crate::terminal_font::font_id(font_px, false, false);
        let probe = ui
            .painter()
            .layout_no_wrap("M".to_string(), font.clone(), th.fg);
        let cw = probe.rect.width().max(1.0);
        let rh = probe.rect.height().max(1.0);
        // A dead Remote Session gives its bottom strip to the disconnect bar,
        // so the grid shrinks instead of the bar covering ssh's last words. A
        // Win too short for both shows only the bar.
        let disconnected = self.disconnected();
        let bar_h = disconnect_bar_height(ui);
        let (rect, bar) = if disconnected && rect.height() >= bar_h + rh {
            let (grid, bar) = rect.split_top_bottom_at_y(rect.max.y - bar_h);
            (grid, Some(bar))
        } else {
            (rect, disconnected.then_some(rect))
        };
        if disconnected {
            // A held multi-line paste has nowhere to go now.
            self.pending_paste = None;
        }
        // The bar is a button too: a click reconnects, focused or not.
        let bar_resp = bar.map(|b| {
            ui.interact(
                b,
                resp.id.with(("foreman_disconnect_bar", self.term_id)),
                egui::Sense::click(),
            )
        });
        if let Some(r) = &bar_resp {
            if r.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if r.clicked() {
                self.reconnect_requested = true;
                ui.ctx().request_repaint();
            }
        }
        // A held Remote Session gives its bottom strip to the held cue the
        // same way. Its action is read before the grid is sized, so the frame
        // the hold opens (hook event, settle, click) shows no cue and the
        // full grid. A Win too short for both shows only the agent.
        // It shows only once the hold has lasted `HELD_CUE_AFTER`: every
        // launch of a hooked Claude holds for a moment, and a cue then would
        // resize the PTY twice while Claude draws its startup screen.
        let mut cue = None;
        let cue_in = if disconnected {
            None
        } else {
            self.held_cue_in(std::time::Instant::now())
        };
        if let Some(wait) = cue_in.filter(|w| !w.is_zero()) {
            ui.ctx().request_repaint_after(wait);
        }
        if cue_in.is_some_and(|w| w.is_zero()) && rect.height() >= bar_h + rh {
            let strip = rect.with_min_y(rect.max.y - bar_h);
            let agent = crate::remote::program_agent(self.dispatched()).map(|p| p.agent);
            let c = HeldCue::layout(ui, strip, agent, &th);
            let r = ui
                .interact(
                    c.hit_rect,
                    resp.id.with(("foreman_held_cue", self.term_id)),
                    HELD_CUE_SENSE,
                )
                // Built only while its tooltip shows, not every cue frame.
                .on_hover_ui(|ui| {
                    ui.label(held_cue_tooltip(agent));
                });
            if r.clicked() {
                self.release_chat_hold();
                ui.ctx().request_repaint();
            } else {
                if r.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                cue = Some((c, r.hovered()));
            }
        }
        // The cue's strip is not grid: no press there reaches the agent or
        // starts a selection, like the search bar.
        let cue_bar = cue.as_ref().map(|(c, _)| c.bar);
        let rect = match &cue {
            Some((c, _)) => rect.with_max_y(c.bar.min.y),
            None => rect,
        };
        let cols = ((rect.width() / cw).floor() as usize).clamp(2, 600);
        let rows = ((rect.height() / rh).floor() as usize).clamp(1, 300);
        self.resize(cols, rows);
        self.pump();
        // A keyboard-focused session needs no attention routing — the Bell is
        // suppressed while attended (after pump, so a BEL parsed this frame in
        // the focused pane never flickers the chrome for one frame).
        if active {
            self.clear_bell();
            self.agent_state.clear_finished();
        }
        let metrics = crate::geom::CellMetrics::new(rect, cw, rh, cols, rows);
        let search_was_open = self.search.is_open();
        // Shared bar geometry for mouse hit-testing and paint (before paint).
        let search_bar = if search_was_open {
            Some(crate::search::search_bar_rect(rect))
        } else {
            None
        };

        // OS/window focus loss: synthesize button-ups so TUIs are not stuck.
        // Also block new presses from raw events later in this same frame.
        let viewport_focused = ui.input(|i| i.viewport().focused).unwrap_or(true);
        let mut block_new_presses = false;
        if !viewport_focused {
            self.cancel_all_mouse_captures();
            block_new_presses = true;
        }

        // Cancel app-mouse capture when this pane becomes inactive/hidden.
        if !active {
            self.cancel_all_mouse_captures();
            // Surrender TextEdit focus while hidden; keep query/results.
        }

        // A pending multi-line paste owns this pane's mouse/keyboard input —
        // it must resolve (Paste/Cancel) before any of it reaches the shell.
        let paste_pending = self.pending_paste.is_some();
        if active && !paste_pending {
            // Disconnected: a bare, fresh Enter reconnects (a held one at the
            // moment ssh died must not reconnect and then submit an empty
            // password). While search is open, its keys come first: Esc
            // closes it, and only then does Enter mean reconnect.
            if disconnected && !search_was_open && ui.input(|i| bare_enter_pressed(&i.events)) {
                self.reconnect_requested = true;
                ui.ctx().request_repaint();
            }
            // --- Mouse: raw events before selection (press must be immediate) ---
            // Disconnected: no app owns the mouse any more, so every gesture
            // is local (selection, copy-on-select, the thumb).
            let suppress_local = if disconnected {
                self.cancel_all_mouse_captures();
                self.ctrl_click_link(ui, resp, &metrics, search_bar)
            } else {
                self.handle_mouse(
                    ui,
                    resp,
                    &metrics,
                    search_was_open,
                    &[search_bar, cue_bar],
                    block_new_presses,
                )
            };

            // Local selection allowed when not app-owned, including while search
            // is open — but never when the pointer is over the search bar.
            let over_chrome = |p: egui::Pos2| {
                [search_bar, cue_bar]
                    .iter()
                    .flatten()
                    .any(|b| b.contains(p))
            };
            // A gesture that began on a bar stays off the grid after it moves
            // (egui reports a drag start where the pointer is by then) and
            // through the frame it is released on.
            let (over, pressed, settled) = ui.input(|i| {
                let p = &i.pointer;
                (
                    p.interact_pos().is_some_and(over_chrome),
                    p.press_origin().is_some_and(over_chrome),
                    !p.primary_down() && !p.primary_released(),
                )
            });
            if pressed {
                self.press_on_bar = true;
            } else if settled || ui.input(|i| i.pointer.primary_pressed()) {
                self.press_on_bar = false;
            }
            let pointer_over_bar = over || self.press_on_bar;
            // Scrollback thumb drag. Claimed BEFORE local selection, which
            // otherwise swallows every primary drag on the pane. Gated on
            // `!suppress_local` so an app that owns the mouse still wins — the
            // same rule the rest of the pane follows, and alt-screen TUIs have
            // no history so no thumb exists there anyway.
            let hist = self.term.grid().history_size();
            if !suppress_local && !pointer_over_bar && hist > 0 {
                let track = metrics.rect();
                let rows = metrics.rows();
                let off = self.term.grid().display_offset() as i32;
                let band = crate::geom::thumb_track_rect(track);

                // Engage on the PRESS, not on `drag_started` — that only fires
                // once the pointer has moved past a threshold, so a plain click
                // on the track would sit there doing nothing until you jiggled.
                if ui.input(|i| i.pointer.primary_pressed())
                    && let Some(p) = resp.interact_pointer_pos()
                    && band.contains(p)
                {
                    let hit = crate::geom::thumb_hit_rect(track, rows, hist, off);
                    // On the thumb: keep the grab point. On bare track: centre
                    // the thumb under the cursor, then behave as if grabbed
                    // there, so click-then-drag is one continuous gesture.
                    self.thumb_drag = Some(if hit.contains(p) {
                        p.y - hit.min.y
                    } else {
                        hit.height() / 2.0
                    });
                }

                if let Some(anchor) = self.thumb_drag
                    && let Some(p) = resp.interact_pointer_pos()
                {
                    let want = crate::geom::offset_for_thumb_top(track, rows, hist, p.y - anchor);
                    if want != off {
                        self.term.scroll_display(Scroll::Delta(want - off));
                    }
                }
            }
            // Read BEFORE releasing the drag: the frame the button comes up is
            // still the thumb's, or `selection_finished` below fires on it and
            // ends a selection the user never started.
            let thumb_dragging = self.thumb_drag.is_some();
            // Release on the physical button, not on `is_pointer_button_down_on`
            // — the pointer routinely leaves the pane mid-drag, and a thumb drag
            // has to survive that.
            if thumb_dragging && !ui.input(|i| i.pointer.primary_down()) {
                self.thumb_drag = None;
            }

            if !suppress_local && !pointer_over_bar && !thumb_dragging {
                // Local selection — primary button only (middle/right never start it).
                let primary = ui.input(|i| i.pointer.button_down(egui::PointerButton::Primary))
                    || resp.dragged_by(egui::PointerButton::Primary)
                    || resp.drag_started_by(egui::PointerButton::Primary)
                    || resp.clicked_by(egui::PointerButton::Primary)
                    || resp.double_clicked_by(egui::PointerButton::Primary)
                    || resp.triple_clicked_by(egui::PointerButton::Primary);
                if primary {
                    if resp.triple_clicked_by(egui::PointerButton::Primary) {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if !over_chrome(p) {
                                let (point, side) = self.sel_point(&metrics, p);
                                self.term.selection =
                                    Some(Selection::new(SelectionType::Lines, point, side));
                            }
                        }
                    } else if resp.double_clicked_by(egui::PointerButton::Primary) {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if !over_chrome(p) {
                                let (point, side) = self.sel_point(&metrics, p);
                                self.term.selection =
                                    Some(Selection::new(SelectionType::Semantic, point, side));
                            }
                        }
                    } else if resp.drag_started_by(egui::PointerButton::Primary) {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if !over_chrome(p) {
                                let (point, side) = self.sel_point(&metrics, p);
                                self.term.selection =
                                    Some(Selection::new(SelectionType::Simple, point, side));
                            }
                        }
                    } else if resp.dragged_by(egui::PointerButton::Primary) {
                        if let Some(p) = resp.interact_pointer_pos() {
                            let (point, side) = self.sel_point(&metrics, p);
                            if let Some(sel) = self.term.selection.as_mut() {
                                sel.update(point, side);
                            }
                        }
                    } else if resp.clicked_by(egui::PointerButton::Primary) {
                        if let Some(p) = resp.interact_pointer_pos() {
                            if !over_chrome(p) {
                                self.term.selection = None;
                            }
                        } else {
                            self.term.selection = None;
                        }
                    }
                }
                // Copy-on-select: mirror the explicit-copy path the instant a
                // selection gesture finishes (mouse released, or the click that
                // completes a double/triple-click selection), when enabled.
                let selection_finished = resp.drag_stopped_by(egui::PointerButton::Primary)
                    || resp.double_clicked_by(egui::PointerButton::Primary)
                    || resp.triple_clicked_by(egui::PointerButton::Primary);
                if selection_finished && crate::config::live(ui.ctx()).copy_on_select {
                    self.copy_selection(ui);
                }
                // Secondary click over the search bar must not paste into the PTY.
                if resp.secondary_clicked() && !disconnected {
                    let paste_ok = resp.interact_pointer_pos().is_none_or(|p| !over_chrome(p));
                    if paste_ok {
                        if let Some(txt) = read_clipboard().filter(|t| !t.is_empty()) {
                            self.request_paste(txt, ui);
                        }
                    }
                }
            }

            // Keyboard: search owns input when open at frame start.
            if search_was_open {
                self.handle_search_keys(ui);
            } else {
                self.read_input(ui);
                // read_input may have set open_search via process_input side channel —
                // handled inside read_input.
            }
        }

        // One shared search model tick per UI frame while open.
        if self.search.is_open() {
            let search_gen = crate::search::SearchGen {
                content_gen: self.content_gen,
                cols: self.cols,
                rows: self.rows,
            };
            let off = self.term.grid().display_offset();
            self.search
                .tick(&mut self.term, search_gen, off, std::time::Instant::now());
            // Only repaint while scan/seek/quiescence still has work.
            if self.search.needs_repaint {
                ui.ctx().request_repaint();
            }
        }

        // Mouse-wheel (works whenever the pane is hovered). On the alternate
        // screen / under mouse reporting, foreman's own scrollback is empty, so
        // the wheel is forwarded to the app (mouse events or arrow keys) via the
        // pure `input::wheel_input` seam; otherwise it scrolls local scrollback.
        if resp.hovered() {
            // egui delivers a wheel notch as smoothed per-frame fractions. Rounding
            // each frame both drops gentle scrolls (→0) and over-emits fast ones, so
            // accumulate the sub-line remainder and emit only whole lines.
            let (dy, ctrl) = ui.input(|i| {
                (
                    i.smooth_scroll_delta.y,
                    i.modifiers.ctrl || i.modifiers.command,
                )
            });
            if ctrl && dy != 0.0 {
                // Ctrl+Scroll zooms the GLOBAL terminal font instead of scrolling.
                // Same notch unit as scroll (`WHEEL_NOTCH_PX`); the wheel is fully
                // consumed here so it neither moves scrollback nor reaches the app.
                let (steps, rem) =
                    crate::input::wheel_steps(self.zoom_accum, dy, crate::input::WHEEL_NOTCH_PX);
                self.zoom_accum = rem;
                if steps != 0.0 {
                    let step_size = crate::config::live(ui.ctx()).zoom_step;
                    let next = crate::input::zoom_step(font_size(ui.ctx()), steps, step_size);
                    set_font_size(ui.ctx(), next);
                }
            } else if dy != 0.0 {
                // Accumulate whole physical notches (not row-height lines) so
                // scroll speed is independent of font zoom (issue #8).
                let (steps, rem) =
                    crate::input::wheel_steps(self.scroll_accum, dy, crate::input::WHEEL_NOTCH_PX);
                self.scroll_accum = rem;
                let notches = steps as i32;
                let lines_per_notch = crate::config::live(ui.ctx()).scroll_speed;
                if notches != 0 {
                    // Search open or disconnected: wheel is always local
                    // history scroll (nothing may reach the PTY).
                    if self.search.is_open() || disconnected {
                        let lines = (notches as f32 * lines_per_notch).round() as i32;
                        self.term
                            .scroll_display(alacritty_terminal::grid::Scroll::Delta(lines));
                    } else {
                        // pointer → 1-based viewport cell (mouse-protocol order)
                        let (col, row) = match resp.hover_pos() {
                            Some(p) => metrics.mouse_cell(p),
                            None => (1, 1),
                        };
                        let mode = *self.term.mode();
                        let action =
                            crate::input::wheel_input(notches, mode, col, row, lines_per_notch);
                        // Hover is the gate (we're inside `resp.hovered()`). Pty
                        // wheel is navigation under the pointer (SGR / arrows), not
                        // typed input — so it is not focus-gated (issue #7). Keyboard
                        // remains focus-gated in `read_input` above.
                        match crate::input::wheel_action_for_hover(action, active) {
                            crate::input::WheelAction::Pty(b) => self.send(&b),
                            crate::input::WheelAction::Scrollback(s) => {
                                self.term.scroll_display(s);
                            }
                        }
                    }
                }
            }
        }

        // Link under the pointer (OSC 8 or plain URL): underlined on hover,
        // hand cursor while Ctrl is held (Ctrl+Click opens it — handle_mouse).
        let hovered_link = if paste_pending {
            None
        } else {
            resp.hover_pos()
                .filter(|p| search_bar.is_none_or(|b| !b.contains(*p)))
                .and_then(|p| self.link_under(&metrics, p))
        };
        if let Some(link) = &hovered_link {
            if ui.input(|i| i.modifiers.ctrl || i.modifiers.command) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            // OSC 8 text can say anything; show where it really goes.
            if link.kind == crate::hyperlink::LinkKind::Osc8 {
                resp.show_tooltip_text(format!("{}\nCtrl+Click to open", link.uri));
            }
        }

        let (cur_line, cur_col, cur_shape) = {
            let cursor = self.term.renderable_content().cursor;
            (cursor.point.line.0, cursor.point.column.0, cursor.shape)
        };
        // The caret is the model cursor, drawn where the grid says it is —
        // no debouncing (see `crate::caret` module docs for why the old gate
        // was retired). Unfocused panes show a hollow full-cell outline
        // (Alacritty/Kitty/Ghostty convention), so force Block for the rect.
        let mut cursor_draw = crate::caret::draw(cur_line, cur_col, cur_shape);
        if !active && let crate::caret::CursorDraw::At { shape, .. } = &mut cursor_draw {
            *shape = alacritty_terminal::vte::ansi::CursorShape::Block;
        }

        // Selection range in viewport coords: the ONE `term.selection` feeds both
        // the copy text (`selection_to_string`) and this highlight range.
        // `to_range` returns ordered buffer coords clamped to the live grid; the
        // cull maps them onto the visible viewport.
        let sel = self
            .term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&self.term))
            .and_then(|r| {
                let grid = self.term.grid();
                sel_viewport_range(
                    r,
                    grid.display_offset(),
                    grid.screen_lines(),
                    grid.columns(),
                )
            });

        let overlays = crate::frame::overlays(self.term.grid(), &metrics, sel, cursor_draw);

        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, egui::CornerRadius::ZERO, th.bg);

        // Grid-locked mono paint — Strategy P: one galley per non-blank placement,
        // blit pos from live cell_rect (not free-flow advances; not cached Pos2).
        // Item list rebuilt when content/scroll/dims/font change; cache hit
        // re-blits only (0 layout_*). Scroll misses reuse MonoGalleyAtlas
        // (0 layout_* if the alphabet is already shaped). Blank galleys skipped;
        // non-default SGR bg rects cached for all cells incl. spaces.
        // Selection + caret are overlays (below), so they never invalidate this.
        let key = MonoPaintKey {
            content_gen: self.content_gen,
            off: self.term.grid().display_offset(),
            cols: self.cols,
            rows: self.rows,
            font_bits: font_px.to_bits(),
            colors: gc,
        };
        // Plan only on miss so cache hits stay free of plan_paint + layout_*.
        // Built before borrowing mono_paint mutably (self.term vs cache).
        // emoji_sites are stored with the mono key so hits still stamp without
        // replan; atlas fill never changes this key (separate texture cache).
        let plan = match &self.mono_paint {
            Some(c) if c.key == key => None,
            _ => Some(crate::frame::plan_paint(self.term.grid(), &metrics, &gc)),
        };
        let (items, bgs, emoji_sites) = {
            let cache = self.mono_paint.get_or_insert_with(MonoPaintCache::empty);
            cache.get_or_rebuild(key, |atlas| {
                let plan = plan.expect("rebuild closure only runs on cache miss");
                let mut layout = |ch: char, st: GlyphStyle| {
                    note_layout_call();
                    let line = |on: bool| {
                        if on {
                            egui::Stroke::new(1.0, st.fg)
                        } else {
                            egui::Stroke::NONE
                        }
                    };
                    let mut job = LayoutJob::default();
                    job.wrap.max_width = f32::INFINITY;
                    // Cell SGR bg paints via the MonoBg rect pass (incl. blank cells);
                    // keep TextFormat background transparent so we don't double-fill.
                    job.append(
                        &ch.to_string(),
                        0.0,
                        egui::TextFormat {
                            font_id: crate::terminal_font::font_id(font_px, st.bold, st.italic),
                            color: st.fg,
                            background: egui::Color32::TRANSPARENT,
                            underline: line(st.underline),
                            strikethrough: line(st.strikethrough),
                            // Real italic face — do not also shear the mesh.
                            italics: false,
                            ..Default::default()
                        },
                    );
                    painter.layout_job(job)
                };
                let (items, bgs) = mono_paint_items(&plan, atlas, key.font_bits, &mut layout);
                (items, bgs, plan.emoji_sites)
            })
        };
        for bg in bgs.iter() {
            let end_col = bg.col + (bg.width_cells as usize).saturating_sub(1);
            painter.rect_filled(
                metrics.span_rect(bg.row, bg.col, end_col),
                egui::CornerRadius::ZERO,
                bg.color,
            );
        }

        // Color emoji stamps — resolve textures first so successful stamps can
        // suppress mono blit (mono outlines overhang the cell and fringe the
        // stamp). Fail-open: atlas None keeps mono. Separate texture cache;
        // never rebuilds mono on atlas hit/miss.
        let emoji_px = font_px.round().max(1.0) as u32;
        retain_emoji_textures_at_px(&mut self.emoji_textures, emoji_px);
        let mut stamp_ready: Vec<(&crate::frame::EmojiSite, egui::TextureHandle)> = Vec::new();
        if !emoji_sites.is_empty() {
            for site in emoji_sites.iter() {
                let tex = match self.emoji_textures.get(&(site.ch, emoji_px)) {
                    Some(t) => Some(t.clone()),
                    None => match self.emoji_raster.color_glyph(site.ch, emoji_px) {
                        Some(g) => {
                            let img = egui::ColorImage::from_rgba_unmultiplied(
                                [g.w as usize, g.h as usize],
                                &g.rgba,
                            );
                            // Nearest: color emoji are small bitmaps; linear
                            // stretch fringes alpha edges against the cell bg.
                            let t = ui.ctx().load_texture(
                                format!("emoji_{}_{}", site.ch as u32, emoji_px),
                                img,
                                egui::TextureOptions::NEAREST,
                            );
                            self.emoji_textures.insert((site.ch, emoji_px), t.clone());
                            Some(t)
                        }
                        None => None,
                    },
                };
                if let Some(tex) = tex {
                    stamp_ready.push((site, tex));
                }
            }
        }
        let stamped: std::collections::HashSet<(usize, usize)> =
            stamp_ready.iter().map(|(s, _)| (s.row, s.col)).collect();

        for g in items.iter() {
            if stamped.contains(&(g.row, g.col)) {
                continue; // color stamp covers this cell; mono would fringe
            }
            // Unstamped EP emoji fall through here on purpose: mono tofu is
            // the fail-open when the color raster has no glyph.
            painter.galley(metrics.cell_rect(g.row, g.col).min, g.galley.clone(), th.fg);
        }

        if !stamp_ready.is_empty() {
            let off = self.term.grid().display_offset() as i32;
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            for (site, tex) in &stamp_ready {
                let cell = &self.term.grid()[Line(site.row as i32 - off)][Column(site.col)];
                let style = glyph_style(cell.flags, cell.fg, cell.bg, &gc);
                let bg = style.bg.unwrap_or(th.bg);
                let end_col = site.col + (site.width_cells as usize).saturating_sub(1);
                let span = metrics.span_rect(site.row, site.col, end_col);
                // Cell bg underlay (clears mono hole + transparent stamp corners).
                painter.rect_filled(span, egui::CornerRadius::ZERO, bg);
                // Aspect-fit inside the span — stretch-to-fill squashes DWrite
                // padding into soft fringes.
                let size = tex.size_vec2();
                let fit = emoji_stamp_fit_rect(span, size.x, size.y);
                painter.image(tex.id(), fit, uv, egui::Color32::WHITE);
            }
        }

        // Kitty graphics overlay — images are pure overlay; the grid stays
        // text (spec: docs/superpowers/specs/2026-07-02-terminal-image-support-design.md).
        // Drop textures whose image data is gone (deleted/evicted). Runs even
        // when no placements are live — a delete of the LAST image must still
        // release its texture (the paint block below is skipped entirely then).
        if !self.textures.is_empty() {
            self.textures.retain(|id, _| self.graphics.has_image(*id));
        }
        if self.graphics.active() {
            let (alt, hist, off, lines) = {
                let g = self.term.grid();
                (
                    self.term.mode().contains(TermMode::ALT_SCREEN),
                    g.history_size(),
                    g.display_offset(),
                    g.screen_lines(),
                )
            };
            let vv = crate::graphics::ViewportView {
                alt_screen: alt,
                history_size: hist,
                display_offset: off,
                screen_lines: lines,
            };
            for p in self.graphics.visible(&vv) {
                let tex = match self.textures.get(&p.id) {
                    Some((g, t)) if *g == p.r#gen => t.clone(), // cheap Arc clone
                    _ => {
                        let img = egui::ColorImage::from_rgba_unmultiplied(
                            [p.w as usize, p.h as usize],
                            p.rgba,
                        );
                        let t = ui.ctx().load_texture(
                            format!("kittyimg{}", p.id),
                            img,
                            egui::TextureOptions::LINEAR,
                        );
                        self.textures.insert(p.id, (p.r#gen, t.clone()));
                        t
                    }
                };
                // c/r from the client when given (pets always sends them);
                // otherwise derive the cell span from pixel size.
                let cols_f = if p.cols > 0 {
                    p.cols as f32
                } else {
                    (p.w as f32 / cw).ceil().max(1.0)
                };
                let rows_f = if p.rows > 0 {
                    p.rows as f32
                } else {
                    (p.h as f32 / rh).ceil().max(1.0)
                };
                let min = egui::pos2(
                    rect.min.x + p.col as f32 * cw,
                    rect.min.y + p.line as f32 * rh,
                );
                let img_rect = egui::Rect::from_min_size(min, egui::vec2(cols_f * cw, rows_f * rh));
                painter.image(
                    tex.id(),
                    img_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }

        if let Some(link) = &hovered_link {
            let g = self.term.grid();
            let spans = crate::hyperlink::viewport_spans(
                link,
                g.display_offset(),
                g.screen_lines(),
                g.columns(),
            );
            for (row, c0, c1) in spans {
                let r = metrics.span_rect(row, c0, c1);
                let y = r.max.y - 1.0;
                painter.line_segment(
                    [egui::pos2(r.min.x, y), egui::pos2(r.max.x, y)],
                    egui::Stroke::new(1.0, th.fg),
                );
            }
        }

        // Search highlights (ordinary then current), then selection, then caret.
        // Overlays only — never invalidate mono galley cache.
        if self.search.is_open() {
            let view = self.search.view();
            let off = self.term.grid().display_offset();
            let sl = self.term.grid().screen_lines();
            let gc = self.term.grid().columns();
            for m in &view.visible {
                if let Some(r) = crate::search::match_viewport_range(m, off, sl, gc) {
                    let is_cur = view.focused.as_ref() == Some(m);
                    if is_cur {
                        continue; // paint current second
                    }
                    for row in r.start.0..=r.end.0 {
                        let c0 = if row == r.start.0 { r.start.1 } else { 0 };
                        let c1 = if row == r.end.0 {
                            r.end.1
                        } else {
                            gc.saturating_sub(1)
                        };
                        painter.rect_filled(
                            metrics.span_rect(row, c0, c1),
                            egui::CornerRadius::ZERO,
                            th.search_match,
                        );
                    }
                }
            }
            if let Some(cur) = &view.focused {
                if let Some(r) = crate::search::match_viewport_range(cur, off, sl, gc) {
                    for row in r.start.0..=r.end.0 {
                        let c0 = if row == r.start.0 { r.start.1 } else { 0 };
                        let c1 = if row == r.end.0 {
                            r.end.1
                        } else {
                            gc.saturating_sub(1)
                        };
                        painter.rect_filled(
                            metrics.span_rect(row, c0, c1),
                            egui::CornerRadius::ZERO,
                            th.search_current,
                        );
                    }
                }
            }
        }

        for r in &overlays.highlights {
            painter.rect_filled(*r, egui::CornerRadius::ZERO, th.selection);
        }

        // caret — hidden while search owns input. Focused pane: filled rect;
        // unfocused: hollow outline at the cursor cell.
        if !self.search.is_open()
            && let Some(r) = overlays.caret
        {
            if active {
                painter.rect_filled(r, egui::CornerRadius::ZERO, th.caret);
            } else {
                painter.rect_stroke(
                    r,
                    egui::CornerRadius::ZERO,
                    egui::Stroke::new(1.0, th.caret),
                    egui::StrokeKind::Inside,
                );
            }
        }

        // Dim unfocused panes: a soft scrim over the grid+caret so the
        // focused pane reads clearly amid several visible siblings. Painted
        // before the scrollback thumb/search bar so those stay full brightness.
        if !active && crate::config::live(ui.ctx()).dim_unfocused {
            painter.rect_filled(rect, egui::CornerRadius::ZERO, th.dim_unfocused);
        }

        // Scrollback indicator: thin right-edge thumb, present only when the
        // pane has history. Solid while "held" — pointer in the track band, a
        // live drag, or the offset moved — then fading to a floor: dim while
        // scrolled back (the only sign you are not at the live prompt), gone at
        // the bottom, where there is nothing to say.
        if let Some(r) = overlays.thumb {
            let band = crate::geom::thumb_track_rect(metrics.rect());
            let in_band = ui.input(|i| i.pointer.hover_pos().is_some_and(|p| band.contains(p)));
            let off_now = self.term.grid().display_offset() as i32;
            let scrolled = off_now != self.thumb_last_off;
            self.thumb_last_off = off_now;
            if in_band || self.thumb_drag.is_some() || scrolled {
                self.thumb_seen = Some(std::time::Instant::now());
            }

            let idle = self
                .thumb_seen
                .map_or(f64::MAX, |t| t.elapsed().as_secs_f64());
            // Faint-but-present whenever there's something to say: you're not at
            // the live prompt, OR the pointer is in this pane at all. The latter
            // is what keeps the thumb discoverable — without it, hovering a
            // terminal shows nothing until you happen to reach for the edge.
            let floor = if overlays.scrolled_back || resp.hovered() {
                crate::theme::THUMB_DIM_FLOOR
            } else {
                0.0
            };
            let alpha = crate::theme::thumb_alpha(idle, floor);
            if alpha > 0.0 {
                // Widen while held so it reads as grabbable. Hover is tested
                // against the band rather than the bar, so it fattens as you
                // approach it, not only once you are dead on the 4px line.
                let hot = self.thumb_drag.is_some() || in_band;
                let r = if hot {
                    crate::geom::thumb_hot_rect(r)
                } else {
                    r
                };
                painter.rect_filled(
                    r,
                    egui::CornerRadius::same(2),
                    th.scroll_thumb.gamma_multiply(alpha),
                );
            }
            // Animation frames ONLY while the fade is in flight. The idle
            // cadence is 100ms (main.rs), which would render this as ~3 visible
            // steps; 30ms matches the bell pulse in panel.rs. Once settled we
            // stop asking, so an idle foreman costs exactly what it did before.
            if !crate::theme::thumb_settled(idle) {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(30));
            }
        }

        // Search bar last inside this pane's draw order (not a global layer).
        // Only the active session keeps the TextEdit focused so a hidden tab
        // cannot steal keyboard input.
        if self.search.is_open() {
            self.paint_search_bar(ui, rect, active);
        }

        if let Some(bar) = bar {
            let hovered = bar_resp.as_ref().is_some_and(|r| r.hovered());
            paint_disconnect_bar(ui, bar, self.disconnect_text(), active, hovered, &th);
        }
        if let Some((c, hovered)) = &cue {
            c.paint(ui, *hovered, &th);
        }

        // Multi-line-paste confirm, last so it draws on top of everything else
        // in this pane. Scoped to this Session's own `rect` — never leaks to
        // another terminal's pane.
        if active && paste_pending {
            if let Some(text) = self.pending_paste.clone() {
                self.show_paste_confirm(ui, rect, text);
            }
        }
    }

    fn paint_search_bar(&mut self, ui: &mut egui::Ui, content: egui::Rect, active: bool) {
        let th = crate::theme::live(ui.ctx());
        let view = self.search.view();
        let bar = crate::search::search_bar_rect(content);
        let painter = ui.painter_at(content);
        painter.rect_filled(bar, egui::CornerRadius::same(4), th.search_bar_bg);
        painter.rect_stroke(
            bar,
            egui::CornerRadius::same(4),
            egui::Stroke::new(1.0, th.search_bar_border),
            egui::StrokeKind::Inside,
        );

        let total_s = if view.total_capped {
            format!("{}+", crate::search::COUNT_CAP)
        } else if view.scanning {
            format!("{}…", view.total)
        } else {
            view.total.to_string()
        };
        let cur_s = view
            .current
            .map(|c| c.to_string())
            .unwrap_or_else(|| "–".into());
        let status = if view.invalid_regex {
            "invalid regex".to_string()
        } else if view.query.is_empty() {
            "type to search".to_string()
        } else {
            format!("{cur_s} / {total_s}")
        };
        let status_color = if view.invalid_regex {
            th.search_error
        } else {
            th.dim
        };

        // Focused TextEdit owns keyboard (blocks WM leader via focused().is_some()).
        // While Navigating, keep the same Id focused but non-interactive so n/N
        // never mutate the query and leader chords stay dormant.
        let edit_id = egui::Id::new(("foreman_term_search", self.term_id));
        let mut query = self.search.query().to_string();
        let editing = view.phase == crate::search::SearchPhase::Editing;
        let inner = bar.shrink(4.0);
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let te = egui::TextEdit::singleline(&mut query)
            .id(edit_id)
            .desired_width(inner.width() * 0.55)
            .font(egui::TextStyle::Monospace)
            .text_color(th.text)
            .interactive(editing)
            .frame(egui::Frame::NONE);
        let te_resp = child.add(te);
        if active {
            te_resp.request_focus();
            self.search_focus_request = false;
        } else {
            te_resp.surrender_focus();
        }
        if editing && te_resp.changed() {
            self.search.set_query_str(query);
        }
        child.label(egui::RichText::new(format!("  {status}  n/N Esc")).color(status_color));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::index::Line;

    type RecordedWrites = Arc<Mutex<Vec<(Vec<u8>, Option<String>)>>>;

    #[test]
    fn terminal_keyboard_belongs_to_search_and_paste_overlays_when_open() {
        let ctx = egui::Context::default();
        let mut session = Session::spawn_argv(
            &["cmd.exe".into(), "/c".into(), "pause".into()],
            None,
            &[],
            ctx,
        )
        .unwrap();
        assert!(session.owns_terminal_keyboard());
        session.search.apply(crate::search::SearchCmd::Open);
        assert!(!session.owns_terminal_keyboard());
        session.search.apply(crate::search::SearchCmd::Close);
        assert!(session.owns_terminal_keyboard());
        session.pending_paste = Some("two\nlines".into());
        assert!(!session.owns_terminal_keyboard());
        session.pending_paste = None;
        assert!(session.owns_terminal_keyboard());
    }

    /// Ctrl+Click on a URL emits egui's OpenUrl; a plain click does not, and
    /// the link press owns the button (local selection suppressed) through
    /// its release frame only.
    #[test]
    fn ctrl_click_on_a_url_opens_it_and_plain_click_does_not() {
        let ctx = egui::Context::default();
        let mut s = Session::spawn_argv(
            &["cmd.exe".into(), "/c".into(), "pause".into()],
            None,
            &[],
            ctx.clone(),
        )
        .unwrap();
        // Parsed straight into the model; nothing here pumps the PTY, so the
        // child's own output can't land on top of it.
        s.parser.advance(&mut s.term, b"go https://a.io/x now");
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 480.0));
        let metrics = crate::geom::CellMetrics::new(rect, 10.0, 20.0, 80, 24);
        let on_url = egui::pos2(55.0, 10.0); // row 0, col 5
        let frame = |s: &mut Session, pressed: Option<bool>, ctrl: bool| {
            let mut input = egui::RawInput::default();
            input.events.push(egui::Event::PointerMoved(on_url));
            if let Some(pressed) = pressed {
                input.events.push(egui::Event::PointerButton {
                    pos: on_url,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers {
                        ctrl,
                        command: ctrl,
                        ..Default::default()
                    },
                });
            }
            let mut suppress = false;
            let out = ctx.run_ui(input, |ui| {
                let resp = ui.interact(rect, egui::Id::new("pane"), egui::Sense::click_and_drag());
                suppress = s.handle_mouse(ui, &resp, &metrics, false, &[], false);
            });
            let urls: Vec<String> = out
                .platform_output
                .commands
                .into_iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::OpenUrl(u) => Some(u.url),
                    _ => None,
                })
                .collect();
            (urls, suppress)
        };

        frame(&mut s, None, false); // warm-up: layers exist from here on
        assert_eq!(frame(&mut s, Some(true), false).0, Vec::<String>::new());
        frame(&mut s, Some(false), false);

        assert_eq!(
            frame(&mut s, Some(true), true),
            (vec!["https://a.io/x".to_string()], true)
        );
        assert!(s.link_press);
        assert_eq!(frame(&mut s, Some(false), true), (vec![], true));
        assert!(!s.link_press);
        assert_eq!(frame(&mut s, None, false), (vec![], false));
    }

    /// Acceptance for the PSReadLine-side wide-edit fix: drives a REAL
    /// PowerShell spawned exactly as production spawns it (`Session::spawn`,
    /// so the fix args are whatever ship), and proves the three symptoms are
    /// gone: (1) paste survives a wrap, (2) Backspace deletes a WHOLE emoji
    /// (no lone surrogate), (3) Left/Right cross a whole emoji so an edit
    /// after navigating lands where the user aimed.
    #[test]
    #[ignore = "live: drives a real PowerShell through ConPTY"]
    fn live_psreadline_wide_edits_delete_and_cross_whole_emoji() {
        fn pump_for(s: &mut Session, ms: u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        fn press(ctx: &egui::Context, s: &mut Session, key: egui::Key) {
            for pressed in [true, false] {
                let mut ri = egui::RawInput::default();
                ri.events.push(egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::default(),
                });
                let _ = ctx.run_ui(ri, |ui| s.read_input(ui));
            }
            pump_for(s, 700);
        }
        fn screen(s: &mut Session) -> String {
            s.snapshot_text(None).join("\n")
        }

        let ctx = egui::Context::default();
        let mut s = Session::spawn(Shell::PowerShell, None, &[], ctx.clone()).expect("spawn");
        s.resize(40, 20);
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !s.ready() {
            s.pump();
            assert!(std::time::Instant::now() < dl, "PowerShell never ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        pump_for(&mut s, 1200); // let the -Command bindings apply

        // A line long enough to WRAP, with emoji straddling the margin.
        let mut ri = egui::RawInput::default();
        ri.events.push(egui::Event::Paste(
            "\u{1F952}\u{1F923}\u{1F923}\u{1F923} ".repeat(12),
        ));
        let _ = ctx.run_ui(ri, |ui| s.read_input(ui));
        pump_for(&mut s, 1800);

        let t = screen(&mut s);
        assert_eq!(t.matches('\u{FFFD}').count(), 0, "paste corrupted: {t:?}");
        assert_eq!(t.matches('\u{1F923}').count(), 36, "paste lost glyphs");
        assert_eq!(t.matches('\u{1F952}').count(), 12, "paste lost glyphs");

        // (2) Backspace over the trailing space, then over an EMOJI.
        press(&ctx, &mut s, egui::Key::Backspace);
        press(&ctx, &mut s, egui::Key::Backspace);
        let t = screen(&mut s);
        assert_eq!(
            t.matches('\u{FFFD}').count(),
            0,
            "Backspace half-deleted an emoji (lone surrogate): {t:?}"
        );
        assert_eq!(
            t.matches('\u{1F923}').count(),
            35,
            "Backspace must remove exactly one whole emoji: {t:?}"
        );

        // (3) The tail is now `…🥒🤣🤣` with the caret at the end. Two Lefts
        // must cross the two rofls WHOLE, landing exactly after the cucumber —
        // so Backspace removes the CUCUMBER, both rofls survive, and nothing
        // splits. (A unit-based cross would park mid-glyph and produce U+FFFD.)
        press(&ctx, &mut s, egui::Key::ArrowLeft);
        press(&ctx, &mut s, egui::Key::ArrowLeft);
        press(&ctx, &mut s, egui::Key::Backspace);
        let t = screen(&mut s);
        assert_eq!(
            t.matches('\u{FFFD}').count(),
            0,
            "arrow crossing parked mid-glyph and split it: {t:?}"
        );
        assert_eq!(
            t.matches('\u{1F952}').count(),
            11,
            "Backspace after 2 Lefts must remove the whole cucumber: {t:?}"
        );
        assert_eq!(
            t.matches('\u{1F923}').count(),
            35,
            "the two crossed rofls must survive intact: {t:?}"
        );

        // (4) RightArrow is intentionally NOT bound (binding it breaks
        // inline-prediction accept), so it steps one UTF-16 unit and PARKS THE
        // CARET INSIDE the next emoji. Delete must still remove that glyph
        // WHOLE — this is the safety net that makes leaving Right stock safe.
        press(&ctx, &mut s, egui::Key::ArrowRight);
        press(&ctx, &mut s, egui::Key::Delete);
        let t = screen(&mut s);
        assert_eq!(
            t.matches('\u{FFFD}').count(),
            0,
            "Delete from a caret parked INSIDE a glyph split it: {t:?}"
        );
        assert_eq!(
            t.matches('\u{1F923}').count(),
            34,
            "Delete must remove exactly one whole emoji: {t:?}"
        );
        assert_eq!(
            t.matches('\u{1F952}').count(),
            11,
            "Delete hit the wrong glyph: {t:?}"
        );
    }

    /// Regression (live report 2026-07-13): the wide-edit handlers must
    /// DELEGATE to PSReadLine's built-ins in every non-surrogate case, or they
    /// silently kill default behavior. Two symptoms, both pinned here:
    ///   1. Ctrl+A (select all) + Backspace no longer cleared the line — the
    ///      built-in BackwardDeleteChar is what deletes an active selection.
    ///   2. RightArrow no longer accepted the inline prediction — at the end of
    ///      the line, ForwardChar is what accepts a suggestion.
    #[test]
    #[ignore = "live: drives a real PowerShell through ConPTY"]
    fn live_psreadline_handlers_preserve_selection_delete_and_prediction_accept() {
        fn settle(s: &mut Session, ms: u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        fn press(ctx: &egui::Context, s: &mut Session, key: egui::Key, modifiers: egui::Modifiers) {
            for pressed in [true, false] {
                let mut ri = egui::RawInput::default();
                ri.modifiers = modifiers;
                ri.events.push(egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                });
                let _ = ctx.run_ui(ri, |ui| s.read_input(ui));
            }
            settle(s, 600);
        }

        // Condition-based waiting (repo rule: no sleep-tuning). A live shell's
        // echo latency varies with machine load; fixed settles made this test
        // flake 3 times before this rewrite.
        fn wait_until(s: &mut Session, what: &str, mut cond: impl FnMut(&mut Session) -> bool) {
            let dl = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                s.pump();
                if cond(s) {
                    return;
                }
                if std::time::Instant::now() >= dl {
                    let shown = s.snapshot_text(None).join("\n");
                    panic!("timed out waiting for {what}\n--- screen ---\n{shown}\n--------------");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        fn screen(s: &mut Session) -> String {
            s.snapshot_text(None).join("\n")
        }
        /// Colors of the cursor row. Ctrl+A repaints it (PSReadLine highlights
        /// the selection), so a DIFFERENTIAL check — "the row's colors changed
        /// from what they were before the keypress" — is the only reliable
        /// proof it landed. Absolute checks all failed: INVERSE is never set,
        /// and "bg != default" false-positives on ordinary syntax highlighting,
        /// which made the wait return instantly and let Backspace race Ctrl+A
        /// (measured: the screen showed one char deleted, not the selection).
        fn row_colors(s: &mut Session) -> Vec<(u32, u32)> {
            let g = s.term.grid();
            let (cols, row) = (g.columns(), g.cursor.point.line.0);
            (0..cols)
                .map(|c| {
                    let cell = &g[Line(row)][Column(c)];
                    // hash the enum variants cheaply; exact values don't matter,
                    // only that the row's coloring CHANGED.
                    let f = format!("{:?}", cell.fg).len() as u32
                        + format!("{:?}", cell.fg)
                            .chars()
                            .map(|ch| ch as u32)
                            .sum::<u32>();
                    let b = format!("{:?}", cell.bg).len() as u32
                        + format!("{:?}", cell.bg)
                            .chars()
                            .map(|ch| ch as u32)
                            .sum::<u32>();
                    (f, b)
                })
                .collect()
        }

        let ctx = egui::Context::default();
        let mut s = Session::spawn(Shell::PowerShell, None, &[], ctx.clone()).expect("spawn");
        s.resize(80, 20);
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !s.ready() {
            s.pump();
            assert!(std::time::Instant::now() < dl, "PowerShell never ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Predictions OFF for part 1 (an inline suggestion would confuse the
        // selection assertions), and nothing this session does may reach the
        // persisted history file.
        s.feed_text("Set-PSReadLineOption -PredictionSource None -HistorySaveStyle SaveNothing\r");
        wait_until(&mut s, "options applied", |s| {
            screen(s).matches("PS ").count() >= 2
        });
        settle(&mut s, 400);

        // --- 1. Ctrl+A then Backspace must clear the whole line -------------
        s.feed_text("Write-Output ZZmarkerZZ");
        wait_until(&mut s, "typed text echo", |s| {
            screen(s).contains("ZZmarkerZZ")
        });
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let before_ctrl_a = row_colors(&mut s);
        press(&ctx, &mut s, egui::Key::A, ctrl);
        wait_until(&mut s, "Ctrl+A to repaint the row as selected", |s| {
            row_colors(s) != before_ctrl_a
        });
        press(
            &ctx,
            &mut s,
            egui::Key::Backspace,
            egui::Modifiers::default(),
        );
        // NOTE: assert on a PREFIX. A one-char delete (the bug) leaves
        // "ZZmarkerZ", which no longer contains "ZZmarkerZZ" — asserting the
        // full marker's absence would be a false green. Verified: this fails
        // when the handler stops delegating to BackwardDeleteChar.
        wait_until(&mut s, "selection to be deleted", |s| {
            !screen(s).contains("ZZmarker")
        });

        // --- 2. RightArrow at end-of-line must accept the inline prediction --
        // Seed history DETERMINISTICALLY (AddToHistory), never by executing the
        // command: PSReadLine's predictor also reads the PERSISTED history file,
        // and an earlier run that submitted `Write-Output QQ` would make the
        // prediction match the typed text itself — nothing left to accept, and
        // a failure that has nothing to do with the code. ClearHistory drops
        // whatever the file supplied; SaveNothing (above) stops us adding more.
        s.feed_text("Set-PSReadLineOption -PredictionSource History\r");
        wait_until(&mut s, "prediction enabled", |s| {
            screen(s).matches("PS ").count() >= 3
        });
        s.feed_text("[Microsoft.PowerShell.PSConsoleReadLine]::ClearHistory()\r");
        wait_until(&mut s, "history cleared", |s| {
            screen(s).matches("PS ").count() >= 4
        });
        s.feed_text(
            "[Microsoft.PowerShell.PSConsoleReadLine]::AddToHistory('Write-Output QQpredictQQ')\r",
        );
        wait_until(&mut s, "history seeded", |s| {
            screen(s).matches("PS ").count() >= 5
        });
        s.feed_text("Write-Output QQ");
        // Wait for the inline suggestion to actually render — pressing Right
        // before it exists would test nothing.
        wait_until(&mut s, "inline prediction to render", |s| {
            let cursor_row = s.term.grid().cursor.point.line.0.max(0) as usize;
            s.snapshot_text(None)
                .get(cursor_row)
                .is_some_and(|l| l.contains("Write-Output QQpredictQQ"))
        });
        // NOTE: PSReadLine RENDERS the suggestion (grey) BEFORE it is accepted,
        // so "the row shows QQpredictQQ" is a false green, and a caret-delta
        // check races the shell's redraw under load (measured: flaked in a
        // parallel run). The load-independent discriminator is BEHAVIORAL —
        // accept, submit, and see which command actually ran:
        //   accepted     -> `Write-Output QQpredictQQ` echoes + prints again
        //   not accepted -> `Write-Output QQ` runs instead and prints `QQ`
        // `before` already counts the rendered prediction ON the input row, so
        // accepting adds exactly ONE new occurrence (the command's output).
        // If RightArrow did NOT accept, Enter runs `Write-Output QQ` instead:
        // the prediction text vanishes with the redraw and the count DROPS.
        let before = screen(&mut s).matches("QQpredictQQ").count();
        press(
            &ctx,
            &mut s,
            egui::Key::ArrowRight,
            egui::Modifiers::default(),
        );
        press(&ctx, &mut s, egui::Key::Enter, egui::Modifiers::default());
        wait_until(
            &mut s,
            "the ACCEPTED command to run (RightArrow must delegate to ForwardChar)",
            |s| screen(s).matches("QQpredictQQ").count() > before,
        );
    }

    /// The case that defeated every terminal-side model: HELD Backspace, where
    /// key repeat outruns the echo. Foreman now sends one DEL per press and
    /// keeps no state, so there is nothing to desync — PSReadLine deletes a
    /// whole glyph per press against its own (always-correct) buffer.
    #[test]
    #[ignore = "live: drives a real PowerShell through ConPTY"]
    fn live_psreadline_held_backspace_over_wrapped_emoji_leaves_no_half_glyph() {
        let ctx = egui::Context::default();
        let mut s = Session::spawn(Shell::PowerShell, None, &[], ctx.clone()).expect("spawn");
        s.resize(40, 20);
        let dl = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !s.ready() {
            s.pump();
            assert!(std::time::Instant::now() < dl, "PowerShell never ready");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let settle = |s: &mut Session, ms: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        settle(&mut s, 1200);

        let mut ri = egui::RawInput::default();
        ri.events.push(egui::Event::Paste(
            "\u{1F952}\u{1F923}\u{1F923}\u{1F923} ".repeat(12),
        ));
        let _ = ctx.run_ui(ri, |ui| s.read_input(ui));
        settle(&mut s, 1800);
        assert_eq!(
            s.snapshot_text(None).join("").matches('\u{FFFD}').count(),
            0
        );

        // 30 repeats at ~25ms — far faster than the wrapped-line redraw.
        for _ in 0..30 {
            for pressed in [true, false] {
                let mut d = egui::RawInput::default();
                d.events.push(egui::Event::Key {
                    key: egui::Key::Backspace,
                    physical_key: None,
                    pressed,
                    repeat: true,
                    modifiers: egui::Modifiers::default(),
                });
                let _ = ctx.run_ui(d, |ui| s.read_input(ui));
            }
            settle(&mut s, 25);
        }
        settle(&mut s, 2500); // release, let the redraw finish

        let t = s.snapshot_text(None).join("\n");
        assert_eq!(
            t.matches('\u{FFFD}').count(),
            0,
            "held Backspace split a glyph: {t:?}"
        );
        // 30 presses over `…🥒🤣🤣🤣 ` units: whatever survives must be whole
        // glyphs — never a half. Count sanity: we deleted 30 of 60 chars.
        let (cuke, rofl) = (
            t.matches('\u{1F952}').count(),
            t.matches('\u{1F923}').count(),
        );
        println!("held-backspace survivors: cuke={cuke} rofl={rofl}");
        assert!(
            cuke + rofl < 48,
            "held Backspace deleted nothing: cuke={cuke} rofl={rofl}"
        );
    }

    struct TitleRecordingWriter {
        title: Arc<Mutex<Option<String>>>,
        writes: RecordedWrites,
    }

    impl Write for TitleRecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let title = self.title.lock().unwrap().clone();
            self.writes.lock().unwrap().push((bytes.to_vec(), title));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "intentional test failure",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn named(n: NamedColor) -> AnsiColor {
        AnsiColor::Named(n)
    }

    #[test]
    fn layout_counter_increments_when_noted() {
        reset_layout_call_count();
        assert_eq!(layout_call_count(), 0);
        note_layout_call();
        note_layout_call();
        assert_eq!(layout_call_count(), 2);
        reset_layout_call_count();
        assert_eq!(layout_call_count(), 0);
    }

    fn default_style() -> GlyphStyle {
        GlyphStyle {
            fg: GridColors::default_warm().fg,
            bg: None,
            underline: false,
            strikethrough: false,
            bold: false,
            italic: false,
        }
    }

    /// Build a real Arc<Galley> via a headless Context (no window).
    /// Fonts are unavailable until the first `Context::run`, so we tick once.
    fn dummy_galley_for_tests(ch: char) -> std::sync::Arc<egui::Galley> {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        ctx.fonts_mut(|f| {
            f.layout_no_wrap(
                ch.to_string(),
                egui::FontId::monospace(14.0),
                egui::Color32::WHITE,
            )
        })
    }

    #[test]
    fn emoji_stamp_fit_preserves_aspect_and_centers() {
        let span = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(16.0, 16.0));
        // Tall texture: limited by height → width < span.
        let fit = emoji_stamp_fit_rect(span, 8.0, 16.0);
        assert!((fit.height() - 16.0).abs() < 0.01);
        assert!((fit.width() - 8.0).abs() < 0.01);
        assert!((fit.center().x - span.center().x).abs() < 0.01);
        assert!((fit.center().y - span.center().y).abs() < 0.01);
    }

    #[test]
    fn mono_paint_skips_blanks_and_dedupes_layouts() {
        reset_layout_call_count();
        let style = default_style();
        let styled_space = GlyphStyle {
            bg: Some(egui::Color32::from_rgb(0, 0, 80)),
            ..default_style()
        };
        let plan = crate::frame::PaintPlan {
            glyphs: vec![
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 0,
                    ch: 'a',
                    style,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 1,
                    ch: 'a',
                    style,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 2,
                    ch: ' ',
                    style: styled_space,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 3,
                    ch: 'b',
                    style,
                    width_cells: 1,
                },
            ],
            emoji_sites: Vec::new(),
        };
        let m = crate::geom::CellMetrics::new(
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(32.0, 16.0)),
            8.0,
            16.0,
            4,
            1,
        );
        let mut layout = |ch: char, _style: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let (items, bgs) = mono_paint_items_for_test(&plan, &mut layout);
        assert_eq!(items.len(), 3, "blank galley skipped");
        assert_eq!(layout_call_count(), 2, "two 'a's share one layout; + 'b'");
        // Grid identity (not free-flow advances); blit pos from live metrics.
        assert_eq!((items[0].row, items[0].col), (0, 0));
        assert_eq!((items[1].row, items[1].col), (0, 1));
        assert_eq!((items[2].row, items[2].col), (0, 3));
        assert_eq!(
            m.cell_rect(items[0].row, items[0].col).min,
            m.cell_rect(0, 0).min
        );
        // Colored blank still yields a bg rect with no layout call.
        assert_eq!(bgs.len(), 1);
        assert_eq!((bgs[0].row, bgs[0].col), (0, 2));
        assert_eq!(bgs[0].width_cells, 1);
        assert_eq!(bgs[0].color, egui::Color32::from_rgb(0, 0, 80));
    }

    #[test]
    fn mono_paint_keeps_emoji_glyphs_for_fail_open() {
        // d5bc017 regression: default-emoji-presentation glyphs were dropped
        // from mono items unconditionally, so a failed color stamp
        // (NullEmojiRaster — DirectWrite init/COM failure) painted NOTHING.
        // The paint loop already suppresses mono under a *successful* stamp
        // (`stamped.contains`), so items must keep EP glyphs: tofu is the
        // fail-open, invisible is content loss.
        let style = default_style();
        let plan = crate::frame::PaintPlan {
            glyphs: vec![crate::frame::GlyphPlacement {
                row: 0,
                col: 0,
                ch: '🤣',
                style,
                width_cells: 2,
            }],
            emoji_sites: Vec::new(),
        };
        let mut layout = |ch: char, _style: GlyphStyle| dummy_galley_for_tests(ch);
        let (items, _bgs) = mono_paint_items_for_test(&plan, &mut layout);
        assert_eq!(
            items.len(),
            1,
            "EP glyph must stay in mono items (fail-open tofu when unstamped)"
        );
        assert_eq!((items[0].row, items[0].col), (0, 0));
    }

    #[test]
    fn mono_paint_wide_glyph_bg_spans_full_width() {
        // plan_paint skips WIDE_CHAR_SPACER, so width-2 SGR bg must ride the
        // primary placement's width_cells and paint via span_rect (2 cells).
        let style = GlyphStyle {
            bg: Some(egui::Color32::from_rgb(40, 0, 0)),
            ..default_style()
        };
        let plan = crate::frame::PaintPlan {
            glyphs: vec![crate::frame::GlyphPlacement {
                row: 0,
                col: 0,
                ch: '中',
                style,
                width_cells: 2,
            }],
            emoji_sites: Vec::new(),
        };
        let m = crate::geom::CellMetrics::new(
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(16.0, 16.0)),
            8.0,
            16.0,
            2,
            1,
        );
        let mut layout = |ch: char, _style: GlyphStyle| dummy_galley_for_tests(ch);
        let (_items, bgs) = mono_paint_items_for_test(&plan, &mut layout);
        assert_eq!(bgs.len(), 1);
        assert_eq!((bgs[0].row, bgs[0].col), (0, 0));
        assert_eq!(bgs[0].width_cells, 2);
        assert_eq!(bgs[0].color, egui::Color32::from_rgb(40, 0, 0));
        let end_col = bgs[0].col + (bgs[0].width_cells as usize).saturating_sub(1);
        let span = m.span_rect(bgs[0].row, bgs[0].col, end_col);
        assert_eq!(span, m.span_rect(0, 0, 1));
        assert_eq!(span.width(), m.cell_rect(0, 0).width() * 2.0);
        // Half-width cell_rect must NOT equal the painted span.
        assert_ne!(span, m.cell_rect(0, 0));
    }

    #[test]
    fn mono_paint_cache_hit_does_zero_layouts() {
        reset_layout_call_count();
        let style = default_style();
        let plan = crate::frame::PaintPlan {
            glyphs: vec![
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 0,
                    ch: 'x',
                    style,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 1,
                    ch: 'y',
                    style,
                    width_cells: 1,
                },
            ],
            emoji_sites: Vec::new(),
        };
        let key = MonoPaintKey {
            content_gen: 1,
            off: 0,
            cols: 2,
            rows: 1,
            font_bits: 14.0f32.to_bits(),
            colors: GridColors::default_warm(),
        };
        let mut cache = MonoPaintCache::empty();
        let mut layout = |_ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests('x')
        };
        let _ = cache.get_or_rebuild(key, |atlas| {
            let (items, bgs) = mono_paint_items(&plan, atlas, key.font_bits, &mut layout);
            (items, bgs, plan.emoji_sites.clone())
        });
        let first = layout_call_count();
        assert!(first > 0);
        reset_layout_call_count();
        let _ = cache.get_or_rebuild(key, |atlas| {
            let (items, bgs) = mono_paint_items(&plan, atlas, key.font_bits, &mut layout);
            (items, bgs, plan.emoji_sites.clone())
        });
        assert_eq!(layout_call_count(), 0, "cache hit must not layout");
    }

    fn two_letter_plan(col_a: usize, col_b: usize) -> crate::frame::PaintPlan {
        let style = default_style();
        crate::frame::PaintPlan {
            glyphs: vec![
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: col_a,
                    ch: 'a',
                    style,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: col_b,
                    ch: 'b',
                    style,
                    width_cells: 1,
                },
            ],
            emoji_sites: Vec::new(),
        }
    }

    #[test]
    fn mono_paint_scroll_offset_reuses_galleys() {
        // Same charset, different cell identity (display_offset change).
        // Production change that must fail this: throwing the (char, style)
        // map away on every MonoPaintKey miss.
        reset_layout_call_count();
        let font_bits = 14.0f32.to_bits();
        let mut atlas = MonoGalleyAtlas::new();
        let mut layout = |ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let plan_a = two_letter_plan(0, 1);
        let (items_a, _) = mono_paint_items(&plan_a, &mut atlas, font_bits, &mut layout);
        assert_eq!(items_a.len(), 2);
        assert_eq!(layout_call_count(), 2, "first view lays out a and b");

        reset_layout_call_count();
        let plan_b = two_letter_plan(2, 3);
        let (items_b, _) = mono_paint_items(&plan_b, &mut atlas, font_bits, &mut layout);
        assert_eq!(items_b.len(), 2);
        assert_eq!((items_b[0].col, items_b[1].col), (2, 3));
        assert_eq!(
            layout_call_count(),
            0,
            "scroll with the same alphabet must not layout"
        );
    }

    #[test]
    fn mono_paint_cache_miss_on_scroll_reuses_atlas() {
        // Production path: MonoPaintKey includes `off`, so every wheel notch
        // misses the item cache. The atlas on the same MonoPaintCache must
        // still suppress layout.
        reset_layout_call_count();
        let font_bits = 14.0f32.to_bits();
        let plan = two_letter_plan(0, 1);
        let mut cache = MonoPaintCache::empty();
        let mut layout = |ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let key0 = MonoPaintKey {
            content_gen: 1,
            off: 0,
            cols: 4,
            rows: 1,
            font_bits,
            colors: GridColors::default_warm(),
        };
        let _ = cache.get_or_rebuild(key0, |atlas| {
            let (items, bgs) = mono_paint_items(&plan, atlas, font_bits, &mut layout);
            (items, bgs, plan.emoji_sites.clone())
        });
        assert_eq!(layout_call_count(), 2);

        reset_layout_call_count();
        let key1 = MonoPaintKey { off: 12, ..key0 };
        let plan_scrolled = two_letter_plan(0, 1);
        let _ = cache.get_or_rebuild(key1, |atlas| {
            let (items, bgs) = mono_paint_items(&plan_scrolled, atlas, font_bits, &mut layout);
            (items, bgs, plan_scrolled.emoji_sites.clone())
        });
        assert_eq!(
            layout_call_count(),
            0,
            "item-cache miss from scroll must reuse the atlas"
        );
    }

    #[test]
    fn mono_paint_font_change_relayouts() {
        reset_layout_call_count();
        let mut atlas = MonoGalleyAtlas::new();
        let mut layout = |ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let plan = two_letter_plan(0, 1);
        let _ = mono_paint_items(&plan, &mut atlas, 14.0f32.to_bits(), &mut layout);
        assert_eq!(layout_call_count(), 2);

        reset_layout_call_count();
        let _ = mono_paint_items(&plan, &mut atlas, 18.0f32.to_bits(), &mut layout);
        assert_eq!(
            layout_call_count(),
            2,
            "zoom must drop stale galleys and reshape"
        );
    }

    #[test]
    fn mono_paint_new_glyph_layouts_only_new() {
        reset_layout_call_count();
        let font_bits = 14.0f32.to_bits();
        let mut atlas = MonoGalleyAtlas::new();
        let mut layout = |ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let plan_a = two_letter_plan(0, 1); // a, b
        let _ = mono_paint_items(&plan_a, &mut atlas, font_bits, &mut layout);
        assert_eq!(layout_call_count(), 2);

        reset_layout_call_count();
        let style = default_style();
        let plan_b = crate::frame::PaintPlan {
            glyphs: vec![
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 0,
                    ch: 'a',
                    style,
                    width_cells: 1,
                },
                crate::frame::GlyphPlacement {
                    row: 0,
                    col: 1,
                    ch: 'c',
                    style,
                    width_cells: 1,
                },
            ],
            emoji_sites: Vec::new(),
        };
        let _ = mono_paint_items(&plan_b, &mut atlas, font_bits, &mut layout);
        assert_eq!(layout_call_count(), 1, "only the unseen 'c' is laid out");
    }

    /// `n` placements of one char, each with a distinct 24-bit fg — the key
    /// shape truecolor image cells and gradients produce.
    fn truecolor_plan(n: usize) -> crate::frame::PaintPlan {
        let glyphs = (0..n)
            .map(|i| crate::frame::GlyphPlacement {
                row: 0,
                col: i,
                ch: 'a',
                style: GlyphStyle {
                    fg: egui::Color32::from_rgb(
                        (i & 0xFF) as u8,
                        ((i >> 8) & 0xFF) as u8,
                        ((i >> 16) & 0xFF) as u8,
                    ),
                    ..default_style()
                },
                width_cells: 1,
            })
            .collect();
        crate::frame::PaintPlan {
            glyphs,
            emoji_sites: Vec::new(),
        }
    }

    #[test]
    fn mono_paint_atlas_dumps_past_cap() {
        // Truecolor cells mint a near-unique key each, and before the cap only a
        // zoom evicted — so the map grew for the life of the Session.
        // Production change that must fail this: dropping the MAX_ATLAS_GALLEYS
        // branch from `prepare`.
        reset_layout_call_count();
        let font_bits = 14.0f32.to_bits();
        let mut atlas = MonoGalleyAtlas::new();
        let one = dummy_galley_for_tests('a');
        let mut layout = |_ch: char, _s: GlyphStyle| {
            note_layout_call();
            one.clone()
        };

        let over = MAX_ATLAS_GALLEYS + 64;
        let (items, _) =
            mono_paint_items(&truecolor_plan(over), &mut atlas, font_bits, &mut layout);
        assert_eq!(items.len(), over, "a rebuild is never cut short by the cap");
        assert_eq!(
            atlas.galleys.len(),
            over,
            "the dump lands between rebuilds, not mid-insert"
        );

        reset_layout_call_count();
        let (items, _) =
            mono_paint_items(&two_letter_plan(0, 1), &mut atlas, font_bits, &mut layout);
        assert_eq!(
            atlas.galleys.len(),
            2,
            "an over-cap atlas is dumped before the next rebuild"
        );
        assert_eq!(items.len(), 2, "paint still produces items after the dump");
        assert_eq!(layout_call_count(), 2, "dumped glyphs reshape on demand");
    }

    #[test]
    fn mono_paint_atlas_holds_at_the_cap() {
        // The cap must not fire on ordinary use — sitting exactly at it still hits.
        reset_layout_call_count();
        let font_bits = 14.0f32.to_bits();
        let mut atlas = MonoGalleyAtlas::new();
        let one = dummy_galley_for_tests('a');
        let mut layout = |_ch: char, _s: GlyphStyle| {
            note_layout_call();
            one.clone()
        };

        let plan = truecolor_plan(MAX_ATLAS_GALLEYS);
        let _ = mono_paint_items(&plan, &mut atlas, font_bits, &mut layout);
        assert_eq!(atlas.galleys.len(), MAX_ATLAS_GALLEYS);

        reset_layout_call_count();
        let _ = mono_paint_items(&plan, &mut atlas, font_bits, &mut layout);
        assert_eq!(layout_call_count(), 0, "at the cap the atlas still hits");
    }

    /// End-to-end scroll proof on a REAL grid: a real `Term` fed through the
    /// real VT parser, walked by the real `plan_paint`, keyed exactly as `show`
    /// keys it (`terminal.rs` — `off: grid().display_offset()`). The atlas tests
    /// above drive synthetic plans; this one pins the claim the whole branch
    /// exists for — a genuine wheel notch changes `display_offset`, which MUST
    /// miss the item cache and MUST still reshape nothing.
    ///
    /// Every line carries the same alphabet, so "the scrolled viewport needs
    /// only glyphs the first frame already shaped" is true by construction
    /// rather than by luck of which line numbers happen to be on screen.
    #[test]
    fn real_grid_scroll_repaints_without_reshaping() {
        let (cols, rows) = (40usize, 24usize);
        let mut feed = String::new();
        for i in 1..=60 {
            feed.push_str(&format!("0123456789 abcdefghij line {i}\r\n"));
        }
        let mut term = term_with(feed.as_bytes(), cols, rows);
        let metrics = crate::geom::CellMetrics::new(
            egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(cols as f32 * 8.0, rows as f32 * 16.0),
            ),
            8.0,
            16.0,
            cols,
            rows,
        );
        let gc = GridColors::default_warm();
        let font_bits = 14.0f32.to_bits();
        let one = dummy_galley_for_tests('x');
        let mut layout = |_ch: char, _s: GlyphStyle| {
            note_layout_call();
            one.clone()
        };
        let mut cache = MonoPaintCache::empty();

        // Frame 1 — pinned to the bottom, as a live session sits.
        assert_eq!(term.grid().display_offset(), 0, "setup: pinned to bottom");
        reset_layout_call_count();
        let key0 = MonoPaintKey {
            content_gen: 1,
            off: term.grid().display_offset(),
            cols,
            rows,
            font_bits,
            colors: gc,
        };
        let plan0 = crate::frame::plan_paint(term.grid(), &metrics, &gc);
        let (items0, _, _) = cache.get_or_rebuild(key0, |atlas| {
            let (i, b) = mono_paint_items(&plan0, atlas, font_bits, &mut layout);
            (i, b, plan0.emoji_sites.clone())
        });
        assert!(
            !items0.is_empty(),
            "setup: the first frame painted something"
        );
        assert!(layout_call_count() > 0, "first paint shapes the alphabet");

        // The wheel notch itself — real scroll through alacritty, not a fake key.
        term.scroll_display(Scroll::Delta(12));
        let off = term.grid().display_offset();
        assert_eq!(off, 12, "setup: the grid really scrolled into history");

        // Frame 2 — the key MUST differ (that is the cache miss this branch is
        // about), yet nothing may reshape.
        reset_layout_call_count();
        let key1 = MonoPaintKey { off, ..key0 };
        assert!(key1 != key0, "scroll must miss the item cache");
        let plan1 = crate::frame::plan_paint(term.grid(), &metrics, &gc);
        let (items1, _, _) = cache.get_or_rebuild(key1, |atlas| {
            let (i, b) = mono_paint_items(&plan1, atlas, font_bits, &mut layout);
            (i, b, plan1.emoji_sites.clone())
        });
        assert!(!items1.is_empty(), "the scrolled frame still paints");
        assert_eq!(
            layout_call_count(),
            0,
            "scrolling a real grid must reshape nothing"
        );
    }

    #[test]
    fn mono_paint_cache_hit_tracks_pane_origin() {
        reset_layout_call_count();
        let style = default_style();
        let plan = crate::frame::PaintPlan {
            glyphs: vec![crate::frame::GlyphPlacement {
                row: 0,
                col: 0,
                ch: 'z',
                style,
                width_cells: 1,
            }],
            emoji_sites: Vec::new(),
        };
        let key = MonoPaintKey {
            content_gen: 1,
            off: 0,
            cols: 1,
            rows: 1,
            font_bits: 14.0f32.to_bits(),
            colors: GridColors::default_warm(),
        };
        let m_a = crate::geom::CellMetrics::new(
            egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(8.0, 16.0)),
            8.0,
            16.0,
            1,
            1,
        );
        let m_b = crate::geom::CellMetrics::new(
            egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(8.0, 16.0)),
            8.0,
            16.0,
            1,
            1,
        );
        let mut cache = MonoPaintCache::empty();
        let mut layout = |_ch: char, _s: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests('z')
        };
        let (items_a, _, _) = cache.get_or_rebuild(key, |atlas| {
            let (items, bgs) = mono_paint_items(&plan, atlas, key.font_bits, &mut layout);
            (items, bgs, plan.emoji_sites.clone())
        });
        assert!(layout_call_count() > 0);
        let pos_a = m_a.cell_rect(items_a[0].row, items_a[0].col).min;
        assert_eq!(pos_a, m_a.cell_rect(0, 0).min);

        reset_layout_call_count();
        let (items_b, _, _) = cache.get_or_rebuild(key, |_atlas| {
            panic!("cache hit must not rebuild");
        });
        assert_eq!(layout_call_count(), 0, "origin change must not layout");
        let pos_b = m_b.cell_rect(items_b[0].row, items_b[0].col).min;
        assert_eq!(pos_b, m_b.cell_rect(0, 0).min);
        assert_ne!(pos_a, pos_b, "blit pos must track new pane origin");
        // Cached content is grid identity, not absolute pixels.
        assert_eq!((items_b[0].row, items_b[0].col), (0, 0));
    }

    #[test]
    fn emoji_texture_retain_evicts_stale_px() {
        let mut map = std::collections::HashMap::new();
        map.insert(('🥒', 14u32), 1u8);
        map.insert(('🚀', 14u32), 2u8);
        map.insert(('🥒', 20u32), 3u8);
        retain_emoji_textures_at_px(&mut map, 14);
        assert_eq!(map.len(), 2);
        assert!(map.contains_key(&('🥒', 14)));
        assert!(map.contains_key(&('🚀', 14)));
        assert!(!map.contains_key(&('🥒', 20)));
    }

    #[test]
    fn mono_paint_cache_hit_keeps_emoji_sites_without_rebuild() {
        let sites = vec![crate::frame::EmojiSite {
            row: 0,
            col: 0,
            ch: '🥒',
            width_cells: 2,
        }];
        let plan = crate::frame::PaintPlan {
            glyphs: vec![crate::frame::GlyphPlacement {
                row: 0,
                col: 0,
                ch: '🥒',
                style: default_style(),
                width_cells: 2,
            }],
            emoji_sites: sites.clone(),
        };
        let key = MonoPaintKey {
            content_gen: 1,
            off: 0,
            cols: 2,
            rows: 1,
            font_bits: 14.0f32.to_bits(),
            colors: GridColors::default_warm(),
        };
        let mut cache = MonoPaintCache::empty();
        let mut layout = |_ch: char, _s: GlyphStyle| dummy_galley_for_tests('x');
        let (_, _, got) = cache.get_or_rebuild(key, |atlas| {
            let (items, bgs) = mono_paint_items(&plan, atlas, key.font_bits, &mut layout);
            (items, bgs, plan.emoji_sites.clone())
        });
        assert_eq!(*got, sites);
        let (_, _, hit) = cache.get_or_rebuild(key, |_atlas| {
            panic!("cache hit must not rebuild (sites still available)");
        });
        assert_eq!(*hit, sites);
    }

    #[test]
    fn preferred_powershell_finds_pwsh_in_first_path_dir() {
        let path = std::env::join_paths(["C:\\one", "C:\\two"]).unwrap();
        let got = preferred_powershell(Some(path.as_os_str()), &|p| {
            p == Path::new("C:\\one\\pwsh.exe")
        });
        assert_eq!(got, "pwsh.exe");
    }

    #[test]
    fn preferred_powershell_finds_pwsh_in_later_path_dir() {
        // pwsh only in the SECOND dir: the whole PATH is scanned.
        let path = std::env::join_paths(["C:\\one", "C:\\two"]).unwrap();
        let got = preferred_powershell(Some(path.as_os_str()), &|p| {
            p == Path::new("C:\\two\\pwsh.exe")
        });
        assert_eq!(got, "pwsh.exe");
    }

    #[test]
    fn preferred_powershell_falls_back_when_pwsh_absent() {
        let path = std::env::join_paths(["C:\\one", "C:\\two"]).unwrap();
        assert_eq!(
            preferred_powershell(Some(path.as_os_str()), &|_| false),
            "powershell.exe"
        );
    }

    #[test]
    fn preferred_powershell_falls_back_without_path_var() {
        // No PATH at all: never probe, just fall back.
        assert_eq!(preferred_powershell(None, &|_| true), "powershell.exe");
    }

    #[test]
    fn content_gen_bumps_on_injected_note() {
        // The dispatch banner is written straight to the emulator (NOT the PTY),
        // so it never rides pump(). The galley cache must still invalidate — this
        // is the one grid mutation output_gen deliberately does not cover.
        let ctx = egui::Context::default();
        let mut s = Session::spawn(Shell::PowerShell, None, &[], ctx).expect("spawn");
        let before = s.content_gen;
        s.inject_note("dispatched: test");
        s.resize(40, 10); // first resize flushes the pending note into the grid
        assert!(
            s.content_gen > before,
            "note injection must bump content_gen (before={before}, after={})",
            s.content_gen
        );
    }

    #[test]
    fn listener_answers_color_request_into_the_pty_buffer() {
        let out = Arc::new(Mutex::new(Vec::new()));
        let l = Listener {
            out: out.clone(),
            title: Arc::new(Mutex::new(None)),
            bell: Arc::new(Mutex::new(None)),
        };
        // Stand-in for alacritty's formatter: echo the RGB it is handed.
        let fmt =
            Arc::new(|c: alacritty_terminal::vte::ansi::Rgb| format!("R{}G{}B{}", c.r, c.g, c.b));
        l.send_event(Event::ColorRequest(NamedColor::Background as usize, fmt));
        let got = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let gc = GridColors::default_warm();
        assert_eq!(got, format!("R{}G{}B{}", gc.bg.r(), gc.bg.g(), gc.bg.b()));
    }

    #[test]
    fn listener_bell_latches_until_cleared() {
        let bell = Arc::new(Mutex::new(None));
        let l = Listener {
            out: Arc::new(Mutex::new(Vec::new())),
            title: Arc::new(Mutex::new(None)),
            bell: bell.clone(),
        };
        assert!(bell.lock().unwrap().is_none(), "quiet until a BEL arrives");
        l.send_event(Event::Bell);
        let first = bell.lock().unwrap().expect("BEL must latch the bell");
        // Re-rings refresh the timestamp; the latch never self-expires —
        // only focus (clear_bell) ends it.
        std::thread::sleep(std::time::Duration::from_millis(5));
        l.send_event(Event::Bell);
        let second = bell.lock().unwrap().expect("still latched");
        assert!(second >= first, "a re-ring must refresh, never unlatch");
    }

    #[test]
    fn query_color_maps_palette_and_named_slots() {
        let gc = GridColors::default_warm();
        // Palette entry 0 → our black; OSC 4;0 callers get it back.
        let p0 = query_color(0);
        assert_eq!(
            (p0.r, p0.g, p0.b),
            (gc.palette[0].r(), gc.palette[0].g(), gc.palette[0].b())
        );
        // OSC 11 (background) → our BG; OSC 10 (foreground) / cursor → our FG.
        let bg = query_color(NamedColor::Background as usize);
        assert_eq!((bg.r, bg.g, bg.b), (gc.bg.r(), gc.bg.g(), gc.bg.b()));
        let fg = query_color(NamedColor::Foreground as usize);
        assert_eq!((fg.r, fg.g, fg.b), (gc.fg.r(), gc.fg.g(), gc.fg.b()));
        let cur = query_color(NamedColor::Cursor as usize);
        assert_eq!((cur.r, cur.g, cur.b), (gc.fg.r(), gc.fg.g(), gc.fg.b()));
    }

    #[test]
    fn resolve_uses_the_supplied_palette_not_a_const() {
        // The pipeline reads colors from the passed GridColors, not a module
        // const: recolor ANSI red (palette[1]) and the resolver returns the new
        // color, proving the parameter is load-bearing.
        let mut gc = GridColors::default_warm();
        gc.palette[1] = egui::Color32::from_rgb(1, 2, 3);
        assert_eq!(
            resolve(AnsiColor::Indexed(1), &gc),
            Some(egui::Color32::from_rgb(1, 2, 3))
        );
        // A default-fg cell still falls back to the supplied gc.fg.
        assert_eq!(
            glyph_style(
                Flags::empty(),
                named(NamedColor::Foreground),
                named(NamedColor::Background),
                &gc,
            )
            .fg,
            gc.fg
        );
    }

    #[test]
    fn glyph_style_plain_is_default_fg_no_bg() {
        let gc = GridColors::default_warm();
        let s = glyph_style(
            Flags::empty(),
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert_eq!(s.fg, gc.fg);
        assert_eq!(s.bg, None);
        assert!(!s.underline && !s.strikethrough);
        assert!(!s.bold && !s.italic);
    }

    #[test]
    fn glyph_style_reads_underline_and_strikeout_flags() {
        let gc = GridColors::default_warm();
        let s = glyph_style(
            Flags::UNDERLINE | Flags::STRIKEOUT,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(s.underline, "UNDERLINE flag must set underline");
        assert!(s.strikethrough, "STRIKEOUT flag must set strikethrough");
    }

    #[test]
    fn glyph_style_reads_bold_and_italic_flags() {
        let gc = GridColors::default_warm();
        let bold = glyph_style(
            Flags::BOLD,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(bold.bold && !bold.italic);
        let italic = glyph_style(
            Flags::ITALIC,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(!italic.bold && italic.italic);
        let both = glyph_style(
            Flags::BOLD | Flags::ITALIC,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(both.bold && both.italic);
        let reset = glyph_style(
            Flags::empty(),
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(!reset.bold && !reset.italic);
    }

    #[test]
    fn glyph_style_dim_bold_darkens_color_keeps_weight() {
        let gc = GridColors::default_warm();
        let plain_bold = glyph_style(
            Flags::BOLD,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        let dim_bold = glyph_style(
            Flags::DIM | Flags::BOLD,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert!(dim_bold.bold);
        assert_ne!(dim_bold.fg, plain_bold.fg);
        assert_eq!(dim_bold.fg, plain_bold.fg.gamma_multiply(0.7));
    }

    #[test]
    fn mono_paint_four_styles_dedupe_separately() {
        reset_layout_call_count();
        let styles = [
            GlyphStyle {
                bold: false,
                italic: false,
                ..default_style()
            },
            GlyphStyle {
                bold: true,
                italic: false,
                ..default_style()
            },
            GlyphStyle {
                bold: false,
                italic: true,
                ..default_style()
            },
            GlyphStyle {
                bold: true,
                italic: true,
                ..default_style()
            },
        ];
        let glyphs: Vec<_> = styles
            .into_iter()
            .enumerate()
            .map(|(i, style)| crate::frame::GlyphPlacement {
                row: 0,
                col: i,
                ch: 'M',
                style,
                width_cells: 1,
            })
            .collect();
        let plan = crate::frame::PaintPlan {
            glyphs,
            emoji_sites: Vec::new(),
        };
        let mut layout = |ch: char, _style: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let (items, _) = mono_paint_items_for_test(&plan, &mut layout);
        assert_eq!(items.len(), 4);
        assert_eq!(layout_call_count(), 4, "four styles ⇒ four layouts");
        // for_test builds a throwaway atlas, so a second call still layouts.
        reset_layout_call_count();
        let mut layout2 = |ch: char, _style: GlyphStyle| {
            note_layout_call();
            dummy_galley_for_tests(ch)
        };
        let _ = mono_paint_items_for_test(&plan, &mut layout2);
        assert_eq!(layout_call_count(), 4);
    }

    #[test]
    fn glyph_style_inverse_swaps_fg_and_bg() {
        // Default fg=FG, bg=None: inverse makes fg the background and bg the old fg.
        let gc = GridColors::default_warm();
        let s = glyph_style(
            Flags::INVERSE,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert_eq!(s.fg, gc.bg);
        assert_eq!(s.bg, Some(gc.fg));
    }

    #[test]
    fn glyph_style_dim_darkens_the_foreground() {
        let gc = GridColors::default_warm();
        let plain = glyph_style(
            Flags::empty(),
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        let dim = glyph_style(
            Flags::DIM,
            named(NamedColor::Foreground),
            named(NamedColor::Background),
            &gc,
        );
        assert_ne!(dim.fg, plain.fg, "DIM must darken the foreground");
    }

    #[test]
    fn spawn_argv_runs_a_plain_exe() {
        let ctx = egui::Context::default();
        let argv = vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "exit 0".to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        // cmd.exe sends a DSR (ESC[6n) at startup waiting for the terminal to reply.
        // pump() reads PTY output and writes back any pending device-status replies;
        // without it cmd.exe hangs before executing /c exit and never exits.
        let mut code = None;
        for _ in 0..750 {
            s.pump(); // answer DSR queries so cmd.exe can proceed to exit
            if let Some(c) = s.exited() {
                code = Some(c);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(code, Some(0));
    }

    #[test]
    fn spawn_argv_npm_codex_preserves_card_prompt_through_pty() {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(node) = std::env::split_paths(&path)
            .map(|dir| dir.join("node.exe"))
            .find(|p| p.is_file())
        else {
            eprintln!("node.exe not installed; skipping npm PTY test");
            return;
        };
        // Pay node.exe's cold start here, outside the deadline below. On a
        // fresh CI runner the first launch pages the binary in off a cold
        // disk: seconds alone, past 15 s under the suite's concurrent tempdir
        // I/O, which left a blank grid at the deadline. Every later launch
        // takes milliseconds, so the deadline then times only the PTY path.
        let warm = std::process::Command::new(&node)
            .args(["-e", ""])
            .output()
            .unwrap();
        assert!(warm.status.success(), "node.exe failed to start: {warm:?}");
        let dir = tempfile::tempdir().unwrap();
        let npm = dir.path().join("npm with spaces");
        let bin = npm.join("node_modules/@openai/codex/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(
            npm.join("codex.cmd"),
            "@echo WRONG_BATCH_WRAPPER\r\n@exit 99\r\n",
        )
        .unwrap();
        let prompt = "# Task\r\nPreserve \"quotes\", %PATH%, & | < > ^, café and trailing \\";
        std::fs::write(bin.join("codex.js"), format!(
            "const expected = {}; if (process.argv.length !== 4 || process.argv[2] !== '--no-daemon' || process.argv[3] !== expected) {{ console.log('BAD_ARGV'); process.exitCode = 1; }} else {{ console.log('NPM_PROMPT_PRESERVED'); }}",
            serde_json::to_string(prompt).unwrap()
        )).unwrap();
        let env = vec![(
            "PATH".into(),
            std::env::join_paths([npm.as_path(), node.parent().unwrap()])
                .unwrap()
                .to_str()
                .unwrap()
                .into(),
        )];
        // Exercise both the board's bare command and an explicit npm shim.
        for program in [
            "codex".to_string(),
            npm.join("codex.cmd").to_str().unwrap().into(),
        ] {
            let argv = vec![program, prompt.into()];
            let mut s =
                Session::spawn_argv(&argv, Some(dir.path()), &env, egui::Context::default())
                    .unwrap();
            assert_eq!(s.dispatch_argv.as_ref(), Some(&argv));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let snapshot = s.snapshot_text(None).join("\n");
                let exit = s.exited();
                if snapshot.contains("NPM_PROMPT_PRESERVED") && exit == Some(0) {
                    break;
                }
                // Name the program and the exit state: a blank grid alone
                // cannot tell a slow start from a child that exited and
                // lost its output (seen once on CI, v0.7.1).
                assert!(
                    std::time::Instant::now() < deadline,
                    "npm launch failed: program {:?}, exit {exit:?}, screen:\n{}",
                    argv[0],
                    snapshot.trim_end()
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }

    #[test]
    fn spawn_argv_falls_back_to_cmd_for_shims() {
        // npm-style shim: a .cmd file is not directly CreateProcess-able, so a
        // bare Ok here proves the cmd /c fallback path actually ran.
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("fake-agent.cmd");
        std::fs::write(&shim, "@echo shim ran\r\n@exit 0\r\n").unwrap();
        let ctx = egui::Context::default();
        let argv = vec![shim.to_string_lossy().to_string()];
        assert!(Session::spawn_argv(&argv, None, &[], ctx).is_ok());
    }

    #[test]
    fn spawn_argv_refuses_cmd_fallback_for_unsafe_args() {
        // cmd.exe re-parses the whole line on the fallback: a newline ends
        // the command (the remainder would EXECUTE as follow-up commands)
        // and an embedded quote flips its quote state. Refuse loudly rather
        // than silently truncate/inject.
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("fake-agent.cmd");
        std::fs::write(&shim, "@echo shim ran\r\n@exit 0\r\n").unwrap();
        let shim = shim.to_string_lossy().to_string();
        let ctx = egui::Context::default();
        for bad in ["line one\nline two", "cr only\rtail", "say \"hi\""] {
            // Explicit .cmd path: CreateProcess silently wraps it in cmd.exe,
            // so the pre-spawn guard must refuse.
            let argv = vec![shim.clone(), bad.to_string()];
            match Session::spawn_argv(&argv, None, &[], ctx.clone()) {
                Ok(_) => panic!("{bad:?} rode the silent cmd wrap"),
                Err(e) => assert!(e.to_string().contains("cmd-shim"), "{bad:?}: {e}"),
            }
            // Bare name with no native exe: the cmd /c fallback must refuse.
            let argv = vec!["no-such-tool-xyzzy".to_string(), bad.to_string()];
            match Session::spawn_argv(&argv, None, &[], ctx.clone()) {
                Ok(_) => panic!("{bad:?} rode the cmd /c fallback"),
                Err(e) => assert!(e.to_string().contains("cmd-shim"), "{bad:?}: {e}"),
            }
        }
    }

    #[test]
    fn shell_sessions_still_spawn_with_env() {
        let ctx = egui::Context::default();
        let env = [("FOREMAN".to_string(), "1".to_string())];
        assert!(Session::spawn(Shell::Cmd, None, &env, ctx).is_ok());
    }

    fn grid_row(s: &Session, line: i32, cols: usize) -> String {
        let grid = s.term.grid();
        (0..cols)
            .map(|c| {
                let ch = grid[Line(line)][Column(c)].c;
                if ch == '\0' { ' ' } else { ch }
            })
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    /// The banner must survive the first-render shrink. Injecting at the
    /// spawn-time 80-col grid and then resizing narrower reflows the row and
    /// strands its head in scrollback (the real bug: only "…──" was visible).
    /// Contract: the note is deferred to the first resize() and fitted to the
    /// real width, so it renders on row 0, whole, never wrapped.
    #[test]
    fn inject_note_survives_first_render_shrink() {
        let ctx = egui::Context::default();
        let argv = vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "exit 0".to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        // 79 chars — the widest banner dispatch_banner() can produce.
        s.inject_note(&format!("── dispatched: {}… ──", "x".repeat(60)));
        s.resize(60, 24); // first render: pane narrower than the banner
        let row0 = grid_row(&s, 0, 60);
        assert!(
            row0.starts_with("── dispatched:"),
            "banner head missing from viewport row 0: {row0:?}"
        );
        assert!(
            row0.ends_with("… ──") && row0.chars().count() <= 60,
            "banner not fitted to width: {row0:?}"
        );
        assert!(
            !grid_row(&s, 1, 60).contains("──"),
            "banner wrapped onto row 1"
        );
        assert_eq!(
            s.term.grid().history_size(),
            0,
            "banner head stranded in scrollback"
        );
    }

    /// Wide (2-column) chars: the fit must count display columns, not chars.
    /// 49 chars of mostly-CJK is ~79 columns — a char-count fit passes it
    /// through unfitted at 60 cols and it wraps, re-stranding the head.
    #[test]
    fn inject_note_fits_wide_chars_by_display_width() {
        let ctx = egui::Context::default();
        let argv = vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "exit 0".to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.inject_note(&format!("── dispatched: {}… ──", "汉".repeat(30)));
        s.resize(60, 24);
        let row0 = grid_row(&s, 0, 60);
        assert!(
            row0.starts_with("── dispatched:") && row0.ends_with("… ──"),
            "banner head missing or unfitted on row 0: {row0:?}"
        );
        assert!(
            !grid_row(&s, 1, 60).contains("──"),
            "banner wrapped onto row 1"
        );
        assert_eq!(
            s.term.grid().history_size(),
            0,
            "banner head stranded in scrollback"
        );
    }

    /// Pane that happens to render at exactly the spawn-time 80x24: resize()
    /// early-returns on the no-op size change, but the deferred note must
    /// still flush.
    #[test]
    fn inject_note_flushes_even_when_first_resize_is_a_noop() {
        let ctx = egui::Context::default();
        let argv = vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "exit 0".to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.inject_note("── dispatched: claude -p task ──");
        s.resize(80, 24); // same as spawn size
        let row0 = grid_row(&s, 0, 80);
        assert!(
            row0.contains("dispatched: claude -p task"),
            "note not flushed on no-op resize: {row0:?}"
        );
    }

    // paste_wrap / InkScan pure tests live in ready.rs (with ReadyGate).
    use crate::ready::paste_wrap;

    #[test]
    fn paste_text_honors_bracketed_paste_and_strips_esc() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "session never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let (tx, rx) = std::sync::mpsc::channel();
        s.rx = rx;
        let writes: RecordedWrites = Arc::new(Mutex::new(Vec::new()));
        s.writer = Box::new(TitleRecordingWriter {
            title: Arc::clone(&s.osc_title),
            writes: Arc::clone(&writes),
        });

        // App enables bracketed paste → wrapped, payload ESC stripped.
        tx.send(b"\x1b[?2004h".to_vec()).unwrap();
        s.pump();
        // Empty paste / feed_text write nothing at all.
        let before_empty = writes.lock().unwrap().len();
        s.feed_paste("");
        s.feed_text("");
        assert_eq!(writes.lock().unwrap().len(), before_empty);

        s.feed_paste("a\x1b[201~b\nc");
        assert_eq!(
            writes.lock().unwrap().last().unwrap().0,
            b"\x1b[200~a[201~b\nc\x1b[201~"
        );

        // App disables it → plain bytes, ESC still stripped.
        tx.send(b"\x1b[?2004l".to_vec()).unwrap();
        s.pump();
        s.feed_paste("a\x1b[201~b\nc");
        assert_eq!(writes.lock().unwrap().last().unwrap().0, b"a[201~b\nc");

        // Raw key/byte feed is written verbatim (no bracketed wrap).
        s.feed(b"x");
        assert_eq!(writes.lock().unwrap().last().unwrap().0, b"x");
    }

    // ---- paste_needs_warning (multi-line paste confirm gate) -----------------
    #[test]
    fn multiline_paste_needs_warning_when_enabled() {
        assert!(paste_needs_warning("a\nb", true));
    }
    #[test]
    fn single_line_paste_never_warns() {
        assert!(!paste_needs_warning("ab", true));
    }
    #[test]
    fn multiline_paste_does_not_warn_when_disabled() {
        assert!(!paste_needs_warning("a\nb", false));
    }
    #[test]
    fn bare_cr_also_counts_as_multiline() {
        assert!(paste_needs_warning("a\rb", true));
    }

    #[test]
    fn session_latches_ready_after_dsr_is_answered() {
        let ctx = egui::Context::default();
        // `pause` keeps the child alive past the DSR exchange so we can observe
        // the latch (cmd /c exit could race to exit first).
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        assert!(
            !s.ready(),
            "freshly spawned: not ready until DSR is answered"
        );
        // cmd.exe sends ESC[6n at startup; pump() flushes the reply back to the
        // PTY — that first flush is the readiness latch.
        let mut became_ready = false;
        for _ in 0..750 {
            s.pump();
            if s.ready() {
                became_ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            became_ready,
            "session never became ready (DSR never answered)"
        );
    }

    #[test]
    fn pump_flushes_cpr_before_later_rx_chunks_without_advancing_ready() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "session never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let (tx, rx) = std::sync::mpsc::channel();
        s.rx = rx;
        let writes: RecordedWrites = Arc::new(Mutex::new(Vec::new()));
        s.writer = Box::new(TitleRecordingWriter {
            title: Arc::clone(&s.osc_title),
            writes: Arc::clone(&writes),
        });
        *s.osc_title.lock().unwrap() = None;
        s.resp.lock().unwrap().clear();
        s.ready_gate.clear_latch();
        s.ready_gate.pending_inject = vec!["held".to_string()];
        s.ready_gate.pending_submit = None;

        tx.send(b"\x1b[5;7H\x1b[6".to_vec()).unwrap();
        tx.send(b"n".to_vec()).unwrap();
        tx.send(b"\x1b]0;LATE\x07".to_vec()).unwrap();
        s.pump();

        let recorded = writes.lock().unwrap().clone();
        assert_eq!(recorded[0].0, b"\x1b[5;7R");
        assert_eq!(
            recorded[0].1, None,
            "later RX was parsed before the blocking CPR was written"
        );
        assert!(s.ready_gate.dsr_replied);
        assert!(!s.ready_gate.painted);
        assert!(!s.ready());
        assert_eq!(s.ready_gate.pending_inject, ["held"]);
        assert_eq!(*s.osc_title.lock().unwrap(), Some("LATE".to_string()));

        tx.send(b"X".to_vec()).unwrap();
        s.pump();

        let recorded = writes.lock().unwrap().clone();
        assert!(s.ready());
        assert!(s.ready_gate.pending_inject.is_empty());
        assert_eq!(recorded[1].0, paste_wrap("held"));
        assert_eq!(recorded[1].1.as_deref(), Some("LATE"));
    }

    #[test]
    fn failed_cpr_write_does_not_latch_readiness() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "session never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let (tx, rx) = std::sync::mpsc::channel();
        s.rx = rx;
        s.writer = Box::new(FailingWriter);
        s.resp.lock().unwrap().clear();
        s.ready_gate.clear_latch();
        s.ready_gate.pending_inject = vec!["held".to_string()];

        tx.send(b"X\x1b[6n".to_vec()).unwrap();
        s.pump();

        assert!(s.ready_gate.painted);
        assert!(!s.ready_gate.dsr_replied);
        assert!(!s.ready());
        assert_eq!(s.ready_gate.pending_inject, ["held"]);
    }

    #[test]
    fn inject_before_ready_is_queued_then_flushed() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        assert!(!s.ready(), "freshly spawned: not ready");
        // A post during the startup window must be held, not pasted (a paste now
        // gets eaten by the DSR scan), so no submit is armed yet.
        s.inject_input("hello room");
        assert!(
            s.ready_gate.pending_submit.is_none(),
            "injection before ready must not arm the submit"
        );
        assert!(
            !s.ready_gate.pending_inject.is_empty(),
            "injection before ready must be queued"
        );
        // The pump that latches readiness also flushes the held post.
        let mut flushed = false;
        for _ in 0..750 {
            s.pump();
            if s.ready() && s.ready_gate.pending_inject.is_empty() {
                flushed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(flushed, "queued post never flushed after becoming ready");
        assert!(
            s.ready_gate.pending_submit.is_some(),
            "flushing the queue arms the deferred submit"
        );
    }

    #[test]
    fn ready_waits_for_the_childs_first_paint() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        // The DSR reply alone must not latch readiness: a passthrough ConPTY
        // host answers the startup DSR microseconds after spawn, seconds
        // before the child's input path is open — bytes injected in that
        // window are eaten (the 2026-07-03 chat-delivery regression).
        // Readiness must also require the child's first visible output.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "session never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !s.snapshot_text(None).join("").trim().is_empty(),
            "ready latched before the child painted anything — \
             input injected now would be eaten by the boot window"
        );
    }

    /// Session wiring: graphics replies must not go through the DSR latch path.
    /// The gate only advances on `on_dsr_reply_flushed`; paint alone (or any
    /// write that isn't a resp flush) leaves Ready false.
    #[test]
    fn graphics_reply_path_does_not_latch_ready() {
        let mut g = crate::ready::ReadyGate::new();
        g.on_rx_chunk(b"X"); // paint half
        // Simulate: Session flushed a graphics reply without calling
        // on_dsr_reply_flushed — Ready must stay false.
        assert!(!g.ready());
        assert!(!g.dsr_replied);
        // Only an explicit DSR flush outcome latches the other half.
        g.on_dsr_reply_flushed(true);
        assert!(g.ready());
    }

    /// Submit deferral with injected clock (no real sleep). Pure timing lives
    /// in ready.rs; this pins Session::inject_input + pump_at applying writes.
    #[test]
    fn inject_input_defers_the_submit_keypress() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        for _ in 0..750 {
            s.pump();
            if s.ready() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(s.ready(), "session never became ready");

        let (tx, rx) = std::sync::mpsc::channel();
        s.rx = rx;
        let writes: RecordedWrites = Arc::new(Mutex::new(Vec::new()));
        s.writer = Box::new(TitleRecordingWriter {
            title: Arc::clone(&s.osc_title),
            writes: Arc::clone(&writes),
        });
        let _ = tx; // no further rx; only write side matters

        let t0 = std::time::Instant::now();
        // Drive inject with a known clock via the gate + pump_at (inject_input
        // uses Instant::now(); pin deadline by overwriting after inject).
        s.inject_input("hello");
        assert!(
            s.ready_gate.pending_submit.is_some(),
            "submit must be deferred, not written with the paste"
        );
        let due = s.ready_gate.pending_submit.unwrap();
        // Before deadline: pump must not fire \r.
        s.pump_at(due - std::time::Duration::from_millis(1));
        assert!(s.ready_gate.pending_submit.is_some());
        // Second post queues behind the first; it does not move the deadline.
        s.inject_input("world");
        assert_eq!(s.ready_gate.pending_submit, Some(due));
        assert_eq!(s.ready_gate.pending_inject, ["world"]);
        s.pump_at(due + std::time::Duration::from_millis(1));
        assert!(
            s.ready_gate.pending_inject.is_empty(),
            "the queued post goes out once the first is submitted"
        );
        assert!(
            s.ready_gate.pending_submit.is_some(),
            "the second post gets its own submit"
        );
        let recorded = writes.lock().unwrap().clone();
        assert!(
            recorded.iter().any(|(b, _)| b == b"\r"),
            "deferred submit must write CR; got {recorded:?}"
        );
        let _ = t0;
    }

    #[test]
    fn inject_input_reaches_child_stdin() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string(), "/c".to_string(), "pause".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        // `cmd /c pause` blocks until any key arrives on stdin. If the injected
        // bytes reach the child, pause consumes one and the process exits.
        // Wait until pause's prompt has rendered — proof the startup DSR
        // exchange resolved and the child is now blocked reading stdin
        // (bytes injected before that get eaten by the DSR scan).
        let ready = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            s.pump();
            if !grid_row(&s, 0, 80).trim().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < ready,
                "pause prompt never rendered"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        s.inject_input("hello room");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.exited().is_none() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "pause never saw the injected input"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    fn advance_scanned_places_at_the_cursor_where_the_command_completed() {
        use base64::Engine as _;
        let mut term = term_with(b"", 40, 10);
        let mut parser: Processor = Processor::new();
        let mut g = crate::graphics::Graphics::default();
        let mut replies = Vec::new();

        let rgba = [255u8, 0, 0, 255];
        let b64 = base64::engine::general_purpose::STANDARD.encode(rgba);
        // Move to row 5, col 10 (1-based CUP), then place, then keep printing —
        // all in ONE chunk. The placement must sample the moved cursor, and the
        // trailing text must land where the app expects (grid untouched by APC).
        let bytes =
            format!("AB\x1b[5;10H\x1b_Ga=T,t=d,f=32,s=1,v=1,c=2,r=1,q=2,i=3;{b64}\x1b\\tail");
        advance_scanned(
            &mut parser,
            &mut term,
            &mut g,
            bytes.as_bytes(),
            &mut replies,
        );

        assert!(replies.is_empty());
        let vp = crate::graphics::ViewportView {
            alt_screen: false,
            history_size: 0,
            display_offset: 0,
            screen_lines: 10,
        };
        let vis = g.visible(&vp);
        assert_eq!(vis.len(), 1);
        assert_eq!((vis[0].col, vis[0].line), (9, 4)); // CUP 5;10 is 0-based (4,9)

        // grid_row(&Session, ..) doesn't apply here — this test drives a bare
        // Term<VoidListener> (the sanctioned pure-parse pattern), not a Session.
        let row = |line: i32| -> String {
            (0..40)
                .map(|c| {
                    let ch = term.grid()[Line(line)][Column(c)].c;
                    if ch == '\0' { ' ' } else { ch }
                })
                .collect::<String>()
                .trim_end()
                .to_string()
        };
        assert!(row(0).starts_with("AB"));
        assert!(row(4).contains("tail")); // vte ignored the APC
    }

    /// The codex pet frame rides INSIDE a synchronized update (?2026h..?2026l):
    /// BSU, delete, save, CUP(pet spot), chunked transmit, restore, ESU — with
    /// the cursor last parked at the composer caret by the PREVIOUS block. The
    /// vte parser buffers all sync-block bytes, so a naive cursor sample at the
    /// cut reads the stale caret; the anchor must be the in-block pet CUP.
    /// Distilled from a real codex 0.142.5 rx capture (codex_pet_rx_capture).
    #[test]
    fn sync_update_frame_anchors_at_the_pet_cup_not_the_stale_caret() {
        use base64::Engine as _;
        let mut term = term_with(b"", 80, 24);
        let mut parser: Processor = Processor::new();
        let mut g = crate::graphics::Graphics::default();
        let mut replies = Vec::new();

        let rgba = [255u8, 0, 0, 255];
        let b64 = base64::engine::general_purpose::STANDARD.encode(rgba);
        let bytes = format!(
            "\x1b[14;3H\x1b[?2026l\
             \x1b[?2026h\
             \x1b_Ga=d,d=I,i=9,q=2\x1b\\\
             \x1b7\x1b[11;72H\
             \x1b_Ga=T,t=d,f=32,s=1,v=1,q=2,i=9,m=1;{b64}\x1b\\\
             \x1b_Gm=0;\x1b\\\
             \x1b8\x1b[?2026l"
        );
        advance_scanned(
            &mut parser,
            &mut term,
            &mut g,
            bytes.as_bytes(),
            &mut replies,
        );

        let vp = crate::graphics::ViewportView {
            alt_screen: false,
            history_size: 0,
            display_offset: 0,
            screen_lines: 24,
        };
        let vis = g.visible(&vp);
        assert_eq!(vis.len(), 1);
        // CUP 11;72 is 0-based (10, 71); the stale caret would be (13, 2).
        assert_eq!((vis[0].line, vis[0].col), (10, 71));
    }

    #[test]
    fn exit_is_noted_exactly_once() {
        let ctx = egui::Context::default();
        let argv = vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "exit 0".to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let mut noted = None;
        for _ in 0..750 {
            s.pump();
            if let Some(c) = s.exit_to_note() {
                noted = Some(c);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(noted, Some(0));
        assert_eq!(s.exit_to_note(), None); // second note must not fire
        assert_eq!(s.exited(), Some(0)); // plain exited() still reports
    }

    /// Closing a pane / dropping a Session must take the child process with
    /// it — an interactive shell never exits on its own when the PTY closes,
    /// and used to pile up as orphans (2,000+ found from test runs alone).
    #[test]
    fn dropping_a_session_kills_its_child() {
        let ctx = egui::Context::default();
        let argv = vec!["cmd.exe".to_string()]; // interactive — never exits by itself
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let pid = s.root_pid.expect("no root pid");
        let watch = crate::job::DeathWatch::open(pid).expect("cannot watch child");
        for _ in 0..10 {
            s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(s.exited().is_none(), "shell died prematurely");
        drop(s);
        assert!(
            watch.dead_within_ms(5000),
            "child cmd.exe survived Session drop"
        );
    }

    /// Diagnostic canary, machine-dependent: does THIS Windows' ConPTY pass a
    /// kitty graphics APC (`ESC _ G … ESC \`) through to the hosting terminal?
    /// The in-process pipeline is covered by pure tests; this exercises the OS
    /// layer in between. Run manually: cargo test --release conpty_passes -- --ignored
    #[test]
    #[ignore = "diagnostic: result depends on the OS conhost version"]
    fn conpty_passes_kitty_apc_through() {
        let ctx = egui::Context::default();
        let cmd = "Start-Sleep -Milliseconds 250; Write-Host MARKER; \
                   Write-Host ([char]27 + '_Ga=T,t=d,f=32,s=1,v=1,q=2,i=9;' \
                   + [Convert]::ToBase64String([byte[]](255,0,0,255)) + [char]27 + '\\'); \
                   $sw = [Diagnostics.Stopwatch]::StartNew(); \
                   $p = $Host.UI.RawUI.CursorPosition; \
                   $sw.Stop(); \
                   Write-Host ('AFTER_GCSBI {0},{1} ELAPSED_MS={2}' -f $p.X,$p.Y,$sw.ElapsedMilliseconds)";
        let argv = vec![
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-Command".to_string(),
            cmd.to_string(),
        ];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        let dump = std::env::temp_dir().join("foreman-conpty-apc-cpr.bin");
        let _ = std::fs::remove_file(&dump);
        s.rx_dump = std::fs::File::create(&dump).ok();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while s.exited().is_none() {
            s.pump();
            assert!(std::time::Instant::now() < deadline, "child never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.pump(); // drain anything buffered after exit
        let screen: String = (0..24).map(|r| grid_row(&s, r, 80)).collect();
        assert!(
            screen.contains("MARKER"),
            "child produced no output at all — the ConPTY host failed to run, \
             so this proves nothing about APC passthrough"
        );
        assert!(
            s.graphics.has_image(9),
            "ConPTY stripped the kitty APC before it reached the terminal"
        );
        assert!(
            screen.contains("AFTER_GCSBI"),
            "screen-buffer query never resumed after the kitty APC"
        );
        let trace = std::fs::read(&dump).unwrap_or_default();
        let trace_text = String::from_utf8_lossy(&trace);
        let latency_ms: u64 = trace_text
            .split("ELAPSED_MS=")
            .nth(1)
            .and_then(|tail| {
                tail.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok()
            })
            .expect("child did not report the post-APC query duration");
        assert!(
            latency_ms < 400,
            "post-APC screen-buffer query took {latency_ms}ms; likely hit ConPTY's 500ms CPR timeout"
        );
        let apc = trace
            .windows(3)
            .position(|window| window == b"\x1b_G")
            .expect("kitty APC missing from raw PTY trace");
        assert!(
            trace[apc..].windows(4).any(|window| window == b"\x1b[6n"),
            "ConPTY did not request a cursor report after the unknown kitty APC"
        );
        assert!(
            trace.windows(11).any(|window| window == b"<<PTY_REPLY"),
            "Foreman did not send the requested CPR"
        );
        assert!(
            !trace.windows(15).any(|window| window == b"<<PTY_REPLY_ERR"),
            "Foreman generated but failed to write the CPR"
        );
        println!("post-APC GCSBI completed in {latency_ms}ms");
    }

    /// Diagnostic canary #2, machine-dependent: does ConPTY preserve a cursor
    /// move that immediately precedes a kitty APC — (a) as a bare CUP, and
    /// (b) wrapped in codex's DECSC/CUP/APC/DECRC sandwich (net-zero cursor
    /// delta, which a diffing renderer may optimize away)? Prints the anchor
    /// each style produced; the CUP target is row 2, col 9 (0-based).
    /// Run manually: cargo test --release conpty_preserves -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: result depends on the OS conhost version"]
    fn conpty_preserves_cursor_moves_for_apc() {
        for (style, seq) in [
            ("bare CUP", "[char]27 + '[3;10H' + $img"),
            (
                "DECSC sandwich",
                "[char]27 + '7' + [char]27 + '[3;10H' + $img + [char]27 + '8'",
            ),
        ] {
            let ctx = egui::Context::default();
            let cmd = format!(
                "$img = [char]27 + '_Ga=T,t=d,f=32,s=1,v=1,q=2,i=9;' \
                 + [Convert]::ToBase64String([byte[]](255,0,0,255)) + [char]27 + '\\'; \
                 Write-Host MARKER; [Console]::Write({seq}); Start-Sleep -Milliseconds 300"
            );
            let argv = vec![
                "powershell.exe".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                cmd,
            ];
            let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while s.exited().is_none() {
                s.pump();
                assert!(std::time::Instant::now() < deadline, "child never exited");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            s.pump();
            let screen: String = (0..24).map(|r| grid_row(&s, r, 80)).collect();
            assert!(
                screen.contains("MARKER"),
                "{style}: child produced no output"
            );
            let vp = crate::graphics::ViewportView {
                alt_screen: false,
                history_size: s.term.grid().history_size(),
                display_offset: 0,
                screen_lines: s.term.grid().screen_lines(),
            };
            let vis = s.graphics.visible(&vp);
            assert_eq!(vis.len(), 1, "{style}: image never arrived");
            println!(
                "{style}: anchored at (line {}, col {}) — CUP target was (2, 9)",
                vis[0].line, vis[0].col
            );
        }
    }

    fn resize_probe_scenario(label: &str, from: (usize, usize), to: (usize, usize)) {
        resize_probe_scenario_with(label, from, to, "1..40 | % { \"line $_\" }\r");
    }

    /// Phase-0 caret probe (temporary): spawn claude, type chars with
    /// realistic gaps, record raw ConPTY bytes + per-pump model-cursor
    /// samples. Answers: does Claude Code emit ?2026 sync blocks, does it
    /// hide-bracket redraws (?25l/h), and how does its cursor move per
    /// keystroke — the evidence for replacing the caret gate.
    /// Run: cargo test --lib caret_probe_claude_typing -- --ignored --nocapture
    #[test]
    #[ignore]
    fn caret_probe_claude_typing() {
        fn esc(bytes: &[u8]) -> String {
            bytes
                .iter()
                .map(|&b| match b {
                    0x1b => "␛".to_string(),
                    b'\r' => "\\r".to_string(),
                    b'\n' => "\\n\n".to_string(),
                    0x20..=0x7e => (b as char).to_string(),
                    _ => format!("\\x{b:02x}"),
                })
                .collect()
        }
        fn count(hay: &[u8], needle: &[u8]) -> usize {
            hay.windows(needle.len()).filter(|w| *w == needle).count()
        }
        fn pump_sampled(
            s: &mut Session,
            ms: u64,
            t0: std::time::Instant,
            out: &mut Vec<(u128, i32, usize, String)>,
        ) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                let c = s.cursor_info();
                if out.last().map(|l| (l.1, l.2, l.3.clone()))
                    != Some((c.row, c.col, c.shape.clone()))
                {
                    out.push((t0.elapsed().as_millis(), c.row, c.col, c.shape));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        let dump = std::env::temp_dir().join("foreman_caret_probe_claude.bin");
        let _ = std::fs::remove_file(&dump);
        let ctx = egui::Context::default();
        let argv = vec![std::env::var("CARET_PROBE_CMD").unwrap_or("claude".to_string())];
        let cwd = std::env::current_dir().expect("cwd");
        let mut s =
            Session::spawn_argv(&argv, Some(cwd.as_path()), &[], ctx).expect("spawn failed");
        s.rx_dump = std::fs::File::create(&dump).ok();
        s.resize(100, 30);

        let t0 = std::time::Instant::now();
        let deadline = t0 + std::time::Duration::from_secs(20);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "claude never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let mut samples = Vec::new();
        // Wait until the TUI actually renders (node cold start is slow), then
        // let the startup animation finish.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
        while s
            .snapshot_text(None)
            .iter()
            .filter(|r| !r.is_empty())
            .count()
            < 3
        {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "claude UI never rendered"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_sampled(&mut s, 5000, t0, &mut samples);
        let startup_len = std::fs::metadata(&dump).map(|m| m.len()).unwrap_or(0) as usize;
        let startup_samples = samples.len();

        // Type like a human: one char every ~150ms.
        for ch in "hello world".bytes() {
            s.send(&[ch]);
            pump_sampled(&mut s, 150, t0, &mut samples);
        }
        pump_sampled(&mut s, 1000, t0, &mut samples);

        let bytes = std::fs::read(&dump).unwrap_or_default();
        let typing = &bytes[startup_len.min(bytes.len())..];
        println!("=== caret probe: claude ===");
        println!(
            "startup: {} bytes, 2026h={} 25l={} 25h={}",
            startup_len,
            count(&bytes[..startup_len], b"\x1b[?2026h"),
            count(&bytes[..startup_len], b"\x1b[?25l"),
            count(&bytes[..startup_len], b"\x1b[?25h"),
        );
        println!(
            "typing: {} bytes, 2026h={} 2026l={} 25l={} 25h={}",
            typing.len(),
            count(typing, b"\x1b[?2026h"),
            count(typing, b"\x1b[?2026l"),
            count(typing, b"\x1b[?25l"),
            count(typing, b"\x1b[?25h"),
        );
        println!("--- model-cursor samples while typing (ms row col shape) ---");
        for (ms, row, col, shape) in &samples[startup_samples..] {
            println!("{ms:>7} {row:>3} {col:>3} {shape}");
        }
        println!("--- raw typing bytes ---");
        println!("{}", esc(typing));
        println!("--- final screen ---");
        for (i, row) in s.snapshot_text(None).iter().enumerate() {
            if !row.is_empty() {
                println!("{i:3} |{row}");
            }
        }
    }

    fn resize_probe_scenario_with(
        label: &str,
        from: (usize, usize),
        to: (usize, usize),
        fill: &str,
    ) {
        fn pump_for(s: &mut Session, ms: u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        fn esc(bytes: &[u8]) -> String {
            bytes
                .iter()
                .map(|&b| match b {
                    0x1b => "␛".to_string(),
                    b'\r' => "\\r".to_string(),
                    b'\n' => "\\n\n".to_string(),
                    0x20..=0x7e => (b as char).to_string(),
                    _ => format!("\\x{b:02x}"),
                })
                .collect()
        }
        fn dump_state(s: &mut Session, label: &str) {
            let cur = s.cursor_info();
            println!("=== {label}: cursor row={} col={} ===", cur.row, cur.col);
            for (i, row) in s.snapshot_text(None).iter().enumerate() {
                if !row.is_empty() {
                    println!("{i:3} |{row}");
                }
            }
        }

        let dump = std::env::temp_dir().join(format!("foreman_resize_probe_{label}.bin"));
        let _ = std::fs::remove_file(&dump);
        let ctx = egui::Context::default();
        let shell = std::env::var("FOREMAN_PROBE_SHELL").unwrap_or("powershell.exe".into());
        let argv = vec![shell, "-NoProfile".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.rx_dump = std::fs::File::create(&dump).ok();
        s.resize(from.0, from.1);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "shell never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 1000); // let PSReadLine finish its startup render

        s.send(fill.as_bytes());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.snapshot_text(None).iter().any(|r| r.contains("line 40")) {
            assert!(std::time::Instant::now() < deadline, "output never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 500);
        let len = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) as usize;
        dump_state(&mut s, &format!("[{label}] before resize {from:?}"));
        let mark0 = len(&dump);

        s.resize(to.0, to.1);
        pump_for(&mut s, 1500);
        dump_state(&mut s, &format!("[{label}] after resize to {to:?}"));
        let mark1 = len(&dump);

        s.send(b"sdfs");
        pump_for(&mut s, 1500);
        dump_state(&mut s, &format!("[{label}] after typing sdfs"));

        let bytes = std::fs::read(&dump).unwrap_or_default();
        println!(
            "=== [{label}] raw ConPTY bytes: resize repaint ===\n{}",
            esc(&bytes[mark0.min(bytes.len())..mark1.min(bytes.len())])
        );
        println!(
            "=== [{label}] raw ConPTY bytes: typed echo ===\n{}",
            esc(&bytes[mark1.min(bytes.len())..])
        );
    }

    /// Simulate a mouse drag: step the width down 100→60 and back up at frame
    /// cadence (one Session::resize per ~16ms with pumping between), over
    /// wide `ls`-like rows that wrap when narrow. Then type and report where
    /// the echo lands relative to the prompt.
    fn drag_probe_scenario(label: &str, rows: usize) {
        fn pump_for(s: &mut Session, ms: u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
        let ctx = egui::Context::default();
        let shell = std::env::var("FOREMAN_PROBE_SHELL").unwrap_or("powershell.exe".into());
        let argv = vec![shell, "-NoProfile".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.resize(100, rows);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "shell never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 1000);
        s.send(b"1..40 | % { \"line $_ \" + (\"x\" * 80) }\r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.snapshot_text(None).iter().any(|r| r.contains("line 40")) {
            assert!(std::time::Instant::now() < deadline, "output never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 500);

        for w in (60..=100).rev().chain(60..=100).step_by(1) {
            s.resize(w, rows);
            pump_for(&mut s, 16);
        }
        pump_for(&mut s, 1500);

        s.send(b"sdfs");
        pump_for(&mut s, 1500);
        let rows_txt = s.snapshot_text(None);
        let cur = s.cursor_info();
        let echo = rows_txt.iter().position(|r| r.contains("sdfs"));
        let prompt = rows_txt.iter().rposition(|r| r.contains('>'));
        println!(
            "=== [{label}] after drag+typing: cursor row={} col={} echo_row={echo:?} prompt_row={prompt:?} ===",
            cur.row, cur.col
        );
        for (i, row) in rows_txt.iter().enumerate() {
            if !row.is_empty() {
                println!("{i:3} |{row}");
            }
        }
    }

    /// Reproduce the original width-shrink + Up-history failure. The pending
    /// input is deliberately wrapped before the resize; Up then makes
    /// PSReadLine query the console cursor and repaint the previous command.
    fn recall_probe_scenario(label: &str) {
        fn pump_for(s: &mut Session, ms: u64) {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            while std::time::Instant::now() < end {
                s.pump();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        fn esc(bytes: &[u8]) -> String {
            bytes
                .iter()
                .map(|&b| match b {
                    0x1b => "<ESC>".to_string(),
                    b'\r' => "\\r".to_string(),
                    b'\n' => "\\n\n".to_string(),
                    0x20..=0x7e => (b as char).to_string(),
                    _ => format!("\\x{b:02x}"),
                })
                .collect()
        }

        let dump = std::env::temp_dir().join(format!("foreman_resize_probe_{label}.bin"));
        let _ = std::fs::remove_file(&dump);
        let ctx = egui::Context::default();
        let argv = vec!["powershell.exe".to_string(), "-NoProfile".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.rx_dump = std::fs::File::create(&dump).ok();
        s.resize(100, 30);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "shell never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 500);
        s.send(b"1..12 | % { \"line $_\" }\r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.snapshot_text(None).iter().any(|r| r.contains("line 12")) {
            assert!(std::time::Instant::now() < deadline, "output never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        pump_for(&mut s, 500);

        let pending = format!("PENDING_{}", "z".repeat(80));
        s.send(pending.as_bytes());
        pump_for(&mut s, 500);
        let mark = std::fs::metadata(&dump).map(|m| m.len()).unwrap_or(0) as usize;

        s.resize(60, 30);
        pump_for(&mut s, 500);
        s.send(b"\x1b[A");
        pump_for(&mut s, 1500);

        let rows = s.snapshot_text(None);
        let cur = s.cursor_info();
        println!(
            "=== [{label}] after shrink+Up: cursor row={} col={} recalled_rows={:?} pending_rows={:?} ===",
            cur.row,
            cur.col,
            rows.iter()
                .enumerate()
                .filter_map(|(i, row)| row.contains("1..12").then_some(i))
                .collect::<Vec<_>>(),
            rows.iter()
                .enumerate()
                .filter_map(|(i, row)| row.contains("PENDING_").then_some(i))
                .collect::<Vec<_>>(),
        );
        for (i, row) in rows.iter().enumerate() {
            if !row.is_empty() {
                println!("{i:3} |{row}");
            }
        }
        let bytes = std::fs::read(&dump).unwrap_or_default();
        let phase = &bytes[mark.min(bytes.len())..];
        println!(
            "=== [{label}] raw ConPTY bytes + host replies: resize through Up ===\n{}",
            esc(phase)
        );
        println!(
            "=== [{label}] post-resize DSR count={} host CPR markers={} ===",
            phase.windows(4).filter(|w| *w == b"\x1b[6n").count(),
            phase.windows(11).filter(|w| *w == b"<<PTY_REPLY").count(),
        );
    }

    /// Diagnostic: does the bundled ConPTY request and consume a host cursor
    /// report before PSReadLine recalls history after a width shrink?
    /// Run: cargo test --release resize_recall_probe -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: result depends on the bundled ConPTY version"]
    fn resize_recall_probe() {
        recall_probe_scenario("recall-after-shrink");
    }

    /// Diagnostic: after width overflow and recovery, does plain input land on
    /// the visible prompt? Run with the candidate pair beside the test exe.
    /// Run: cargo test --release resize_drag_probe -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: result depends on the bundled ConPTY version"]
    fn resize_drag_probe() {
        drag_probe_scenario("drag-narrow-widen", 30);
    }

    /// Diagnostic, machine-dependent: after a pane resize, does plain typed
    /// input echo at the prompt or stranded mid-screen? Prints grid + cursor +
    /// raw ConPTY bytes for each phase so the divergence is attributable
    /// (foreman/alacritty grid state vs what ConPTY actually emitted).
    /// Run: cargo test --release resize_typing_probe -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: result depends on the OS ConPTY version"]
    fn resize_typing_probe() {
        resize_probe_scenario("grow", (100, 30), (80, 45));
        resize_probe_scenario("shrink", (100, 45), (100, 30));
        // Wide rows that wrap when the pane narrows — the reflow divergence.
        resize_probe_scenario_with(
            "wrap-narrow",
            (100, 30),
            (80, 30),
            "1..40 | % { \"line $_ \" + (\"x\" * 90) }\r",
        );
        // ...and widening back out after the wrap.
        resize_probe_scenario_with(
            "wrap-widen",
            (80, 30),
            (100, 30),
            "1..40 | % { \"line $_ \" + (\"x\" * 70) }\r",
        );
    }

    /// ConPTY anchors its layout on a height grow (zero bytes emitted, blank
    /// rows appear below) and keeps addressing the cursor by the same absolute
    /// rows. So growing must NOT pull scrollback back in — content and cursor
    /// stay put, or every subsequent absolute repaint from the child lands
    /// mid-scrollback. See docs/conpty-resize-reflow.md, second manifestation.
    #[test]
    fn height_grow_anchors_content_instead_of_pulling_scrollback() {
        let mut feed = String::new();
        for i in 1..=40 {
            feed.push_str(&format!("line {i}\r\n"));
        }
        feed.push_str("PS>");
        let mut term = term_with(feed.as_bytes(), 80, 30);
        assert_eq!(
            term.grid().cursor.point.line.0,
            29,
            "setup: prompt on the last row"
        );

        resize_anchored(&mut term, Size { cols: 80, rows: 45 });

        let rows = crate::inspect::snapshot_text(&term, None);
        assert_eq!(
            term.grid().cursor.point.line.0,
            29,
            "cursor must stay on ConPTY's row"
        );
        assert_eq!(rows[29], "PS>", "prompt row must stay anchored");
        assert!(
            rows[30..].iter().all(|r| r.is_empty()),
            "the new rows appear blank below, as in ConPTY's layout"
        );
        // The lines alacritty pulled in must go back to scrollback, not vanish.
        term.scroll_display(Scroll::Top);
        let scrolled = crate::inspect::snapshot_text(&term, None);
        assert!(
            scrolled.iter().any(|r| r == "line 1"),
            "history intact after re-anchoring"
        );
    }

    /// A live selection must keep pointing at the same content when a height
    /// grow is re-anchored: `Term::resize` rotates the selection to track the
    /// history pull, so cancelling the pull must rotate it back.
    #[test]
    fn height_grow_keeps_selection_on_its_content() {
        let mut feed = String::new();
        for i in 1..=40 {
            feed.push_str(&format!("line {i}\r\n"));
        }
        feed.push_str("PS>");
        let mut term = term_with(feed.as_bytes(), 80, 30);
        // History holds lines 1-11, so viewport row 5 shows "line 17".
        select(
            &mut term,
            SelectionType::Simple,
            (5, 0, Side::Left),
            Some((5, 6, Side::Right)),
        );
        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("line 17"),
            "setup: selection covers line 17"
        );

        resize_anchored(&mut term, Size { cols: 80, rows: 45 });

        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("line 17"),
            "selection must stick to its content across a re-anchored grow"
        );
    }

    /// Regression, machine-dependent: grow a pane taller while scrollback
    /// exists, then type. The echo and the caret must land on the prompt row,
    /// not rows above it inside old output (the height-grow divergence in
    /// docs/conpty-resize-reflow.md). Run manually:
    /// cargo test --release typed_echo_lands -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: result depends on the OS ConPTY version"]
    fn typed_echo_lands_on_the_prompt_after_a_height_grow() {
        let ctx = egui::Context::default();
        let argv = vec!["powershell.exe".to_string(), "-NoProfile".to_string()];
        let mut s = Session::spawn_argv(&argv, None, &[], ctx).expect("spawn failed");
        s.resize(100, 30);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.ready() {
            s.pump();
            assert!(
                std::time::Instant::now() < deadline,
                "shell never became ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.send(b"1..40 | % { \"line $_\" }\r");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !s.snapshot_text(None).iter().any(|r| r.contains("line 40")) {
            assert!(std::time::Instant::now() < deadline, "output never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Settle, then grow taller only — isolates the height policy from the
        // separately documented (and unfixable-cheap) width reflow divergence.
        std::thread::sleep(std::time::Duration::from_millis(300));
        s.pump();
        s.resize(100, 45);
        std::thread::sleep(std::time::Duration::from_millis(500));
        s.pump();
        s.send(b"sdfs");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !s.snapshot_text(None).iter().any(|r| r.contains("sdfs")) {
            assert!(std::time::Instant::now() < deadline, "echo never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let rows = s.snapshot_text(None);
        let echo = rows.iter().position(|r| r.contains("sdfs")).unwrap();
        let prompt = rows.iter().rposition(|r| r.contains('>')).unwrap();
        assert_eq!(
            echo,
            prompt,
            "typed echo stranded {} rows above the prompt:\n{rows:#?}",
            prompt.saturating_sub(echo)
        );
        let cur = s.cursor_info();
        assert_eq!(
            cur.row as usize, prompt,
            "caret stranded off the prompt row"
        );
    }

    /// Run the installed Codex against a loopback-only response fixture. No
    /// model service is contacted. At the old submit delay, chat stays in the
    /// composer while the initial response is pending; a later Enter sends it.
    /// Run alone: cargo test codex_chat_submit_while_busy -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: drives a real codex TUI against a loopback fixture"]
    fn codex_chat_submit_while_busy() {
        use std::net::TcpListener;
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let (request_tx, request_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(45);
            loop {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "Codex never requested a response"
                        );
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(err) => panic!("accept loopback request: {err}"),
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = [0; 65536];
                let n = stream.read(&mut request).unwrap();
                println!(
                    "loopback request: {}",
                    String::from_utf8_lossy(&request[..n])
                        .lines()
                        .next()
                        .unwrap_or("")
                );
                if request[..n].starts_with(b"GET /v1/models") {
                    stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                assert!(request[..n].starts_with(b"POST /v1/responses "));
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_fixture\"}}\n\n").unwrap();
                stream.flush().unwrap();
                request_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_secs(15));
                break;
            }
        });
        let argv = vec![
            "codex".into(),
            "--no-alt-screen".into(),
            "-c".into(),
            "model_provider=\"foreman_fixture\"".into(),
            "-c".into(),
            "model_providers.foreman_fixture.name=\"Foreman fixture\"".into(),
            "-c".into(),
            format!("model_providers.foreman_fixture.base_url=\"http://{address}/v1\""),
            "-c".into(),
            "model_providers.foreman_fixture.wire_api=\"responses\"".into(),
        ];
        let mut s = Session::spawn_argv(
            &argv,
            Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))),
            &[],
            egui::Context::default(),
        )
        .unwrap();
        let screen = |s: &Session| {
            (0..s.rows as i32)
                .map(|r| grid_row(s, r, s.cols))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !screen(&s).contains("Context 0% used") && !screen(&s).contains("? for shortcuts") {
            s.pump();
            if Instant::now() >= deadline {
                let remaining = screen(&s);
                if let Some(c) = s.child.as_mut() {
                    let _ = c.kill();
                }
                panic!("composer did not open:\n{remaining}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        s.inject_input("Start local transport fixture.");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            s.pump();
            if request_rx.try_recv().is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                let remaining = screen(&s);
                if let Some(c) = s.child.as_mut() {
                    let _ = c.kill();
                }
                panic!("initial prompt was not submitted:\n{remaining}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for i in 0..3 {
            s.inject_input(&format!("[chat p0 #{}] t1: {}", i + 1, "x".repeat(1100)));
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            s.pump();
            std::thread::sleep(Duration::from_millis(20));
        }
        let remaining = screen(&s);
        let transcript = crate::inspect::snapshot_tail(&s.term, 1000).join("\n");
        let exited = s.exited();
        if let Some(c) = s.child.as_mut() {
            let _ = c.kill();
        }
        println!("final screen:\n{remaining}");
        assert!(exited.is_none(), "Codex exited before chat was submitted");
        assert!(
            !remaining.contains("[Pasted Content")
                && remaining.contains("Ask Codex to do anything"),
            "chat text remained in the composer"
        );
        for i in 1..=3 {
            assert!(
                transcript.contains(&format!("[chat p0 #{i}]")),
                "post {i} never reached Codex"
            );
        }
    }

    /// Diagnostic capture: run the real codex TUI headlessly (pets enabled via
    /// ~/.codex/config.toml) and dump the raw post-ConPTY byte stream so pet
    /// frames can be inspected offline: where do conhost's cursor moves sit
    /// relative to the kitty chunk chain? No prompt is submitted — ambient pet
    /// frames render on idle, so this consumes zero codex usage.
    /// Run: cargo test --release codex_pet_rx_capture -- --ignored --nocapture
    /// (the default test host initializer installs the embedded OpenConsole pair).
    #[test]
    #[ignore = "diagnostic: drives a real codex TUI"]
    fn codex_pet_rx_capture() {
        let dump = std::env::temp_dir().join("foreman-codex-rx.bin");
        let _ = std::fs::remove_file(&dump);
        // Safety: set before the Session exists, removed right after spawn;
        // this #[ignore]d diagnostic runs alone.
        unsafe { std::env::set_var("FOREMAN_RX_DUMP", &dump) };
        let ctx = egui::Context::default();
        let env = [("KITTY_WINDOW_ID".to_string(), "1".to_string())];
        let argv = vec!["codex".to_string()];
        let mut s = Session::spawn_argv(
            &argv,
            Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))),
            &env,
            ctx,
        )
        .expect("spawn failed");
        unsafe { std::env::remove_var("FOREMAN_RX_DUMP") };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
        while std::time::Instant::now() < deadline && s.exited().is_none() {
            s.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let vp = crate::graphics::ViewportView {
            alt_screen: s.term.mode().contains(TermMode::ALT_SCREEN),
            history_size: s.term.grid().history_size(),
            display_offset: 0,
            screen_lines: s.term.grid().screen_lines(),
        };
        println!(
            "cursor: line {} col {}  history {}  alt {}",
            s.term.grid().cursor.point.line.0,
            s.term.grid().cursor.point.column.0,
            vp.history_size,
            vp.alt_screen,
        );
        for p in s.graphics.visible(&vp) {
            println!(
                "placed id={} at (line {}, col {}) px {}x{} cells {:?}x{:?}",
                p.id, p.line, p.col, p.w, p.h, p.cols, p.rows
            );
        }
        for r in 0..s.rows as i32 {
            println!("|{}|", grid_row(&s, r, s.cols));
        }
        if let Some(c) = s.child.as_mut() {
            let _ = c.kill();
        }
        let bytes = std::fs::read(&dump).expect("no dump written");
        println!("captured {} bytes -> {}", bytes.len(), dump.display());
        assert!(!bytes.is_empty(), "no rx captured");
    }

    /// Companion analyzer for `codex_pet_rx_capture`: walks the captured dump
    /// and prints every kitty APC header plus the raw (escaped) bytes between
    /// consecutive APCs, so the cursor moves around the chunk chain are
    /// visible. Pure file analysis — no PTY, no GUI.
    /// Run: cargo test --release codex_pet_rx_analyze -- --ignored --nocapture
    #[test]
    #[ignore = "diagnostic: analyzes a prior capture"]
    fn codex_pet_rx_analyze() {
        let dump = std::env::temp_dir().join("foreman-codex-rx.bin");
        let bytes = std::fs::read(&dump).expect("run codex_pet_rx_capture first");
        let esc = |b: &[u8]| -> String {
            b.iter()
                .map(|&c| match c {
                    0x1b => "\\e".to_string(),
                    0x20..=0x7e => (c as char).to_string(),
                    _ => format!("\\x{c:02x}"),
                })
                .collect()
        };
        let mut i = 0;
        let mut last_end = 0usize;
        while i + 2 < bytes.len() {
            if bytes[i] == 0x1b && bytes[i + 1] == b'_' && bytes[i + 2] == b'G' {
                let hdr_end = bytes[i..]
                    .iter()
                    .position(|&c| c == b';')
                    .map(|o| i + o)
                    .unwrap_or_else(|| (i + 80).min(bytes.len()));
                let mut end = bytes.len();
                let mut j = i + 3;
                while j + 1 < bytes.len() {
                    if bytes[j] == 0x1b && bytes[j + 1] == b'\\' {
                        end = j + 2;
                        break;
                    }
                    j += 1;
                }
                let gap = &bytes[last_end..i];
                let shown = if gap.len() > 600 {
                    format!(
                        "{} ...[{} bytes]... {}",
                        esc(&gap[..300]),
                        gap.len() - 600,
                        esc(&gap[gap.len() - 300..])
                    )
                } else {
                    esc(gap)
                };
                println!("GAP [{last_end}..{i}] ({}b): {shown}", gap.len());
                println!(
                    "APC @{i} len {}: {}",
                    end - i,
                    esc(&bytes[i..hdr_end.min(end)])
                );
                last_end = end;
                i = end;
            } else {
                i += 1;
            }
        }
        let tail = &bytes[last_end..(last_end + 600).min(bytes.len())];
        println!(
            "== trailing {} bytes after last APC ==\n{}",
            bytes.len() - last_end,
            esc(tail)
        );
    }

    #[test]
    #[ignore = "perf: cargo test --release scanner_overhead -- --ignored --nocapture"]
    fn scanner_overhead_on_plain_and_ansi_floods() {
        let plain = {
            let line = "x".repeat(120) + "\r\n";
            line.repeat(200_000).into_bytes() // ~24 MB
        };
        let ansi = {
            let mut v = Vec::new();
            for r in 0..200_000 {
                v.extend_from_slice(
                    format!(
                        "\x1b[{};1H\x1b[38;5;{}mrow of colorful tui text",
                        (r % 40) + 1,
                        r % 256
                    )
                    .as_bytes(),
                );
            }
            v
        };
        for (name, corpus) in [("plain", &plain), ("ansi", &ansi)] {
            let mut term = term_with(b"", 120, 40);
            let mut parser: Processor = Processor::new();
            let t0 = std::time::Instant::now();
            parser.advance(&mut term, corpus);
            let vte = t0.elapsed();
            let mut g = crate::graphics::Graphics::default();
            let t1 = std::time::Instant::now();
            let cuts = g.feed(corpus);
            let scan = t1.elapsed();
            assert!(cuts.is_empty());
            println!(
                "{name}: vte {vte:?} ({:.0} MB/s) | scanner {scan:?} ({:.0} MB/s) | overhead {:.2}%",
                corpus.len() as f64 / vte.as_secs_f64() / 1e6,
                corpus.len() as f64 / scan.as_secs_f64() / 1e6,
                100.0 * scan.as_secs_f64() / vte.as_secs_f64(),
            );
        }
    }

    fn sel_range((l0, c0): (i32, usize), (l1, c1): (i32, usize)) -> SelectionRange {
        SelectionRange {
            start: Point::new(Line(l0), Column(c0)),
            end: Point::new(Line(l1), Column(c1)),
            is_block: false,
        }
    }

    #[test]
    fn sel_viewport_range_passes_a_fully_visible_range_through() {
        let r = sel_viewport_range(sel_range((1, 2), (3, 4)), 0, 10, 20).unwrap();
        assert_eq!((r.start, r.end), ((1, 2), (3, 4)));
    }

    #[test]
    fn sel_viewport_range_shifts_with_display_offset_so_selection_sticks_to_content() {
        let r = sel_viewport_range(sel_range((1, 2), (3, 4)), 2, 10, 20).unwrap();
        assert_eq!((r.start, r.end), ((3, 2), (5, 4)));
    }

    #[test]
    fn sel_viewport_range_culls_a_start_above_the_viewport_to_the_origin() {
        // The start row is scrolled off the top; its column no longer applies
        // to the first visible row, which is mid-selection and fully covered.
        let r = sel_viewport_range(sel_range((-3, 5), (1, 4)), 1, 10, 20).unwrap();
        assert_eq!((r.start, r.end), ((0, 0), (2, 4)));
    }

    #[test]
    fn sel_viewport_range_culls_an_end_below_the_viewport_to_the_last_cell() {
        let r = sel_viewport_range(sel_range((3, 2), (12, 4)), 0, 10, 20).unwrap();
        assert_eq!((r.start, r.end), ((3, 2), (9, 19)));
    }

    #[test]
    fn sel_viewport_range_is_none_when_entirely_above_the_viewport() {
        assert!(sel_viewport_range(sel_range((-5, 0), (-2, 4)), 0, 10, 20).is_none());
    }

    #[test]
    fn sel_viewport_range_is_none_when_entirely_below_the_viewport() {
        assert!(sel_viewport_range(sel_range((2, 0), (4, 4)), 20, 10, 20).is_none());
    }

    // ---- pins of alacritty's Selection semantics (the Phase 4 contract) ----

    fn term_with(bytes: &[u8], cols: usize, rows: usize) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &Size { cols, rows }, VoidListener);
        feed_term(&mut term, bytes);
        term
    }

    fn feed_term(term: &mut Term<VoidListener>, bytes: &[u8]) {
        let mut parser: Processor = Processor::new();
        parser.advance(term, bytes);
    }

    fn select(
        term: &mut Term<VoidListener>,
        ty: SelectionType,
        (l0, c0, s0): (i32, usize, Side),
        head: Option<(i32, usize, Side)>,
    ) {
        let mut sel = Selection::new(ty, Point::new(Line(l0), Column(c0)), s0);
        if let Some((l1, c1, s1)) = head {
            sel.update(Point::new(Line(l1), Column(c1)), s1);
        }
        term.selection = Some(sel);
    }

    #[test]
    fn simple_selection_copies_the_dragged_span() {
        let mut term = term_with(b"hello world", 20, 4);
        select(
            &mut term,
            SelectionType::Simple,
            (0, 0, Side::Left),
            Some((0, 4, Side::Right)),
        );
        assert_eq!(term.selection_to_string().as_deref(), Some("hello"));
    }

    #[test]
    fn semantic_selection_expands_to_word_boundaries() {
        let mut term = term_with(b"cargo test --lib", 30, 4);
        // double-click lands mid-"test"
        select(&mut term, SelectionType::Semantic, (0, 7, Side::Left), None);
        assert_eq!(term.selection_to_string().as_deref(), Some("test"));
    }

    #[test]
    fn semantic_selection_takes_a_whole_path() {
        let mut term = term_with(b"see docs/epics/file.md here", 40, 4);
        select(&mut term, SelectionType::Semantic, (0, 8, Side::Left), None);
        assert_eq!(
            term.selection_to_string().as_deref(),
            Some("docs/epics/file.md")
        );
    }

    #[test]
    fn lines_selection_takes_the_whole_line_with_a_trailing_newline() {
        let mut term = term_with(b"alpha beta", 20, 4);
        select(&mut term, SelectionType::Lines, (0, 4, Side::Left), None);
        assert_eq!(term.selection_to_string().as_deref(), Some("alpha beta\n"));
    }

    #[test]
    fn cjk_selection_copies_whole_glyphs_and_highlights_their_full_span() {
        // 你 and 好 each occupy two columns (wide char + spacer), cols 0..=3.
        let mut term = term_with("你好".as_bytes(), 20, 4);
        select(
            &mut term,
            SelectionType::Simple,
            (0, 0, Side::Left),
            Some((0, 3, Side::Right)),
        );
        assert_eq!(term.selection_to_string().as_deref(), Some("你好"));
        let range = term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(&term))
            .unwrap();
        let vr = sel_viewport_range(range, 0, 4, 20).unwrap();
        assert_eq!(
            (vr.start, vr.end),
            ((0, 0), (0, 3)),
            "highlight spans both columns of each glyph"
        );
    }

    #[test]
    fn semantic_selection_expands_over_a_cjk_run() {
        let mut term = term_with("你好 abc".as_bytes(), 20, 4);
        // double-click on 好 (its wide cell is col 2)
        select(&mut term, SelectionType::Semantic, (0, 2, Side::Left), None);
        assert_eq!(term.selection_to_string().as_deref(), Some("你好"));
    }

    #[test]
    fn selection_sticks_to_content_as_new_output_scrolls_it_into_history() {
        let mut term = term_with(b"target", 10, 2);
        select(
            &mut term,
            SelectionType::Simple,
            (0, 0, Side::Left),
            Some((0, 5, Side::Right)),
        );
        // Two more lines push "target" into scrollback; the Term rotates the
        // selection's buffer points with it (the Q5 stick-to-content behavior).
        feed_term(&mut term, b"\r\nnext\r\nmore");
        assert_eq!(term.selection_to_string().as_deref(), Some("target"));
    }

    #[test]
    fn out_of_bounds_selection_points_are_clamped_not_panicking() {
        // Stale drag coords can outlive a grid shrink (alt-screen/resize);
        // to_range must clamp them — Line/Column indexing panics otherwise and
        // a panic in the winit callback aborts the process.
        let mut term = term_with(b"hi", 4, 2);
        select(
            &mut term,
            SelectionType::Semantic,
            (50, 50, Side::Left),
            Some((-50, 50, Side::Right)),
        );
        let _ = term.selection_to_string();
        let _ = term.selection.as_ref().and_then(|s| s.to_range(&term));
    }

    #[test]
    fn selection_survives_an_actual_grid_shrink_without_panicking() {
        let mut term = term_with(b"0123456789 the quick brown fox", 40, 10);
        select(
            &mut term,
            SelectionType::Simple,
            (0, 35, Side::Left),
            Some((8, 39, Side::Right)),
        );
        term.resize(Size { cols: 4, rows: 2 });
        if let Some(r) = term.selection.as_ref().and_then(|s| s.to_range(&term)) {
            let _ = sel_viewport_range(
                r,
                term.grid().display_offset(),
                term.screen_lines(),
                term.columns(),
            );
        }
        let _ = term.selection_to_string();
    }

    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Drives `show` for a disconnected Session one frame at a time; returns
    /// the text each frame copied to the clipboard.
    struct PaneDriver {
        ctx: egui::Context,
        rect: egui::Rect,
        t: f64,
    }

    impl PaneDriver {
        fn new(size: egui::Vec2) -> Self {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::terminal_font::load_font_definitions(&|p| {
                std::fs::read(p)
            }));
            Self {
                ctx,
                rect: egui::Rect::from_min_size(egui::Pos2::ZERO, size),
                t: 0.0,
            }
        }

        fn frame(&mut self, s: &mut Session, events: Vec<egui::Event>) -> Vec<String> {
            self.run(s, events)
                .into_iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::CopyText(t) => Some(t),
                    _ => None,
                })
                .collect()
        }

        fn run(&mut self, s: &mut Session, events: Vec<egui::Event>) -> Vec<egui::OutputCommand> {
            self.t += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(self.rect),
                time: Some(self.t),
                events,
                ..Default::default()
            };
            let rect = self.rect;
            let out = self.ctx.run_ui(input, |ui| {
                let resp = ui.interact(rect, egui::Id::new("pane"), egui::Sense::click_and_drag());
                s.show(ui, rect, true, &resp);
            });
            out.platform_output.commands
        }

        /// A frame in which this pane is not shown (input landed elsewhere,
        /// e.g. while the Session was still connected).
        fn idle(&mut self, events: Vec<egui::Event>) {
            self.t += 0.05;
            let input = egui::RawInput {
                screen_rect: Some(self.rect),
                time: Some(self.t),
                events,
                ..Default::default()
            };
            let _ = self.ctx.run_ui(input, |_| {});
        }
    }

    /// Press and release `key` in one frame: a fresh press, never repeat
    /// (egui derives `repeat` from its own keys-down state).
    fn tap(key: egui::Key) -> Vec<egui::Event> {
        let up = egui::Event::Key {
            key,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        vec![key_event(key, egui::Modifiers::NONE, false), up]
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        }
    }

    fn pointer(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn watched_disconnected(ctx: &egui::Context) -> (Session, Arc<Mutex<Vec<u8>>>) {
        let mut s = Session::disconnected_remote("desk", Vec::new(), None, ctx.clone());
        let sent = Arc::new(Mutex::new(Vec::new()));
        s.writer = Box::new(SharedWriter(sent.clone()));
        (s, sent)
    }

    #[test]
    fn a_disconnected_remote_session_reads_only_a_bare_fresh_enter() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_disconnected(&d.ctx);
        assert!(s.disconnected());
        assert_eq!(s.root_pid(), None, "restored: no process behind it");
        d.frame(&mut s, vec![]);
        d.frame(
            &mut s,
            vec![
                egui::Event::Text("ls".into()),
                key_event(egui::Key::A, egui::Modifiers::NONE, false),
                key_event(egui::Key::Enter, egui::Modifiers::CTRL, false),
                egui::Event::Paste("rm -rf\nfor real".into()),
            ],
        );
        assert!(!s.take_reconnect(), "only a bare Enter reconnects");
        assert!(s.pending_paste.is_none(), "no paste confirm for a dead PTY");
        // Enter went down while the connection was alive, and is still held
        // when ssh dies: what arrives now is key repeat.
        let enter = key_event(egui::Key::Enter, egui::Modifiers::NONE, false);
        d.idle(vec![enter.clone()]);
        d.frame(&mut s, vec![enter.clone(), enter]);
        assert!(
            !s.take_reconnect(),
            "a held Enter (key repeat) does not reconnect"
        );
        d.frame(&mut s, tap(egui::Key::Enter));
        assert!(!s.take_reconnect(), "still held: that press was repeat too");
        d.frame(&mut s, tap(egui::Key::Enter));
        assert!(s.take_reconnect());
        assert!(!s.take_reconnect(), "taken once");
        assert!(sent.lock().unwrap().is_empty(), "nothing reached the PTY");
    }

    /// The user must be able to copy the ssh error they are looking at:
    /// selection, copy-on-select, the copy shortcut and the wheel all stay
    /// local while disconnected, even when the dead app had mouse reporting
    /// on; nothing is written to the PTY.
    #[test]
    fn a_disconnected_session_keeps_selection_and_copy_and_writes_nothing() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_disconnected(&d.ctx);
        // ssh's last words, under a TUI that owned the mouse when it died.
        s.parser.advance(
            &mut s.term,
            b"\x1b[?1000h\x1b[?1006hssh: connect to host desk port 22: timed out",
        );
        d.frame(&mut s, vec![]);
        let row = 5.0;
        let (a, b) = (egui::pos2(2.0, row), egui::pos2(160.0, row));
        d.frame(&mut s, vec![egui::Event::PointerMoved(a), pointer(a, true)]);
        for x in [40.0, 100.0, 160.0] {
            d.frame(&mut s, vec![egui::Event::PointerMoved(egui::pos2(x, row))]);
        }
        let copied = d.frame(&mut s, vec![pointer(b, false)]);
        let selected = s.term.selection_to_string().expect("a local selection");
        assert!(selected.contains("connect to host"), "{selected:?}");
        if crate::config::live(&d.ctx).copy_on_select {
            assert_eq!(copied, [selected.clone()], "copy-on-select");
        }
        let copied = d.frame(&mut s, vec![egui::Event::Copy]);
        assert_eq!(copied, [selected], "the copy shortcut");
        // The wheel scrolls locally instead of reaching the app.
        d.frame(
            &mut s,
            vec![
                egui::Event::PointerMoved(egui::pos2(300.0, 100.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: egui::vec2(0.0, 3.0),
                    phase: egui::TouchPhase::Move,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        // Ctrl+C with nothing selected is not an interrupt either.
        s.term.selection = None;
        d.frame(
            &mut s,
            vec![key_event(egui::Key::C, egui::Modifiers::CTRL, false)],
        );
        assert!(
            sent.lock().unwrap().is_empty(),
            "nothing reached the PTY: {:?}",
            sent.lock().unwrap()
        );
    }

    #[test]
    fn ctrl_click_opens_a_link_while_disconnected() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_disconnected(&d.ctx);
        // Mouse reporting was on when the app died; the link still opens.
        s.parser
            .advance(&mut s.term, b"\x1b[?1000hhttps://a.io/x is the log");
        d.frame(&mut s, vec![]);
        let on_url = egui::pos2(20.0, 5.0);
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let press = |pressed| egui::Event::PointerButton {
            pos: on_url,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: ctrl,
        };
        let urls = |out: Vec<egui::OutputCommand>| -> Vec<String> {
            out.into_iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::OpenUrl(u) => Some(u.url),
                    _ => None,
                })
                .collect()
        };
        let out = d.run(&mut s, vec![egui::Event::PointerMoved(on_url), press(true)]);
        assert_eq!(urls(out), ["https://a.io/x"]);
        d.run(&mut s, vec![press(false)]);
        assert!(!s.link_press, "released");
        assert!(!s.take_reconnect());
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn with_search_open_esc_closes_it_before_enter_means_reconnect() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, _) = watched_disconnected(&d.ctx);
        d.frame(&mut s, vec![]);
        s.search.apply(crate::search::SearchCmd::Open);
        d.frame(&mut s, tap(egui::Key::Enter));
        assert!(!s.take_reconnect(), "Enter belongs to search while open");
        d.frame(&mut s, tap(egui::Key::Escape));
        assert!(!s.search_is_open(), "Esc closed search");
        assert!(!s.take_reconnect());
        d.frame(&mut s, tap(egui::Key::Enter));
        assert!(s.take_reconnect(), "now Enter reconnects");
    }

    #[test]
    fn a_click_on_the_disconnect_bar_reconnects() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_disconnected(&d.ctx);
        d.frame(&mut s, vec![]);
        let on_bar = egui::pos2(100.0, 296.0);
        d.frame(
            &mut s,
            vec![egui::Event::PointerMoved(on_bar), pointer(on_bar, true)],
        );
        d.frame(&mut s, vec![pointer(on_bar, false)]);
        assert!(s.take_reconnect());
        // A click in the grid above is a selection click, not a reconnect.
        let in_grid = egui::pos2(100.0, 40.0);
        d.frame(
            &mut s,
            vec![egui::Event::PointerMoved(in_grid), pointer(in_grid, true)],
        );
        d.frame(&mut s, vec![pointer(in_grid, false)]);
        assert!(!s.take_reconnect());
        assert!(sent.lock().unwrap().is_empty());
    }

    /// A connected Remote Claude, Ready, holding its chat, with its writes
    /// captured. No process behind it.
    fn watched_held(ctx: &egui::Context) -> (Session, Arc<Mutex<Vec<u8>>>) {
        let (mut s, sent) = watched_disconnected(ctx);
        s.dispatch_argv = Some(vec!["claude".into()]);
        s.reshape_for_test(true, true);
        s.ready_gate.on_dsr_reply_flushed(true);
        s.ready_gate.on_rx_chunk(b"X");
        s.hold_chat_until_hook(crate::remote::ChatHold::UntilStart);
        // Held long enough that the cue shows.
        s.chat_held_since = Some(std::time::Instant::now() - crate::remote::HELD_CUE_AFTER);
        (s, sent)
    }

    /// Where the held cue's action sits in a [`PaneDriver`] pane.
    fn held_cue_action(d: &mut PaneDriver) -> egui::Pos2 {
        let rect = d.rect;
        let mut at = None;
        let input = egui::RawInput {
            screen_rect: Some(rect),
            time: Some(d.t),
            ..Default::default()
        };
        let _ = d.ctx.run_ui(input, |ui| {
            let th = crate::theme::live(ui.ctx());
            let strip = rect.with_min_y(rect.max.y - disconnect_bar_height(ui));
            at = Some(
                HeldCue::layout(ui, strip, Some("claude"), &th)
                    .hit_rect
                    .center(),
            );
        });
        at.unwrap()
    }

    /// Keys typed into a held pane go to the agent (they answer its trust
    /// dialog) and never open the hold. The cue's action opens it, and the
    /// frame it does shows the full grid. Held input then goes once each, in
    /// order.
    #[test]
    fn only_the_held_cue_s_action_opens_a_hold_by_hand() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_held(&d.ctx);
        for text in ["note", "post 1", "post 2"] {
            s.inject_input(text);
        }
        d.frame(&mut s, vec![]);
        let held_rows = s.term.screen_lines();
        d.frame(
            &mut s,
            [tap(egui::Key::ArrowDown), tap(egui::Key::Enter)].concat(),
        );
        assert!(s.chat_held(), "keys never open a hold");
        let typed = std::mem::take(&mut *sent.lock().unwrap());
        assert!(!typed.is_empty(), "the keys reached the agent");
        assert!(
            !typed.windows(6).any(|w| w == b"\x1b[200~"),
            "nothing held was pasted: {typed:?}"
        );
        // A click elsewhere on the strip is not the action.
        let off = egui::pos2(4.0, 296.0);
        d.frame(
            &mut s,
            vec![egui::Event::PointerMoved(off), pointer(off, true)],
        );
        d.frame(&mut s, vec![pointer(off, false)]);
        assert!(s.chat_held());
        let action = held_cue_action(&mut d);
        // egui hit-tests against the last frame's widgets: draw the pane once
        // after the probe frame.
        d.frame(&mut s, vec![egui::Event::PointerMoved(action)]);
        d.frame(&mut s, vec![pointer(action, true)]);
        assert_eq!(s.term.screen_lines(), held_rows, "pressed, not clicked");
        d.frame(&mut s, vec![pointer(action, false)]);
        assert!(!s.chat_held(), "the action opened it");
        assert!(
            s.term.screen_lines() > held_rows,
            "the frame it opened has no cue: {} rows",
            s.term.screen_lines()
        );
        let mut t = std::time::Instant::now();
        for _ in 0..8 {
            t += crate::ready::SUBMIT_DELAY;
            s.pump_at(t);
        }
        let mut want = Vec::new();
        for text in ["note", "post 1", "post 2"] {
            want.extend(crate::ready::paste_wrap(text));
            want.push(b'\r');
        }
        assert_eq!(*sent.lock().unwrap(), want, "each once, in order");
    }

    /// A settle that has run out opens the hold in the frame laid out before
    /// the pump that lets it go: no frame shows a cue for a hold that is over.
    #[test]
    fn the_held_cue_is_gone_the_frame_a_settle_runs_out() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, _) = watched_held(&d.ctx);
        d.frame(&mut s, vec![]);
        let held_rows = s.term.screen_lines();
        let past = std::time::Instant::now()
            - crate::remote::START_SETTLE
            - std::time::Duration::from_millis(1);
        s.hook_arrived_at(crate::agent_state::HookEvent::SessionStart, past);
        assert!(!s.chat_held());
        d.frame(&mut s, vec![]);
        assert!(s.term.screen_lines() > held_rows);
    }

    #[test]
    fn the_held_cue_names_the_agent_and_its_one_action() {
        assert_eq!(
            held_cue_text(Some("claude")),
            (
                "Chat waiting until claude is ready".to_string(),
                " — ",
                "deliver now"
            )
        );
        assert_eq!(
            held_cue_text(None).0,
            "Chat waiting until the agent is ready"
        );
        assert_eq!(
            held_cue_tooltip(Some("claude")),
            "Types the waiting chat into this pane now. If claude is showing a prompt, answer it first."
        );
    }

    /// The action's hit rect spans the strip's height and 6 px past its text
    /// on each side; a narrow Win truncates the lead, never the separator or
    /// the action.
    #[test]
    fn the_held_cue_s_action_is_a_full_height_target_and_survives_truncation() {
        let mut widths = Vec::new();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::terminal_font::load_font_definitions(&|p| {
            std::fs::read(p)
        }));
        for width in [600.0, 140.0] {
            let mut got = None;
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                let th = crate::theme::live(ui.ctx());
                let bar =
                    egui::Rect::from_min_size(egui::pos2(0.0, 280.0), egui::vec2(width, 20.0));
                let c = HeldCue::layout(ui, bar, Some("claude"), &th);
                got = Some((
                    c.bar,
                    c.hit_rect,
                    c.action_rect,
                    c.lead.size().x,
                    c.sep.size().x,
                    c.action.size().x,
                ));
            });
            let (bar, hit, text, lead, sep, action) = got.unwrap();
            assert_eq!(hit.y_range(), bar.y_range(), "{width}");
            assert_eq!(hit.min.x, text.min.x - 6.0, "{width}");
            assert_eq!(hit.max.x, text.max.x + 6.0, "{width}");
            assert!(hit.max.x <= bar.max.x, "{width}: inside the strip");
            widths.push((lead, sep, action));
        }
        let (wide, narrow) = (widths[0], widths[1]);
        assert!(narrow.0 < wide.0, "the lead gave way: {widths:?}");
        assert_eq!(
            (narrow.1, narrow.2),
            (wide.1, wide.2),
            "separator and action kept"
        );
    }

    /// `chat_held` is true from the moment a hold begins; the cue, and the
    /// row it takes from the grid, waits for `HELD_CUE_AFTER`.
    #[test]
    fn the_held_cue_waits_for_a_hold_to_last() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, _) = watched_held(&d.ctx);
        s.chat_held_since = Some(std::time::Instant::now());
        d.frame(&mut s, vec![]);
        let full = s.term.screen_lines();
        assert!(s.chat_held(), "status reports it at once");
        let now = std::time::Instant::now();
        assert!(s.held_cue_in(now).is_some_and(|w| !w.is_zero()));
        s.chat_held_since = Some(now - crate::remote::HELD_CUE_AFTER);
        assert_eq!(s.held_cue_in(now), Some(std::time::Duration::ZERO));
        d.frame(&mut s, vec![]);
        assert!(s.term.screen_lines() < full, "the cue took its row");
        assert!(s.release_chat_hold());
        assert_eq!(s.held_cue_in(std::time::Instant::now()), None);
        // A normal hooked launch's hold must open well inside the wait.
        assert!(crate::remote::HELD_CUE_AFTER > crate::remote::START_SETTLE * 2);
    }

    /// No key reaches the action: it is not focusable, so Tab never lands on
    /// it and Enter or Space never press it.
    #[test]
    fn no_key_can_press_the_held_cue_s_action() {
        assert!(!HELD_CUE_SENSE.is_focusable());
        assert!(HELD_CUE_SENSE.senses_click());
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, _) = watched_held(&d.ctx);
        d.frame(&mut s, vec![]);
        let action = held_cue_action(&mut d);
        d.frame(&mut s, vec![egui::Event::PointerMoved(action)]);
        for _ in 0..4 {
            for key in [egui::Key::Tab, egui::Key::Enter, egui::Key::Space] {
                d.frame(&mut s, tap(key));
                assert!(s.chat_held(), "{key:?} opened the hold");
            }
        }
        let focused = d.ctx.memory(|m| m.focused());
        assert!(
            focused.is_none_or(|id| id == egui::Id::new("pane")),
            "focus went to {focused:?}"
        );
    }

    /// A press on the cue's strip, on its lead or its action, is not a press
    /// on the grid: an agent with mouse reporting on gets no mouse bytes.
    #[test]
    fn a_press_on_the_held_cue_sends_no_mouse_bytes() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        let (mut s, sent) = watched_held(&d.ctx);
        s.parser
            .advance(&mut s.term, b"\x1b[?1000h\x1b[?1006hClaude");
        d.frame(&mut s, vec![]);
        let action = held_cue_action(&mut d);
        let lead = egui::pos2(4.0, 296.0);
        for at in [lead, action] {
            d.frame(&mut s, vec![egui::Event::PointerMoved(at)]);
            d.frame(&mut s, vec![pointer(at, true)]);
            d.frame(&mut s, vec![pointer(at, false)]);
            assert!(
                sent.lock().unwrap().is_empty(),
                "{at:?} sent {:?}",
                sent.lock().unwrap()
            );
        }
        assert!(!s.chat_held(), "the action still works");
        // The same press on the grid does reach the agent.
        let grid = egui::pos2(100.0, 40.0);
        d.frame(
            &mut s,
            vec![egui::Event::PointerMoved(grid), pointer(grid, true)],
        );
        d.frame(&mut s, vec![pointer(grid, false)]);
        assert!(sent.lock().unwrap().starts_with(b"\x1b[<0;"));
    }

    /// Press at `from`, drag along row y=5 of the grid, release there. Returns
    /// what the release frame copied, then what the frame after it copied.
    fn drag_to_grid(
        d: &mut PaneDriver,
        s: &mut Session,
        from: egui::Pos2,
    ) -> (Vec<String>, Vec<String>) {
        d.frame(
            s,
            vec![egui::Event::PointerMoved(from), pointer(from, true)],
        );
        for x in [40.0, 100.0, 160.0] {
            d.frame(s, vec![egui::Event::PointerMoved(egui::pos2(x, 5.0))]);
        }
        let release = d.frame(s, vec![pointer(egui::pos2(160.0, 5.0), false)]);
        (release, d.frame(s, vec![]))
    }

    fn copy_on_select(ctx: &egui::Context) {
        let settings = crate::config::Settings {
            copy_on_select: true,
            ..Default::default()
        };
        crate::config::seed_live(ctx, &settings);
    }

    /// A drag that starts on the cue's strip selects nothing and, through its
    /// release frame, copies nothing: not even a selection already there.
    /// One that starts on the grid still selects and copies.
    #[test]
    fn a_drag_from_the_held_cue_starts_no_selection() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        copy_on_select(&d.ctx);
        let (mut s, sent) = watched_held(&d.ctx);
        s.parser.advance(&mut s.term, b"some text on the first row");
        d.frame(&mut s, vec![]);
        let cue = egui::pos2(4.0, 296.0);
        let copied = drag_to_grid(&mut d, &mut s, cue);
        assert!(
            s.term.selection.is_none(),
            "{:?}",
            s.term.selection_to_string()
        );
        assert_eq!(copied, (vec![], vec![]));
        assert!(s.chat_held());
        let (copied, _) = drag_to_grid(&mut d, &mut s, egui::pos2(2.0, 5.0));
        let stale = s
            .term
            .selection_to_string()
            .expect("the grid still selects");
        assert_eq!(copied, [stale.clone()], "the grid's drag copies on select");
        // The release frame of a drag from the cue leaves the old selection
        // alone and off the clipboard.
        let copied = drag_to_grid(&mut d, &mut s, cue);
        assert_eq!(copied, (vec![], vec![]), "re-copied {stale:?}");
        assert_eq!(s.term.selection_to_string(), Some(stale));
        assert!(s.chat_held());
        assert!(sent.lock().unwrap().is_empty());
    }

    /// The search bar's equivalent: a drag from the bar onto the grid
    /// selects nothing and copies nothing through its release frame.
    #[test]
    fn a_drag_from_the_search_bar_starts_no_selection_and_copies_nothing() {
        let mut d = PaneDriver::new(egui::vec2(600.0, 300.0));
        copy_on_select(&d.ctx);
        let (mut s, sent) = watched_disconnected(&d.ctx);
        s.parser.advance(&mut s.term, b"some text on the first row");
        d.frame(&mut s, vec![]);
        let (copied, _) = drag_to_grid(&mut d, &mut s, egui::pos2(2.0, 5.0));
        let stale = s.term.selection_to_string().expect("the grid selects");
        assert_eq!(copied, [stale.clone()]);
        s.search.apply(crate::search::SearchCmd::Open);
        d.frame(&mut s, vec![]);
        let bar = crate::search::search_bar_rect(d.rect);
        for from in [bar.left_center() + egui::vec2(2.0, 0.0), bar.center()] {
            let copied = drag_to_grid(&mut d, &mut s, from);
            assert_eq!(
                copied,
                (vec![], vec![]),
                "from {from:?} re-copied {stale:?}"
            );
            assert_eq!(s.term.selection_to_string().as_ref(), Some(&stale));
        }
        assert!(sent.lock().unwrap().is_empty());
    }

    #[test]
    fn injects_while_disconnected_are_held_and_handed_over() {
        let ctx = egui::Context::default();
        let (mut s, sent) = watched_disconnected(&ctx);
        s.inject_input("posted while down");
        s.pump();
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(s.take_pending_injects(), ["posted while down"]);
        // The fresh connection's typed note goes first; a note that waits
        // for a delivery rides the first carried input instead.
        let (mut fresh, _) = watched_disconnected(&ctx);
        fresh.ready_gate.pending_inject = vec!["typed note".into()];
        fresh.carry_injects(vec!["older".into(), "newer".into()]);
        assert_eq!(
            fresh.ready_gate.pending_inject,
            ["typed note", "older", "newer"]
        );
    }

    /// A one-row note is inert text that never wraps: an argv's escape, CR
    /// or newline becomes U+FFFD before the elision.
    #[test]
    fn a_note_is_written_as_inert_text_fitted_to_the_width() {
        assert_eq!(
            fit_note("── dispatched: vi a\x1b[2Jb\r\n ──", 80),
            "── dispatched: vi a\u{FFFD}[2Jb\u{FFFD}\u{FFFD} ──"
        );
        assert_eq!(fit_note("abcdefghij", 8), "abcd… ──");
        assert_eq!(fit_note("ab\x07cdefghij", 8), "ab\u{FFFD}c… ──");
        assert_eq!(note_safe("a\tb"), "a\u{FFFD}b");
    }

    #[test]
    fn a_full_note_keeps_every_character_within_the_width() {
        assert_eq!(full_note_rows("abcdef", 4), ["abcd", "ef"]);
        assert_eq!(full_note_rows("ab\ncd", 80), ["ab", "cd"]);
        // A wide char never splits across the edge.
        assert_eq!(full_note_rows("abc漢", 4), ["abc", "漢"]);
        // Control characters cannot reach the emulator.
        assert_eq!(full_note_rows("a\x1b[2Jb\r", 80), ["a\u{FFFD}[2Jb\u{FFFD}"]);
        let long = "x".repeat(250);
        let rows = full_note_rows(&long, 80);
        assert_eq!(rows.concat(), long);
        assert!(rows.iter().all(|r| r.len() <= 80));
    }

    #[test]
    fn the_disconnect_bar_says_what_enter_will_do() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let text = |ran, code, argv: &[String]| {
            disconnect_bar_text("desk", ran, code, &crate::remote::relaunch(argv))
        };
        assert_eq!(
            text(true, 255, &[]),
            "Disconnected from desk — Enter to reconnect"
        );
        assert_eq!(
            text(true, 0, &[]),
            "Disconnected from desk — Enter to reconnect"
        );
        assert_eq!(
            text(true, 1, &[]),
            "Disconnected from desk (ssh exit 1) — Enter to reconnect"
        );
        assert_eq!(
            text(false, 0, &[]),
            "Not connected to desk — Enter to connect"
        );
        assert_eq!(
            text(true, 255, &v(&["claude", "do X"])),
            "Disconnected from desk — Enter to resume claude"
        );
        assert_eq!(
            text(false, 0, &v(&["claude"])),
            "Not connected to desk — Enter to resume claude"
        );
        assert_eq!(
            text(true, 255, &v(&["grok", "do X"])),
            "Disconnected from desk — Enter to start grok fresh"
        );
        assert_eq!(
            text(true, 255, &v(&["npx", "@anthropic-ai/claude-code", "do X"])),
            "Disconnected from desk — Enter to start claude fresh through npx"
        );
        assert_eq!(
            text(true, 255, &v(&["wsl", "-d", "U", "--", "claude", "do X"])),
            "Disconnected from desk — Enter to resume claude through wsl"
        );
        // A command naming an agent foreman cannot vouch for: a shell, said
        // before Enter.
        let brief = v(&["env", "FOO=1", "claude", "do X"]);
        assert_eq!(
            text(true, 255, &brief),
            "Disconnected from desk — Enter to reconnect to a shell"
        );
        assert_eq!(
            text(false, 0, &brief),
            "Not connected to desk — Enter to connect to a shell"
        );
        // An install Session: its result, and never "resume claude" or a
        // second run of the installer, though the URL names the agent.
        let desk = crate::remote::Remote {
            name: "desk".into(),
            target: "desk".into(),
            shell: crate::remote::RemoteShell::Posix,
            base: String::new(),
            dirs: Default::default(),
        };
        let install = crate::remote_install::session_argv(&desk, "claude").unwrap();
        assert_eq!(
            text(true, 0, &install),
            "claude install finished on desk — Enter for a shell there to log in"
        );
        assert_eq!(
            text(true, 1, &install),
            "claude install on desk exited 1 — Enter for a shell there"
        );
        assert_eq!(
            text(true, 255, &install),
            "Disconnected from desk during the claude install — Enter for a shell there"
        );
        assert_eq!(
            text(false, 0, &install),
            "Not connected to desk — Enter for a shell there"
        );
    }
}
