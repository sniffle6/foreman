//! The Site strip along the top of both Git windows: which PC and directory
//! git runs in (`Local · <dir>` or `<Remote> · <dir>`), drawn like the
//! launcher's selected where-strip segment, then the pin and Refresh. One
//! line of fixed height whatever it holds, so a change of Site never moves
//! what is under it. The directory is cut from the left: its end names it.
use super::toolbar::{self, Glyph};
use eframe::egui;

/// Unscaled height of the strip, gap below included.
pub(super) const STRIP_H: f32 = 30.0;
const ROW_H: f32 = 24.0;
const BUTTON: f32 = 22.0;
const PAD: f32 = 6.0;

/// The Refresh slot: a button, or a spinner while a read is in flight.
pub(super) enum Refresh<'a> {
    Ready(&'a str),
    Reading,
}

pub(super) struct Strip<'a> {
    /// "Local" or the Remote's name.
    pub name: &'a str,
    pub dir: &'a str,
    /// The label's tooltip.
    pub tip: &'a str,
    /// The pin, and whether it is on; `None`: no pin.
    pub pin: Option<bool>,
    pub pin_hint: &'a str,
    pub refresh: Option<Refresh<'a>>,
    /// Dim text after the label, dropped when there is no room.
    pub note: Option<&'static str>,
}

#[derive(Default)]
pub(super) struct Clicked {
    pub pin: bool,
    pub refresh: bool,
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
    label: Option<std::sync::Arc<egui::Galley>>,
    note: Option<std::sync::Arc<egui::Galley>>,
    /// The label as shown.
    pub(super) shown: String,
}

struct Key {
    name: String,
    dir: String,
    note: Option<&'static str>,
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
            clicked.refresh =
                toolbar::button(&mut ui, Glyph::Refresh, side, true, false, hint).clicked();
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
    let pad = PAD * scale;
    let room = ui.available_width();
    let fresh = cache.key.as_ref().is_some_and(|k| {
        k.name == strip.name
            && k.dir == strip.dir
            && k.note == strip.note
            && k.room == room
            && k.font == font
            && k.text == th.text
            && k.dim == th.dim
    });
    if !fresh {
        let painter = ui.painter();
        let layout = |t: String, color| painter.layout_no_wrap(t, font.clone(), color);
        let width = |t: &str| layout(t.to_owned(), th.text).size().x + 2.0 * pad;
        let whole = format!("{} · {}", strip.name, strip.dir);
        let whole_w = width(&whole);
        // The note only when the whole label still fits beside it.
        let note = strip
            .note
            .map(|n| layout(n.to_owned(), th.dim))
            .filter(|g| whole_w + g.size().x + pad <= room);
        let label_room = room - note.as_ref().map_or(0.0, |g| g.size().x + pad);
        let shown = if whole_w <= label_room {
            whole
        } else {
            cut_left(strip.name, strip.dir, |t| width(t) <= label_room)
        };
        cache.label = Some(layout(shown.clone(), th.text));
        cache.note = note;
        cache.shown = shown;
        cache.key = Some(Key {
            name: strip.name.to_owned(),
            dir: strip.dir.to_owned(),
            note: strip.note,
            room,
            font,
            text: th.text,
            dim: th.dim,
        });
    }
    if let Some(note) = &cache.note {
        ui.add_space(pad);
        let (r, response) = ui.allocate_exact_size(
            egui::vec2(note.size().x, row.height()),
            egui::Sense::hover(),
        );
        let at = egui::pos2(r.min.x, r.center().y - note.size().y / 2.0);
        ui.painter().galley(at, note.clone(), th.dim);
        response.on_hover_text(strip.tip);
    }
    let width = ui.available_width();
    let pill = egui::Rect::from_min_max(
        egui::pos2(row.min.x, row.min.y + 1.0),
        egui::pos2(row.min.x + width, row.max.y - 1.0),
    );
    ui.interact(pill, ui.id().with("site"), egui::Sense::hover())
        .on_hover_text(strip.tip);
    let painter = ui.painter_at(pill);
    let radius = egui::CornerRadius::same(4);
    painter.rect_filled(pill, radius, th.sel_bg);
    painter.rect_stroke(
        pill.shrink(0.5),
        radius,
        egui::Stroke::new(1.0, th.border_focus),
        egui::StrokeKind::Inside,
    );
    if let Some(label) = &cache.label {
        let at = egui::pos2(pill.min.x + pad, pill.center().y - label.size().y / 2.0);
        painter.galley(at, label.clone(), th.text);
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
            tip: "",
            pin: Some(false),
            pin_hint: "",
            refresh: Some(Refresh::Ready("")),
            note: None,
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
            cache.label.clone().unwrap()
        };
        let first = draw(600.0, &mut cache);
        assert!(std::sync::Arc::ptr_eq(&first, &draw(600.0, &mut cache)));
        assert_eq!(cache.shown, r"Local · H:\claude code\foreman");
        let narrow = draw(120.0, &mut cache);
        assert!(!std::sync::Arc::ptr_eq(&first, &narrow));
        assert!(cache.shown.starts_with("Local · …"), "{}", cache.shown);
    }
}
