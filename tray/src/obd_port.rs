//! Vector-painted SAE J1962 (OBD-II) 16-pin connector diagram in two sizes:
//! - `draw_mini`: compact plug for the Status tab with per-pin hover labels and
//!   click-to-expand into the Pin Mux drawer.
//! - `draw_large`: full numbered 16-pin connector inside the Pin Mux drawer
//!   where hovering inspects every pin and clicking a signal pin selects its
//!   corresponding pin-mux preset.

use crate::theme::{
    AMBER, BLUE_TEXT, BORDER, BORDER_STRONG, DIM, GREEN, INSET, MUTED, PURPLE, SURFACE2, TEAL, TEXT,
};
use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Pos2, Rect, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2,
};

#[derive(Clone, Copy, Debug)]
pub struct PinSpec {
    pub num: u8,
    pub short: &'static str,
    pub label: &'static str,
    pub detail: &'static str,
    pub color: Color32,
}

pub fn pin_spec(pin: u8) -> PinSpec {
    match pin {
        1 => PinSpec {
            num: 1,
            short: "SW-CAN",
            label: "SW-CAN / Vendor",
            detail: "GM Single-Wire CAN or vendor K-line",
            color: TEAL,
        },
        2 => PinSpec {
            num: 2,
            short: "J1850+",
            label: "SAE J1850 Bus+",
            detail: "J1850 PWM / VPW positive line",
            color: PURPLE,
        },
        3 => PinSpec {
            num: 3,
            short: "MS-CAN+",
            label: "MS-CAN High",
            detail: "Mid-speed / secondary CAN High (3/11)",
            color: BLUE_TEXT,
        },
        4 => PinSpec {
            num: 4,
            short: "GND",
            label: "Chassis Ground",
            detail: "Vehicle chassis ground reference",
            color: MUTED,
        },
        5 => PinSpec {
            num: 5,
            short: "SGND",
            label: "Signal Ground",
            detail: "Logic / transceiver signal ground",
            color: MUTED,
        },
        6 => PinSpec {
            num: 6,
            short: "CAN-H",
            label: "HS-CAN High",
            detail: "ISO 15765-4 / OBD-II CAN High (6/14)",
            color: BLUE_TEXT,
        },
        7 => PinSpec {
            num: 7,
            short: "K-Line",
            label: "K-Line (ISO 9141 / KWP)",
            detail: "Primary engine / diagnostics K-line",
            color: AMBER,
        },
        8 => PinSpec {
            num: 8,
            short: "Vendor",
            label: "Vendor / Aux K-Line",
            detail: "Manufacturer-assigned (e.g. ignition / K-line)",
            color: TEAL,
        },
        9 => PinSpec {
            num: 9,
            short: "Vendor",
            label: "Vendor / Aux K-Line",
            detail: "Manufacturer-assigned diagnostic pin",
            color: TEAL,
        },
        10 => PinSpec {
            num: 10,
            short: "J1850−",
            label: "SAE J1850 Bus−",
            detail: "J1850 PWM negative line",
            color: PURPLE,
        },
        11 => PinSpec {
            num: 11,
            short: "MS-CAN−",
            label: "MS-CAN Low",
            detail: "Mid-speed / secondary CAN Low (3/11)",
            color: BLUE_TEXT,
        },
        12 => PinSpec {
            num: 12,
            short: "Vendor",
            label: "Vendor / Aux K-Line",
            detail: "Manufacturer-assigned diagnostic pin",
            color: TEAL,
        },
        13 => PinSpec {
            num: 13,
            short: "Vendor",
            label: "Vendor / Aux K-Line",
            detail: "Manufacturer-assigned diagnostic pin",
            color: TEAL,
        },
        14 => PinSpec {
            num: 14,
            short: "CAN-L",
            label: "HS-CAN Low",
            detail: "ISO 15765-4 / OBD-II CAN Low (6/14)",
            color: BLUE_TEXT,
        },
        15 => PinSpec {
            num: 15,
            short: "L-Line",
            label: "L-Line (Wake)",
            detail: "ISO 9141-2 / KWP2000 L-line wake",
            color: AMBER,
        },
        _ => PinSpec {
            num: 16,
            short: "+12V",
            label: "Battery +12V",
            detail: "Unfused vehicle battery supply",
            color: GREEN,
        },
    }
}

/// Parse a J1962 pin pair string such as `"0x060E"` or `"0x0700"` into active
/// physical pin numbers (`1..=16`).
pub fn parse_active_pins(hex_str: &str) -> Vec<u8> {
    let raw = hex_str.trim();
    let clean = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    let Ok(val) = u32::from_str_radix(clean, 16) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for shift in [16, 8, 0] {
        let p = ((val >> shift) & 0xFF) as u8;
        if (1..=16).contains(&p) && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub struct PortOutcome {
    pub clicked_body: bool,
    pub hovered_pin: Option<u8>,
}

/// Draw a J1962 OBD-II 16-pin connector.
/// When `large == false`, draws a compact interactive plug for the Status card
/// (hover pins to inspect, click anywhere on the plug to expand).
/// When `large == true`, draws the full numbered connector for the Pinout page
/// (hover-only inspection so clicking a pin can never accidentally re-mux).
pub fn draw_obd_port(
    ui: &mut Ui,
    id_salt: &str,
    size: Vec2,
    active_pins: &[u8],
    locked: bool,
    vbatt_mv: i64,
    large: bool,
) -> PortOutcome {
    let body_sense = if large { Sense::hover() } else { Sense::click() };
    let (rect, body_resp) = ui.allocate_exact_size(size, body_sense);
    let p = ui.painter();

    // Trapezoidal J1962 outer housing (wider on top row 1..8, tapered on bottom 9..16).
    let taper = if large { 14.0 } else { 7.0 };
    let pad_y = if large { 2.0 } else { 1.0 };
    let top_y = rect.top() + pad_y;
    let bot_y = rect.bottom() - pad_y;
    let shell_pts = vec![
        Pos2::new(rect.left() + 3.0, top_y),
        Pos2::new(rect.right() - 3.0, top_y),
        Pos2::new(rect.right() - taper, bot_y),
        Pos2::new(rect.left() + taper, bot_y),
    ];
    let shell_stroke_col = if !large && body_resp.hovered() {
        BLUE_TEXT.gamma_multiply(0.85)
    } else if locked {
        AMBER.gamma_multiply(0.65)
    } else {
        BORDER_STRONG
    };
    p.add(Shape::convex_polygon(
        shell_pts,
        INSET,
        Stroke::new(if large { 1.4 } else { 1.1 }, shell_stroke_col),
    ));

    // Inner recessed cavity
    let inset_x = if large { 6.0 } else { 3.5 };
    let inset_y = if large { 5.0 } else { 3.0 };
    let inner_pts = vec![
        Pos2::new(rect.left() + inset_x + 2.0, top_y + inset_y),
        Pos2::new(rect.right() - inset_x - 2.0, top_y + inset_y),
        Pos2::new(rect.right() - taper - inset_x * 0.6, bot_y - inset_y),
        Pos2::new(rect.left() + taper + inset_x * 0.6, bot_y - inset_y),
    ];
    p.add(Shape::convex_polygon(
        inner_pts,
        Color32::from_rgb(0x09, 0x0c, 0x11),
        Stroke::new(0.8, BORDER),
    ));

    // Center alignment keyway divider bar between top (1..8) and bottom (9..16) rows
    let mid_y = rect.center().y;
    let key_half = rect.width() * 0.24;
    let key_h = if large { 3.0 } else { 1.8 };
    p.rect_filled(
        Rect::from_center_size(Pos2::new(rect.center().x, mid_y), Vec2::new(key_half * 2.0, key_h)),
        1.0,
        BORDER,
    );

    // Pin grid geometry: 8 columns × 2 rows
    let row_margin_top = if large { 18.0 } else { 9.0 };
    let row_margin_bot = if large { 24.0 } else { 13.0 };
    let pin_w = if large { 16.0 } else { 8.0 };
    let pin_h = if large { 13.0 } else { 7.5 };
    let top_row_y = if large { mid_y - 16.0 } else { mid_y - 8.5 };
    let bot_row_y = if large { mid_y + 16.0 } else { mid_y + 8.5 };

    let mut hovered_pin = None;
    let mut mini_pin_clicked = false;

    for idx in 0..16u8 {
        let pin_num = idx + 1;
        let is_top = idx < 8;
        let col = (idx % 8) as f32;
        let margin = if is_top { row_margin_top } else { row_margin_bot };
        let usable_w = (rect.width() - margin * 2.0).max(40.0);
        let cx = rect.left() + margin + usable_w * ((col + 0.5) / 8.0);
        let cy = if is_top { top_row_y } else { bot_row_y };

        let pin_rect = Rect::from_center_size(Pos2::new(cx, cy), Vec2::new(pin_w, pin_h));
        let hit_rect = pin_rect.expand(if large { 4.5 } else { 2.5 });
        let pin_sense = if large { Sense::hover() } else { Sense::click() };
        let pin_resp = ui.interact(hit_rect, Id::unique(("obd_pin", id_salt, pin_num)), pin_sense);
        let hov = pin_resp.hovered();
        if hov {
            hovered_pin = Some(pin_num);
        }
        if !large && pin_resp.clicked() {
            mini_pin_clicked = true;
        }

        let spec = pin_spec(pin_num);
        let is_active = active_pins.contains(&pin_num);
        let is_power = pin_num == 16 && vbatt_mv > 0;
        let is_gnd = pin_num == 4 || pin_num == 5;

        let (fill, stroke_col, glow) = if is_active {
            let accent = if locked { AMBER } else { spec.color };
            (accent, Color32::WHITE.gamma_multiply(0.85), Some(accent))
        } else if is_power {
            let vc = if vbatt_mv >= 12_000 { GREEN } else { AMBER };
            (vc.gamma_multiply(0.75), vc, Some(vc.gamma_multiply(0.45)))
        } else if is_gnd {
            (SURFACE2, BORDER_STRONG, None)
        } else {
            (Color32::from_rgb(0x16, 0x1d, 0x28), BORDER, None)
        };

        if let Some(gc) = glow {
            p.rect_filled(
                pin_rect.expand(if large { 3.5 } else { 2.0 }),
                CornerRadius::same(if large { 5 } else { 3 }),
                gc.gamma_multiply(0.24),
            );
        }
        p.rect(
            pin_rect,
            CornerRadius::same(if large { 3 } else { 2 }),
            fill,
            Stroke::new(if hov { 1.6 } else { 1.0 }, if hov { Color32::WHITE } else { stroke_col }),
            StrokeKind::Inside,
        );

        // Pin number labels on the large diagram
        if large {
            let lbl_y = if is_top { pin_rect.top() - 8.5 } else { pin_rect.bottom() + 8.5 };
            let lbl_col = if is_active || hov {
                TEXT
            } else if is_power {
                GREEN
            } else if is_gnd {
                MUTED
            } else {
                DIM
            };
            let galley = p.layout_no_wrap(
                pin_num.to_string(),
                FontId::monospace(9.5),
                lbl_col,
            );
            let pos = Align2::CENTER_CENTER.anchor_size(Pos2::new(cx, lbl_y), galley.size()).min;
            p.galley(pos, galley, lbl_col);
        }

        if !large {
            pin_resp.on_hover_cursor(CursorIcon::PointingHand);
        }
    }

    if !large {
        body_resp.clone().on_hover_cursor(CursorIcon::PointingHand);
    }

    PortOutcome {
        clicked_body: !large && (body_resp.clicked() || mini_pin_clicked),
        hovered_pin,
    }
}
