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
/// The chip's corners: the menu's own, so the two read as one control.
const CHIP_RADIUS: f32 = 4.0;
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
    /// The Site menu's id: the window's own, since the menu's open state
    /// lives under it.
    pub menu: egui::Id,
}

/// A choice from the Site menu under the chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Pick {
    Local,
    /// A Remote's name, as Settings spells it.
    Remote(String),
}

/// The chevron that marks the chip as a menu, and its gap from the name.
/// Shown only while there is a Remote to choose.
const CARET_W: f32 = 7.0;
const CARET_GAP: f32 = 6.0;

/// The Site menu: the launcher's where choices, one to a row, with the Site
/// shown selected.
/// Built only while the menu is open, which is what keeps the reach probes
/// to while it is on screen.
fn site_menu(ctx: &egui::Context, strip: &Strip) -> Vec<crate::hover_menu::Entry<Pick>> {
    let live = crate::config::live(ctx);
    let spots: Vec<crate::launcher::Spot> = live
        .remotes
        .iter()
        .map(|r| crate::launcher::Spot {
            name: &r.name,
            target: &r.target,
            shell: r.shell,
            reach: crate::remote_probe::reach(ctx, &r.target),
            port: None,
            agents: None,
        })
        .collect();
    let on = spots
        .iter()
        .position(|s| strip.remote && s.name.eq_ignore_ascii_case(strip.name));
    let mut segs = crate::launcher::where_segs(&spots, on, |name| {
        name.map_or(Pick::Local, |n| Pick::Remote(n.to_owned()))
    });
    // A Remote gone from Settings is still not this PC.
    if strip.remote
        && on.is_none()
        && let Some(local) = segs.first_mut()
    {
        local.selected = false;
    }
    segs.into_iter()
        .map(crate::hover_menu::Entry::Choice)
        .collect()
}

#[derive(Default)]
pub(super) struct Clicked {
    pub pin: bool,
    pub refresh: bool,
    /// A Site chosen from the chip's menu.
    pub site: Option<Pick>,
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
    pick: bool,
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
    // With no Remote there is nothing to choose: the chip is only a label.
    let pick = !crate::config::live(ui.ctx()).remotes.is_empty();
    let caret_slot = if pick {
        (CARET_GAP + CARET_W) * scale
    } else {
        0.0
    };
    let fresh = cache.key.as_ref().is_some_and(|k| {
        k.name == strip.name
            && k.dir == strip.dir
            && k.remote == strip.remote
            && k.pick == pick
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
        let beside = name.size().x + caret_slot + 2.0 * chip_pad + gap;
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
            pick,
            room,
            font,
            text: th.text,
            dim: th.dim,
        });
    }
    let label = egui::Rect::from_min_max(row.min, egui::pos2(row.min.x + room, row.max.y));
    let painter = ui.painter_at(label);
    if let (Some(name), Some(dir)) = (&cache.name, &cache.dir) {
        let chip_w = name.size().x + caret_slot + 2.0 * chip_pad;
        let chip = egui::Rect::from_center_size(
            egui::pos2(row.min.x + chip_w / 2.0, row.center().y),
            egui::vec2(chip_w, CHIP_H * scale),
        );
        // The chip opens its menu on hover, so the tooltip keeps clear of it.
        let tip_at = if pick {
            egui::Rect::from_min_max(
                egui::pos2(chip.max.x.min(label.max.x), row.min.y),
                label.max,
            )
        } else {
            label
        };
        ui.interact(tip_at, ui.id().with("site"), egui::Sense::hover())
            .on_hover_text(if strip.remote { REMOTE_TIP } else { LOCAL_TIP });
        if pick {
            let ctx = ui.ctx().clone();
            clicked.site = crate::hover_menu::show(
                &mut ui,
                strip.menu,
                chip.intersect(label),
                ctx.content_rect(),
                || site_menu(&ctx, strip),
                false,
                false,
            );
        }
        let fill = if strip.remote { th.sel_bg } else { th.tab_bg };
        painter.rect_filled(
            chip,
            egui::CornerRadius::same((CHIP_RADIUS * scale) as u8),
            fill,
        );
        let name_at = egui::pos2(chip.min.x + chip_pad, chip.center().y - name.size().y / 2.0);
        painter.galley(name_at, name.clone(), th.text);
        if pick {
            // Drawn, not a glyph: the font's "▾" sits high and small.
            let half = CARET_W * scale / 2.0;
            let c = egui::pos2(chip.max.x - chip_pad - half, chip.center().y);
            let stroke =
                egui::Stroke::new(1.2 * scale, if strip.remote { th.text } else { th.dim });
            let tip = egui::pos2(c.x, c.y + half / 2.0);
            for dx in [-half, half] {
                painter.line_segment([egui::pos2(c.x + dx, c.y - half / 2.0), tip], stroke);
            }
        }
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
            menu: egui::Id::new("steady"),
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

    /// Draws a strip on Remote `box` and returns each frame's pick.
    fn frames(ctx: &egui::Context, menu: egui::Id) -> impl FnMut(Vec<egui::Event>) -> Option<Pick> {
        let ctx = ctx.clone();
        let mut cache = Cache::default();
        move |events| {
            let strip = Strip {
                name: "box",
                dir: "~/app",
                remote: true,
                pin: Some(false),
                pin_hint: "",
                refresh: None,
                menu,
            };
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 400.0));
            let mut picked = None;
            let _ = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ui| picked = show(ui, rect, &strip, 1.0, &mut cache).site,
            );
            picked
        }
    }

    fn press(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn menu_open(ctx: &egui::Context, menu: egui::Id) -> bool {
        ctx.data(|d| d.get_temp::<bool>(menu.with("open")))
            .unwrap_or(false)
    }

    /// Inside the chip, and inside the menu's first row (Local) under it.
    const ON_CHIP: egui::Pos2 = egui::pos2(12.0, 12.0);
    const ON_LOCAL: egui::Pos2 = egui::pos2(14.0, 41.0);

    #[test]
    fn the_chip_opens_the_site_menu_and_a_segment_picks() {
        let ctx = egui::Context::default();
        let settings = crate::config::Settings {
            remotes: vec![crate::remote::Remote {
                name: "box".into(),
                target: "me@box".into(),
                shell: crate::remote::RemoteShell::Posix,
                base: String::new(),
                dirs: Default::default(),
            }],
            ..Default::default()
        };
        crate::config::seed_live(&ctx, &settings);
        let menu = egui::Id::new("pick");
        let mut frame = frames(&ctx, menu);
        assert_eq!(frame(vec![]), None);
        assert!(!menu_open(&ctx, menu));
        assert_eq!(frame(vec![egui::Event::PointerMoved(ON_CHIP)]), None);
        assert!(menu_open(&ctx, menu), "hovering the chip opens the menu");
        frame(vec![egui::Event::PointerMoved(ON_LOCAL)]);
        frame(vec![press(ON_LOCAL, true)]);
        assert_eq!(frame(vec![press(ON_LOCAL, false)]), Some(Pick::Local));
        assert!(!menu_open(&ctx, menu), "a pick closes the menu");
    }

    /// With no Remote there is nothing to choose between.
    #[test]
    fn without_a_remote_the_chip_opens_nothing() {
        let ctx = egui::Context::default();
        let menu = egui::Id::new("none");
        let mut frame = frames(&ctx, menu);
        frame(vec![]);
        frame(vec![egui::Event::PointerMoved(ON_CHIP)]);
        assert!(!menu_open(&ctx, menu));
        frame(vec![egui::Event::PointerMoved(ON_LOCAL)]);
        frame(vec![press(ON_LOCAL, true)]);
        assert_eq!(frame(vec![press(ON_LOCAL, false)]), None);
    }
}
