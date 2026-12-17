//! High-contrast dark theme and precision layout primitives for the 380×560
//! tray flyout. Every card, row, pill, tile and option control goes through
//! these helpers so widths stay locked to `ui.available_width()` and nothing
//! wraps mid-token or clips on the right.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Id, Margin, Pos2,
    Rect, Response, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2,
};
use std::fmt::Debug;
use std::hash::Hash;

// Surfaces (near-black canvas → chrome → elevated cards → interactive controls)
pub const BG: Color32 = Color32::from_rgb(0x0b, 0x0e, 0x13);
pub const CHROME: Color32 = Color32::from_rgb(0x10, 0x14, 0x1c);
pub const INSET: Color32 = Color32::from_rgb(0x0f, 0x13, 0x1a);
pub const SURFACE: Color32 = Color32::from_rgb(0x16, 0x1c, 0x26);
pub const SURFACE2: Color32 = Color32::from_rgb(0x1f, 0x27, 0x35);
pub const HOVER: Color32 = Color32::from_rgb(0x28, 0x32, 0x44);
pub const ACTIVE_BG: Color32 = Color32::from_rgb(0x32, 0x3e, 0x54);

// Borders & text (high contrast: primary ~17:1, muted ~8.5:1)
pub const BORDER: Color32 = Color32::from_rgb(0x28, 0x32, 0x42);
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x3e, 0x4c, 0x63);
pub const TEXT: Color32 = Color32::from_rgb(0xf2, 0xf5, 0xfa);
pub const MUTED: Color32 = Color32::from_rgb(0xa3, 0xb0, 0xc4);
pub const DIM: Color32 = Color32::from_rgb(0x6e, 0x7b, 0x91);

// Accent & semantic state colours
pub const BLUE: Color32 = Color32::from_rgb(0x2b, 0x79, 0xf7);
pub const BLUE_HOVER: Color32 = Color32::from_rgb(0x45, 0x8b, 0xf9);
pub const BLUE_ACTIVE: Color32 = Color32::from_rgb(0x1f, 0x64, 0xd9);
pub const BLUE_TEXT: Color32 = Color32::from_rgb(0x7a, 0xb6, 0xff);
pub const GREEN: Color32 = Color32::from_rgb(0x34, 0xd3, 0x99);
pub const AMBER: Color32 = Color32::from_rgb(0xfb, 0xbf, 0x24);
pub const RED: Color32 = Color32::from_rgb(0xf8, 0x71, 0x71);
pub const RED_FILL: Color32 = Color32::from_rgb(0xd4, 0x2a, 0x2a);
pub const RED_HOVER: Color32 = Color32::from_rgb(0xe3, 0x3b, 0x3b);
pub const RED_ACTIVE: Color32 = Color32::from_rgb(0xb8, 0x20, 0x20);
pub const IDLE: Color32 = Color32::from_rgb(0x68, 0x75, 0x88);

// Protocol family accents
pub const PURPLE: Color32 = Color32::from_rgb(0xc4, 0xa1, 0xff);
pub const TEAL: Color32 = Color32::from_rgb(0x5e, 0xea, 0xd4);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use FontFamily::{Monospace, Proportional};
        s.text_styles = [
            (TextStyle::Small, FontId::new(11.0, Proportional)),
            (TextStyle::Body, FontId::new(12.5, Proportional)),
            (TextStyle::Button, FontId::new(12.5, Proportional)),
            (TextStyle::Heading, FontId::new(16.0, Proportional)),
            (TextStyle::Monospace, FontId::new(11.5, Monospace)),
        ]
        .into();
        s.interaction.selectable_labels = false;
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
        s.spacing.button_padding = Vec2::new(10.0, 4.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.combo_width = 132.0;

        // Floating scrollbar inside the outer right gutter so content width
        // never shifts or clips when scrolling activates.
        s.spacing.scroll.floating = true;
        s.spacing.scroll.floating_allocated_width = 0.0;
        s.spacing.scroll.bar_width = 5.0;
        s.spacing.scroll.bar_outer_margin = 3.0;
        s.spacing.scroll.bar_inner_margin = 0.0;

        let v = &mut s.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER_STRONG);
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(8);
        v.faint_bg_color = SURFACE;
        v.extreme_bg_color = Color32::from_rgb(0x07, 0x09, 0x0d);
        v.code_bg_color = INSET;
        v.weak_text_color = Some(MUTED);
        v.hyperlink_color = BLUE_TEXT;
        v.warn_fg_color = AMBER;
        v.error_fg_color = RED;
        v.selection.bg_fill = BLUE;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.indent_has_left_vline = false;
        v.collapsing_header_frame = false;

        let r = CornerRadius::same(7);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = r;
        for (wv, bg, stroke) in [
            (&mut w.inactive, SURFACE2, BORDER_STRONG),
            (&mut w.hovered, HOVER, Color32::from_rgb(0x5c, 0x6d, 0x87)),
            (&mut w.active, ACTIVE_BG, BLUE_TEXT),
            (&mut w.open, SURFACE2, BLUE_TEXT),
        ] {
            wv.bg_fill = bg;
            wv.weak_bg_fill = bg;
            wv.bg_stroke = Stroke::new(1.0, stroke);
            wv.fg_stroke = Stroke::new(1.4, TEXT);
            wv.corner_radius = r;
            wv.expansion = 0.0;
        }
    });
}

/// Lock a child `Ui` to its current available width so nested layouts cannot
/// expand past the right margin.
pub fn lock_width(ui: &mut Ui) -> f32 {
    let w = ui.available_width().max(1.0);
    ui.set_min_width(w);
    ui.set_max_width(w);
    w
}

// ---------------------------------------------------------------- buttons

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Primary,
    Danger,
    Secondary,
}

/// Full-width action button.
pub fn wide(ui: &mut Ui, text: &str, kind: Kind, enabled: bool) -> Response {
    let w = ui.available_width().max(1.0);
    paint_button(ui, text, kind, enabled, Some(w), 32.0, (12.5, 12.0))
}

/// Compact inline action button (Connect, Switch, Disconnect, Apply).
pub fn inline(ui: &mut Ui, text: &str, kind: Kind, enabled: bool) -> Response {
    paint_button(ui, text, kind, enabled, None, 26.0, (12.0, 11.0))
}

/// Toolbar micro-button (Rescan, Refresh, Clear, quick probes).
pub fn small(ui: &mut Ui, text: &str, enabled: bool) -> Response {
    paint_button(ui, text, Kind::Secondary, enabled, None, 23.0, (11.5, 9.0))
}

fn paint_button(
    ui: &mut Ui,
    text: &str,
    kind: Kind,
    enabled: bool,
    fixed_w: Option<f32>,
    height: f32,
    (font_size, pad_x): (f32, f32),
) -> Response {
    let font = FontId::proportional(font_size);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE);
    let w = fixed_w.unwrap_or_else(|| galley.size().x + pad_x * 2.0);
    let size = Vec2::new(w, height);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);

    let down = enabled && resp.is_pointer_button_down_on();
    let hov = enabled && resp.hovered();
    let (fill, fg, stroke) = match (kind, enabled) {
        (_, false) => (SURFACE, DIM, Stroke::new(1.0, BORDER)),
        (Kind::Primary, true) => {
            let bg = if down { BLUE_ACTIVE } else if hov { BLUE_HOVER } else { BLUE };
            let bdr = Color32::from_white_alpha(if hov { 70 } else { 32 });
            (bg, Color32::WHITE, Stroke::new(1.0, bdr))
        }
        (Kind::Danger, true) => {
            let bg = if down { RED_ACTIVE } else if hov { RED_HOVER } else { RED_FILL };
            let bdr = Color32::from_white_alpha(if hov { 70 } else { 32 });
            (bg, Color32::WHITE, Stroke::new(1.0, bdr))
        }
        (Kind::Secondary, true) => {
            let bg = if down { ACTIVE_BG } else if hov { HOVER } else { SURFACE2 };
            let bdr = if hov { Color32::from_rgb(0x58, 0x69, 0x84) } else { BORDER_STRONG };
            (bg, TEXT, Stroke::new(1.0, bdr))
        }
    };

    let p = ui.painter();
    p.rect(rect, 7.0, fill, stroke, StrokeKind::Inside);
    let text_galley = p.layout_no_wrap(text.to_string(), font, fg);
    let pos = Align2::CENTER_CENTER.anchor_size(rect.center(), text_galley.size()).min;
    p.galley(pos, text_galley, fg);
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Compact navigation back button with a vector left chevron.
#[allow(dead_code)]
pub fn back_button(ui: &mut Ui, text: &str) -> Response {
    let font = FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), TEXT);
    let size = Vec2::new(galley.size().x + 24.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hov = resp.hovered();
    let down = resp.is_pointer_button_down_on();
    let p = ui.painter();
    if hov || down {
        let bg = if down { ACTIVE_BG } else { SURFACE2 };
        p.rect(rect, 6.0, bg, Stroke::new(1.0, BORDER_STRONG), StrokeKind::Inside);
    }
    let col = if hov { TEXT } else { MUTED };
    let cx = rect.left() + 9.0;
    let cy = rect.center().y;
    let s = Stroke::new(1.6, col);
    p.line_segment([Pos2::new(cx + 2.0, cy - 4.0), Pos2::new(cx - 2.0, cy)], s);
    p.line_segment([Pos2::new(cx - 2.0, cy), Pos2::new(cx + 2.0, cy + 4.0)], s);
    let tg = p.layout_no_wrap(text.to_string(), font, col);
    p.galley(Pos2::new(rect.left() + 17.0, rect.center().y - tg.size().y * 0.5), tg, col);
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Subtle vector trashcan icon button (barely visible until hovered).
pub fn trash_button(ui: &mut Ui) -> Response {
    let size = Vec2::new(22.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hov = resp.hovered();
    let down = resp.is_pointer_button_down_on();
    let p = ui.painter();
    if hov || down {
        let bg = if down { ACTIVE_BG } else { HOVER };
        p.rect(rect, 5.0, bg, Stroke::NONE, StrokeKind::Inside);
    }
    let col = if down {
        RED
    } else if hov {
        TEXT
    } else {
        Color32::from_rgba_unmultiplied(MUTED.r(), MUTED.g(), MUTED.b(), 85)
    };
    let s = Stroke::new(1.25, col);
    let cx = rect.center().x;
    let cy = rect.center().y;
    // Handle + lid
    p.line_segment([Pos2::new(cx - 2.0, cy - 5.0), Pos2::new(cx + 2.0, cy - 5.0)], s);
    p.line_segment([Pos2::new(cx - 4.8, cy - 3.2), Pos2::new(cx + 4.8, cy - 3.2)], s);
    // Body
    p.line_segment([Pos2::new(cx - 3.6, cy - 3.2), Pos2::new(cx - 2.8, cy + 4.8)], s);
    p.line_segment([Pos2::new(cx + 3.6, cy - 3.2), Pos2::new(cx + 2.8, cy + 4.8)], s);
    p.line_segment([Pos2::new(cx - 2.8, cy + 4.8), Pos2::new(cx + 2.8, cy + 4.8)], s);
    // Inner ribs
    p.line_segment([Pos2::new(cx - 1.2, cy - 1.2), Pos2::new(cx - 1.0, cy + 2.8)], s);
    p.line_segment([Pos2::new(cx + 1.2, cy - 1.2), Pos2::new(cx + 1.0, cy + 2.8)], s);
    resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text("Dismiss")
}

/// Subtle vector `(i)` info icon button for toggling technical error details.
pub fn info_button(ui: &mut Ui, active: bool) -> Response {
    let size = Vec2::new(22.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hov = resp.hovered();
    let down = resp.is_pointer_button_down_on();
    let p = ui.painter();
    if active || hov || down {
        let bg = if down { ACTIVE_BG } else if active { SURFACE2 } else { HOVER };
        p.rect(rect, 5.0, bg, Stroke::NONE, StrokeKind::Inside);
    }
    let col = if active {
        BLUE_TEXT
    } else if hov {
        TEXT
    } else {
        Color32::from_rgba_unmultiplied(MUTED.r(), MUTED.g(), MUTED.b(), 110)
    };
    let cx = rect.center().x;
    let cy = rect.center().y;
    p.circle_stroke(Pos2::new(cx, cy), 6.2, Stroke::new(1.2, col));
    p.circle_filled(Pos2::new(cx, cy - 2.6), 0.9, col);
    p.line_segment([Pos2::new(cx, cy - 0.6), Pos2::new(cx, cy + 3.2)], Stroke::new(1.3, col));
    let tip = if active { "Hide technical details" } else { "Show technical details" };
    resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip)
}

// ---------------------------------------------------------------- surfaces & rows

/// Padded card surface for grouped controls or content.
pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::same(11))
        .show(ui, |ui| {
            lock_width(ui);
            add(ui)
        })
        .inner
}

/// Edge-to-edge card container (`0` margin) for multi-row lists and composite
/// panels with full-bleed hairline dividers.
pub fn group_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            lock_width(ui);
            ui.spacing_mut().item_spacing.y = 0.0;
            add(ui)
        })
        .inner
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RowPos {
    Single,
    First,
    Middle,
    Last,
}

impl RowPos {
    pub fn of(idx: usize, len: usize) -> Self {
        match (idx, len) {
            (_, 0 | 1) => Self::Single,
            (0, _) => Self::First,
            (i, n) if i + 1 >= n => Self::Last,
            _ => Self::Middle,
        }
    }

    fn radius(self) -> CornerRadius {
        match self {
            Self::Single => CornerRadius::same(8),
            Self::First => CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 },
            Self::Middle => CornerRadius::ZERO,
            Self::Last => CornerRadius { nw: 0, ne: 0, sw: 8, se: 8 },
        }
    }
}

/// Full-width clickable row inside a `group_card`, with an optional 3 px left
/// status accent stripe (used for Active / Needs-setup items).
pub fn group_click_row_accent(
    ui: &mut Ui,
    pos: RowPos,
    accent: Option<Color32>,
    add: impl FnOnce(&mut Ui),
) -> Response {
    ui.scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
        let hovered = ui.response().hovered();
        let bg_slot = ui.painter().add(egui::Shape::Noop);
        let accent_slot = ui.painter().add(egui::Shape::Noop);
        let frame_resp = egui::Frame::new()
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                lock_width(ui);
                add(ui);
            });
        let r = frame_resp.response.rect;
        if hovered {
            ui.painter()
                .set(bg_slot, egui::Shape::rect_filled(r, pos.radius(), HOVER.gamma_multiply(0.75)));
        } else if let Some(ac) = accent {
            ui.painter()
                .set(bg_slot, egui::Shape::rect_filled(r, pos.radius(), ac.gamma_multiply(0.06)));
        }
        if let Some(ac) = accent {
            let bar = Rect::from_min_max(
                Pos2::new(r.left() + 1.0, r.top() + 5.0),
                Pos2::new(r.left() + 3.5, r.bottom() - 5.0),
            );
            ui.painter().set(accent_slot, egui::Shape::rect_filled(bar, 1.5, ac));
        }
    })
    .response
    .on_hover_cursor(CursorIcon::PointingHand)
}

/// Full-width clickable row inside a `group_card`. Nested buttons inside `add`
/// still receive their own clicks while the rest of the row navigates.
pub fn group_click_row(ui: &mut Ui, pos: RowPos, add: impl FnOnce(&mut Ui)) -> Response {
    group_click_row_accent(ui, pos, None, add)
}

/// Full-bleed 1 px divider between bands of a `group_card`.
pub fn group_divider(ui: &mut Ui) {
    let w = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(w, 1.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, BORDER));
}

/// Hairline separator between stacked option rows inside a padded `card`.
pub fn thin_rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width().max(1.0), 11.0), Sense::hover());
    ui.painter().hline(rect.x_range(), rect.center().y, Stroke::new(1.0, BORDER));
}

/// Callout banner for manager-down, busy spinner, or errors.
pub fn callout(ui: &mut Ui, accent: Color32, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(accent.gamma_multiply(0.11))
        .stroke(Stroke::new(1.0, accent.gamma_multiply(0.48)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(11, 8))
        .show(ui, |ui| {
            lock_width(ui);
            add(ui);
        });
}

// ---------------------------------------------------------------- headings, dots & badges

/// Small uppercase section label.
pub fn section(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text.to_uppercase()).size(10.5).strong().color(MUTED));
}

/// Section header with a right-aligned toolbar widget or legend.
pub fn section_row(ui: &mut Ui, text: &str, right: impl FnOnce(&mut Ui)) {
    let w = lock_width(ui);
    ui.allocate_ui_with_layout(Vec2::new(w, 23.0), egui::Layout::left_to_right(Align::Center), |ui| {
        section(ui, text);
        ui.with_layout(egui::Layout::right_to_left(Align::Center), right);
    });
}

/// Two-column horizontal row with a minimum height so right-aligned controls
/// stay vertically centred against multi-line left content.
pub fn split_row(
    ui: &mut Ui,
    min_h: f32,
    right_w: f32,
    left: impl FnOnce(&mut Ui, f32),
    right: impl FnOnce(&mut Ui),
) {
    let avail = lock_width(ui);
    let gap = 8.0;
    let left_w = (avail - right_w - gap).max(60.0);
    ui.allocate_ui_with_layout(Vec2::new(avail, min_h), egui::Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_size(Vec2::new(avail, min_h));
        ui.set_max_width(avail);
        ui.spacing_mut().item_spacing.x = gap;
        ui.allocate_ui_with_layout(Vec2::new(left_w, min_h), egui::Layout::left_to_right(Align::Center), |ui| {
            ui.set_max_width(left_w);
            left(ui, left_w);
        });
        ui.with_layout(egui::Layout::right_to_left(Align::Center), right);
    });
}

/// Non-wrapping status pill (exact-sized so it never wraps or distorts row height).
pub fn badge(ui: &mut Ui, text: &str, color: Color32) {
    let font = FontId::proportional(10.5);
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let size = Vec2::new(galley.size().x + 14.0, 19.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        9.5,
        color.gamma_multiply(0.15),
        Stroke::new(1.0, color.gamma_multiply(0.55)),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size()).min;
    p.galley(pos, galley, color);
}

pub fn dot(ui: &mut Ui, color: Color32, r: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(r * 2.0 + 2.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), r, color);
}

/// Status indicator with a soft halo ring when active/live.
#[allow(dead_code)]
pub fn status_dot(ui: &mut Ui, color: Color32, active: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
    let p = ui.painter();
    if active {
        p.circle_filled(rect.center(), 6.5, color.gamma_multiply(0.22));
    }
    p.circle_filled(rect.center(), 4.0, color);
}

/// Crisp vector right-chevron `›` (avoids font baseline drift).
pub fn chevron_right(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 16.0), Sense::hover());
    let c = rect.center();
    let s = Stroke::new(1.6, DIM);
    let p = ui.painter();
    p.line_segment([Pos2::new(c.x - 2.0, c.y - 4.0), Pos2::new(c.x + 2.0, c.y)], s);
    p.line_segment([Pos2::new(c.x + 2.0, c.y), Pos2::new(c.x - 2.0, c.y + 4.0)], s);
}

// ---------------------------------------------------------------- segmented tabs & toggle

/// Segmented control (top tab bar) with pixel-exact column widths and a
/// smoothly gliding active pill indicator.
pub fn segmented(ui: &mut Ui, items: &[(String, bool)]) -> Option<usize> {
    let mut clicked = None;
    let total_w = ui.available_width().max(1.0);
    let (outer, _) = ui.allocate_exact_size(Vec2::new(total_w, 32.0), Sense::hover());
    ui.painter().rect(outer, 8.0, INSET, Stroke::new(1.0, BORDER), StrokeKind::Inside);

    let inner = outer.shrink(3.0);
    let n = items.len().max(1);
    let gap = 3.0;
    let usable = (inner.width() - gap * (n.saturating_sub(1) as f32)).max(1.0);
    let cell_w = usable / (n as f32);

    // Animate active pill position across segments.
    let active_idx = items.iter().position(|(_, sel)| *sel).unwrap_or(0);
    let anim_idx = ui
        .ctx()
        .animate_value_with_time(Id::unique("seg_active_pos"), active_idx as f32, 0.15);
    let pill_x = inner.left() + anim_idx * (cell_w + gap);
    let pill_rect = Rect::from_min_max(
        Pos2::new(pill_x.round(), inner.top()),
        Pos2::new((pill_x + cell_w).round().min(inner.right()), inner.bottom()),
    );

    // Reserve hover rects first, then paint the animated pill, then labels.
    let mut rects = Vec::with_capacity(n);
    let mut hovered = Vec::with_capacity(n);
    for (i, _) in items.iter().enumerate() {
        let x0 = inner.left() + (usable * (i as f32) / (n as f32)).round() + gap * (i as f32);
        let x1 = if i + 1 == n {
            inner.right()
        } else {
            inner.left() + (usable * ((i + 1) as f32) / (n as f32)).round() + gap * (i as f32)
        };
        let rect = Rect::from_min_max(Pos2::new(x0, inner.top()), Pos2::new(x1.max(x0 + 1.0), inner.bottom()));
        let resp = ui.interact(rect, Id::unique(("seg", i)), Sense::click());
        let hov = resp.hovered();
        if !items[i].1 && hov {
            ui.painter().rect_filled(rect, 6.0, HOVER.gamma_multiply(0.55));
        }
        if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
            clicked = Some(i);
        }
        rects.push(rect);
        hovered.push(hov);
    }

    let p = ui.painter();
    p.rect(pill_rect, 6.0, SURFACE2, Stroke::new(1.0, BORDER_STRONG), StrokeKind::Inside);

    for (i, (label, selected)) in items.iter().enumerate() {
        let col = if *selected || hovered[i] { TEXT } else { MUTED };
        let font = FontId::proportional(12.0);
        let galley = p.layout_no_wrap(label.clone(), font, col);
        let pos = Align2::CENTER_CENTER.anchor_size(rects[i].center(), galley.size()).min;
        p.galley(pos, galley, col);
    }
    clicked
}

/// iOS-style pill switch for boolean options.
pub fn toggle(ui: &mut Ui, on: &mut bool, enabled: bool) -> Response {
    let size = Vec2::new(34.0, 19.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let fill = if *on { BLUE } else { SURFACE2 };
    let fill = if enabled { fill } else { fill.gamma_multiply(0.45) };
    let bdr = if *on {
        if enabled { BLUE_HOVER } else { BLUE.gamma_multiply(0.5) }
    } else if resp.hovered() && enabled {
         Color32::from_rgb(0x58, 0x69, 0x84)
    } else {
        BORDER_STRONG
    };
    let p = ui.painter();
    p.rect(rect, 9.5, fill, Stroke::new(1.0, bdr), StrokeKind::Inside);
    let cx = egui::lerp((rect.left() + 9.5)..=(rect.right() - 9.5), t);
    p.circle_filled(Pos2::new(cx, rect.center().y), 6.5, if enabled { Color32::WHITE } else { MUTED });
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

// ---------------------------------------------------------------- option & kv rows

/// Width-bounded boolean option row: label + wrapping help on the left, toggle
/// flush on the right. Returns true when toggled.
pub fn option_toggle_row(ui: &mut Ui, label: &str, help: &str, on: &mut bool, enabled: bool) -> bool {
    let avail = lock_width(ui);
    let toggle_w = 34.0;
    let gap = 12.0;
    let text_w = (avail - toggle_w - gap).max(80.0);
    let mut changed = false;
    ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.allocate_ui_with_layout(Vec2::new(text_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
            ui.set_min_width(text_w);
            ui.set_max_width(text_w);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(egui::Label::new(RichText::new(label).size(12.5).strong().color(if enabled { TEXT } else { MUTED })).wrap());
            if !help.is_empty() {
                ui.add(egui::Label::new(RichText::new(help).size(11.0).color(MUTED)).wrap());
            }
        });
        ui.allocate_ui_with_layout(Vec2::new(toggle_w, 22.0), egui::Layout::right_to_left(Align::Center), |ui| {
            if toggle(ui, on, enabled).changed() {
                changed = true;
            }
        });
    });
    changed
}

/// Width-bounded dropdown option row: label + wrapping help on the left,
/// truncating `ComboBox` flush on the right.
pub fn option_combo_row(
    ui: &mut Ui,
    id_salt: impl Hash + Debug,
    label: &str,
    help: &str,
    selected: &str,
    enabled: bool,
    add_items: impl FnOnce(&mut Ui),
) {
    let avail = lock_width(ui);
    let combo_w = 136.0_f32.min((avail * 0.46).floor());
    let gap = 10.0;
    let text_w = (avail - combo_w - gap).max(80.0);
    ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.allocate_ui_with_layout(Vec2::new(text_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
            ui.set_min_width(text_w);
            ui.set_max_width(text_w);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(egui::Label::new(RichText::new(label).size(12.5).strong().color(if enabled { TEXT } else { MUTED })).wrap());
            if !help.is_empty() {
                ui.add(egui::Label::new(RichText::new(help).size(11.0).color(MUTED)).wrap());
            }
        });
        ui.allocate_ui_with_layout(Vec2::new(combo_w, 26.0), egui::Layout::top_down(Align::Max), |ui| {
            ui.set_max_width(combo_w);
            ui.add_enabled_ui(enabled, |ui| {
                egui::ComboBox::from_id_salt(id_salt)
                    .width(combo_w)
                    .truncate()
                    .selected_text(selected)
                    .show_ui(ui, add_items);
            });
        });
    });
}

/// Compact key/value row with monospace right-aligned value (About card).
#[allow(dead_code)]
pub fn kv_row(ui: &mut Ui, key: &str, val: impl AsRef<str>) {
    let avail = lock_width(ui);
    ui.horizontal(|ui| {
        ui.set_min_width(avail);
        ui.set_max_width(avail);
        ui.label(RichText::new(key).size(12.0).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(val.as_ref()).monospace().size(11.5).color(TEXT)).truncate());
        });
    });
}

// ---------------------------------------------------------------- stat strip (replaces broken tiles)

pub struct StatCell<'a> {
    pub key: &'a str,
    pub key_color: Color32,
    pub value: String,
    pub value_color: Color32,
    pub clickable: bool,
    pub tip: Option<String>,
}

impl<'a> StatCell<'a> {
    pub fn new(key: &'a str, value: impl Into<String>, value_color: Color32) -> Self {
        Self { key, key_color: MUTED, value: value.into(), value_color, clickable: false, tip: None }
    }

    #[allow(dead_code)]
    pub fn key_color(mut self, c: Color32) -> Self {
        self.key_color = c;
        self
    }

    pub fn clickable(mut self, tip: impl Into<String>) -> Self {
        self.clickable = true;
        self.tip = Some(tip.into());
        self
    }

    #[allow(dead_code)]
    pub fn tip(mut self, tip: impl Into<String>) -> Self {
        self.tip = Some(tip.into());
        self
    }
}

/// Equal-width, uniform-height top-down stat band inside a `group_card`.
/// Paints subtle inset fill, vertical `1 px` dividers, truncated single-line
/// values, and hover affordance on clickable cells.
pub fn stat_band(ui: &mut Ui, id_salt: impl Hash + Debug, cells: &[StatCell<'_>], round_bottom: bool) -> Vec<Response> {
    let total_w = ui.available_width().max(1.0);
    let h = 44.0;
    let (band, _) = ui.allocate_exact_size(Vec2::new(total_w, h), Sense::hover());
    let radius = if round_bottom {
        CornerRadius { nw: 0, ne: 0, sw: 8, se: 8 }
    } else {
        CornerRadius::ZERO
    };
    ui.painter().rect_filled(band, radius, INSET);

    let n = cells.len().max(1);
    let mut out = Vec::with_capacity(n);
    for (i, cell) in cells.iter().enumerate() {
        let x0 = band.left() + (total_w * (i as f32) / (n as f32)).round();
        let x1 = if i + 1 == n {
            band.right()
        } else {
            band.left() + (total_w * ((i + 1) as f32) / (n as f32)).round()
        };
        let rect = Rect::from_min_max(Pos2::new(x0, band.top()), Pos2::new(x1.max(x0 + 1.0), band.bottom()));
        let sense = if cell.clickable { Sense::click() } else { Sense::hover() };
        let mut resp = ui.interact(rect, Id::unique((&id_salt, i)), sense);

        if cell.clickable && resp.hovered() {
            let cell_r = match (round_bottom, i == 0, i + 1 == n) {
                (true, true, true) => CornerRadius { nw: 0, ne: 0, sw: 8, se: 8 },
                (true, true, false) => CornerRadius { nw: 0, ne: 0, sw: 8, se: 0 },
                (true, false, true) => CornerRadius { nw: 0, ne: 0, sw: 0, se: 8 },
                _ => CornerRadius::ZERO,
            };
            ui.painter().rect_filled(rect, cell_r, HOVER.gamma_multiply(0.8));
        }

        if i > 0 {
            ui.painter().vline(rect.left(), rect.top() + 6.0..=rect.bottom() - 6.0, Stroke::new(1.0, BORDER));
        }

        let pad_x = 10.0;
        let max_text_w = (rect.width() - pad_x * 2.0 - if cell.clickable { 8.0 } else { 0.0 }).max(12.0);

        // Key (top line)
        let key_text = cell.key.to_uppercase();
        let key_galley = layout_truncated(ui, &key_text, FontId::proportional(9.5), cell.key_color, max_text_w);
        ui.painter().galley(Pos2::new(rect.left() + pad_x, rect.top() + 7.0), key_galley, cell.key_color);

        if cell.clickable {
            let cx = rect.right() - 9.0;
            let cy = rect.top() + 12.0;
            let s = Stroke::new(1.4, if resp.hovered() { TEXT } else { MUTED });
            ui.painter().line_segment([Pos2::new(cx - 1.5, cy - 3.0), Pos2::new(cx + 1.5, cy)], s);
            ui.painter().line_segment([Pos2::new(cx + 1.5, cy), Pos2::new(cx - 1.5, cy + 3.0)], s);
        }

        // Value (bottom line)
        let val_max_w = (rect.width() - pad_x * 2.0).max(12.0);
        let (val_galley, truncated) = layout_truncated_flag(ui, &cell.value, FontId::proportional(12.5), cell.value_color, val_max_w);
        ui.painter().galley(Pos2::new(rect.left() + pad_x, rect.bottom() - 21.0), val_galley, cell.value_color);

        if cell.clickable {
            resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        }
        match (&cell.tip, truncated) {
            (Some(t), true) => resp = resp.on_hover_text(format!("{}\n{t}", cell.value)),
            (Some(t), false) => resp = resp.on_hover_text(t),
            (None, true) => resp = resp.on_hover_text(&cell.value),
            (None, false) => {}
        }
        out.push(resp);
    }
    out
}

pub fn layout_truncated(ui: &Ui, text: &str, font: FontId, color: Color32, max_w: f32) -> std::sync::Arc<egui::Galley> {
    layout_truncated_flag(ui, text, font, color, max_w).0
}

fn layout_truncated_flag(ui: &Ui, text: &str, font: FontId, color: Color32, max_w: f32) -> (std::sync::Arc<egui::Galley>, bool) {
    let full = ui.painter().layout_no_wrap(text.to_string(), font.clone(), color);
    if full.size().x <= max_w {
        return (full, false);
    }
    let mut job = egui::text::LayoutJob::single_section(text.to_string(), egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping {
        max_width: max_w,
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    (ui.fonts_mut(|f| f.layout_job(job)), true)
}

// ---------------------------------------------------------------- protocols

/// Short label, colour and hover text for a J2534 protocol name.
pub fn protocol_style(p: &str) -> (String, Color32, &'static str) {
    let base = p.split(' ').next().unwrap_or(p);
    match base {
        "ISO15765" | "ISO15765_PS" => ("ISO-TP".into(), BLUE_TEXT, "CAN · ISO 15765 transport (UDS, KWP on CAN)"),
        "CAN" | "CAN_PS" => ("CAN".into(), BLUE_TEXT, "CAN · raw frames"),
        "FD_CAN_PS" => ("CAN-FD".into(), BLUE_TEXT, "CAN-FD · raw frames"),
        "FD_ISO15765_PS" => ("ISO-TP FD".into(), BLUE_TEXT, "CAN-FD · ISO 15765 transport"),
        "SW_CAN_PS" => ("SW CAN".into(), TEAL, "Single-wire CAN"),
        "SW_ISO15765_PS" => ("SW ISO-TP".into(), TEAL, "Single-wire CAN · ISO-TP"),
        "FT_CAN_PS" => ("FT CAN".into(), TEAL, "Fault-tolerant CAN"),
        "FT_ISO15765_PS" => ("FT ISO-TP".into(), TEAL, "Fault-tolerant CAN · ISO-TP"),
        "ISO9141" | "ISO9141_PS" => ("ISO 9141".into(), AMBER, "K-line · ISO 9141"),
        "ISO14230" | "ISO14230_PS" => ("KWP2000".into(), AMBER, "K-line · ISO 14230 (KWP2000)"),
        "J1850VPW" | "J1850VPW_PS" => ("J1850 VPW".into(), PURPLE, "SAE J1850 VPW"),
        "J1850PWM" | "J1850PWM_PS" => ("J1850 PWM".into(), PURPLE, "SAE J1850 PWM"),
        other => (other.to_string(), TEAL, "Other protocol"),
    }
}

/// Non-wrapping protocol pill: measured once and allocated at exact size so
/// `horizontal_wrapped` wraps whole pills cleanly onto the next row instead of
/// breaking words like "CAN" into "CA/N".
pub fn protocol_pill(ui: &mut Ui, p: &str) {
    let (label, color, tip) = protocol_style(p);
    let font = FontId::proportional(11.5);
    let galley = ui.painter().layout_no_wrap(label, font, color);
    let size = Vec2::new(galley.size().x + 18.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        11.0,
        color.gamma_multiply(0.14),
        Stroke::new(1.0, color.gamma_multiply(0.50)),
        StrokeKind::Inside,
    );
    let pos = Align2::CENTER_CENTER.anchor_size(rect.center(), galley.size()).min;
    painter.galley(pos, galley, color);
    resp.on_hover_text(format!("{tip}\n({p})"));
}

/// Compact family legend ("● CAN  ● K-line  ● J1850") for protocols present.
/// Called inside a right-to-left layout.
pub fn protocol_legend(ui: &mut Ui, protos: &[String]) {
    let fams: [(&str, Color32); 4] = [("J1850", PURPLE), ("K-line", AMBER), ("CAN", BLUE_TEXT), ("other", TEAL)];
    let present = |c: Color32| protos.iter().any(|p| protocol_style(p).1 == c);
    ui.spacing_mut().item_spacing.x = 4.0;
    let mut first = true;
    for (name, c) in fams.iter().filter(|(_, c)| present(*c)) {
        if !first {
            ui.add_space(4.0);
        }
        first = false;
        ui.label(RichText::new(*name).size(10.5).color(MUTED));
        dot(ui, *c, 3.0);
    }
}

// ---------------------------------------------------------------- overflow & drawers

/// Compact square `⋯` overflow menu button matching `segmented` height (32 px).
pub fn overflow_button(ui: &mut Ui, open: bool, badge_color: Option<Color32>) -> Response {
    let size = Vec2::new(32.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hov = resp.hovered();
    let down = resp.is_pointer_button_down_on();
    let fill = if open || down {
        ACTIVE_BG
    } else if hov {
        HOVER
    } else {
        INSET
    };
    let stroke = Stroke::new(1.0, if open || hov { BORDER_STRONG } else { BORDER });
    let p = ui.painter();
    p.rect(rect, 8.0, fill, stroke, StrokeKind::Inside);
    let dot_col = if open || hov { TEXT } else { MUTED };
    let cy = rect.center().y;
    for dx in [-5.0, 0.0, 5.0] {
        p.circle_filled(Pos2::new(rect.center().x + dx, cy), 1.5, dot_col);
    }
    if let Some(bc) = badge_color {
        p.circle_filled(Pos2::new(rect.right() - 5.5, rect.top() + 5.5), 2.5, bc);
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Compact `×` close icon button for slide-over drawer headers.
pub fn close_button(ui: &mut Ui) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(24.0, 24.0), Sense::click());
    let hov = resp.hovered();
    let p = ui.painter();
    if hov {
        p.rect(rect, 6.0, HOVER, Stroke::new(1.0, BORDER_STRONG), StrokeKind::Inside);
    }
    let col = if hov { TEXT } else { MUTED };
    let c = rect.center();
    let s = Stroke::new(1.6, col);
    p.line_segment([Pos2::new(c.x - 4.0, c.y - 4.0), Pos2::new(c.x + 4.0, c.y + 4.0)], s);
    p.line_segment([Pos2::new(c.x + 4.0, c.y - 4.0), Pos2::new(c.x - 4.0, c.y + 4.0)], s);
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Cubic ease-out curve for crisp UI slide/fade animations.
pub fn ease_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    1.0 - (1.0 - c).powi(3)
}

/// Clean inline drill-in page header: compact square `‹` icon button directly
/// to the left of the page title and optional subtitle (saves vertical space
/// and anchors navigation cleanly to the heading). Returns `true` on Back click.
pub fn page_header(ui: &mut Ui, back_label: &str, title: &str, subtitle: Option<&str>) -> bool {
    let avail = lock_width(ui);
    let mut go_back = false;
    let btn_sz = 28.0;
    let gap = 10.0;
    let h = if subtitle.is_some() { 34.0 } else { 28.0 };
    let text_w = (avail - btn_sz - gap).max(80.0);

    ui.allocate_ui_with_layout(Vec2::new(avail, h), egui::Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = gap;

        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(btn_sz), Sense::click());
        let hov = resp.hovered();
        let down = resp.is_pointer_button_down_on();
        let bg = if down {
            ACTIVE_BG
        } else if hov {
            HOVER
        } else {
            SURFACE
        };
        let bdr = if hov || down { BORDER_STRONG } else { BORDER };
        let p = ui.painter();
        p.rect(rect, 7.0, bg, Stroke::new(1.0, bdr), StrokeKind::Inside);
        let col = if hov || down { TEXT } else { MUTED };
        let c = rect.center();
        let s = Stroke::new(1.7, col);
        p.line_segment([Pos2::new(c.x + 2.0, c.y - 4.5), Pos2::new(c.x - 2.5, c.y)], s);
        p.line_segment([Pos2::new(c.x - 2.5, c.y), Pos2::new(c.x + 2.0, c.y + 4.5)], s);
        if resp
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(format!("Back to {back_label}"))
            .clicked()
        {
            go_back = true;
        }

        ui.allocate_ui_with_layout(Vec2::new(text_w, h), egui::Layout::top_down(Align::Min), |ui| {
            ui.set_max_width(text_w);
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add(egui::Label::new(RichText::new(title).size(14.5).strong().color(TEXT)).truncate());
            if let Some(sub) = subtitle {
                ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(MUTED)).truncate());
            }
        });
    });
    ui.add_space(6.0);
    go_back
}

/// Compact centered floating popover card over a dimmed scrim (used for
/// lightweight utility pickers like Serial Port or Bench Simulator).
/// Returns `true` if dismissed (scrim click, `×`, or Esc).
pub fn modal_popover(
    ctx: &egui::Context,
    id_salt: &str,
    title: &str,
    subtitle: Option<&str>,
    progress: f32,
    body: impl FnOnce(&mut Ui),
) -> bool {
    let full = ctx.content_rect();
    let ease = ease_out_cubic(progress);
    let pop_w = (full.width() - 28.0).max(260.0);
    let y_off = (-10.0 * (1.0 - ease)).round();

    let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape));

    egui::Area::new(Id::unique(("pop_scrim", id_salt)))
        .order(egui::Order::Middle)
        .fixed_pos(full.min)
        .show(ctx, |ui| {
            let (r, resp) = ui.allocate_exact_size(full.size(), Sense::click());
            let alpha = (140.0 * ease).round().clamp(0.0, 255.0) as u8;
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha(alpha));
            if resp.clicked() {
                close = true;
            }
        });

    egui::Area::new(Id::unique(("pop_card", id_salt)))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::new(0.0, y_off))
        .show(ctx, |ui| {
            ui.set_min_width(pop_w);
            ui.set_max_width(pop_w);
            egui::Frame::new()
                .fill(BG)
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(11))
                .shadow(egui::Shadow {
                    offset: [0, 8],
                    blur: 22,
                    spread: 0,
                    color: Color32::from_black_alpha(165),
                })
                .inner_margin(Margin::ZERO)
                .show(ui, |ui| {
                    ui.set_min_width(pop_w);
                    ui.set_max_width(pop_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    egui::Frame::new()
                        .fill(CHROME)
                        .corner_radius(CornerRadius { nw: 11, ne: 11, sw: 0, se: 0 })
                        .inner_margin(Margin { left: 14, right: 10, top: 10, bottom: 9 })
                        .show(ui, |ui| {
                            lock_width(ui);
                            let h = if subtitle.is_some() { 32.0 } else { 24.0 };
                            split_row(
                                ui,
                                h,
                                28.0,
                                |ui, left_w| {
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(left_w, h),
                                        egui::Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.set_max_width(left_w);
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(title).size(13.5).strong().color(TEXT),
                                                )
                                                .truncate(),
                                            );
                                            if let Some(sub) = subtitle {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(sub).size(10.5).color(MUTED),
                                                    )
                                                    .truncate(),
                                                );
                                            }
                                        },
                                    );
                                },
                                |ui| {
                                    if close_button(ui).clicked() {
                                        close = true;
                                    }
                                },
                            );
                        });
                    group_divider(ui);

                    egui::Frame::new()
                        .inner_margin(Margin { left: 14, right: 14, top: 10, bottom: 14 })
                        .show(ui, |ui| {
                            lock_width(ui);
                            ui.spacing_mut().item_spacing.y = 6.0;
                            body(ui);
                        });
                });
        });

    close
}

/// Clickable menu row inside a floating overflow popover.
pub fn popover_row(
    ui: &mut Ui,
    label: &str,
    right_hint: Option<(&str, Color32)>,
    enabled: bool,
) -> Response {
    let w = lock_width(ui);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), sense);
    let hov = enabled && resp.hovered();
    let p = ui.painter();
    if hov {
        p.rect_filled(rect, 6.0, HOVER);
    }
    let fg = if enabled { TEXT } else { DIM };
    let lg = p.layout_no_wrap(label.to_string(), FontId::proportional(12.0), fg);
    p.galley(Pos2::new(rect.left() + 9.0, rect.center().y - lg.size().y * 0.5), lg, fg);
    if let Some((hint, hcol)) = right_hint {
        let hg = p.layout_no_wrap(hint.to_string(), FontId::proportional(10.5), hcol);
        p.galley(
            Pos2::new(rect.right() - 9.0 - hg.size().x, rect.center().y - hg.size().y * 0.5),
            hg,
            hcol,
        );
    }
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}


