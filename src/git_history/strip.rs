//! The Site strip along the top of both Git windows: which PC and directory
//! git runs in: a chip naming the PC (`Local` quiet, a Remote in the accent
//! so another PC is never missed), the directory in dim text beside it, then
//! the pin and Refresh. One line of fixed height whatever it holds, so a
//! change of Site never moves what is under it. The directory is cut from
//! the left: its end names it.
use super::git::Site;
use super::toolbar::{self, Glyph};
use eframe::egui;
use std::borrow::Cow;

/// Unscaled height of the strip, gap below included.
pub(super) const STRIP_H: f32 = 30.0;
const ROW_H: f32 = 24.0;
const BUTTON: f32 = 22.0;
/// The chip's height, its side padding, and the gap to the directory.
const CHIP_H: f32 = 18.0;
const CHIP_PAD: f32 = 8.0;
const GAP: f32 = 8.0;

/// The label's tooltip on this PC and on a Remote.
pub(super) const LOCAL_TIP: &str = "Git runs on this PC, in this directory";
pub(super) const REMOTE_TIP: &str = "Git runs on this Remote over ssh, in this directory there";
pub(super) const PINNED_HINT: &str = "Pinned: stays on this Site whatever terminal is focused. \
     Click to follow the focused terminal again.";
pub(super) const FOLLOW_HINT: &str = "Follows the Site of the last focused terminal in this \
     Project. Click to stay on this one.";

/// The strip's directory for a Site that has none.
const NO_DIR: &str = "no directory";

/// What the strip names for `site`: `Local` or the Remote, and the
/// directory. Borrowed, not built: this runs every frame.
pub(super) fn label(site: Option<&Site>) -> (&str, Cow<'_, str>) {
    match site {
        Some(Site::Local(dir)) => ("Local", dir.to_string_lossy()),
        Some(Site::Remote { remote, dir }) if dir.is_empty() => (remote, Cow::Borrowed(NO_DIR)),
        Some(Site::Remote { remote, dir }) => (remote, Cow::Borrowed(dir.as_str())),
        None => ("Local", Cow::Borrowed(NO_DIR)),
    }
}

/// The Refresh slot: a button, or a spinner while a read is in flight.
pub(super) enum Refresh<'a> {
    Ready(&'a str),
    Reading,
}

pub(super) struct Strip<'a> {
    /// "Local" or the Remote's name.
    pub name: &'a str,
    pub dir: &'a str,
    /// On a Remote: the chip takes the accent.
    pub remote: bool,
    /// The pin, and whether it is on; `None`: no pin.
    pub pin: Option<bool>,
    pub pin_hint: &'a str,
    pub refresh: Option<Refresh<'a>>,
}

#[derive(Default)]
pub(super) struct Clicked {
    pub pin: bool,
    pub refresh: bool,
    /// Where the Refresh button was drawn.
    #[cfg(test)]
    pub refresh_at: Option<egui::Rect>,
}

/// `name · dir`, with the front of `dir` cut to "…" until `fits` it. When
/// even `name · …` does not fit, that is returned and the painter clips it.
pub(super) fn cut_left(name: &str, dir: &str, fits: impl Fn(&str) -> bool) -> String {
    let whole = format!("{name} · {dir}");
    if fits(&whole) {
        return whole;
    }
    let cut = |k: usize| format!("{name} · …{}", &dir[k..]);
    // Char boundaries after the first: dropping more never makes it wider.
    let starts: Vec<usize> = dir.char_indices().map(|(i, _)| i).skip(1).collect();
    let (mut lo, mut hi) = (0, starts.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if fits(&cut(starts[mid])) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    starts
        .get(lo)
        .map_or_else(|| format!("{name} · …"), |&k| cut(k))
}

/// The strip's laid-out text, rebuilt only when what it shows, the room it
/// has or the font changes: a steady strip builds no strings and measures
/// nothing.
#[derive(Default)]
pub(super) struct Cache {
    key: Option<Key>,
    name: Option<std::sync::Arc<egui::Galley>>,
    dir: Option<std::sync::Arc<egui::Galley>>,
    /// The label as shown, as `name · dir`.
    pub(super) shown: String,
}

struct Key {
    name: String,
    dir: String,
    remote: bool,
    room: f32,
    font: egui::FontId,
    text: egui::Color32,
    dim: egui::Color32,
}

/// Draw the strip across the top of `rect`; returns what was clicked.
pub(super) fn show(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    strip: &Strip,
    scale: f32,
    cache: &mut Cache,
) -> Clicked {
    let th = crate::theme::live(ui.ctx());
    let row = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), ROW_H * scale));
    let mut ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(row)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    ui.set_clip_rect(row.intersect(ui.clip_rect()));
    ui.spacing_mut().item_spacing.x = 2.0 * scale;
    let side = BUTTON * scale;
    let mut clicked = Clicked::default();
    match &strip.refresh {
        Some(Refresh::Ready(hint)) => {
            let button = toolbar::button(&mut ui, Glyph::Refresh, side, true, false, hint);
            #[cfg(test)]
            {
                clicked.refresh_at = Some(button.rect);
            }
            clicked.refresh = button.clicked();
        }
        Some(Refresh::Reading) => {
            let (r, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
            egui::Spinner::new()
                .size(side * 0.7)
                .paint_at(&ui, r.shrink(side * 0.15));
        }
        None => {}
    }
    if let Some(on) = strip.pin {
        clicked.pin =
            toolbar::button(&mut ui, Glyph::Pin, side, true, on, strip.pin_hint).clicked();
    }
    let font = egui::TextStyle::Body.resolve(ui.style());
    let (chip_pad, gap) = (CHIP_PAD * scale, GAP * scale);
    let room = ui.available_width();
    let fresh = cache.key.as_ref().is_some_and(|k| {
        k.name == strip.name
            && k.dir == strip.dir
            && k.remote == strip.remote
            && k.room == room
            && k.font == font
            && k.text == th.text
            && k.dim == th.dim
    });
    if !fresh {
        let painter = ui.painter();
        let layout = |t: &str, color| painter.layout_no_wrap(t.to_owned(), font.clone(), color);
        let name = layout(strip.name, if strip.remote { th.text } else { th.dim });
        // Every candidate is `name · <dir as shown>`: only the directory
        // is measured, beside the chip.
        let lead = strip.name.len() + " · ".len();
        let beside = name.size().x + 2.0 * chip_pad + gap;
        let width = |t: &str| beside + layout(&t[lead..], th.dim).size().x;
        let whole = format!("{} · {}", strip.name, strip.dir);
        let shown = if width(&whole) <= room {
            whole
        } else {
            cut_left(strip.name, strip.dir, |t| width(t) <= room)
        };
        cache.dir = Some(layout(&shown[lead..], th.dim));
        cache.name = Some(name);
        cache.shown = shown;
        cache.key = Some(Key {
            name: strip.name.to_owned(),
            dir: strip.dir.to_owned(),
            remote: strip.remote,
            room,
            font,
            text: th.text,
            dim: th.dim,
        });
    }
    let label = egui::Rect::from_min_max(row.min, egui::pos2(row.min.x + room, row.max.y));
    ui.interact(label, ui.id().with("site"), egui::Sense::hover())
        .on_hover_text(if strip.remote { REMOTE_TIP } else { LOCAL_TIP });
    let painter = ui.painter_at(label);
    if let (Some(name), Some(dir)) = (&cache.name, &cache.dir) {
        let chip = egui::Rect::from_center_size(
            egui::pos2(row.min.x + name.size().x / 2.0 + chip_pad, row.center().y),
            egui::vec2(name.size().x + 2.0 * chip_pad, CHIP_H * scale),
        );
        let fill = if strip.remote { th.sel_bg } else { th.tab_bg };
        painter.rect_filled(
            chip,
            egui::CornerRadius::same((CHIP_H * scale / 2.0) as u8),
            fill,
        );
        painter.galley(chip.center() - name.size() / 2.0, name.clone(), th.text);
        let at = egui::pos2(chip.max.x + gap, row.center().y - dir.size().y / 2.0);
        painter.galley(at, dir.clone(), th.dim);
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_directory_is_cut_from_the_left() {
        let fits = |n: usize| move |t: &str| t.chars().count() <= n;
        let dir = r"H:\claude code\foreman";
        assert_eq!(
            cut_left("Local", dir, fits(99)),
            r"Local · H:\claude code\foreman"
        );
        assert_eq!(cut_left("Local", dir, fits(20)), r"Local · …ode\foreman");
        assert_eq!(cut_left("box", "~/src/my app", fits(12)), "box · …y app");
        // Not even the name and an ellipsis fit: that much, for the clip.
        assert_eq!(cut_left("box", "~/src/app", fits(3)), "box · …");
        // Multi-byte text is cut on a character boundary.
        assert_eq!(cut_left("box", "~/é/ü/app", fits(10)), "box · …app");
        assert_eq!(cut_left("box", "", fits(1)), "box · …");
    }

    /// A steady strip lays nothing out again; a narrower one does.
    #[test]
    fn a_steady_strip_reuses_its_text() {
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let strip = Strip {
            name: "Local",
            dir: r"H:\claude code\foreman",
            remote: false,
            pin: Some(false),
            pin_hint: "",
            refresh: Some(Refresh::Ready("")),
        };
        let mut draw = |width: f32, cache: &mut Cache| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 40.0));
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    ..Default::default()
                },
                |ui| {
                    show(ui, rect, &strip, 1.0, cache);
                },
            );
            cache.dir.clone().unwrap()
        };
        let first = draw(600.0, &mut cache);
        assert!(std::sync::Arc::ptr_eq(&first, &draw(600.0, &mut cache)));
        assert_eq!(cache.shown, r"Local · H:\claude code\foreman");
        let narrow = draw(120.0, &mut cache);
        assert!(!std::sync::Arc::ptr_eq(&first, &narrow));
        assert!(cache.shown.starts_with("Local · …"), "{}", cache.shown);
    }
}
