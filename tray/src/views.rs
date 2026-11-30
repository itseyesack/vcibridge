//! The flyout's tabs:
//!   Adapters  grouped adapter list with drill-down pages per adapter,
//!             the bench simulator while it runs, and "Other ways to connect"
//!   Pins      live J1962 pin mux, only while an adapter with `pin_mux` is connected
//!   Settings  tray behaviour + global manager options from /api/options
//!   Log       RPC frame inspector
//! Adapter differences come strictly from capability fields (`pin_mux`,
//! `firmware`, and which options the manager offers), never adapter names.

use crate::api::{arr, b, enc, mac_norm, n, s, Api};
use crate::theme::{
    self, Kind, RowPos, StatCell, AMBER, BLUE, BLUE_TEXT, BORDER, BORDER_STRONG, DIM, GREEN, HOVER,
    IDLE, INSET, MUTED, RED, SURFACE, SURFACE2, TEXT,
};
use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, FontId, Id, Margin, Pos2, Rect, RichText,
    Sense, Stroke, StrokeKind, Ui, Vec2,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Adapters,
    Pins,
    Settings,
    Log,
}

/// A drill-down page on the Adapters tab.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Page {
    /// Adapter key: normalised MAC (or port for cable adapters).
    Adapter(String),
    Bench,
    Add,
}

/// J1962 pins: short names, and which pin value a click locks.
const PIN_SHORT: [&str; 17] = [
    "", "K", "VPW", "K", "GND", "GND", "CANH", "K", "K", "K", "PWM", "ESP", "SRS", "EWM", "CANL", "L", "+12V",
];

fn pin_click(p: u32) -> Option<&'static str> {
    Some(match p {
        1 => "0x0100",
        3 => "0x0300",
        6 | 14 => "0x060E",
        7 => "0x0700",
        8 => "0x0800",
        9 => "0x0900",
        11 => "0x0B00",
        12 => "0x0C00",
        13 => "0x0D00",
        15 => "0x070F",
        _ => return None,
    })
}

const PIN_PRESETS: [(&str, &str, &str); 8] = [
    ("0x060E", "CAN High/Low", "6+14"),
    ("0x070F", "OBD-II K+L", "7+15"),
    ("0x0700", "Engine CDI", "Pin 7"),
    ("0x0B00", "Sprinter ESP", "Pin 11"),
    ("0x0C00", "Airbag / SRS", "Pin 12"),
    ("0x0D00", "Shifter EWM", "Pin 13"),
    ("0x0100", "Aux K-Line", "Pin 1"),
    ("0x0900", "Aux K-Line", "Pin 9"),
];

pub const MENU_PIN_PRESETS: [(&str, &str); 9] = [
    ("auto", "Follow the application"),
    ("0x060E", "CAN 6+14"),
    ("0x070F", "OBD K+L 7+15"),
    ("0x0700", "Engine CDI pin 7"),
    ("0x0B00", "Sprinter ESP pin 11"),
    ("0x0C00", "Airbag pin 12"),
    ("0x0D00", "Shifter EWM pin 13"),
    ("0x0100", "Aux K pin 1"),
    ("0x0900", "Aux K pin 9"),
];

/// Per-flyout UI state that isn't stored on the manager.
#[derive(Default)]
pub struct ViewState {
    pub pin_remember: bool,
    pub log_open: HashSet<i64>,
    /// Adapter pages: pin choice + remember, keyed by normalised MAC.
    pub opt_pins: HashMap<String, (String, bool)>,
    /// Adapters tab: `None` = list, `Some(..)` = drill-down page.
    pub page: Option<Page>,
}

pub fn is_connected(st: &Value) -> bool {
    matches!(s(st, "mode"), "hardware" | "mock")
}

fn akey(a: &Value) -> String {
    if s(a, "mac").is_empty() { s(a, "port").to_string() } else { mac_norm(s(a, "mac")) }
}

fn label_of(a: &Value) -> &str {
    if s(a, "label").is_empty() { s(a, "kind") } else { s(a, "label") }
}

fn adapters(st: &Value) -> Vec<&Value> {
    arr(st, "adapters").iter().filter(|a| !s(a, "mac").is_empty() || !s(a, "port").is_empty()).collect()
}

fn last_seen_text(ms: i64) -> String {
    if ms <= 0 {
        return "Never".into();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    match (now - ms).max(0) {
        d if d < 60_000 => "Just now".into(),
        d if d < 3_600_000 => format!("{} min ago", d / 60_000),
        d if d < 86_400_000 => format!("{} h ago", d / 3_600_000),
        d => format!("{} d ago", d / 86_400_000),
    }
}

fn active_channel_short(st: &Value) -> Option<String> {
    let proto = s(st, "active_proto");
    if proto.is_empty() || proto == "NONE" {
        None
    } else {
        Some(theme::protocol_style(proto).0)
    }
}

// ---------------------------------------------------------------- header & notices

pub fn header(ui: &mut Ui, st: Option<&Value>, reachable: bool) {
    let avail = theme::lock_width(ui);
    let conn = st.map(is_connected).unwrap_or(false);
    let mode = st.map(|v| s(v, "mode")).unwrap_or("disconnected");
    let label = st.map(|v| s(v, "active_label")).filter(|l| !l.is_empty()).unwrap_or("VCI");
    let (orb, badge_text) = if !reachable {
        (AMBER, "Manager down".to_string())
    } else if mode == "hardware" {
        (GREEN, format!("{label} live"))
    } else if mode == "mock" {
        (BLUE_TEXT, "Bench sim".to_string())
    } else {
        (IDLE, "Offline".to_string())
    };

    let badge_w = ui
        .painter()
        .layout_no_wrap(badge_text.clone(), FontId::proportional(10.5), orb)
        .size()
        .x
        + 20.0;
    let _ = avail;

    theme::split_row(
        ui,
        34.0,
        badge_w,
        |ui, left_w| {
            ui.spacing_mut().item_spacing.x = 8.0;
            theme::status_dot(ui, orb, reachable && conn);
            let text_w = (left_w - 22.0).max(60.0);
            ui.allocate_ui_with_layout(Vec2::new(text_w, 34.0), egui::Layout::top_down(Align::Min), |ui| {
                ui.set_max_width(text_w);
                ui.spacing_mut().item_spacing.y = 1.0;
                let title = if conn && mode != "mock" { label } else { "VCI Bridge" };
                ui.add(egui::Label::new(RichText::new(title).strong().size(14.5).color(TEXT)).truncate());
                let sub = match st {
                    _ if !reachable => "Connection manager not running".to_string(),
                    Some(_) if !conn => "No adapter connected".to_string(),
                    Some(_) if mode == "mock" => "Bench simulator".to_string(),
                    Some(v) => {
                        let sn = s(v, "serial");
                        let fw = s(v, "fw");
                        let fw_part = if fw.is_empty() { "Connected".to_string() } else { format!("FW {fw}") };
                        if sn.is_empty() || sn == "UNKNOWN" {
                            fw_part
                        } else {
                            format!("{fw_part} · SN {sn}")
                        }
                    }
                    None => "Waiting for the manager…".to_string(),
                };
                ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(MUTED)).truncate());
            });
        },
        |ui| theme::badge(ui, &badge_text, orb),
    );
}

/// Busy / error / manager-down notices shown above every tab.
pub fn notices(ui: &mut Ui, api: &Api, reachable: bool, busy: Option<&str>, error: Option<&str>, starting: bool) {
    if !reachable && busy.is_none() {
        theme::callout(ui, AMBER, |ui| {
            if starting {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(14.0).color(AMBER));
                    ui.label(RichText::new("Starting connection manager…").size(12.0).color(TEXT));
                });
            } else {
                theme::split_row(
                    ui,
                    36.0,
                    104.0,
                    |ui, text_w| {
                        ui.allocate_ui_with_layout(Vec2::new(text_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
                            ui.set_max_width(text_w);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new("Manager not running").size(12.0).strong().color(AMBER));
                            ui.add(
                                egui::Label::new(
                                    RichText::new("J2534 apps start it on demand, or start it here now.")
                                        .size(11.0)
                                        .color(TEXT),
                                )
                                .wrap(),
                            );
                        });
                    },
                    |ui| {
                        if theme::inline(ui, "Start Manager", Kind::Primary, true).clicked() {
                            api.ensure_manager();
                        }
                    },
                );
            }
        });
        ui.add_space(8.0);
    }
    if let Some(bz) = busy {
        theme::callout(ui, BLUE_TEXT, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0).color(BLUE_TEXT));
                ui.add(egui::Label::new(RichText::new(bz).size(12.0).color(TEXT)).wrap());
            });
        });
        ui.add_space(8.0);
    }
    if let Some(e) = error {
        theme::callout(ui, RED, |ui| {
            ui.add(egui::Label::new(RichText::new(e).size(11.5).color(RED)).wrap());
        });
        ui.add_space(8.0);
    }
}

// ---------------------------------------------------------------- adapters tab

/// Drop a drill-down page whose subject disappeared (adapter removed, sim stopped).
fn check_page(st: &Value, vs: &mut ViewState) {
    let ads = adapters(st);
    let valid = match &vs.page {
        Some(Page::Adapter(k)) => ads.iter().any(|a| akey(a) == *k),
        Some(Page::Bench) => s(st, "mode") == "mock",
        Some(Page::Add) | None => true,
    };
    if !valid {
        vs.page = None;
    }
}

/// Adapters tab: landing list + per-adapter / bench / add drill-down pages.
/// Returns true when the active page changed so the caller refreshes `/api/options`.
pub fn adapters_tab(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    opts: Option<&Value>,
    busy: bool,
    tab: &mut Tab,
    vs: &mut ViewState,
) -> bool {
    let before = vs.page.clone();
    check_page(st, vs);
    let banner = s(st, "status_banner");
    if !banner.is_empty() {
        theme::callout(ui, AMBER, |ui| {
            ui.add(egui::Label::new(RichText::new(banner).size(11.5).color(AMBER)).wrap());
        });
        ui.add_space(8.0);
    }
    let ads = adapters(st);
    match vs.page.clone() {
        None => adapter_list(ui, api, st, &ads, busy, vs),
        Some(page) => {
            if theme::back_button(ui, "All adapters").clicked() {
                vs.page = None;
            }
            ui.add_space(6.0);
            match page {
                Page::Adapter(k) => {
                    if let Some(a) = ads.iter().find(|a| akey(a) == k) {
                        let oentry = opts.and_then(|o| arr(o, "adapters").iter().find(|x| mac_norm(s(x, "mac")) == k));
                        let schema = opts.map(|o| arr(o, "schema")).unwrap_or(&[]);
                        adapter_page(ui, api, st, a, oentry, schema, opts.is_some(), busy, tab, vs);
                    }
                }
                Page::Bench => bench_page(ui, api, st, busy, tab),
                Page::Add => add_page(ui, api, st, busy),
            }
        }
    }
    before != vs.page
}

fn adapter_list(ui: &mut Ui, api: &Api, st: &Value, ads: &[&Value], busy: bool, vs: &mut ViewState) {
    let mv = n(st, "vbatt_mv");
    let volts = if mv > 0 { format!("{:.2} V", mv as f32 / 1000.0) } else { String::new() };
    let ch_name = active_channel_short(st).unwrap_or_else(|| "idle".into());

    if s(st, "mode") == "mock" {
        let mut r_clicked = false;
        theme::group_card(ui, |ui| {
            let r = theme::group_click_row(ui, RowPos::Single, |ui| {
                theme::split_row(
                    ui,
                    34.0,
                    84.0,
                    |ui, left_w| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        theme::status_dot(ui, BLUE_TEXT, true);
                        let tw = (left_w - 22.0).max(60.0);
                        ui.allocate_ui_with_layout(Vec2::new(tw, 34.0), egui::Layout::top_down(Align::Min), |ui| {
                            ui.set_max_width(tw);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(egui::Label::new(RichText::new("Bench simulator").size(13.0).strong().color(TEXT)).truncate());
                            let parts: Vec<&str> = ["Running", volts.as_str(), ch_name.as_str()]
                                .into_iter()
                                .filter(|x| !x.is_empty())
                                .collect();
                            ui.add(egui::Label::new(RichText::new(parts.join(" · ")).size(11.0).color(BLUE_TEXT)).truncate());
                        });
                    },
                    |ui| {
                        theme::chevron_right(ui);
                        theme::badge(ui, "Running", BLUE_TEXT);
                    },
                );
            });
            if r.clicked() {
                r_clicked = true;
            }
        });
        if r_clicked {
            vs.page = Some(Page::Bench);
        }
        ui.add_space(10.0);
    }

    theme::section_row(ui, "Adapters", |ui| {
        if theme::small(ui, "Rescan", !busy).clicked() {
            api.post("/api/scan", None);
        }
    });
    ui.add_space(4.0);

    if ads.is_empty() {
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.label(RichText::new("No adapters known yet").size(12.5).strong().color(TEXT));
            ui.label(RichText::new("Pair one below, or click Rescan if an adapter is already paired.").size(11.0).color(MUTED));
        });
    } else {
        // Connected adapter first, then the manager's remembered order.
        let mut sorted: Vec<&&Value> = ads.iter().collect();
        sorted.sort_by_key(|a| !b(a, "connected"));
        let any_conn = is_connected(st);
        let last = mac_norm(s(st, "last_adapter"));
        let len = sorted.len();
        let mut open_key: Option<String> = None;

        theme::group_card(ui, |ui| {
            for (idx, a) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    theme::group_divider(ui);
                }
                let label = label_of(a);
                let connected = b(a, "connected");
                let is_last = !last.is_empty() && akey(a) == last;
                let mut line = Vec::new();
                if connected {
                    line.push("Connected".to_string());
                    if !volts.is_empty() {
                        line.push(volts.clone());
                    }
                    line.push(ch_name.clone());
                } else {
                    line.push(if is_last {
                        "Last used".to_string()
                    } else {
                        format!("Seen {}", last_seen_text(n(a, "last_seen")).to_lowercase())
                    });
                    if !s(a, "fw").is_empty() {
                        line.push(format!("FW {}", s(a, "fw")));
                    }
                }
                let connect_key = if s(a, "mac").is_empty() { s(a, "name") } else { s(a, "mac") };
                let r = theme::group_click_row(ui, RowPos::of(idx, len), |ui| {
                    let right_w = if connected { 18.0 } else { 88.0 };
                    theme::split_row(
                        ui,
                        34.0,
                        right_w,
                        |ui, left_w| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let dot_col = if connected { GREEN } else if is_last { BLUE_TEXT } else { IDLE };
                            theme::status_dot(ui, dot_col, connected);
                            let tw = (left_w - 22.0).max(60.0);
                            ui.allocate_ui_with_layout(Vec2::new(tw, 34.0), egui::Layout::top_down(Align::Min), |ui| {
                                ui.set_max_width(tw);
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(RichText::new(label).size(13.0).strong().color(TEXT));
                                    let bt_name = s(a, "name");
                                    if !bt_name.is_empty() {
                                        ui.add(egui::Label::new(RichText::new(bt_name).monospace().size(10.5).color(MUTED)).truncate());
                                    }
                                });
                                let line_col = if connected { GREEN } else { MUTED };
                                ui.add(egui::Label::new(RichText::new(line.join(" · ")).size(11.0).color(line_col)).truncate());
                            });
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            theme::chevron_right(ui);
                            if !connected {
                                let btn_text = if any_conn { "Switch" } else { "Connect" };
                                if theme::inline(ui, btn_text, Kind::Primary, !busy).clicked() {
                                    api.post(
                                        format!("/api/connect-adapter?key={}", enc(connect_key)),
                                        Some(&format!("Connecting {label}…")),
                                    );
                                }
                            }
                        },
                    );
                });
                if r.clicked() {
                    open_key = Some(akey(a));
                }
            }
        });
        if let Some(k) = open_key {
            vs.page = Some(Page::Adapter(k));
        }
    }

    ui.add_space(10.0);
    if theme::wide(ui, "Pair New Adapter…", Kind::Secondary, !busy).clicked() {
        api.post("/api/connect-serial?pair=1", Some("Scanning Bluetooth for supported VCIs and pairing…"));
    }
    ui.add_space(6.0);
    let mut open_add = false;
    theme::group_card(ui, |ui| {
        let r = theme::group_click_row(ui, RowPos::Single, |ui| {
            theme::split_row(
                ui,
                32.0,
                18.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(Vec2::new(left_w, 32.0), egui::Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(left_w);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new("Other ways to connect").size(12.5).strong().color(TEXT));
                        ui.add(egui::Label::new(RichText::new("Serial / cable port · Bench simulator").size(11.0).color(MUTED)).truncate());
                    });
                },
                theme::chevron_right,
            );
        });
        if r.clicked() {
            open_add = true;
        }
    });
    if open_add {
        vs.page = Some(Page::Add);
    }
}

/// Protocol list without `_PS` pin-switched duplicates.
fn protocols(a: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in s(a, "caps").split(", ").filter(|p| !p.is_empty()).map(|p| p.replace("_PS", "")) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn adapter_page(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    a: &Value,
    oentry: Option<&Value>,
    schema: &[Value],
    opts_loaded: bool,
    busy: bool,
    tab: &mut Tab,
    vs: &mut ViewState,
) {
    let label = label_of(a);
    let connected = b(a, "connected");
    let any_conn = is_connected(st);
    let last = !s(a, "mac").is_empty() && mac_norm(s(a, "mac")) == mac_norm(s(st, "last_adapter"));
    let connect_key = if s(a, "mac").is_empty() { s(a, "name") } else { s(a, "mac") };
    let norm_key = akey(a);

    let badge = if connected {
        Some(("Connected", GREEN))
    } else if last {
        Some(("Last used", BLUE_TEXT))
    } else {
        None
    };

    // Unified Identity + Hardware Facts card.
    theme::group_card(ui, |ui| {
        egui::Frame::new().inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
            let btn_w = if connected { 92.0 } else { 78.0 };
            theme::split_row(
                ui,
                38.0,
                btn_w,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(left_w);
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            ui.label(RichText::new(label).size(16.5).strong().color(TEXT));
                            if let Some((t, c)) = badge {
                                theme::badge(ui, t, c);
                            }
                        });
                        let mut sub = Vec::new();
                        if !s(a, "name").is_empty() {
                            sub.push(s(a, "name").to_string());
                        }
                        let addr = if s(a, "mac").is_empty() {
                            s(a, "port").to_string()
                        } else {
                            s(a, "mac").to_uppercase().replace('-', ":")
                        };
                        if !addr.is_empty() {
                            sub.push(addr);
                        }
                        let sn = s(a, "serial");
                        if !sn.is_empty() && sn != "UNKNOWN" {
                            sub.push(format!("SN {sn}"));
                        }
                        ui.add(egui::Label::new(RichText::new(sub.join(" · ")).monospace().size(11.0).color(MUTED)).wrap());
                    });
                },
                |ui| {
                    if connected {
                        if theme::inline(ui, "Disconnect", Kind::Danger, !busy).clicked() {
                            api.post("/api/disconnect", None);
                        }
                    } else {
                        let active = if s(st, "mode") == "mock" {
                            "bench simulator".to_string()
                        } else {
                            s(st, "active_label").to_string()
                        };
                        let text = if any_conn { "Switch" } else { "Connect" };
                        let r = theme::inline(ui, text, Kind::Primary, !busy);
                        let r = if any_conn { r.on_hover_text(format!("Disconnects the {active} first")) } else { r };
                        if r.clicked() {
                            api.post(
                                format!("/api/connect-adapter?key={}", enc(connect_key)),
                                Some(&format!("Connecting {label}…")),
                            );
                        }
                    }
                },
            );
        });

        theme::group_divider(ui);

        let (fw, fw_col) = match (s(a, "fw"), oentry.and_then(|o| o.get("firmware")).map(|f| s(f, "state"))) {
            ("", _) => ("Unread".to_string(), DIM),
            (v, Some("application")) => (v.to_string(), GREEN),
            (v, Some("bootloader")) => (format!("{v} (boot)"), AMBER),
            (v, _) => (v.to_string(), TEXT),
        };
        let seen = if connected { "Now".to_string() } else { last_seen_text(n(a, "last_seen")) };
        let has_mux = b(a, "pin_mux");
        let (mux_txt, mux_col, mux_tip) = if has_mux {
            ("Electronic", TEXT, "Switches J1962 pins electronically (Pins tab while connected)")
        } else {
            ("Fixed pins", MUTED, "Uses the standard OBD-II pins")
        };
        theme::stat_band(
            ui,
            ("facts", &norm_key),
            &[
                StatCell::new("Firmware", fw, fw_col),
                StatCell::new("Last seen", seen, if connected { GREEN } else { TEXT }),
                StatCell::new("Pin mux", mux_txt, mux_col).tip(mux_tip),
            ],
            true,
        );
    });

    if connected {
        ui.add_space(10.0);
        live_section(ui, api, st, busy, tab);
    }

    let protos = protocols(a);
    if !protos.is_empty() {
        ui.add_space(10.0);
        theme::section_row(ui, "Protocols", |ui| theme::protocol_legend(ui, &protos));
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                for p in &protos {
                    theme::protocol_pill(ui, p);
                }
            });
        });
    }

    ui.add_space(10.0);
    theme::section(ui, "Options");
    ui.add_space(4.0);
    theme::card(ui, |ui| match oentry {
        None if !opts_loaded => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(RichText::new("Loading options…").size(11.5).color(MUTED));
            });
        }
        None => {
            ui.label(RichText::new("No options for this adapter.").size(11.5).color(MUTED));
        }
        Some(o) => adapter_options(ui, api, o, schema, vs),
    });
}

/// Adapter-scoped options rendered from the manager's schema (capability-filtered).
fn adapter_options(ui: &mut Ui, api: &Api, o: &Value, schema: &[Value], vs: &mut ViewState) {
    let mac = s(o, "mac").to_string();
    let path = format!("/api/adapters/{}/options", enc(&mac));
    let aopts = o.get("options").cloned().unwrap_or(Value::Null);
    let mut first = true;
    for d in schema.iter().filter(|d| s(d, "scope") == "adapter") {
        let key = s(d, "key");
        let Some(cur) = aopts.get(key) else { continue };
        if !first {
            theme::thin_rule(ui);
        }
        first = false;
        match s(d, "type") {
            "bool" => {
                let mut v = b(cur, "value");
                if theme::option_toggle_row(ui, s(d, "label"), s(d, "help"), &mut v, true) {
                    api.put_options(path.clone(), json!({ key: v }));
                }
            }
            "pins" => {
                let remembered = cur.get("value").and_then(Value::as_str).unwrap_or("").to_string();
                let session = cur.get("session").and_then(Value::as_str).unwrap_or("").to_string();
                let mut help = s(d, "help").to_string();
                if !remembered.is_empty() {
                    help.push_str(&format!(" Saved: {remembered}."));
                }
                if !session.is_empty() {
                    help.push_str(&format!(" Active: {session}."));
                }
                let entry = vs.opt_pins.entry(mac_norm(&mac)).or_insert_with(|| {
                    (
                        if session.is_empty() { remembered.clone() } else { session.clone() },
                        !remembered.is_empty(),
                    )
                });

                let avail = theme::lock_width(ui);
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(s(d, "label")).size(12.5).strong().color(TEXT));
                ui.add(egui::Label::new(RichText::new(&help).size(11.0).color(MUTED)).wrap());
                ui.add_space(6.0);

                let sel = MENU_PIN_PRESETS
                    .iter()
                    .find(|(v, _)| (*v == "auto" && entry.0.is_empty()) || v.eq_ignore_ascii_case(&entry.0))
                    .map(|(_, t)| t.to_string())
                    .unwrap_or_else(|| entry.0.clone());

                let apply_w = 58.0;
                let combo_w = (avail - apply_w - 8.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    egui::ComboBox::from_id_salt(("pins", &mac))
                        .width(combo_w)
                        .truncate()
                        .selected_text(sel)
                        .show_ui(ui, |ui| {
                            for (v, t) in MENU_PIN_PRESETS {
                                let val = if v == "auto" { String::new() } else { v.to_string() };
                                if ui.selectable_label(val.eq_ignore_ascii_case(&entry.0), t).clicked() {
                                    entry.0 = val;
                                }
                            }
                        });
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if theme::inline(ui, "Apply", Kind::Secondary, true).clicked() {
                            let v = if entry.0.is_empty() { Value::Null } else { Value::String(entry.0.clone()) };
                            api.put_options(path.clone(), json!({ "pin_override": v, "remember": entry.1 }));
                        }
                    });
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    theme::toggle(ui, &mut entry.1, true);
                    ui.add(egui::Label::new(RichText::new("Remember across connects").size(11.5).color(TEXT)).truncate());
                });
                if b(d, "overrides_app") {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(RichText::new("Overrides what the application asks for.").size(11.0).color(AMBER))
                            .wrap(),
                    );
                }
            }
            _ => {}
        }
    }
    if first {
        ui.label(RichText::new("No adapter-specific options.").size(11.5).color(MUTED));
    }
}

fn bench_page(ui: &mut Ui, api: &Api, st: &Value, busy: bool, tab: &mut Tab) {
    theme::card(ui, |ui| {
        theme::split_row(
            ui,
            38.0,
            66.0,
            |ui, left_w| {
                ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        ui.label(RichText::new("Bench simulator").size(16.5).strong().color(TEXT));
                        theme::badge(ui, "Running", BLUE_TEXT);
                    });
                    ui.add(
                        egui::Label::new(RichText::new("Simulated W211 & Sprinter ECUs · no hardware needed.").size(11.0).color(MUTED))
                            .wrap(),
                    );
                });
            },
            |ui| {
                if theme::inline(ui, "Stop", Kind::Danger, !busy).clicked() {
                    api.post("/api/disconnect", None);
                }
            },
        );
    });
    ui.add_space(10.0);
    live_section(ui, api, st, busy, tab);
}

fn add_page(ui: &mut Ui, api: &Api, st: &Value, busy: bool) {
    theme::section_row(ui, "Serial / cable port", |ui| {
        if b(st, "ap200_present") {
            theme::badge(ui, "ready", GREEN);
        }
    });
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        let avail = theme::lock_width(ui);
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new("Direct port connection").size(13.0).strong().color(TEXT));
        ui.add(egui::Label::new(RichText::new("Select a cable or Bluetooth serial port device.").size(11.0).color(MUTED)).wrap());
        ui.add_space(6.0);
        let cur = s(st, "port").to_string();
        let ports: Vec<&str> = arr(st, "ports").iter().filter_map(Value::as_str).collect();
        egui::ComboBox::from_id_salt("port")
            .width(avail)
            .truncate()
            .selected_text(if cur.is_empty() { "(none)" } else { &cur })
            .show_ui(ui, |ui| {
                for p in &ports {
                    if ui.selectable_label(*p == cur, if p.is_empty() { "(none)" } else { p }).clicked() {
                        api.post(format!("/api/set-port?port={}", enc(p)), None);
                    }
                }
            });
        if b(st, "ap200_present") {
            ui.add_space(8.0);
            if theme::wide(ui, "Connect Selected Port", Kind::Primary, !busy).clicked() {
                api.post("/api/connect-serial", Some("Connecting…"));
            }
        }
    });

    ui.add_space(10.0);
    theme::section(ui, "Simulator");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.label(RichText::new("No vehicle plugged in?").size(13.0).strong().color(TEXT));
        ui.add(
            egui::Label::new(
                RichText::new("The bench simulator answers like a W211 and a Sprinter for testing J2534 applications.")
                    .size(11.0)
                    .color(MUTED),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        if theme::wide(ui, "Start Bench Simulator", Kind::Secondary, !busy && !is_connected(st)).clicked() {
            api.post("/api/connect-mock", None);
        }
    });
}

/// Unified live telemetry instrument card for a connected adapter or simulator.
fn live_section(ui: &mut Ui, api: &Api, st: &Value, busy: bool, tab: &mut Tab) {
    let mv = n(st, "vbatt_mv");
    let volts = mv as f32 / 1000.0;
    let vcol = if mv == 0 {
        MUTED
    } else if volts >= 12.0 {
        GREEN
    } else {
        AMBER
    };
    let state = if mv == 0 {
        "No reading"
    } else if volts >= 13.2 {
        "Charging"
    } else if volts >= 12.0 {
        "Ignition on"
    } else {
        "Low / idle"
    };

    theme::section(ui, "Live telemetry");
    ui.add_space(4.0);

    let mut open_pins = false;
    theme::group_card(ui, |ui| {
        // Band 1: Vehicle supply voltage + bar
        egui::Frame::new().inner_margin(Margin::symmetric(12, 10)).show(ui, |ui| {
            let avail = theme::lock_width(ui);
            theme::split_row(
                ui,
                38.0,
                70.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new("VEHICLE SUPPLY · PIN 16").size(9.5).strong().color(MUTED));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let v_str = if mv > 0 { format!("{volts:.2} V") } else { "--.-- V".into() };
                            ui.label(RichText::new(v_str).size(23.0).strong().color(TEXT));
                            theme::badge(ui, state, vcol);
                        });
                    });
                },
                |ui| {
                    if theme::small(ui, "Refresh", !busy).clicked() {
                        api.post("/api/vbatt", None);
                    }
                },
            );
            ui.add_space(6.0);
            let pct = if mv > 0 { ((volts - 11.0) / 3.8).clamp(0.0, 1.0) } else { 0.0 };
            let (rect, _) = ui.allocate_exact_size(Vec2::new(avail, 5.0), Sense::hover());
            ui.painter().rect_filled(rect, 2.5, SURFACE2);
            if pct > 0.0 {
                let mut fill = rect;
                fill.set_width((rect.width() * pct).max(5.0));
                ui.painter().rect_filled(fill, 2.5, vcol);
            }
        });

        theme::group_divider(ui);

        // Band 2: Channel · Clients · Pins stat strip
        let proto = s(st, "active_proto");
        let (ch, ch_col) = if !proto.is_empty() && proto != "NONE" {
            let k = n(st, "active_baud") as f64 / 1000.0;
            let ks = if k.fract() == 0.0 { format!("{k:.0}") } else { format!("{k:.1}") };
            let (pname, pcol, _) = theme::protocol_style(proto);
            (format!("{pname} {ks}k"), pcol)
        } else {
            ("Idle".to_string(), MUTED)
        };
        let clients = n(st, "clients");
        let mut cells = vec![
            StatCell::new("Channel", ch, ch_col),
            StatCell::new(
                "Clients",
                if clients > 0 { clients.to_string() } else { "None".into() },
                if clients > 0 { GREEN } else { MUTED },
            ),
        ];
        let mux = b(st, "pin_mux");
        if mux {
            let locked = !st.get("pin_override").map(Value::is_null).unwrap_or(true);
            let raw_desc = s(st, "active_pins_desc").trim_start_matches("Pins ").trim();
            let desc = if raw_desc.is_empty() { s(st, "active_pins").to_string() } else { raw_desc.to_string() };
            cells.push(
                StatCell::new(if locked { "Pins · locked" } else { "Pins · auto" }, desc, if locked { AMBER } else { TEXT })
                    .key_color(if locked { AMBER } else { GREEN })
                    .clickable("Open the pin multiplexer"),
            );
        }
        let resps = theme::stat_band(ui, "live_stats", &cells, false);
        if mux && resps.get(2).is_some_and(egui::Response::clicked) {
            open_pins = true;
        }

        theme::group_divider(ui);

        // Band 3: Quick probes toolbar
        egui::Frame::new().inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
            theme::lock_width(ui);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                ui.label(RichText::new("PROBE").size(10.0).strong().color(MUTED));
                if theme::small(ui, "W211 CAN (07E0)", !busy).clicked() {
                    api.post("/api/quick-test?target=w211_can", Some("Probing W211 CAN…"));
                }
                if mux && theme::small(ui, "Sprinter ESP (pin 11)", !busy).clicked() {
                    api.post("/api/quick-test?target=sprinter_esp", Some("Probing Sprinter ESP…"));
                }
            });
        });
    });

    if open_pins {
        *tab = Tab::Pins;
    }
}

// ---------------------------------------------------------------- pins tab

fn set_pin(api: &Api, v: &str, remember: bool) {
    api.post(format!("/api/pin-override?pins={v}{}", if remember { "&remember=1" } else { "" }), None);
}

pub fn pins_tab(ui: &mut Ui, api: &Api, st: &Value, vs: &mut ViewState) {
    let active = u32::from_str_radix(s(st, "active_pins").trim_start_matches("0x"), 16).unwrap_or(0);
    let (p1, p2) = ((active >> 8) & 0xff, active & 0xff);
    let ovr = st.get("pin_override").and_then(Value::as_str).map(str::to_uppercase);
    let locked = ovr.is_some();

    theme::section_row(ui, "J1962 connector", |ui| {
        theme::badge(ui, if locked { "LOCKED" } else { "AUTO" }, if locked { AMBER } else { GREEN });
    });
    ui.add_space(4.0);

    theme::card(ui, |ui| {
        let avail = theme::lock_width(ui);
        ui.horizontal(|ui| {
            let desc = s(st, "active_pins_desc");
            ui.label(RichText::new(if desc.is_empty() { "OBD-II Pinout" } else { desc }).size(12.5).strong().color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new("Click a pin to lock").size(10.5).color(MUTED));
            });
        });
        ui.add_space(6.0);

        // Recessed J1962 2×8 pin housing with pixel-exact column geometry.
        egui::Frame::new()
            .fill(INSET)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::same(6))
            .show(ui, |ui| {
                let inner_w = theme::lock_width(ui);
                let cols = 8usize;
                let gap = 4.0;
                let usable = (inner_w - gap * (cols.saturating_sub(1) as f32)).max(8.0);
                let cell_h = 36.0;

                for (r_idx, row) in [1u32..=8, 9..=16].into_iter().enumerate() {
                    if r_idx > 0 {
                        ui.add_space(4.0);
                    }
                    let (row_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, cell_h), Sense::hover());
                    for (i, p) in row.enumerate() {
                        let x0 = row_rect.left() + (usable * (i as f32) / (cols as f32)).round() + gap * (i as f32);
                        let x1 = if i + 1 == cols {
                            row_rect.right()
                        } else {
                            row_rect.left() + (usable * ((i + 1) as f32) / (cols as f32)).round() + gap * (i as f32)
                        };
                        let rect = Rect::from_min_max(Pos2::new(x0, row_rect.top()), Pos2::new(x1.max(x0 + 1.0), row_rect.bottom()));
                        let clickable = pin_click(p).is_some();
                        let resp = ui.interact(rect, Id::unique(("j1962", p)), if clickable { Sense::click() } else { Sense::hover() });
                        let on = p == p1 || p == p2;
                        let accent = if locked { AMBER } else { GREEN };
                        let (fill, stroke) = if on {
                            (accent.gamma_multiply(0.24), Stroke::new(1.5, accent))
                        } else if resp.hovered() && clickable {
                            (HOVER, Stroke::new(1.0, BORDER_STRONG))
                        } else if clickable {
                            (SURFACE2, Stroke::new(1.0, BORDER_STRONG.gamma_multiply(0.7)))
                        } else {
                            (SURFACE, Stroke::new(1.0, BORDER))
                        };
                        let painter = ui.painter();
                        painter.rect(rect, 5.0, fill, stroke, StrokeKind::Inside);
                        let num_col = if on || clickable { TEXT } else { DIM };
                        let sub_col = if on { accent } else if clickable { MUTED } else { DIM };
                        painter.text(
                            rect.center_top() + Vec2::new(0.0, 10.5),
                            Align2::CENTER_CENTER,
                            p.to_string(),
                            FontId::proportional(12.0),
                            num_col,
                        );
                        painter.text(
                            rect.center_bottom() - Vec2::new(0.0, 9.5),
                            Align2::CENTER_CENTER,
                            PIN_SHORT[p as usize],
                            FontId::proportional(9.0),
                            sub_col,
                        );
                        if let Some(v) = pin_click(p) {
                            if resp.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(format!("Lock pin {p}")).clicked() {
                                set_pin(api, v, vs.pin_remember);
                            }
                        }
                    }
                }
                let _ = avail;
            });
    });

    ui.add_space(10.0);
    theme::section_row(ui, "Presets", |ui| {
        if locked && theme::small(ui, "Unlock (follow the app)", true).clicked() {
            set_pin(api, "auto", vs.pin_remember);
        }
    });
    ui.add_space(4.0);

    let total_w = theme::lock_width(ui);
    let gap = 6.0;
    let w0 = ((total_w - gap) * 0.5).floor();
    let w1 = total_w - gap - w0;
    for (row_idx, pair) in PIN_PRESETS.chunks(2).enumerate() {
        if row_idx > 0 {
            ui.add_space(5.0);
        }
        let (row_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 34.0), Sense::hover());
        for (col_idx, (v, name, sub)) in pair.iter().enumerate() {
            let rect = if col_idx == 0 {
                Rect::from_min_size(row_rect.min, Vec2::new(w0, 34.0))
            } else {
                Rect::from_min_size(Pos2::new(row_rect.left() + w0 + gap, row_rect.top()), Vec2::new(w1, 34.0))
            };
            let sel = ovr.as_deref() == Some(&v.to_uppercase()[..]);
            let resp = ui.interact(rect, Id::unique(("preset", row_idx, col_idx)), Sense::click());
            let (fill, stroke) = if sel {
                (BLUE.gamma_multiply(0.24), Stroke::new(1.5, BLUE_TEXT))
            } else if resp.hovered() {
                (HOVER, Stroke::new(1.0, BORDER_STRONG))
            } else {
                (SURFACE, Stroke::new(1.0, BORDER))
            };
            let p = ui.painter();
            p.rect(rect, 7.0, fill, stroke, StrokeKind::Inside);
            p.text(
                Pos2::new(rect.left() + 10.0, rect.center().y),
                Align2::LEFT_CENTER,
                *name,
                FontId::proportional(12.0),
                TEXT,
            );
            p.text(
                Pos2::new(rect.right() - 10.0, rect.center().y),
                Align2::RIGHT_CENTER,
                *sub,
                FontId::monospace(10.5),
                if sel { BLUE_TEXT } else { MUTED },
            );
            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                set_pin(api, v, vs.pin_remember);
            }
        }
    }

    ui.add_space(10.0);
    theme::card(ui, |ui| {
        theme::option_toggle_row(
            ui,
            "Remember for this adapter",
            "Re-applied on every connect, overriding the application.",
            &mut vs.pin_remember,
            true,
        );
    });
}

// ---------------------------------------------------------------- settings tab

/// Returns true when a tray-local preference changed (`main.rs` persists it).
pub fn settings_tab(ui: &mut Ui, api: &Api, opts: Option<&Value>, prefs: &mut crate::prefs::Prefs) -> bool {
    let mut changed = false;
    theme::section(ui, "Tray");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        if theme::option_toggle_row(
            ui,
            "Hide when clicking elsewhere",
            "Close the flyout when another window is used. It reopens where you left it.",
            &mut prefs.hide_on_blur,
            true,
        ) {
            changed = true;
        }
        theme::thin_rule(ui);
        if theme::option_toggle_row(
            ui,
            "Notifications",
            "Connects, disconnects and errors, while the flyout is closed.",
            &mut prefs.notifications,
            true,
        ) {
            changed = true;
        }
        theme::thin_rule(ui);
        if theme::option_toggle_row(
            ui,
            "Launch at login",
            "Start the tray when you log in. Not needed for diagnostics: J2534 apps start the manager, which starts the tray.",
            &mut prefs.launch_at_login,
            true,
        ) {
            if let Err(e) = crate::autostart::set(prefs.launch_at_login) {
                prefs.launch_at_login = crate::autostart::is_enabled();
                api.lock().error = Some(format!("Launch at login: {e}"));
            }
        }
    });

    ui.add_space(10.0);
    let Some(o) = opts else {
        theme::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0));
                ui.label(RichText::new("Loading settings…").size(11.5).color(MUTED));
            });
        });
        return changed;
    };

    let schema = arr(o, "schema");
    let ads = arr(o, "adapters");
    theme::section(ui, "Connection manager");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        let mut first = true;
        for d in schema.iter().filter(|d| s(d, "scope") == "global") {
            if !first {
                theme::thin_rule(ui);
            }
            first = false;
            let key = s(d, "key");
            let cur = o.get("global").and_then(|g| g.get(key)).cloned().unwrap_or(Value::Null);
            let by = cur.get("overridden_by").and_then(Value::as_str);
            let mut help = s(d, "help").to_string();
            if b(d, "restart") {
                help.push_str(" Applies after a restart.");
            }
            match s(d, "type") {
                "bool" => {
                    let mut v = b(&cur, "value");
                    if theme::option_toggle_row(ui, s(d, "label"), &help, &mut v, by.is_none()) {
                        api.put_options("/api/options".into(), json!({ key: v }));
                    }
                }
                "bind" => {
                    let v = s(&cur, "value").to_string();
                    let mut choices = vec![("last_used".to_string(), "Last used".to_string())];
                    choices.extend(ads.iter().map(|a| (s(a, "mac").to_string(), format!("Always {}", s(a, "label")))));
                    let sel = choices
                        .iter()
                        .find(|(k, _)| mac_norm(k) == mac_norm(&v))
                        .map(|(_, t)| t.clone())
                        .unwrap_or_else(|| v.clone());
                    theme::option_combo_row(ui, ("opt", key), s(d, "label"), &help, &sel, by.is_none(), |ui| {
                        for (k, t) in &choices {
                            if ui.selectable_label(mac_norm(k) == mac_norm(&v), t).clicked() {
                                api.put_options("/api/options".into(), json!({ key: k }));
                            }
                        }
                    });
                }
                _ => {}
            }
            if let Some(by) = by {
                ui.add_space(2.0);
                ui.label(RichText::new(format!("Set by {by} for this run.")).size(11.0).color(AMBER));
            }
        }
    });

    ui.add_space(6.0);
    ui.label(RichText::new("Each adapter's own options are on its page in the Adapters tab.").size(11.0).color(MUTED));

    ui.add_space(10.0);
    theme::section(ui, "About");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        theme::kv_row(ui, "Tray app", format!("v{}", env!("CARGO_PKG_VERSION")));
        theme::kv_row(ui, "Manager", format!("http://{}", api.addr));
        theme::kv_row(ui, "J2534 bridge", "127.0.0.1:25340");
    });
    changed
}

// ---------------------------------------------------------------- log tab

pub fn log_tab(ui: &mut Ui, api: &Api, st: &Value, vs: &mut ViewState) {
    let logs = arr(st, "logs");
    if logs.is_empty() {
        ui.add_space(36.0);
        theme::card(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                ui.label(RichText::new("⇄").size(22.0).color(DIM));
                ui.add_space(2.0);
                ui.label(RichText::new("No J2534 traffic yet").size(13.0).strong().color(TEXT));
                ui.add_space(2.0);
                ui.label(RichText::new("Frames appear here when DAS, Xentry or a probe connects.").size(11.0).color(MUTED));
                ui.add_space(8.0);
            });
        });
        return;
    }

    theme::section_row(ui, &format!("{} frames · click for raw hex", n(st, "total_frames")), |ui| {
        if theme::small(ui, "Clear", true).clicked() {
            api.post("/api/clear-log", None);
        }
    });
    ui.add_space(4.0);

    ui.spacing_mut().item_spacing.y = 5.0;
    for l in logs {
        let id = n(l, "id");
        let dir = s(l, "dir");
        let col = match dir {
            "TX" | "REQ" | "->" => BLUE_TEXT,
            "RX" | "RSP" | "<-" => GREEN,
            "ERR" => RED,
            "SYS" => AMBER,
            _ => MUTED,
        };
        let open = vs.log_open.contains(&id);
        let resp = ui
            .scope_builder(egui::UiBuilder::new().sense(Sense::click()), |ui| {
                let hov = ui.response().hovered();
                let fill = if open { SURFACE2 } else if hov { HOVER } else { SURFACE };
                let bdr = if open || hov { BORDER_STRONG } else { BORDER };
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(10, 7))
                    .corner_radius(CornerRadius::same(8))
                    .fill(fill)
                    .stroke(Stroke::new(1.0, bdr))
                    .show(ui, |ui| {
                        let avail = theme::lock_width(ui);
                        ui.spacing_mut().item_spacing.y = 3.0;
                        let meta = format!("#{id} · {}", s(l, "ch"));
                        let meta_w = ui.painter().layout_no_wrap(meta.clone(), FontId::monospace(10.5), DIM).size().x + 12.0;
                        let left_w = (avail - meta_w).max(80.0);
                        ui.horizontal(|ui| {
                            ui.allocate_ui_with_layout(Vec2::new(left_w, 19.0), egui::Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                theme::badge(ui, dir, col);
                                ui.add(egui::Label::new(RichText::new(s(l, "op")).size(12.0).strong().color(TEXT)).truncate());
                            });
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(meta).monospace().size(10.5).color(DIM));
                            });
                        });
                        let det = s(l, "detail");
                        if !det.is_empty() {
                            let lbl = egui::Label::new(RichText::new(det).size(11.0).color(MUTED));
                            ui.add(if open { lbl.wrap() } else { lbl.truncate() });
                        }
                        let hex = s(l, "hex");
                        if open && !hex.is_empty() {
                            ui.add_space(2.0);
                            egui::Frame::new()
                                .fill(INSET)
                                .stroke(Stroke::new(1.0, BORDER))
                                .corner_radius(CornerRadius::same(5))
                                .inner_margin(Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    theme::lock_width(ui);
                                    ui.add(egui::Label::new(RichText::new(hex).monospace().size(10.5).color(TEXT)).wrap());
                                });
                        }
                    });
            })
            .response
            .on_hover_cursor(CursorIcon::PointingHand);
        if resp.clicked() && !vs.log_open.remove(&id) {
            vs.log_open.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::epaint::Shape;

    fn sample_status(mode: &str, pin_mux: bool) -> Value {
        json!({
            "mode": mode,
            "fw": "V2.06",
            "serial": "UNKNOWN",
            "status_banner": "",
            "vbatt_mv": 12430,
            "active_proto": "ISO15765 (ISO-TP)",
            "active_baud": 500000,
            "active_pins": "0x060E",
            "active_pins_desc": "Pins 6+14 (CAN)",
            "pin_override": if mode == "mock" { Value::String("0x0B00".into()) } else { Value::Null },
            "clients": 1,
            "total_frames": 42,
            "active_kind": "ap200",
            "active_label": "AP200",
            "pin_mux": pin_mux,
            "last_adapter": "aa-bb-cc-11-22-33",
            "port": "/dev/cu.Bluetooth-Incoming-Port",
            "ports": ["", "/dev/cu.Bluetooth-Incoming-Port", "/dev/cu.usbserial-1420"],
            "ap200_present": true,
            "adapters": [
                {
                    "kind": "ap200",
                    "label": "AP200",
                    "name": "MaxiAP200-AABBCC",
                    "mac": "aa-bb-cc-11-22-33",
                    "port": "rfcomm://aa-bb-cc-11-22-33",
                    "fw": "V2.06",
                    "serial": "DF987654321",
                    "caps": "J1850VPW, J1850PWM, ISO9141, ISO9141_PS, ISO14230, ISO14230_PS, CAN, CAN_PS, ISO15765, ISO15765_PS, SW_CAN_PS, FT_CAN_PS",
                    "pin_mux": true,
                    "last_seen": 1_794_761_177_337_i64,
                    "connected": mode == "hardware"
                },
                {
                    "kind": "topscan",
                    "label": "TopScan",
                    "name": "JV11DEMO00000001",
                    "mac": "aa-bb-cc-44-55-66",
                    "port": "rfcomm://aa-bb-cc-44-55-66",
                    "fw": "V1.63",
                    "serial": "UNKNOWN",
                    "caps": "J1850VPW, J1850PWM, ISO9141, ISO14230 (KWP2000), CAN, ISO15765 (ISO-TP)",
                    "pin_mux": false,
                    "last_seen": 1_794_760_000_000_i64,
                    "connected": false
                }
            ],
            "logs": [
                {
                    "id": 7,
                    "ts": 0,
                    "dir": "TX",
                    "op": "PassThruWriteMsgs",
                    "ch": "0x0001",
                    "detail": "ISO15765 · 12 bytes · flags=0x00000040",
                    "hex": "00 00 07 E0 02 10 81 00 00 00 00 00 55 AA 11 22 33 44 55 66 77 88 99 AA BB CC DD EE FF"
                },
                {
                    "id": 8,
                    "ts": 1,
                    "dir": "RX",
                    "op": "PassThruReadMsgs",
                    "ch": "0x0001",
                    "detail": "ISO15765 · 8 bytes",
                    "hex": "00 00 07 E8 50 81"
                }
            ]
        })
    }

    fn sample_options() -> Value {
        json!({
            "schema": [
                { "key": "auto_connect", "scope": "global", "type": "bool", "label": "Connect at startup", "help": "Connect the bound adapter when the manager starts.", "requires": null, "overrides_app": false, "restart": true },
                { "key": "bind", "scope": "global", "type": "bind", "label": "Adapter binding", "help": "Which adapter auto-connect uses: the last one connected, or always the same one.", "requires": null, "overrides_app": false, "restart": false },
                { "key": "rpc_trace", "scope": "global", "type": "bool", "label": "RPC frame tracing", "help": "Log every RPC frame (diagnostics).", "requires": null, "overrides_app": false, "restart": true },
                { "key": "listen_all", "scope": "global", "type": "bool", "label": "Listen on all interfaces", "help": "Accept J2534 clients from other machines (e.g. a Windows VM).", "requires": null, "overrides_app": false, "restart": true },
                { "key": "auto_connect", "scope": "adapter", "type": "bool", "label": "Auto-connect candidate", "help": "May be tried when nothing is bound yet (first run).", "requires": null, "overrides_app": false, "restart": false },
                { "key": "pin_override", "scope": "adapter", "type": "pins", "label": "Pin mux override", "help": "Force the OBD pins instead of following the application. Session-only unless remembered.", "requires": "pin_mux", "overrides_app": true, "restart": false }
            ],
            "global": {
                "auto_connect": { "value": true, "overridden_by": null },
                "bind": { "value": "last_used", "overridden_by": null },
                "rpc_trace": { "value": false, "overridden_by": "--rpc-trace" },
                "listen_all": { "value": false, "overridden_by": null }
            },
            "last_adapter": "AA:BB:CC:11:22:33",
            "adapters": [
                {
                    "mac": "aa-bb-cc-11-22-33",
                    "kind": "ap200",
                    "label": "AP200",
                    "name": "MaxiAP200-AABBCC",
                    "connected": true,
                    "options": {
                        "auto_connect": { "value": true },
                        "pin_override": { "value": "0x060E", "session": null }
                    }
                },
                {
                    "mac": "aa-bb-cc-44-55-66",
                    "kind": "topscan",
                    "label": "TopScan",
                    "name": "JV11DEMO00000001",
                    "connected": false,
                    "options": {
                        "auto_connect": { "value": true }
                    },
                    "firmware": { "version": "V1.63", "state": "unknown" }
                }
            ]
        })
    }

    type TextHit = (String, usize, Rect);

    fn collect_shapes(shapes: &[egui::epaint::ClippedShape], out_rects: &mut Vec<Rect>, out_texts: &mut Vec<TextHit>) {
        for cs in shapes {
            walk_shape(&cs.shape, out_rects, out_texts);
        }
    }

    fn walk_shape(sh: &Shape, out_rects: &mut Vec<Rect>, out_texts: &mut Vec<TextHit>) {
        match sh {
            Shape::Vec(v) => {
                for s in v {
                    walk_shape(s, out_rects, out_texts);
                }
            }
            Shape::Rect(r) => {
                out_rects.push(r.rect);
            }
            Shape::Text(t) => {
                out_texts.push((t.galley.text().to_string(), t.galley.rows.len(), t.visual_bounding_rect()));
            }
            _ => {}
        }
    }

    fn render_flyout(tab: Tab, page: Option<Page>, st: &Value, opts: &Value, reachable: bool) -> (Vec<Rect>, Vec<TextHit>) {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let api = Api::new(ctx.clone());
        let mut prefs = crate::prefs::Prefs::default();
        let mut vs = ViewState { page, ..Default::default() };
        vs.log_open.insert(7);
        let mut cur_tab = tab;

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 560.0))),
            ..Default::default()
        };

        // Run two passes so egui settles sizing/animations.
        let mut out1 = ctx.run_ui(raw.clone(), |ui| {
            draw_frame(ui, &api, (st, opts, reachable), &mut cur_tab, &mut vs, &mut prefs);
        });
        out1.textures_delta.clear();
        let mut full = ctx.run_ui(raw, |ui| {
            draw_frame(ui, &api, (st, opts, reachable), &mut cur_tab, &mut vs, &mut prefs);
        });
        full.textures_delta.clear();

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        collect_shapes(&full.shapes, &mut rects, &mut texts);
        (rects, texts)
    }

    fn draw_frame(
        ui: &mut Ui,
        api: &Api,
        (st, opts, reachable): (&Value, &Value, bool),
        tab: &mut Tab,
        vs: &mut ViewState,
        prefs: &mut crate::prefs::Prefs,
    ) {
        let pad = |l: i8, r: i8, t: i8, b: i8| Margin { left: l, right: r, top: t, bottom: b };
        let has_mux = b(st, "pin_mux");
        egui::Panel::top("hdr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 10, 10)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                header(ui, Some(st), reachable);
                ui.add_space(8.0);
                let mut tabs = vec![("Adapters".to_string(), *tab == Tab::Adapters)];
                if has_mux {
                    tabs.push(("Pins".into(), *tab == Tab::Pins));
                }
                tabs.push(("Settings".into(), *tab == Tab::Settings));
                tabs.push(("Log · 42".into(), *tab == Tab::Log));
                let _ = theme::segmented(ui, &tabs);
            });
        egui::Panel::bottom("ftr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 7, 7)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                ui.label("footer");
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::ZERO))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    egui::Frame::new().inner_margin(pad(14, 14, 10, 14)).show(ui, |ui| {
                        theme::lock_width(ui);
                        notices(ui, api, reachable, None, None, false);
                        match *tab {
                            Tab::Adapters => {
                                let _ = adapters_tab(ui, api, st, Some(opts), !reachable, tab, vs);
                            }
                            Tab::Pins => pins_tab(ui, api, st, vs),
                            Tab::Settings => {
                                let _ = settings_tab(ui, api, Some(opts), prefs);
                            }
                            Tab::Log => log_tab(ui, api, st, vs),
                        }
                    });
                });
            });
    }

    #[test]
    fn no_screen_clips_horizontally_and_pills_stay_single_line() {
        let opts = sample_options();
        let cases = [
            ("list_disconnected", Tab::Adapters, None, sample_status("disconnected", false), true),
            ("list_manager_down", Tab::Adapters, None, sample_status("disconnected", false), false),
            ("topscan_disconnected", Tab::Adapters, Some(Page::Adapter("AA:BB:CC:44:55:66".into())), sample_status("disconnected", false), true),
            ("ap200_connected", Tab::Adapters, Some(Page::Adapter("AA:BB:CC:11:22:33".into())), sample_status("hardware", true), true),
            ("bench_sim", Tab::Adapters, Some(Page::Bench), sample_status("mock", true), true),
            ("add_page", Tab::Adapters, Some(Page::Add), sample_status("disconnected", false), true),
            ("pins_tab", Tab::Pins, None, sample_status("mock", true), true),
            ("settings_tab", Tab::Settings, None, sample_status("mock", true), true),
            ("log_tab", Tab::Log, None, sample_status("mock", true), true),
        ];

        let pill_names = ["ISO-TP", "CAN", "ISO 9141", "KWP2000", "J1850 VPW", "J1850 PWM", "SW CAN", "FT CAN"];

        for (name, tab, page, st, reachable) in cases {
            let (rects, texts) = render_flyout(tab, page, &st, &opts, reachable);

            // Every non-panel rect inside the 14px-margined layout must stay within [13.5..366.5]
            // (full-bleed panel backgrounds are [0..380], scrollbar handle if shown is [370..379]).
            for r in &rects {
                assert!(
                    r.right() <= 380.5 && r.left() >= -0.5,
                    "{name}: rect {r:?} exceeded 380px viewport"
                );
                if r.left() >= 10.0 && r.width() > 8.0 {
                    assert!(
                        r.right() <= 366.5,
                        "{name}: content rect {r:?} overflowed the 366px right rail!"
                    );
                }
            }

            for (txt, rows, r) in &texts {
                assert!(
                    r.right() <= 367.0 && r.left() >= 13.0,
                    "{name}: text {txt:?} at {r:?} overflowed horizontal content rails [14..366]!"
                );
                if pill_names.contains(&txt.as_str()) {
                    assert_eq!(*rows, 1, "{name}: protocol pill {txt:?} wrapped into {rows} rows!");
                }
            }
        }
    }
}


