//! Tray flyout views: 3 primary tabs (`Status`, `Adapters`, `Clients`), a `⋯`
//! overflow popover, right-anchored slide-over drawers (`Adapter`, `Client`,
//! `Pins`, `Settings`, `Log`, `Bench`, `AddSerial`), and a persistent
//! Basic / Advanced mode switch.
//!
//! Every view uses `theme` primitives with width-locked cards so nothing clips
//! or wraps mid-token inside the 380×560 flyout.

use crate::api::{arr, b, enc, n, s, Api};
use crate::obd_port;
use crate::prefs::Prefs;
use crate::theme::{
    self, Kind, RowPos, AMBER, BLUE_TEXT, BORDER, BORDER_STRONG, DIM, GREEN, IDLE, INSET, MUTED,
    RED, SURFACE, SURFACE2, TEXT,
};
use eframe::egui::{self, Align, Color32, CornerRadius, Margin, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Status,
    Adapters,
    Clients,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Page {
    Adapter(String),
    Client(String),
    Pins,
    Settings,
    Log,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Popover {
    Bench,
    AddSerial,
}

#[derive(Default)]
pub struct ViewState {
    /// Active drill-in sub-page inside the flyout body (`None` = root tab view).
    pub page: Option<Page>,
    /// Active compact floating popover (`Bench` or `AddSerial`).
    pub popover: Option<Popover>,
    /// Retained while a compact popover animates out.
    pub closing_popover: Option<Popover>,
    pub overflow_open: bool,
    pub overflow_rect: Option<Rect>,
    pub log_open: HashSet<i64>,
    pub custom_pins: String,
    pub pin_err: Option<String>,
    /// Tracks which client key's config preview is currently loaded.
    pub client_config_for: Option<String>,
    /// Last seen connection state, used to auto-default `Status` vs `Adapters`.
    pub last_connected: Option<bool>,
}

/// Side-effects returned by the overflow menu or drawers to `main.rs`.
#[derive(Default)]
pub struct UiActions {
    pub prefs_changed: bool,
    pub reload_options: bool,
    pub reload_clients: bool,
    pub quit: bool,
}

const PIN_PRESETS: &[(&str, &str, &str, &str)] = &[
    ("auto", "Auto", "Follow the application", "0x060E"),
    ("0x060E", "6 / 14", "High-speed CAN", "0x060E"),
    ("0x030B", "3 / 11", "Mid-speed CAN", "0x030B"),
    ("0x0100", "Pin 1", "SW-CAN / GM", "0x0100"),
    ("0x0700", "Pin 7", "K-line (engine)", "0x0700"),
    ("0x0F00", "Pin 15", "L-line", "0x0F00"),
];

pub const MENU_PIN_PRESETS: &[(&str, &str)] = &[
    ("auto", "Auto (from application)"),
    ("0x060E", "Pins 6 / 14 · HS-CAN"),
    ("0x030B", "Pins 3 / 11 · MS-CAN"),
    ("0x0100", "Pin 1 · SW-CAN"),
    ("0x0700", "Pin 7 · K-line"),
    ("0x0F00", "Pin 15 · L-line"),
];

pub fn is_connected(st: &Value) -> bool {
    matches!(s(st, "mode"), "hardware" | "mock")
}

pub fn mac_norm(m: &str) -> String {
    m.chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_uppercase()
}

fn format_mac(m: &str) -> String {
    let hex: String = m.chars().filter(char::is_ascii_hexdigit).collect();
    if hex.len() == 12 {
        hex.as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join(":")
            .to_uppercase()
    } else {
        m.to_string()
    }
}

/// Top bar: adapter title/subtitle on the left, connection status pill on the right.
pub fn header(ui: &mut Ui, st: Option<&Value>, reachable: bool) {
    let mode = st.map(|v| s(v, "mode")).unwrap_or("");
    let conn = st.map(is_connected).unwrap_or(false);
    let (title, sub, dot_c, badge_t): (String, String, Color32, &str) = if !reachable {
        ("VCI Bridge".into(), "Manager offline".into(), AMBER, "Offline")
    } else if mode == "mock" {
        ("Bench simulator".into(), "Simulated OBD-II & UDS ECU".into(), BLUE_TEXT, "Simulator")
    } else if conn {
        let v = st.unwrap();
        let label = s(v, "active_label");
        let title = if label.is_empty() { "VCI Bridge".into() } else { label.into() };
        let fw = s(v, "fw");
        let mac = format_mac(s(v, "bt_mac"));
        let sub = match (fw.is_empty(), mac.is_empty()) {
            (false, false) => format!("FW {fw} · {mac}"),
            (false, true) => format!("FW {fw}"),
            (true, false) => mac,
            (true, true) => "Bluetooth connected".into(),
        };
        (title, sub, GREEN, "Connected")
    } else {
        ("VCI Bridge".into(), "J2534 pass-thru driver".into(), IDLE, "Offline")
    };

    theme::split_row(
        ui,
        34.0,
        92.0,
        |ui, left_w| {
            ui.allocate_ui_with_layout(Vec2::new(left_w, 34.0), egui::Layout::top_down(Align::Min), |ui| {
                ui.set_max_width(left_w);
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.add(egui::Label::new(RichText::new(title).size(15.0).strong().color(TEXT)).truncate());
                ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(MUTED)).truncate());
            });
        },
        |ui| {
            theme::badge(ui, badge_t, dot_c);
        },
    );
}

/// 3-tab primary bar (`Status`, `Adapters`, `Clients`) + `⋯` overflow trigger.
pub fn nav_bar(
    ui: &mut Ui,
    st: Option<&Value>,
    tab: &mut Tab,
    vs: &mut ViewState,
    prefs: &Prefs,
    api: &Api,
) {
    let w = theme::lock_width(ui);
    let gap = 6.0;
    let menu_w = 32.0;
    let seg_w = (w - menu_w - gap).max(120.0);

    let has_override = st
        .and_then(|v| v.get("pin_override").and_then(Value::as_str))
        .is_some();
    let badge = if has_override {
        Some(AMBER)
    } else if prefs.advanced_mode {
        Some(BLUE_TEXT)
    } else {
        None
    };

    ui.allocate_ui_with_layout(Vec2::new(w, 32.0), egui::Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = gap;
        ui.allocate_ui(Vec2::new(seg_w, 32.0), |ui| {
            let items = [
                ("Status".to_string(), *tab == Tab::Status),
                ("Adapters".to_string(), *tab == Tab::Adapters),
                ("Clients".to_string(), *tab == Tab::Clients),
            ];
            if let Some(idx) = theme::segmented(ui, &items) {
                let next = match idx {
                    0 => Tab::Status,
                    1 => Tab::Adapters,
                    _ => Tab::Clients,
                };
                vs.overflow_open = false;
                vs.page = None;
                vs.popover = None;
                if next != *tab {
                    *tab = next;
                    if next == Tab::Clients {
                        api.load_clients();
                    } else if next == Tab::Adapters {
                        api.load_options();
                    }
                }
            }
        });
        let resp = theme::overflow_button(ui, vs.overflow_open, badge);
        vs.overflow_rect = Some(resp.rect);
        if resp.clicked() {
            vs.overflow_open = !vs.overflow_open;
        }
        resp.on_hover_text("More: Settings, Log, Pin Mux, Basic/Advanced");
    });
}

/// Floating `⋯` overflow popover rendered above the window chrome.
pub fn overflow_popover(
    ctx: &egui::Context,
    api: &Api,
    st: Option<&Value>,
    reachable: bool,
    busy: bool,
    prefs: &mut Prefs,
    vs: &mut ViewState,
    actions: &mut UiActions,
) {
    let t = ctx.animate_bool_with_time(egui::Id::unique("overflow_open_anim"), vs.overflow_open, 0.12);
    if !vs.overflow_open && t <= 0.01 {
        return;
    }
    let ease = theme::ease_out_cubic(t);
    let anchor = vs
        .overflow_rect
        .unwrap_or_else(|| Rect::from_min_size(Pos2::new(334.0, 56.0), Vec2::new(32.0, 32.0)));
    let pop_w = 204.0;
    let full = ctx.content_rect();
    let left = (anchor.right() - pop_w).clamp(12.0, (full.right() - pop_w - 10.0).max(12.0));
    let top = anchor.bottom() + 4.0 - 6.0 * (1.0 - ease);

    let frames = st.map(|v| n(v, "total_frames")).unwrap_or(0);
    let has_mux = st.map(|v| b(v, "pin_mux")).unwrap_or(false);
    let pin_ovr = st.and_then(|v| v.get("pin_override").and_then(Value::as_str));
    let mode = st.map(|v| s(v, "mode")).unwrap_or("");
    let conn = st.map(is_connected).unwrap_or(false);

    // Click outside dismisses. Keep solid SURFACE fill so text underneath never
    // bleeds through; animate position smoothly on open/close.
    let area_resp = egui::Area::new(egui::Id::unique("overflow_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(Pos2::new(left, top))
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(SURFACE)
                .stroke(Stroke::new(1.0, BORDER_STRONG))
                .corner_radius(CornerRadius::same(9))
                .shadow(egui::Shadow {
                    offset: [0, 6],
                    blur: 18,
                    spread: 0,
                    color: Color32::from_black_alpha(130),
                })
                .inner_margin(Margin::same(5))
                .show(ui, |ui| {
                    ui.set_min_width(pop_w - 10.0);
                    ui.set_max_width(pop_w - 10.0);
                    ui.spacing_mut().item_spacing.y = 2.0;

                    if theme::popover_row(ui, "Settings", None, true).clicked() {
                        vs.overflow_open = false;
                        vs.popover = None;
                        vs.page = Some(Page::Settings);
                        actions.reload_options = true;
                    }
                    let log_hint = if frames > 0 {
                        Some((format!("{frames}"), BLUE_TEXT))
                    } else {
                        None
                    };
                    if theme::popover_row(
                        ui,
                        "Traffic Log",
                        log_hint.as_ref().map(|(s, c)| (s.as_str(), *c)),
                        reachable,
                    )
                    .clicked()
                    {
                        vs.overflow_open = false;
                        vs.popover = None;
                        vs.page = Some(Page::Log);
                    }
                    if has_mux {
                        let hint = pin_ovr.map(|p| (p, AMBER)).unwrap_or(("Auto", MUTED));
                        if theme::popover_row(ui, "Pin Mux", Some(hint), reachable).clicked() {
                            vs.overflow_open = false;
                            vs.popover = None;
                            vs.page = Some(Page::Pins);
                        }
                    }

                    theme::group_divider(ui);

                    let mode_hint = if prefs.advanced_mode {
                        ("Advanced", BLUE_TEXT)
                    } else {
                        ("Basic", MUTED)
                    };
                    if theme::popover_row(ui, "Interface Mode", Some(mode_hint), true).clicked() {
                        prefs.advanced_mode = !prefs.advanced_mode;
                        actions.prefs_changed = true;
                        vs.overflow_open = false;
                    }

                    let sim_label = if mode == "mock" { "Stop Simulator" } else { "Bench Simulator" };
                    let sim_hint = if mode == "mock" { Some(("Live", BLUE_TEXT)) } else { None };
                    if theme::popover_row(ui, sim_label, sim_hint, reachable && !busy).clicked() {
                        vs.overflow_open = false;
                        if mode == "mock" {
                            api.post("/api/disconnect", None);
                        } else if !conn {
                            api.post("/api/connect-mock", None);
                        } else {
                            vs.popover = Some(Popover::Bench);
                        }
                    }

                    if theme::popover_row(ui, "Rescan Adapters", None, reachable && !busy).clicked() {
                        vs.overflow_open = false;
                        api.post("/api/scan", None);
                    }

                    theme::group_divider(ui);

                    if theme::popover_row(ui, "Quit VCI Bridge", None, true).clicked() {
                        vs.overflow_open = false;
                        actions.quit = true;
                    }
                });
        });

    if ctx.input(|i| {
        i.key_pressed(egui::Key::Escape)
            || (i.pointer.any_pressed()
                && !area_resp.response.rect.contains(i.pointer.interact_pos().unwrap_or_default())
                && !anchor.contains(i.pointer.interact_pos().unwrap_or_default()))
    }) {
        vs.overflow_open = false;
    }
}

/// Manager-down, busy, and error banners shown above every tab.
pub fn notices(
    ui: &mut Ui,
    api: &Api,
    reachable: bool,
    busy: Option<&str>,
    error: Option<&str>,
    starting: bool,
) {
    if !reachable {
        theme::callout(ui, AMBER, |ui| {
            theme::split_row(
                ui,
                32.0,
                74.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(Vec2::new(left_w, 0.0), egui::Layout::top_down(Align::Min), |ui| {
                        ui.set_max_width(left_w);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(RichText::new("Manager not running").size(12.5).strong().color(AMBER));
                        let sub = if starting {
                            "Starting background service…"
                        } else {
                            "Start it to connect an adapter."
                        };
                        ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(MUTED)).wrap());
                    });
                },
                |ui| {
                    if starting {
                        ui.spinner();
                    } else if theme::inline(ui, "Start", Kind::Primary, true).clicked() {
                        let a = api.clone();
                        std::thread::spawn(move || a.ensure_manager());
                    }
                },
            );
        });
        ui.add_space(8.0);
    }
    if let Some(msg) = busy {
        theme::callout(ui, BLUE_TEXT, |ui| {
            theme::split_row(
                ui,
                26.0,
                68.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 26.0),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_max_width(left_w);
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.spinner();
                            ui.add(egui::Label::new(RichText::new(msg).size(12.0).color(TEXT)).truncate());
                        },
                    );
                },
                |ui| {
                    if theme::small(ui, "Cancel", true).clicked() {
                        api.cancel_busy();
                    }
                },
            );
        });
        ui.add_space(8.0);
    }
    if let Some(err) = error {
        let (has_retry, needs_restart, show_details) = {
            let sh = api.lock();
            let restart = sh
                .status
                .as_ref()
                .is_some_and(|st| b(st, "needs_restart"))
                || err.contains("bluetoothd");
            (sh.last_post.is_some(), restart, sh.error_details)
        };
        let (title, summary) = friendly_error(err, needs_restart);
        theme::callout(ui, RED, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            let w = theme::lock_width(ui);
            ui.allocate_ui_with_layout(Vec2::new(w, 22.0), egui::Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                theme::dot(ui, RED, 3.5);
                ui.label(RichText::new(title).size(12.5).strong().color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if theme::trash_button(ui).clicked() {
                        api.dismiss_error();
                    }
                    if theme::info_button(ui, show_details).clicked() {
                        api.toggle_error_details();
                    }
                });
            });
            ui.add(egui::Label::new(RichText::new(summary).size(11.5).color(MUTED)).wrap());
            if show_details {
                egui::Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        theme::lock_width(ui);
                        ui.add(egui::Label::new(RichText::new(err).size(10.5).color(DIM)).wrap());
                    });
            }
            if needs_restart || (has_retry && busy.is_none()) {
                ui.allocate_ui_with_layout(Vec2::new(w, 26.0), egui::Layout::left_to_right(Align::Center), |ui| {
                    if needs_restart {
                        if theme::inline(ui, "Restart Manager", Kind::Primary, !starting).clicked() {
                            api.restart_manager();
                        }
                    } else if theme::inline(ui, "Retry", Kind::Primary, true).clicked() {
                        api.retry_last();
                    }
                });
            }
        });
        ui.add_space(8.0);
    }
}

fn friendly_error(raw: &str, needs_restart: bool) -> (&'static str, &'static str) {
    if needs_restart || raw.contains("bluetoothd") {
        (
            "Bluetooth service restarted",
            "macOS Bluetooth restarted in the background. Restart the manager to reconnect.",
        )
    } else if raw.contains("SDP/baseband connect failed") {
        (
            "Adapter unreachable",
            "Make sure it's powered on, in range, and not connected to another app.",
        )
    } else if raw.contains("no matching paired Bluetooth device") || raw.contains("not paired") {
        (
            "Adapter not paired",
            "Pair the adapter in System Settings → Bluetooth, then try again.",
        )
    } else if raw.contains("RFCOMM channel open failed") {
        (
            "Bluetooth channel busy",
            "Close any other diagnostic app using the adapter and retry.",
        )
    } else if raw.contains("bootloader") {
        (
            "Adapter in bootloader mode",
            "Firmware recovery is required before this adapter can connect.",
        )
    } else if raw.contains("did not answer ReadVersion") {
        (
            "Adapter didn't respond",
            "Unplug and replug the adapter, then try again.",
        )
    } else if raw.contains("Connection cancelled") {
        ("Connection cancelled", "No changes were made.")
    } else if raw.contains("manager:") || raw.contains("Connection refused") || raw.contains("timed out") {
        ("Manager unavailable", "Could not reach the background service.")
    } else {
        ("Something went wrong", "Inspect the technical details or try again.")
    }
}

// ============================================================================
// PRIMARY TAB 1: STATUS
// ============================================================================

pub fn status_tab(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    busy: bool,
    prefs: &Prefs,
    tab: &mut Tab,
    vs: &mut ViewState,
) {
    let conn = is_connected(st);
    let mode = s(st, "mode");

    if !conn {
        // Clean disconnected state with fast one-click reconnect or adapter browse.
        let ads: Vec<&Value> = arr(st, "adapters")
            .iter()
            .filter(|a| !s(a, "mac").is_empty())
            .collect();
        let last_mac = mac_norm(s(st, "last_adapter"));
        let last_ad = ads.iter().find(|a| mac_norm(s(a, "mac")) == last_mac).copied();

        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                theme::dot(ui, IDLE, 4.0);
                ui.label(RichText::new("No adapter connected").size(14.0).strong().color(TEXT));
            });
            let hint = if let Some(a) = last_ad {
                format!(
                    "Last used: {} ({}). Plug the adapter into the OBD-II port and reconnect.",
                    s(a, "label"),
                    s(a, "name")
                )
            } else {
                "Plug a supported Bluetooth VCI into the vehicle and pick it in Adapters.".into()
            };
            ui.add(egui::Label::new(RichText::new(hint).size(11.5).color(MUTED)).wrap());
            ui.add_space(6.0);
            if let Some(a) = last_ad {
                let label = format!("Reconnect {}", s(a, "label"));
                if theme::wide(ui, &label, Kind::Primary, !busy).clicked() {
                    let mac = s(a, "mac").to_string();
                    api.post(
                        format!("/api/connect-adapter?key={}", enc(&mac)),
                        Some(&format!("Connecting {}…", s(a, "label"))),
                    );
                }
                ui.add_space(2.0);
                if theme::wide(ui, "Choose Another Adapter", Kind::Secondary, true).clicked() {
                    *tab = Tab::Adapters;
                }
            } else if theme::wide(ui, "Choose an Adapter", Kind::Primary, true).clicked() {
                *tab = Tab::Adapters;
            }
        });

        let banner = s(st, "status_banner");
        let dup_top_error = api.lock().error.as_deref() == Some(banner);
        if !banner.is_empty() && !dup_top_error {
            ui.add_space(8.0);
            theme::callout(ui, AMBER, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.add(egui::Label::new(RichText::new(banner).size(11.5).color(AMBER)).wrap());
                if b(st, "needs_restart") {
                    let w = ui.available_width().max(1.0);
                    ui.allocate_ui_with_layout(Vec2::new(w, 26.0), egui::Layout::right_to_left(Align::Center), |ui| {
                        if theme::inline(ui, "Restart Manager", Kind::Primary, !busy).clicked() {
                            api.restart_manager();
                        }
                    });
                }
            });
        }

        ui.add_space(10.0);
        theme::group_card(ui, |ui| {
            let r = theme::group_click_row(ui, RowPos::Single, |ui| {
                theme::split_row(
                    ui,
                    32.0,
                    66.0,
                    |ui, left_w| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 32.0),
                            egui::Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.y = 1.0;
                                ui.label(RichText::new("Bench simulator").size(12.5).strong().color(TEXT));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new("Test J2534 apps without a vehicle").size(11.0).color(MUTED),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                    },
                    |ui| {
                        if theme::inline(ui, "Start", Kind::Secondary, !busy).clicked() {
                            api.post("/api/connect-mock", None);
                        }
                    },
                );
            });
            if r.clicked() {
                vs.popover = Some(Popover::Bench);
            }
        });
        return;
    }

    // Connected hero telemetry card
    live_telemetry_card(ui, api, st, busy, tab);

    // Interactive OBD-II J1962 connector card (hover any pin for label; click to expand)
    ui.add_space(10.0);
    obd_port_status_card(ui, st, vs);

    // Contextual quick drawer rows
    ui.add_space(10.0);
    theme::section(ui, "Diagnostics");
    ui.add_space(4.0);

    let frames = n(st, "total_frames");
    let active_mac = s(st, "bt_mac").to_string();

    theme::group_card(ui, |ui| {
        let title = if mode == "mock" {
            "Bench simulator details"
        } else {
            "Adapter options & protocols"
        };
        let sub = if mode == "mock" {
            "Simulated protocols and ECU responses".to_string()
        } else {
            format!("{} · FW {}", s(st, "active_label"), s(st, "fw"))
        };
        if drawer_link_row(ui, RowPos::First, title, &sub, None).clicked() {
            if mode == "mock" {
                vs.popover = Some(Popover::Bench);
            } else {
                vs.page = Some(Page::Adapter(active_mac.clone()));
            }
        }
        theme::group_divider(ui);
        let log_sub = if frames > 0 {
            format!("{frames} J2534 frames captured")
        } else {
            "No traffic yet".into()
        };
        if drawer_link_row(ui, RowPos::Last, "Traffic Log", &log_sub, None).clicked() {
            vs.page = Some(Page::Log);
        }
    });

    // Advanced mode: quick ECU bus probes right on Status
    if prefs.advanced_mode {
        ui.add_space(10.0);
        theme::section_row(ui, "Quick bus probes", |ui| {
            theme::badge(ui, "Advanced", BLUE_TEXT);
        });
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            ui.horizontal_wrapped(|ui| {
                if theme::small(ui, "CAN 500k OBD", !busy).clicked() {
                    api.post("/api/probe-can", Some("Probing CAN…"));
                }
                if theme::small(ui, "K-line ISO 9141", !busy).clicked() {
                    api.post("/api/probe-kline?proto=iso9141", Some("Probing K-line…"));
                }
                if theme::small(ui, "K-line KWP2000", !busy).clicked() {
                    api.post("/api/probe-kline?proto=kwp2000", Some("Probing K-line…"));
                }
                if theme::small(ui, "Refresh VBATT", !busy).clicked() {
                    api.post("/api/vbatt", None);
                }
            });
        });
    }
}

fn obd_port_status_card(ui: &mut Ui, st: &Value, vs: &mut ViewState) {
    let pin_ovr = st.get("pin_override").and_then(Value::as_str);
    let locked = pin_ovr.is_some();
    let active_hex = pin_ovr.unwrap_or_else(|| s(st, "active_pins"));
    let active_pins = obd_port::parse_active_pins(active_hex);
    let mv = n(st, "vbatt_mv");
    let has_mux = b(st, "pin_mux");

    theme::section_row(ui, "OBD-II connector", |ui| {
        if locked {
            theme::badge(ui, "Locked", AMBER);
        } else if has_mux {
            theme::badge(ui, "Auto mux", MUTED);
        } else {
            theme::badge(ui, "Fixed", IDLE);
        }
    });
    ui.add_space(4.0);

    let mut open_pins = false;
    let cta_text = if has_mux {
        "Inspect pins & mux ›"
    } else {
        "Inspect full pinout ›"
    };
    theme::group_card(ui, |ui| {
        let r = theme::group_click_row(ui, RowPos::Single, |ui| {
            let avail = theme::lock_width(ui);
            let plug_w = 136.0;
            let gap = 12.0;
            let info_w = (avail - plug_w - gap).max(110.0);
            let mut hovered: Option<u8> = None;

            ui.allocate_ui_with_layout(Vec2::new(avail, 48.0), egui::Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let out = obd_port::draw_obd_port(
                    ui,
                    "status_mini",
                    Vec2::new(plug_w, 46.0),
                    &active_pins,
                    locked,
                    mv,
                    false,
                );
                hovered = out.hovered_pin;
                if out.clicked_body {
                    open_pins = true;
                }

                // Exact-width right column + dedicated click target so clicking
                // anywhere on the readout or CTA hint opens the expanded sheet.
                let info_rect = Rect::from_min_size(ui.cursor().min, Vec2::new(info_w, 46.0));
                let info_resp = ui
                    .interact(info_rect, egui::Id::unique("obd_status_info_click"), Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let info_hov = info_resp.hovered();
                if info_resp.clicked() {
                    open_pins = true;
                }
                ui.allocate_ui_with_layout(Vec2::new(info_w, 46.0), egui::Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(info_w);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(hp) = hovered {
                        let spec = obd_port::pin_spec(hp);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Pin {} · {}", spec.num, spec.short))
                                    .size(12.0)
                                    .strong()
                                    .color(spec.color),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(spec.label).size(10.5).color(TEXT))
                                .truncate()
                                .selectable(false),
                        );
                    } else {
                        let (summary, line2) = match active_pins.as_slice() {
                            [] => (
                                "Idle · no signal pins".to_string(),
                                "Hover a pin or click to inspect".to_string(),
                            ),
                            [6, 14] | [14, 6] => (
                                "Pins 6 & 14 · HS-CAN".to_string(),
                                "CAN High + CAN Low".to_string(),
                            ),
                            [3, 11] | [11, 3] => (
                                "Pins 3 & 11 · MS-CAN".to_string(),
                                "Mid-speed CAN High + Low".to_string(),
                            ),
                            [p0] => (
                                format!("Pin {p0} · {}", obd_port::pin_spec(*p0).short),
                                obd_port::pin_spec(*p0).label.to_string(),
                            ),
                            pins => (
                                format!(
                                    "Pins {} · {}",
                                    pins.iter().map(u8::to_string).collect::<Vec<_>>().join(" & "),
                                    obd_port::pin_spec(pins[0]).short
                                ),
                                format!(
                                    "{} + {}",
                                    obd_port::pin_spec(pins[0]).short,
                                    obd_port::pin_spec(pins[1]).short
                                ),
                            ),
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(summary)
                                    .size(12.0)
                                    .strong()
                                    .color(if locked { AMBER } else { TEXT }),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(RichText::new(line2).size(10.5).color(MUTED))
                                .truncate()
                                .selectable(false),
                        );
                    }
                    let cta_rt = RichText::new(cta_text).size(10.5).color(BLUE_TEXT);
                    let cta_rt = if info_hov { cta_rt.underline() } else { cta_rt };
                    ui.add(egui::Label::new(cta_rt).truncate().selectable(false));
                });
            });
        });
        if r.clicked() {
            open_pins = true;
        }
    });

    if open_pins {
        vs.page = Some(Page::Pins);
    }
}

fn live_telemetry_card(ui: &mut Ui, api: &Api, st: &Value, busy: bool, tab: &mut Tab) {
    let mv = n(st, "vbatt_mv");
    let volts = mv as f32 / 1000.0;
    let vcol = if mv == 0 {
        MUTED
    } else if volts >= 12.0 {
        GREEN
    } else if volts >= 11.2 {
        AMBER
    } else {
        RED
    };
    let vstate = if mv == 0 {
        "Reading…"
    } else if volts >= 13.2 {
        "Charging"
    } else if volts >= 12.0 {
        "Ignition on"
    } else {
        "Low battery"
    };

    theme::group_card(ui, |ui| {
        // Band 1: Live Vehicle Voltage + Disconnect
        egui::Frame::new().inner_margin(Margin::symmetric(12, 11)).show(ui, |ui| {
            let avail = theme::lock_width(ui);
            theme::split_row(
                ui,
                42.0,
                92.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(Vec2::new(left_w, 42.0), egui::Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new("VEHICLE SUPPLY · PIN 16").size(9.5).strong().color(MUTED));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            let vtxt = if mv > 0 { format!("{volts:.2} V") } else { "--.-- V".into() };
                            ui.label(RichText::new(vtxt).monospace().size(22.0).strong().color(vcol));
                            theme::badge(ui, vstate, vcol);
                        });
                    });
                },
                |ui| {
                    if theme::inline(ui, "Disconnect", Kind::Danger, !busy).clicked() {
                        api.post("/api/disconnect", None);
                    }
                },
            );
            // Compact 9..15V supply bar
            ui.add_space(6.0);
            let frac = if mv > 0 { ((volts - 9.0) / 6.0).clamp(0.03, 1.0) } else { 0.0 };
            let (bar, _) = ui.allocate_exact_size(Vec2::new(avail, 4.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(bar, 2.0, INSET);
            if frac > 0.0 {
                let fill = Rect::from_min_size(bar.min, Vec2::new(bar.width() * frac, bar.height()));
                p.rect_filled(fill, 2.0, vcol);
            }
        });

        theme::group_divider(ui);

        // Band 2: Clean 2-column Channel | J2534 App telemetry strip (pins live in OBD diagram card)
        let ch_n = n(st, "active_ch");
        let proto = s(st, "active_proto");
        let baud = n(st, "active_baud");
        let (ch_val, ch_col) = if ch_n > 0 && !proto.is_empty() && proto != "NONE" {
            let b_str = if baud >= 1000 {
                format!("{}k", baud / 1000)
            } else {
                format!("{baud}")
            };
            (format!("{proto} · {b_str}"), BLUE_TEXT)
        } else {
            ("Idle".into(), MUTED)
        };

        let clients = n(st, "clients");
        let active_client = s(st, "active_client_label");
        let (cli_val, cli_col) = if clients > 0 {
            if !active_client.is_empty() {
                (active_client.to_string(), GREEN)
            } else {
                (format!("{clients} active"), GREEN)
            }
        } else {
            ("None".into(), MUTED)
        };

        let banner = s(st, "status_banner");
        let app_cell = theme::StatCell::new("J2534 App", cli_val, cli_col).clickable("Open Clients tab");
        let cells = [
            theme::StatCell::new("Channel", ch_val, ch_col),
            app_cell,
        ];
        let resps = theme::stat_band(ui, "status_telemetry", &cells, banner.is_empty());
        if resps.get(1).is_some_and(egui::Response::clicked) {
            *tab = Tab::Clients;
            api.load_clients();
        }

        // Optional status banner footer inside card if non-empty
        if !banner.is_empty() {
            theme::group_divider(ui);
            egui::Frame::new().inner_margin(Margin::symmetric(12, 7)).show(ui, |ui| {
                theme::lock_width(ui);
                ui.add(egui::Label::new(RichText::new(banner).size(11.0).color(AMBER)).wrap());
            });
        }
    });
}

fn drawer_link_row(
    ui: &mut Ui,
    pos: RowPos,
    title: &str,
    sub: &str,
    badge: Option<(&str, Color32)>,
) -> egui::Response {
    theme::group_click_row(ui, pos, |ui| {
        let right_w = if badge.is_some() { 76.0 } else { 18.0 };
        theme::split_row(
            ui,
            30.0,
            right_w,
            |ui, left_w| {
                ui.allocate_ui_with_layout(Vec2::new(left_w, 30.0), egui::Layout::top_down(Align::Min), |ui| {
                    ui.set_max_width(left_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.add(egui::Label::new(RichText::new(title).size(12.5).strong().color(TEXT)).truncate());
                    ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(MUTED)).truncate());
                });
            },
            |ui| {
                theme::chevron_right(ui);
                if let Some((bt, bc)) = badge {
                    theme::badge(ui, bt, bc);
                }
            },
        );
    })
}

// ============================================================================
// PRIMARY TAB 2: ADAPTERS
// ============================================================================

pub fn adapters_tab(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    busy: bool,
    prefs: &Prefs,
    vs: &mut ViewState,
) {
    let ads: Vec<&Value> = arr(st, "adapters")
        .iter()
        .filter(|a| !s(a, "mac").is_empty())
        .collect();
    let conn = is_connected(st);
    let mode = s(st, "mode");
    let any_live = ads.iter().any(|a| b(a, "connected"));

    theme::section_row(ui, "Bluetooth adapters", |ui| {
        if theme::small(ui, "Rescan", !busy).clicked() {
            api.post("/api/scan", None);
        }
    });
    ui.add_space(4.0);

    if ads.is_empty() {
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(RichText::new("No adapters discovered yet").size(13.0).strong().color(TEXT));
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Plug your AP200, AP2500, or TopScan into the OBD-II port and click Rescan. Windows discovers unpaired adapters automatically.",
                    )
                    .size(11.5)
                    .color(MUTED),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            if theme::wide(ui, "Rescan Bluetooth", Kind::Primary, !busy).clicked() {
                api.post("/api/scan", None);
            }
        });
    } else {
        theme::group_card(ui, |ui| {
            for (idx, a) in ads.iter().enumerate() {
                if idx > 0 {
                    theme::group_divider(ui);
                }
                let pos = RowPos::of(idx, ads.len());
                let mac = s(a, "mac").to_string();
                let label = s(a, "label").to_string();
                let name = s(a, "name").to_string();
                let live = b(a, "connected");
                let mut action_clicked = false;

                let r = theme::group_click_row(ui, pos, |ui| {
                    let right_w = if live { 104.0 } else { 88.0 };
                    theme::split_row(
                        ui,
                        34.0,
                        right_w,
                        |ui, left_w| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, 34.0),
                                egui::Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_max_width(left_w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        theme::dot(ui, if live { GREEN } else { IDLE }, 3.5);
                                        ui.add(
                                            egui::Label::new(RichText::new(&label).size(13.0).strong().color(TEXT))
                                                .truncate(),
                                        );
                                        if live {
                                            theme::badge(ui, "Live", GREEN);
                                        }
                                    });
                                    let sub = format!("{} · {}", name, format_mac(&mac));
                                    ui.add(egui::Label::new(RichText::new(sub).size(10.5).color(MUTED)).truncate());
                                },
                            );
                        },
                        |ui| {
                            theme::chevron_right(ui);
                            if live {
                                if theme::inline(ui, "Disconnect", Kind::Danger, !busy).clicked() {
                                    action_clicked = true;
                                    api.post("/api/disconnect", None);
                                }
                            } else {
                                let txt = if any_live || conn { "Switch" } else { "Connect" };
                                if theme::inline(ui, txt, Kind::Primary, !busy).clicked() {
                                    action_clicked = true;
                                    api.post(
                                        format!("/api/connect-adapter?key={}", enc(&mac)),
                                        Some(&format!("Connecting {label}…")),
                                    );
                                }
                            }
                        },
                    );
                });
                if r.clicked() && !action_clicked {
                    vs.page = Some(Page::Adapter(mac));
                    api.load_options();
                }
            }
        });
    }

    // Bench Simulator + (Advanced) Serial Port row
    ui.add_space(10.0);
    theme::section(ui, if prefs.advanced_mode { "Virtual & direct ports" } else { "Simulator" });
    ui.add_space(4.0);

    let total_extra = if prefs.advanced_mode { 2 } else { 1 };
    theme::group_card(ui, |ui| {
        let mut sim_btn_clicked = false;
        let sim_live = mode == "mock";
        let r = theme::group_click_row(ui, RowPos::of(0, total_extra), |ui| {
            theme::split_row(
                ui,
                32.0,
                84.0,
                |ui, left_w| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, 32.0),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(left_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                theme::dot(ui, if sim_live { BLUE_TEXT } else { IDLE }, 3.5);
                                ui.label(RichText::new("Bench simulator").size(12.5).strong().color(TEXT));
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new("Simulated OBD-II & UDS ECU").size(10.5).color(MUTED),
                                )
                                .truncate(),
                            );
                        },
                    );
                },
                |ui| {
                    theme::chevron_right(ui);
                    if sim_live {
                        if theme::inline(ui, "Stop", Kind::Danger, !busy).clicked() {
                            sim_btn_clicked = true;
                            api.post("/api/disconnect", None);
                        }
                    } else if theme::inline(ui, "Start", Kind::Secondary, !busy).clicked() {
                        sim_btn_clicked = true;
                        api.post("/api/connect-mock", None);
                    }
                },
            );
        });
        if r.clicked() && !sim_btn_clicked {
            vs.popover = Some(Popover::Bench);
        }

        if prefs.advanced_mode {
            theme::group_divider(ui);
            let cur_port = s(st, "port");
            let sub = if cur_port.is_empty() {
                "Pick a COM or /dev/cu.* port directly".to_string()
            } else {
                cur_port.to_string()
            };
            let r2 = drawer_link_row(ui, RowPos::of(1, total_extra), "Serial / Cable Port", &sub, None);
            if r2.clicked() {
                vs.popover = Some(Popover::AddSerial);
            }
        }
    });
}

// ============================================================================
// PRIMARY TAB 3: CLIENTS
// ============================================================================

fn client_key(c: &Value) -> &str {
    let k = s(c, "key");
    if !k.is_empty() { k } else { s(c, "id") }
}

fn client_has_das_ini(c: &Value) -> bool {
    c.get("setup_kind")
        .and_then(|sk| sk.get("kind").and_then(Value::as_str))
        .map(|k| k == "das_slave_ini")
        .unwrap_or(false)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ClientStateKind {
    Active = 0,
    NeedsSetup = 1,
    Configured = 2,
    NotDetected = 3,
}

fn classify_client(c: &Value, active_label: &str) -> (ClientStateKind, &'static str, Color32, Option<Color32>) {
    let st = c.get("status");
    let is_active = st.and_then(|v| v.get("active").and_then(Value::as_bool)).unwrap_or(false)
        || (!active_label.is_empty() && s(c, "label").eq_ignore_ascii_case(active_label));
    let needs_setup = st.and_then(|v| v.get("needs_setup").and_then(Value::as_bool)).unwrap_or(false);
    let configured = st.and_then(|v| v.get("configured").and_then(Value::as_bool)).unwrap_or(false);
    let installed = st.and_then(|v| v.get("installed").and_then(Value::as_bool)).unwrap_or(false)
        || n(c, "last_seen") > 0;

    if is_active {
        (ClientStateKind::Active, "Active", GREEN, Some(GREEN))
    } else if needs_setup {
        (ClientStateKind::NeedsSetup, "Needs setup", AMBER, Some(AMBER))
    } else if configured || installed {
        (ClientStateKind::Configured, "Configured", GREEN, None)
    } else {
        (ClientStateKind::NotDetected, "Not detected", IDLE, None)
    }
}

pub fn clients_tab(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    clients_data: Option<&Value>,
    prefs: &Prefs,
    vs: &mut ViewState,
) {
    let Some(cd) = clients_data else {
        theme::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading diagnostic apps…").size(12.0).color(MUTED));
            });
        });
        return;
    };

    // Compact Auto-match switch bar
    let mut auto_match = b(cd, "auto_match_clients");
    theme::card(ui, |ui| {
        if theme::option_toggle_row(
            ui,
            "Auto-match app profiles",
            "Pick each app's J2534 compatibility profile automatically.",
            &mut auto_match,
            true,
        ) {
            api.put_options("/api/options".into(), json!({ "auto_match_clients": auto_match }));
        }
    });

    let personas: Vec<&Value> = arr(cd, "personas").iter().collect();
    let persona_label = |pid: &str| -> String {
        personas
            .iter()
            .find(|p| s(p, "id") == pid)
            .map(|p| s(p, "label").to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| pid.to_string())
    };

    let active_label = if n(st, "clients") > 0 { s(st, "active_client_label") } else { "" };
    let all_clients: Vec<&Value> = arr(cd, "clients").iter().collect();

    let mut detected: Vec<(&Value, ClientStateKind, &'static str, Color32, Option<Color32>)> = Vec::new();
    let mut others: Vec<(&Value, ClientStateKind, &'static str, Color32, Option<Color32>)> = Vec::new();
    for &c in &all_clients {
        let info = classify_client(c, active_label);
        if info.0 == ClientStateKind::NotDetected {
            others.push((c, info.0, info.1, info.2, info.3));
        } else {
            detected.push((c, info.0, info.1, info.2, info.3));
        }
    }
    detected.sort_by_key(|x| x.1);

    let render_group = |ui: &mut Ui,
                        items: &[(&Value, ClientStateKind, &'static str, Color32, Option<Color32>)],
                        vs: &mut ViewState| {
        theme::group_card(ui, |ui| {
            for (idx, (c, kind, badge_lbl, col, accent)) in items.iter().enumerate() {
                if idx > 0 {
                    theme::group_divider(ui);
                }
                let pos = RowPos::of(idx, items.len());
                let cid = client_key(c).to_string();
                let label = s(c, "label").to_string();
                let eff_p = s(c, "effective_persona");
                let manual = c.get("manual_persona").and_then(Value::as_str);
                let p_lbl = persona_label(eff_p);
                let has_cfg = client_has_das_ini(c);
                let cur_dev = c
                    .get("status")
                    .and_then(|v| v.get("current_device"))
                    .and_then(Value::as_str)
                    .unwrap_or("");

                let sub = match *kind {
                    ClientStateKind::Active => format!("{p_lbl} · Live session"),
                    ClientStateKind::NeedsSetup => {
                        if !cur_dev.is_empty() {
                            format!("slave.ini points to \"{cur_dev}\" · Click to set up")
                        } else {
                            format!("{p_lbl} · Click to configure")
                        }
                    }
                    ClientStateKind::Configured => {
                        if has_cfg && !cur_dev.is_empty() {
                            format!("{p_lbl} · slave.ini → {cur_dev}")
                        } else if manual.is_some() {
                            format!("Custom: {p_lbl}")
                        } else {
                            p_lbl.clone()
                        }
                    }
                    ClientStateKind::NotDetected => {
                        if manual.is_some() {
                            format!("Override: {p_lbl}")
                        } else {
                            p_lbl.clone()
                        }
                    }
                };

                let r = theme::group_click_row_accent(ui, pos, *accent, |ui| {
                    let right_w = if *kind == ClientStateKind::NeedsSetup { 102.0 } else { 96.0 };
                    theme::split_row(
                        ui,
                        36.0,
                        right_w,
                        |ui, left_w| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(left_w, 36.0),
                                egui::Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_max_width(left_w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        if *kind == ClientStateKind::Active {
                                            theme::status_dot(ui, GREEN, true);
                                        } else {
                                            theme::dot(ui, *col, 3.5);
                                        }
                                        let name_col = if *kind == ClientStateKind::NotDetected {
                                            TEXT.gamma_multiply(0.82)
                                        } else {
                                            TEXT
                                        };
                                        ui.add(
                                            egui::Label::new(RichText::new(&label).size(12.5).strong().color(name_col))
                                                .truncate(),
                                        );
                                    });
                                    let sub_col = if *kind == ClientStateKind::NeedsSetup {
                                        AMBER.gamma_multiply(0.9)
                                    } else {
                                        MUTED
                                    };
                                    ui.add(egui::Label::new(RichText::new(&sub).size(10.5).color(sub_col)).truncate());
                                },
                            );
                        },
                        |ui| {
                            theme::chevron_right(ui);
                            if *kind == ClientStateKind::NotDetected && manual.is_some() {
                                theme::badge(ui, "Custom", AMBER);
                            } else if *kind != ClientStateKind::NotDetected {
                                theme::badge(ui, badge_lbl, *col);
                            } else if has_cfg {
                                theme::badge(ui, "Setup", IDLE);
                            }
                        },
                    );
                });
                if r.clicked() {
                    vs.client_config_for = None;
                    vs.page = Some(Page::Client(cid.clone()));
                    if has_cfg {
                        vs.client_config_for = Some(cid.clone());
                        api.generate_client_config(cid, false);
                    }
                }
            }
        });
    };

    if !detected.is_empty() {
        ui.add_space(10.0);
        theme::section_row(ui, "Active & detected on this PC", |ui| {
            if prefs.advanced_mode && theme::small(ui, "Reload", true).clicked() {
                api.reload_profiles();
            }
        });
        ui.add_space(4.0);
        render_group(ui, &detected, vs);
    }

    if !others.is_empty() {
        ui.add_space(10.0);
        theme::section_row(
            ui,
            if detected.is_empty() {
                "Supported diagnostic apps"
            } else {
                "Other supported apps"
            },
            |ui| {
                if detected.is_empty() && prefs.advanced_mode && theme::small(ui, "Reload", true).clicked() {
                    api.reload_profiles();
                }
            },
        );
        ui.add_space(4.0);
        render_group(ui, &others, vs);
    }

    if detected.is_empty() && others.is_empty() {
        ui.add_space(10.0);
        theme::card(ui, |ui| {
            ui.label(RichText::new("No client profiles loaded.").size(12.0).color(MUTED));
        });
    }
}

// ============================================================================
// DRILL-IN SUB-PAGES & COMPACT POPOVERS
// ============================================================================

/// Render the active full-height sub-page inside `CentralPanel`.
/// Returns `true` if a sub-page was rendered (caller should skip root tab).
#[allow(clippy::too_many_arguments)]
pub fn render_page(
    ui: &mut Ui,
    api: &Api,
    st: Option<&Value>,
    opts: Option<&Value>,
    clients_data: Option<&Value>,
    client_config: Option<&Value>,
    client_notice: Option<&str>,
    busy: bool,
    tab: Tab,
    prefs: &mut Prefs,
    vs: &mut ViewState,
    actions: &mut UiActions,
) -> bool {
    let Some(page) = vs.page.clone() else {
        return false;
    };

    let tab_back = match tab {
        Tab::Status => "Status",
        Tab::Adapters => "Adapters",
        Tab::Clients => "Clients",
    };

    match page {
        Page::Adapter(ref mac) => {
            let ad = st.and_then(|v| {
                arr(v, "adapters")
                    .iter()
                    .find(|a| mac_norm(s(a, "mac")) == mac_norm(mac))
            });
            let title = ad
                .map(|a| s(a, "label").to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Adapter".into());
            let sub = ad.map(|a| format!("{} · {}", s(a, "name"), format_mac(mac)));
            if theme::page_header(ui, "Adapters", &title, sub.as_deref()) {
                vs.page = None;
                return true;
            }
            if let Some(st) = st {
                adapter_drawer_body(ui, api, st, opts, mac, busy, prefs, vs);
            } else {
                ui.label(RichText::new("Manager not reachable.").size(12.0).color(MUTED));
            }
        }
        Page::Client(ref cid) => {
            let rule = clients_data
                .and_then(|cd| arr(cd, "clients").iter().find(|c| client_key(c) == cid));
            let title = rule
                .map(|r| s(r, "label").to_string())
                .unwrap_or_else(|| cid.clone());
            let sub = rule.map(|r| {
                let eff = s(r, "effective_persona");
                format!("App profile: {eff}")
            });
            if theme::page_header(ui, "Clients", &title, sub.as_deref()) {
                vs.page = None;
                return true;
            }
            client_drawer_body(ui, api, clients_data, client_config, client_notice, cid, prefs);
        }
        Page::Pins => {
            if theme::page_header(
                ui,
                tab_back,
                "OBD-II Pinout & Mux",
                Some("Hover any pin to inspect · choose a preset below to route"),
            ) {
                vs.page = None;
                return true;
            }
            if let Some(st) = st {
                pins_drawer_body(ui, api, st, prefs, vs);
            }
        }
        Page::Settings => {
            if theme::page_header(
                ui,
                tab_back,
                "Settings",
                Some("Tray behaviour and manager options"),
            ) {
                vs.page = None;
                return true;
            }
            if settings_drawer_body(ui, api, opts, prefs) {
                actions.prefs_changed = true;
            }
        }
        Page::Log => {
            let frames = st.map(|v| n(v, "total_frames")).unwrap_or(0);
            let sub = format!("{frames} frames captured");
            if theme::page_header(ui, tab_back, "Traffic Log", Some(&sub)) {
                vs.page = None;
                return true;
            }
            if let Some(st) = st {
                log_drawer_body(ui, api, st, vs);
            }
        }
    }
    true
}

/// Render compact floating popovers (`Bench Simulator`, `Serial / Cable Port`)
/// with smooth ease-out slide + scrim fade.
pub fn render_popover(
    ctx: &egui::Context,
    api: &Api,
    st: Option<&Value>,
    busy: bool,
    vs: &mut ViewState,
) {
    if vs.popover.is_some() {
        vs.closing_popover = vs.popover;
    }
    let progress = ctx.animate_bool_with_time(
        egui::Id::unique("modal_popover_anim"),
        vs.popover.is_some(),
        0.15,
    );
    if vs.popover.is_none() && progress <= 0.01 {
        vs.closing_popover = None;
        return;
    }
    let Some(pop) = vs.popover.or(vs.closing_popover) else {
        return;
    };

    let dismissed = match pop {
        Popover::Bench => theme::modal_popover(
            ctx,
            "bench",
            "Bench Simulator",
            Some("Simulated OBD-II & UDS ECU · no hardware required"),
            progress,
            |ui| {
                if let Some(st) = st {
                    bench_drawer_body(ui, api, st, busy);
                }
            },
        ),
        Popover::AddSerial => theme::modal_popover(
            ctx,
            "serial",
            "Serial / Cable Port",
            Some("Direct COM or /dev/cu.* port connection"),
            progress,
            |ui| {
                if let Some(st) = st {
                    serial_drawer_body(ui, api, st, busy);
                }
            },
        ),
    };

    if dismissed {
        vs.popover = None;
    }
}

fn adapter_drawer_body(
    ui: &mut Ui,
    api: &Api,
    st: &Value,
    opts: Option<&Value>,
    mac: &str,
    busy: bool,
    prefs: &Prefs,
    vs: &mut ViewState,
) {
    let ad = arr(st, "adapters")
        .iter()
        .find(|a| mac_norm(s(a, "mac")) == mac_norm(mac));
    let Some(ad) = ad else {
        ui.label(RichText::new("Adapter is no longer in the list.").size(12.0).color(MUTED));
        return;
    };

    let live = b(ad, "connected");
    let label = s(ad, "label");
    let protos: Vec<String> = arr(ad, "protocols")
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();

    // Action card
    theme::card(ui, |ui| {
        if live {
            if theme::wide(ui, "Disconnect Adapter", Kind::Danger, !busy).clicked() {
                api.post("/api/disconnect", None);
            }
            if !s(st, "fw").is_empty() || !s(st, "serial").is_empty() {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if !s(st, "fw").is_empty() {
                        ui.label(RichText::new(format!("FW {}", s(st, "fw"))).monospace().size(11.0).color(MUTED));
                    }
                    if !s(st, "serial").is_empty() {
                        ui.label(RichText::new(format!("· S/N {}", s(st, "serial"))).monospace().size(11.0).color(MUTED));
                    }
                });
            }
        } else {
            let txt = if is_connected(st) {
                format!("Switch to {label}")
            } else {
                format!("Connect {label}")
            };
            if theme::wide(ui, &txt, Kind::Primary, !busy).clicked() {
                api.post(
                    format!("/api/connect-adapter?key={}", enc(mac)),
                    Some(&format!("Connecting {label}…")),
                );
                vs.page = None;
            }
        }
    });

    // Protocols supported
    if !protos.is_empty() {
        ui.add_space(10.0);
        theme::section_row(ui, "Supported protocols", |ui| {
            theme::protocol_legend(ui, &protos);
        });
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
            ui.horizontal_wrapped(|ui| {
                for p in &protos {
                    theme::protocol_pill(ui, p);
                }
            });
        });
    }

    // Schema-driven per-adapter options
    if let Some(opts) = opts {
        if let Some(opt_ad) = arr(opts, "adapters")
            .iter()
            .find(|a| mac_norm(s(a, "mac")) == mac_norm(mac))
        {
            ui.add_space(10.0);
            theme::section(ui, "Adapter options");
            ui.add_space(4.0);
            theme::card(ui, |ui| {
                adapter_options_rows(ui, api, opts, opt_ad, prefs);
            });
        }
    }

    // Forget adapter (when disconnected)
    if !live {
        ui.add_space(10.0);
        if theme::wide(ui, "Forget Adapter", Kind::Secondary, !busy).clicked() {
            api.post(format!("/api/forget-adapter?key={}", enc(mac)), None);
            vs.page = None;
        }
    }
}

fn adapter_options_rows(ui: &mut Ui, api: &Api, opts: &Value, opt_ad: &Value, prefs: &Prefs) {
    let mac = s(opt_ad, "mac");
    let values = opt_ad.get("options").and_then(Value::as_object);
    let schema = arr(opts, "schema");
    let mut first = true;
    for entry in schema {
        if s(entry, "scope") != "adapter" {
            continue;
        }
        let key = s(entry, "key");
        // In Basic mode, hide pure override/expert adapter flags unless already set.
        let val_obj = values.and_then(|m| m.get(key));
        let Some(val_obj) = val_obj else { continue };
        let is_expert = b(entry, "overrides_app");
        let has_value = !val_obj.get("value").map(Value::is_null).unwrap_or(true);
        if is_expert && !prefs.advanced_mode && !has_value {
            continue;
        }
        if !first {
            theme::thin_rule(ui);
        }
        first = false;
        let label = s(entry, "label");
        let help = s(entry, "help");
        match s(entry, "type") {
            "bool" => {
                let mut cur = val_obj.get("value").and_then(Value::as_bool).unwrap_or(true);
                if theme::option_toggle_row(ui, label, help, &mut cur, true) {
                    api.put_options(format!("/api/adapters/{}/options", enc(mac)), json!({ key: cur }));
                }
            }
            "pins" => {
                let saved = val_obj.get("value").and_then(Value::as_str);
                let cur = saved.unwrap_or("auto");
                let display = PIN_PRESETS
                    .iter()
                    .find(|(v, _, _, _)| v.eq_ignore_ascii_case(cur))
                    .map(|(_, l, _, _)| *l)
                    .unwrap_or(cur);
                let mut picked = None;
                theme::option_combo_row(ui, ("ad_pins", mac, key), label, help, display, true, |ui| {
                    for (v, l, d, _) in PIN_PRESETS {
                        if ui
                            .selectable_label(cur.eq_ignore_ascii_case(v), format!("{l} — {d}"))
                            .clicked()
                        {
                            picked = Some(v.to_string());
                        }
                    }
                });
                if let Some(next) = picked {
                    let jv = if next == "auto" { Value::Null } else { Value::String(next) };
                    api.put_options(format!("/api/adapters/{}/options", enc(mac)), json!({ key: jv }));
                }
                if saved.is_some() {
                    ui.add_space(2.0);
                    ui.label(RichText::new("Overrides pins requested by the app.").size(10.5).color(AMBER));
                }
            }
            _ => {}
        }
    }
    if first {
        ui.label(
            RichText::new(if prefs.advanced_mode {
                "No adapter-specific options."
            } else {
                "No basic options. Switch to Advanced in ⋯ for pin overrides."
            })
            .size(11.5)
            .color(MUTED),
        );
    }
}

fn client_drawer_body(
    ui: &mut Ui,
    api: &Api,
    clients_data: Option<&Value>,
    client_config: Option<&Value>,
    client_notice: Option<&str>,
    cid: &str,
    prefs: &Prefs,
) {
    let Some(cd) = clients_data else {
        ui.spinner();
        return;
    };
    let Some(rule) = arr(cd, "clients").iter().find(|c| client_key(c) == cid) else {
        ui.label(RichText::new("Client profile not found.").size(12.0).color(MUTED));
        return;
    };

    let personas = arr(cd, "personas");
    let default_p = s(rule, "recommended_persona");
    let cur_ovr = rule.get("manual_persona").and_then(Value::as_str);
    let eff_p = {
        let ep = s(rule, "effective_persona");
        if ep.is_empty() { cur_ovr.unwrap_or(default_p) } else { ep }
    };

    let find_p_label = |pid: &str| -> String {
        personas
            .iter()
            .find(|p| s(p, "id") == pid)
            .map(|p| s(p, "label").to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| pid.to_string())
    };

    // 1. App profile assignment card
    theme::section(ui, "J2534 compatibility profile");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        let sel_text = if cur_ovr.is_none() {
            format!("Auto ({})", find_p_label(default_p))
        } else {
            find_p_label(eff_p)
        };
        let mut picked: Option<Option<String>> = None;
        theme::option_combo_row(
            ui,
            ("cli_persona", cid),
            "Active app profile",
            "Controls J2534 quirks, timing and filter behaviour for this application.",
            &sel_text,
            true,
            |ui| {
                if ui
                    .selectable_label(cur_ovr.is_none(), format!("Auto ({})", find_p_label(default_p)))
                    .clicked()
                {
                    picked = Some(None);
                }
                for p in personas {
                    let pid = s(p, "id");
                    let pl = s(p, "label");
                    if ui.selectable_label(cur_ovr == Some(pid), pl).clicked() {
                        picked = Some(Some(pid.to_string()));
                    }
                }
            },
        );
        if let Some(next) = picked {
            api.set_client_persona(cid.to_string(), next);
        }
    });

    // 2. App configuration / opt-in DAS slave.ini patching with backup & restore
    let has_das_ini = client_has_das_ini(rule);
    ui.add_space(10.0);
    theme::section(ui, if has_das_ini { "App configuration (opt-in)" } else { "Setup guide" });
    ui.add_space(4.0);

    if let Some(msg) = client_notice {
        theme::callout(ui, GREEN, |ui| {
            ui.add(egui::Label::new(RichText::new(msg).size(11.5).color(GREEN)).wrap());
        });
        ui.add_space(6.0);
    }

    if has_das_ini {
        let cfg = client_config.filter(|v| s(v, "client_id") == cid);
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "VCI Bridge never edits third-party software automatically during install. Use Apply below to point DAS/Xentry slave.ini at VCI Bridge (a .vcibridge.bak backup is created first).",
                    )
                    .size(11.0)
                    .color(MUTED),
                )
                .wrap(),
            );

            if let Some(cfg) = cfg {
                let files = arr(cfg, "files");
                let mut any_exists = false;
                let mut any_backup = false;
                let mut first_preview = String::new();

                for f in files {
                    let path = s(f, "path");
                    let exists = b(f, "exists");
                    let has_bak = b(f, "has_backup");
                    let cur_dev = s(f, "current_device");
                    let note = s(f, "note");
                    if exists {
                        any_exists = true;
                    }
                    if has_bak {
                        any_backup = true;
                    }
                    if first_preview.is_empty() {
                        first_preview = s(f, "content").to_string();
                    }

                    theme::thin_rule(ui);
                    ui.add(egui::Label::new(RichText::new(path).monospace().size(10.5).color(TEXT)).wrap());
                    ui.horizontal_wrapped(|ui| {
                        if exists {
                            let is_ours = cur_dev.eq_ignore_ascii_case("VCI Bridge");
                            theme::badge(
                                ui,
                                if is_ours { "Configured" } else { "Detected" },
                                if is_ours { GREEN } else { AMBER },
                            );
                            if !cur_dev.is_empty() {
                                ui.label(
                                    RichText::new(format!("DeviceName=\"{cur_dev}\""))
                                        .monospace()
                                        .size(10.5)
                                        .color(MUTED),
                                );
                            }
                        } else {
                            theme::badge(ui, "Not found", IDLE);
                        }
                        if has_bak {
                            theme::badge(ui, "Backup ready", BLUE_TEXT);
                        }
                    });
                    if !note.is_empty() {
                        ui.add(egui::Label::new(RichText::new(note).size(10.5).color(MUTED)).wrap());
                    }
                }

                ui.add_space(4.0);
                if theme::wide(ui, "Apply VCI Bridge to slave.ini", Kind::Primary, any_exists).clicked() {
                    api.generate_client_config(cid.to_string(), true);
                }
                if any_backup {
                    if theme::wide(ui, "Restore Original Backup", Kind::Secondary, true).clicked() {
                        api.restore_client_config(cid.to_string());
                    }
                }

                if prefs.advanced_mode && !first_preview.is_empty() {
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new(RichText::new("Preview [PartJ] snippet").size(11.5).color(BLUE_TEXT))
                        .id_salt(("ini_preview", cid))
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(INSET)
                                .corner_radius(CornerRadius::same(6))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    theme::lock_width(ui);
                                    let snippet: String = first_preview
                                        .lines()
                                        .rev()
                                        .take(12)
                                        .collect::<Vec<_>>()
                                        .into_iter()
                                        .rev()
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    ui.add(
                                        egui::Label::new(RichText::new(snippet).monospace().size(10.0).color(MUTED))
                                            .wrap(),
                                    );
                                });
                            ui.add_space(4.0);
                            if theme::small(ui, "Copy full file", true).clicked() {
                                ui.ctx().copy_text(first_preview);
                            }
                        });
                }
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Inspecting installed config files…").size(11.5).color(MUTED));
                });
            }
        });
    } else {
        let steps = arr(rule, "setup_steps");
        theme::card(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            if steps.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new("Select \"VCI Bridge\" in the application's J2534 Pass-Thru adapter settings.")
                            .size(11.5)
                            .color(MUTED),
                    )
                    .wrap(),
                );
            } else {
                for (i, step) in steps.iter().enumerate() {
                    if let Some(txt) = step.as_str() {
                        ui.add(
                            egui::Label::new(RichText::new(format!("{}. {txt}", i + 1)).size(11.5).color(TEXT)).wrap(),
                        );
                    }
                }
            }
        });
    }

    // Advanced mode: show exe & device matching rules
    if prefs.advanced_mode {
        let exes: Vec<&str> = arr(rule, "exe_names").iter().filter_map(Value::as_str).collect();
        let devs: Vec<&str> = arr(rule, "device_names").iter().filter_map(Value::as_str).collect();
        if !exes.is_empty() || !devs.is_empty() {
            ui.add_space(10.0);
            theme::section(ui, "Match criteria");
            ui.add_space(4.0);
            theme::card(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                if !exes.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Executables: {}", exes.join(", ")))
                                .monospace()
                                .size(10.5)
                                .color(MUTED),
                        )
                        .wrap(),
                    );
                }
                if !devs.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Device names: {}", devs.join(", ")))
                                .monospace()
                                .size(10.5)
                                .color(MUTED),
                        )
                        .wrap(),
                    );
                }
            });
        }
    }
}

fn pins_drawer_body(ui: &mut Ui, api: &Api, st: &Value, prefs: &Prefs, vs: &mut ViewState) {
    let ovr = st.get("pin_override").and_then(Value::as_str);
    let locked = ovr.is_some();
    let has_mux = b(st, "pin_mux");
    let active_hex = ovr.unwrap_or_else(|| s(st, "active_pins"));
    let active_pins = obd_port::parse_active_pins(active_hex);
    let mv = n(st, "vbatt_mv");

    // 1. Large hover-inspect 16-pin SAE J1962 OBD-II diagram (no accidental click actions)
    let mut hovered_pin = None;
    theme::card(ui, |ui| {
        let avail = theme::lock_width(ui);
        let out = obd_port::draw_obd_port(
            ui,
            "drawer_large",
            Vec2::new(avail, 108.0),
            &active_pins,
            locked,
            mv,
            true,
        );
        hovered_pin = out.hovered_pin;
        ui.add_space(6.0);
        // Fixed-height 2-line inspector footer (36 px exact) so hovering pins
        // with long descriptions never shifts cards below.
        ui.allocate_ui_with_layout(Vec2::new(avail, 36.0), egui::Layout::top_down(Align::Min), |ui| {
            ui.set_min_size(Vec2::new(avail, 36.0));
            ui.set_max_size(Vec2::new(avail, 36.0));
            ui.spacing_mut().item_spacing.y = 3.0;
            if let Some(hp) = hovered_pin {
                let sp = obd_port::pin_spec(hp);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    theme::badge(ui, &format!("Pin {}", sp.num), sp.color);
                    ui.add(egui::Label::new(RichText::new(sp.label).size(11.5).strong().color(TEXT)).truncate());
                });
                ui.add(egui::Label::new(RichText::new(sp.detail).size(10.5).color(MUTED)).truncate());
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(RichText::new("Mode:").size(11.0).color(MUTED));
                    theme::badge(
                        ui,
                        if locked { "Locked override" } else { "Auto (from app)" },
                        if locked { AMBER } else { BLUE_TEXT },
                    );
                    if !active_hex.is_empty() {
                        ui.label(RichText::new(active_hex).monospace().size(11.0).color(MUTED));
                    }
                });
                let hint = if has_mux {
                    "Hover any pin to inspect · select a preset below to route"
                } else {
                    "Hover any pin to inspect its OBD-II J1962 function"
                };
                ui.add(egui::Label::new(RichText::new(hint).size(10.5).color(MUTED)).truncate());
            }
        });
    });

    // 2. Active & Power Pinout List (no truncation!)
    ui.add_space(10.0);
    theme::section(ui, "Active pinout");
    ui.add_space(4.0);
    theme::group_card(ui, |ui| {
        let mut listed: Vec<(u8, &'static str, String, Color32)> = Vec::new();
        for &pin in &active_pins {
            let sp = obd_port::pin_spec(pin);
            let role = if locked { "Signal (locked)".into() } else { "Signal (active)".into() };
            listed.push((pin, sp.label, role, if locked { AMBER } else { sp.color }));
        }
        if mv > 0 {
            let vcol = if mv >= 12_000 { GREEN } else { AMBER };
            listed.push((16, "Battery +12V", format!("{:.2} V", mv as f32 / 1000.0), vcol));
        }
        listed.push((4, "Chassis Ground", "GND".into(), MUTED));
        listed.push((5, "Signal Ground", "SGND".into(), MUTED));

        for (idx, (pin, name, role, col)) in listed.iter().enumerate() {
            if idx > 0 {
                theme::group_divider(ui);
            }
            egui::Frame::new().inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                theme::split_row(
                    ui,
                    20.0,
                    92.0,
                    |ui, left_w| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 20.0),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.x = 7.0;
                                theme::badge(ui, &format!("P{pin:02}"), *col);
                                ui.add(egui::Label::new(RichText::new(*name).size(11.5).color(TEXT)).truncate());
                            },
                        );
                    },
                    |ui| {
                        ui.label(RichText::new(role).monospace().size(10.5).color(*col));
                    },
                );
            });
        }
    });

    // 3. Compact 2-column Pin Mux Presets
    if has_mux {
        ui.add_space(10.0);
        theme::section(ui, "Pin mux presets");
        ui.add_space(4.0);
        let avail = theme::lock_width(ui);
        let gap = 6.0;
        let tile_w = ((avail - gap) / 2.0).floor();
        for pair in PIN_PRESETS.chunks(2) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (val, label, desc, _) in pair {
                    let selected = if *val == "auto" {
                        ovr.is_none()
                    } else {
                        ovr.map(|o| o.eq_ignore_ascii_case(val)).unwrap_or(false)
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(tile_w, 42.0), Sense::click());
                    let hov = resp.hovered();
                    let bg = if selected {
                        BLUE_TEXT.gamma_multiply(0.14)
                    } else if hov {
                        SURFACE2
                    } else {
                        SURFACE
                    };
                    let stroke_col = if selected {
                        BLUE_TEXT.gamma_multiply(0.75)
                    } else if hov {
                        BORDER_STRONG
                    } else {
                        BORDER
                    };
                    let p = ui.painter();
                    p.rect(rect, 7.0, bg, Stroke::new(1.0, stroke_col), egui::StrokeKind::Inside);
                    let g1 = p.layout_no_wrap(
                        (*label).to_string(),
                        egui::FontId::proportional(12.0),
                        if selected { BLUE_TEXT } else { TEXT },
                    );
                    let g2 = p.layout_no_wrap((*desc).to_string(), egui::FontId::proportional(10.0), MUTED);
                    p.galley(Pos2::new(rect.left() + 9.0, rect.top() + 7.0), g1, TEXT);
                    p.galley(Pos2::new(rect.left() + 9.0, rect.top() + 23.0), g2, MUTED);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        api.post(format!("/api/pin-override?pins={val}"), None);
                    }
                }
            });
            ui.add_space(4.0);
        }
    }

    if has_mux && prefs.advanced_mode {
        ui.add_space(6.0);
        theme::section(ui, "Custom J1962 mask (hex)");
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            let avail = theme::lock_width(ui);
            ui.horizontal(|ui| {
                let edit_w = (avail - 74.0).max(80.0);
                ui.add_sized(
                    Vec2::new(edit_w, 26.0),
                    egui::TextEdit::singleline(&mut vs.custom_pins)
                        .hint_text("e.g. 0x060E")
                        .font(egui::TextStyle::Monospace),
                );
                if theme::inline(ui, "Apply", Kind::Primary, true).clicked() {
                    let raw = vs.custom_pins.trim();
                    let parsed = u32::from_str_radix(
                        raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")).unwrap_or(raw),
                        16,
                    );
                    match parsed {
                        Ok(v) if v <= 0xFFFF => {
                            vs.pin_err = None;
                            api.post(format!("/api/pin-override?pins=0x{v:04X}"), None);
                        }
                        _ => vs.pin_err = Some("Enter a 16-bit hex mask such as 0x060E.".into()),
                    }
                }
            });
            if let Some(err) = &vs.pin_err {
                ui.add_space(3.0);
                ui.label(RichText::new(err).size(11.0).color(RED));
            }
        });
    }
}

fn settings_drawer_body(ui: &mut Ui, api: &Api, opts: Option<&Value>, prefs: &mut Prefs) -> bool {
    let mut changed = false;

    theme::section(ui, "Interface");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        if theme::option_toggle_row(
            ui,
            "Advanced mode",
            "Reveal ECU probes, serial port picker, custom pin hex, RPC trace and profile tools.",
            &mut prefs.advanced_mode,
            true,
        ) {
            changed = true;
        }
        theme::thin_rule(ui);
        if theme::option_toggle_row(
            ui,
            "Hide on click outside",
            "Dismiss the flyout automatically when another window takes focus.",
            &mut prefs.hide_on_blur,
            true,
        ) {
            changed = true;
        }
        theme::thin_rule(ui);
        let mut launch = prefs.launch_at_login;
        if theme::option_toggle_row(
            ui,
            "Launch at login",
            "Start VCI Bridge automatically when you sign in.",
            &mut launch,
            true,
        ) {
            if crate::autostart::set(launch).is_ok() {
                prefs.launch_at_login = launch;
                changed = true;
            }
        }
        theme::thin_rule(ui);
        if theme::option_toggle_row(
            ui,
            "Desktop notifications",
            "Show connection and error alerts while the flyout is closed.",
            &mut prefs.notifications,
            true,
        ) {
            changed = true;
        }
    });

    if let Some(opts) = opts {
        let global = opts.get("global").and_then(Value::as_object);
        let schema = arr(opts, "schema");
        let basic_keys = ["auto_connect", "bind"];

        ui.add_space(10.0);
        theme::section(ui, "Manager service");
        ui.add_space(4.0);
        theme::card(ui, |ui| {
            let mut first = true;
            for entry in schema {
                if s(entry, "scope") != "global" {
                    continue;
                }
                let key = s(entry, "key");
                if key == "auto_match_clients" {
                    continue; // lives in Clients tab
                }
                if !prefs.advanced_mode && !basic_keys.contains(&key) {
                    continue;
                }
                let Some(val_obj) = global.and_then(|m| m.get(key)) else {
                    continue;
                };
                if !first {
                    theme::thin_rule(ui);
                }
                first = false;
                let label = s(entry, "label");
                let help = s(entry, "help");
                let ovr_by = val_obj.get("overridden_by").and_then(Value::as_str);
                let help_full = match ovr_by {
                    Some(src) => format!("{help} (set by {src})"),
                    None => help.to_string(),
                };
                match s(entry, "type") {
                    "bool" => {
                        let mut cur = val_obj.get("value").and_then(Value::as_bool).unwrap_or(false);
                        if theme::option_toggle_row(ui, label, &help_full, &mut cur, ovr_by.is_none()) {
                            api.put_options("/api/options".into(), json!({ key: cur }));
                        }
                    }
                    "bind" => {
                        let cur = val_obj.get("value").and_then(Value::as_str).unwrap_or("last_used");
                        let cur_label = match cur {
                            "last_used" => "Last used".to_string(),
                            "none" => "Manual only".to_string(),
                            other => format_mac(other),
                        };
                        let mut picked = None;
                        theme::option_combo_row(
                            ui,
                            ("global_bind", key),
                            label,
                            &help_full,
                            &cur_label,
                            ovr_by.is_none(),
                            |ui| {
                                if ui.selectable_label(cur == "last_used", "Last used").clicked() {
                                    picked = Some("last_used".to_string());
                                }
                                if ui.selectable_label(cur == "none", "Manual only").clicked() {
                                    picked = Some("none".to_string());
                                }
                                for a in arr(opts, "adapters") {
                                    let mac = s(a, "mac");
                                    if mac.is_empty() {
                                        continue;
                                    }
                                    let t = format!("{} ({})", s(a, "label"), s(a, "name"));
                                    if ui.selectable_label(mac_norm(cur) == mac_norm(mac), t).clicked() {
                                        picked = Some(mac.to_string());
                                    }
                                }
                            },
                        );
                        if let Some(next) = picked {
                            api.put_options("/api/options".into(), json!({ key: next }));
                        }
                    }
                    _ => {}
                }
            }
            if first {
                ui.label(RichText::new("No manager options available.").size(11.5).color(MUTED));
            }
        });
    }

    changed
}

fn log_drawer_body(ui: &mut Ui, api: &Api, st: &Value, vs: &mut ViewState) {
    let logs = arr(st, "logs");
    theme::section_row(ui, "Recent frames", |ui| {
        if theme::small(ui, "Clear", !logs.is_empty()).clicked() {
            vs.log_open.clear();
            api.post("/api/clear-log", None);
        }
    });
    ui.add_space(4.0);
    if logs.is_empty() {
        theme::card(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new("No J2534 frames yet. Connect an adapter and open a diagnostic application.")
                        .size(11.5)
                        .color(MUTED),
                )
                .wrap(),
            );
        });
        return;
    }

    theme::group_card(ui, |ui| {
        for (idx, l) in logs.iter().enumerate() {
            if idx > 0 {
                theme::group_divider(ui);
            }
            let id = n(l, "id");
            let dir = s(l, "dir");
            let op = s(l, "op");
            let ch = s(l, "ch");
            let det = s(l, "detail");
            let hex = s(l, "hex");
            let expanded = vs.log_open.contains(&id);
            let dir_col = match dir {
                "TX" => BLUE_TEXT,
                "RX" => GREEN,
                "ERR" => RED,
                _ => AMBER,
            };

            let r = theme::group_click_row(ui, RowPos::of(idx, logs.len()), |ui| {
                theme::split_row(
                    ui,
                    18.0,
                    68.0,
                    |ui, left_w| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(left_w, 18.0),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_max_width(left_w);
                                ui.spacing_mut().item_spacing.x = 6.0;
                                theme::badge(ui, dir, dir_col);
                                ui.add(egui::Label::new(RichText::new(op).size(11.5).strong().color(TEXT)).truncate());
                            },
                        );
                    },
                    |ui| {
                        ui.label(RichText::new(format!("#{id} · {ch}")).monospace().size(10.0).color(DIM));
                    },
                );
                if !det.is_empty() {
                    ui.add_space(2.0);
                    ui.add(egui::Label::new(RichText::new(det).size(10.5).color(MUTED)).wrap());
                }
                if expanded && !hex.is_empty() {
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(INSET)
                        .stroke(Stroke::new(1.0, BORDER))
                        .corner_radius(CornerRadius::same(5))
                        .inner_margin(Margin::symmetric(7, 5))
                        .show(ui, |ui| {
                            theme::lock_width(ui);
                            ui.add(egui::Label::new(RichText::new(hex).monospace().size(10.0).color(TEXT)).wrap());
                        });
                }
            });
            if r.clicked() {
                if expanded {
                    vs.log_open.remove(&id);
                } else {
                    vs.log_open.insert(id);
                }
            }
        }
    });
}

fn bench_drawer_body(ui: &mut Ui, api: &Api, st: &Value, busy: bool) {
    let sim_live = s(st, "mode") == "mock";
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 5.0;
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Emulates a multi-protocol OBD-II / UDS ECU directly inside VCI Bridge so you can verify J2534 apps without plugging into a car.",
                )
                .size(11.5)
                .color(MUTED),
            )
            .wrap(),
        );
        ui.add_space(4.0);
        if sim_live {
            if theme::wide(ui, "Stop Bench Simulator", Kind::Danger, !busy).clicked() {
                api.post("/api/disconnect", None);
            }
        } else if theme::wide(ui, "Start Bench Simulator", Kind::Primary, !busy).clicked() {
            api.post("/api/connect-mock", None);
        }
    });

    ui.add_space(10.0);
    theme::section(ui, "Simulated protocols");
    ui.add_space(4.0);
    theme::card(ui, |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
        ui.horizontal_wrapped(|ui| {
            for p in ["CAN", "ISO15765", "ISO9141", "ISO14230", "J1850VPW", "J1850PWM"] {
                theme::protocol_pill(ui, p);
            }
        });
    });
}

fn serial_drawer_body(ui: &mut Ui, api: &Api, st: &Value, busy: bool) {
    theme::card(ui, |ui| {
        let avail = theme::lock_width(ui);
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.add(
            egui::Label::new(
                RichText::new("Select an existing Bluetooth SPP COM port or USB serial cable device.")
                    .size(11.5)
                    .color(MUTED),
            )
            .wrap(),
        );
        ui.add_space(4.0);
        let cur = s(st, "port").to_string();
        let ports: Vec<&str> = arr(st, "ports").iter().filter_map(Value::as_str).collect();
        egui::ComboBox::from_id_salt("serial_port_drawer")
            .width(avail)
            .truncate()
            .selected_text(if cur.is_empty() { "(none)" } else { &cur })
            .show_ui(ui, |ui| {
                for p in &ports {
                    if ui
                        .selectable_label(*p == cur, if p.is_empty() { "(none)" } else { p })
                        .clicked()
                    {
                        api.post(format!("/api/set-port?port={}", enc(p)), None);
                    }
                }
            });
        ui.add_space(6.0);
        if theme::wide(ui, "Connect Selected Port", Kind::Primary, !busy && !cur.is_empty()).clicked() {
            api.post("/api/connect-serial", Some("Connecting…"));
        }
    });
}

// ============================================================================
// HEADLESS LAYOUT REGRESSION TESTS
// ============================================================================

// ============================================================================
// SHARED FIXTURES (used by layout_tests and `--capture-shots`)
// ============================================================================

pub(crate) mod fixtures {
    use serde_json::{json, Value};

    pub fn status(mode: &str, connected: bool) -> Value {
        json!({
            "mode": mode,
            "port": "/dev/cu.MaxiAP200-SerialPort",
            "ports": ["/dev/cu.MaxiAP200-SerialPort", "/dev/cu.Bluetooth-Incoming-Port"],
            "ap200_present": true,
            "bt_mac": "02:00:00:00:00:01",
            "fw": "V1.05",
            "serial": "AP2500000001",
            "status_banner": "",
            "vbatt_mv": if connected { 12640 } else { 0 },
            "active_ch": if connected { 1 } else { 0 },
            "active_proto": if connected { "ISO15765" } else { "NONE" },
            "active_baud": if connected { 500000 } else { 0 },
            "active_pins": "0x060E",
            "active_pins_desc": "OBD 6/14 (CAN)",
            "pin_override": Value::Null,
            "clients": if connected { 1 } else { 0 },
            "active_client_label": if connected { "Mercedes DAS / Xentry" } else { "" },
            "active_client_persona": if connected { "das_partj" } else { "" },
            "total_frames": 42,
            "active_kind": "ap2500",
            "active_label": "AP2500",
            "pin_mux": true,
            "last_adapter": "02:00:00:00:00:01",
            "adapters": [
                {
                    "mac": "02:00:00:00:00:01",
                    "kind": "ap2500",
                    "label": "AP2500",
                    "name": "AP2500-000001",
                    "connected": connected && mode == "hardware",
                    "protocols": ["CAN", "ISO15765", "ISO9141", "ISO14230", "J1850VPW", "J1850PWM", "SW_CAN_PS", "FT_CAN_PS"]
                },
                {
                    "mac": "02:00:00:00:00:02",
                    "kind": "topscan",
                    "label": "TopScan",
                    "name": "JV11000000000001",
                    "connected": false,
                    "protocols": ["CAN", "ISO15765", "FD_CAN_PS", "FD_ISO15765_PS", "ISO9141", "ISO14230"]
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

    pub fn options() -> Value {
        json!({
            "schema": [
                { "key": "auto_connect", "scope": "global", "type": "bool", "label": "Connect at startup", "help": "Connect the bound adapter when the manager starts.", "requires": null, "overrides_app": false, "restart": true },
                { "key": "bind", "scope": "global", "type": "bind", "label": "Adapter binding", "help": "Which adapter auto-connect uses.", "requires": null, "overrides_app": false, "restart": false },
                { "key": "rpc_trace", "scope": "global", "type": "bool", "label": "RPC frame tracing", "help": "Log every RPC frame (diagnostics).", "requires": null, "overrides_app": false, "restart": true },
                { "key": "listen_all", "scope": "global", "type": "bool", "label": "Listen on all interfaces", "help": "Accept J2534 clients from other machines.", "requires": null, "overrides_app": false, "restart": true },
                { "key": "auto_connect", "scope": "adapter", "type": "bool", "label": "Auto-connect candidate", "help": "May be tried on first run.", "requires": null, "overrides_app": false, "restart": false },
                { "key": "pin_override", "scope": "adapter", "type": "pins", "label": "Pin mux override", "help": "Force OBD pins instead of following the app.", "requires": "pin_mux", "overrides_app": true, "restart": false }
            ],
            "global": {
                "auto_connect": { "value": true, "overridden_by": null },
                "bind": { "value": "last_used", "overridden_by": null },
                "rpc_trace": { "value": false, "overridden_by": "--rpc-trace" },
                "listen_all": { "value": false, "overridden_by": null }
            },
            "last_adapter": "02:00:00:00:00:01",
            "adapters": [
                {
                    "mac": "02:00:00:00:00:01",
                    "kind": "ap2500",
                    "label": "AP2500",
                    "name": "AP2500-000001",
                    "connected": true,
                    "options": {
                        "auto_connect": { "value": true },
                        "pin_override": { "value": "0x060E", "session": null }
                    }
                }
            ]
        })
    }

    pub fn clients() -> Value {
        json!({
            "catalog_version": "1.0.0",
            "auto_match_clients": true,
            "personas": [
                { "id": "standard-j2534-2", "label": "Standard J2534-2" },
                { "id": "das-partj", "label": "Mercedes DAS / Xentry (PartJ)" },
                { "id": "openport-2.0", "label": "Virtual OpenPort 2.0" }
            ],
            "clients": [
                {
                    "key": "mercedes-das",
                    "label": "Mercedes DAS / Xentry",
                    "known": true,
                    "recommended_persona": "das-partj",
                    "manual_persona": null,
                    "effective_persona": "das-partj",
                    "source": "auto",
                    "last_seen": 1797349828754_i64,
                    "exe_names": ["das32r2.exe", "c32s.exe"],
                    "device_names": ["VCI Bridge"],
                    "setup_kind": { "kind": "das_slave_ini", "device_name": "VCI Bridge", "paths": ["C:\\ProgramData\\Mercedes-Benz\\config\\DAS\\caesar\\driver\\slave.ini"] },
                    "setup_steps": [],
                    "status": { "active": true, "installed": true, "configured": true, "needs_setup": false, "has_backup": true, "current_device": "VCI Bridge" }
                },
                {
                    "key": "xentry-pt",
                    "label": "Xentry PassThru",
                    "known": true,
                    "recommended_persona": "das-partj",
                    "manual_persona": null,
                    "effective_persona": "das-partj",
                    "source": "auto",
                    "last_seen": 0,
                    "exe_names": ["xentry.exe"],
                    "device_names": ["VCI Bridge"],
                    "setup_kind": { "kind": "das_slave_ini", "device_name": "VCI Bridge", "paths": ["C:\\ProgramData\\Mercedes-Benz\\config\\Xentry\\caesar\\driver\\slave.ini"] },
                    "setup_steps": [],
                    "status": { "active": false, "installed": true, "configured": false, "needs_setup": true, "has_backup": false, "current_device": "PartD" }
                },
                {
                    "key": "forscan",
                    "label": "FORScan",
                    "known": true,
                    "recommended_persona": "standard-j2534-2",
                    "manual_persona": null,
                    "effective_persona": "standard-j2534-2",
                    "source": "auto",
                    "last_seen": 1797349828787_i64,
                    "exe_names": ["forscan.exe"],
                    "device_names": [],
                    "setup_kind": { "kind": "manual_steps" },
                    "setup_steps": ["Open Settings -> Connection", "Choose J2534 and select VCI Bridge"],
                    "status": { "active": false, "installed": true, "configured": true, "needs_setup": false, "has_backup": false, "current_device": "" }
                },
                {
                    "key": "ecuflash",
                    "label": "EcuFlash",
                    "known": true,
                    "recommended_persona": "openport-2.0",
                    "manual_persona": null,
                    "effective_persona": "openport-2.0",
                    "source": "auto",
                    "last_seen": 0,
                    "exe_names": ["ecuflash.exe"],
                    "device_names": [],
                    "setup_kind": { "kind": "manual_steps" },
                    "setup_steps": ["Select VCI Bridge in EcuFlash J2534 settings"],
                    "status": { "active": false, "installed": false, "configured": false, "needs_setup": false, "has_backup": false, "current_device": "" }
                },
                {
                    "key": "opendas",
                    "label": "OpenDAS",
                    "known": true,
                    "recommended_persona": "standard-j2534-2",
                    "manual_persona": null,
                    "effective_persona": "standard-j2534-2",
                    "source": "auto",
                    "last_seen": 0,
                    "exe_names": ["opendas"],
                    "device_names": [],
                    "setup_kind": { "kind": "manual_steps" },
                    "setup_steps": ["Point OpenDAS at VCI Bridge on 127.0.0.1:25340"],
                    "status": { "active": false, "installed": false, "configured": false, "needs_setup": false, "has_backup": false, "current_device": "" }
                }
            ]
        })
    }

    pub fn client_config() -> Value {
        json!({
            "client_id": "mercedes-das",
            "applied": false,
            "files": [
                {
                    "path": "C:\\ProgramData\\Mercedes-Benz\\config\\DAS\\caesar\\driver\\slave.ini",
                    "exists": true,
                    "has_backup": true,
                    "current_device": "VCI Bridge",
                    "wrote": false,
                    "note": "",
                    "content": "[PartJ]\r\nPassThruVersion=\"04.04\"\r\nDeviceName=\"VCI Bridge\"\r\n"
                }
            ]
        })
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use egui::epaint::Shape;

    fn sample_status(mode: &str, connected: bool) -> Value {
        fixtures::status(mode, connected)
    }

    fn sample_options() -> Value {
        fixtures::options()
    }

    fn sample_clients() -> Value {
        fixtures::clients()
    }

    fn sample_client_config() -> Value {
        fixtures::client_config()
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
            Shape::Rect(r) => out_rects.push(r.rect),
            Shape::Text(t) => out_texts.push((
                t.galley.text().to_string(),
                t.galley.rows.len(),
                t.visual_bounding_rect(),
            )),
            _ => {}
        }
    }

    fn render_case(
        tab: Tab,
        page: Option<Page>,
        popover: Option<Popover>,
        overflow_open: bool,
        advanced: bool,
        st: &Value,
        reachable: bool,
    ) -> (Vec<Rect>, Vec<TextHit>) {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let api = Api::new(ctx.clone());
        let opts = sample_options();
        let clients = sample_clients();
        let ccfg = sample_client_config();
        let mut prefs = Prefs {
            advanced_mode: advanced,
            ..Default::default()
        };
        let mut vs = ViewState {
            page,
            popover,
            overflow_open,
            ..Default::default()
        };
        vs.log_open.insert(7);
        let mut cur_tab = tab;

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 560.0))),
            ..Default::default()
        };

        let draw = |ui: &mut Ui,
                    cur_tab: &mut Tab,
                    vs: &mut ViewState,
                    prefs: &mut Prefs| {
            let pad = |l: i8, r: i8, t: i8, b: i8| Margin { left: l, right: r, top: t, bottom: b };
            let mut acts = UiActions::default();
            egui::Panel::top("hdr")
                .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 10, 10)))
                .show_separator_line(true)
                .show(ui, |ui| {
                    theme::lock_width(ui);
                    header(ui, Some(st), reachable);
                    ui.add_space(8.0);
                    nav_bar(ui, Some(st), cur_tab, vs, prefs, &api);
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
                            notices(ui, &api, reachable, None, None, false);
                            if !render_page(
                                ui,
                                &api,
                                Some(st),
                                Some(&opts),
                                Some(&clients),
                                Some(&ccfg),
                                None,
                                !reachable,
                                *cur_tab,
                                prefs,
                                vs,
                                &mut acts,
                            ) {
                                match *cur_tab {
                                    Tab::Status => status_tab(ui, &api, st, !reachable, prefs, cur_tab, vs),
                                    Tab::Adapters => adapters_tab(ui, &api, st, !reachable, prefs, vs),
                                    Tab::Clients => clients_tab(ui, &api, st, Some(&clients), prefs, vs),
                                }
                            }
                        });
                    });
                });
            overflow_popover(ui.ctx(), &api, Some(st), reachable, !reachable, prefs, vs, &mut acts);
            render_popover(ui.ctx(), &api, Some(st), !reachable, vs);
        };

        let mut out1 = ctx.run_ui(raw.clone(), |ui| draw(ui, &mut cur_tab, &mut vs, &mut prefs));
        out1.textures_delta.clear();
        let mut full = ctx.run_ui(raw, |ui| draw(ui, &mut cur_tab, &mut vs, &mut prefs));
        full.textures_delta.clear();

        let mut rects = Vec::new();
        let mut texts = Vec::new();
        collect_shapes(&full.shapes, &mut rects, &mut texts);
        (rects, texts)
    }

    #[test]
    fn no_tab_popover_or_page_clips_horizontally_and_pills_stay_single_line() {
        let cases = [
            ("status_disconnected_basic", Tab::Status, None, None, false, false, sample_status("disconnected", false), true),
            ("status_connected_basic", Tab::Status, None, None, false, false, sample_status("hardware", true), true),
            ("status_connected_advanced", Tab::Status, None, None, false, true, sample_status("hardware", true), true),
            ("adapters_disconnected_basic", Tab::Adapters, None, None, false, false, sample_status("disconnected", false), true),
            ("adapters_connected_advanced", Tab::Adapters, None, None, false, true, sample_status("hardware", true), true),
            ("adapters_manager_down", Tab::Adapters, None, None, false, false, sample_status("disconnected", false), false),
            ("clients_basic", Tab::Clients, None, None, false, false, sample_status("hardware", true), true),
            ("clients_advanced", Tab::Clients, None, None, false, true, sample_status("hardware", true), true),
            ("overflow_open", Tab::Status, None, None, true, true, sample_status("hardware", true), true),
            ("page_adapter", Tab::Adapters, Some(Page::Adapter("02:00:00:00:00:01".into())), None, false, true, sample_status("hardware", true), true),
            ("page_client_das", Tab::Clients, Some(Page::Client("mercedes-das".into())), None, false, true, sample_status("hardware", true), true),
            ("page_client_manual", Tab::Clients, Some(Page::Client("forscan".into())), None, false, false, sample_status("hardware", true), true),
            ("page_pins", Tab::Status, Some(Page::Pins), None, false, true, sample_status("hardware", true), true),
            ("page_settings_basic", Tab::Status, Some(Page::Settings), None, false, false, sample_status("hardware", true), true),
            ("page_settings_adv", Tab::Status, Some(Page::Settings), None, false, true, sample_status("hardware", true), true),
            ("page_log", Tab::Status, Some(Page::Log), None, false, false, sample_status("hardware", true), true),
            ("popover_bench", Tab::Adapters, None, Some(Popover::Bench), false, false, sample_status("mock", true), true),
            ("popover_serial", Tab::Adapters, None, Some(Popover::AddSerial), false, true, sample_status("disconnected", false), true),
        ];

        let pill_names = ["ISO-TP", "CAN", "CAN-FD", "ISO-TP FD", "ISO 9141", "KWP2000", "J1850 VPW", "J1850 PWM", "SW CAN", "FT CAN"];

        for (name, tab, page, popover, ovf, adv, st, reachable) in cases {
            let (rects, texts) = render_case(tab, page, popover, ovf, adv, &st, reachable);
            for r in &rects {
                assert!(
                    r.right() <= 380.5 && r.left() >= -0.5,
                    "{name}: rect {r:?} exceeded 380px viewport"
                );
            }
            for (txt, rows, r) in &texts {
                if txt.is_empty() || !r.is_finite() {
                    continue;
                }
                assert!(
                    r.right() <= 376.0 && r.left() >= 10.0,
                    "{name}: text {txt:?} at {r:?} clipped outside viewport rails!"
                );
                if pill_names.contains(&txt.as_str()) {
                    assert_eq!(*rows, 1, "{name}: protocol pill {txt:?} wrapped into {rows} rows!");
                }
            }
        }
    }

    #[test]
    fn clicking_directly_on_row_text_navigates() {
        // Verify that disabling selectable_labels makes clicking directly on
        // text labels inside clickable rows navigate (never swallowed by labels).
        let click_label = |tab: Tab, needle: &str| -> Option<Page> {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let api = Api::new(ctx.clone());
            let st = sample_status("hardware", true);
            let clients = sample_clients();
            let prefs = Prefs::default();
            let mut vs = ViewState::default();
            let mut cur_tab = tab;

            let render = |input: egui::RawInput, cur_tab: &mut Tab, vs: &mut ViewState| {
                let mut out = ctx.run_ui(input, |ui| {
                    let pad = |l: i8, r: i8, t: i8, b: i8| Margin { left: l, right: r, top: t, bottom: b };
                    egui::CentralPanel::default()
                        .frame(egui::Frame::new().fill(theme::BG).inner_margin(pad(14, 14, 10, 14)))
                        .show(ui, |ui| {
                            theme::lock_width(ui);
                            match *cur_tab {
                                Tab::Status => status_tab(ui, &api, &st, false, &prefs, cur_tab, vs),
                                Tab::Adapters => adapters_tab(ui, &api, &st, false, &prefs, vs),
                                Tab::Clients => clients_tab(ui, &api, &st, Some(&clients), &prefs, vs),
                            }
                        });
                });
                out.textures_delta.clear();
                out
            };

            let base = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(380.0, 560.0))),
                ..Default::default()
            };
            let _ = render(base(), &mut cur_tab, &mut vs);
            let out = render(base(), &mut cur_tab, &mut vs);
            let mut rects = Vec::new();
            let mut texts = Vec::new();
            collect_shapes(&out.shapes, &mut rects, &mut texts);
            let target_pos = texts
                .iter()
                .find(|(t, _, _)| t.contains(needle))
                .unwrap_or_else(|| panic!("label containing {needle:?} not found on {tab:?}"))
                .2
                .center();

            let mut down = base();
            down.events.push(egui::Event::PointerMoved(target_pos));
            down.events.push(egui::Event::PointerButton {
                pos: target_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            });
            let _ = render(down, &mut cur_tab, &mut vs);

            let mut up = base();
            up.events.push(egui::Event::PointerMoved(target_pos));
            up.events.push(egui::Event::PointerButton {
                pos: target_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            });
            let _ = render(up, &mut cur_tab, &mut vs);
            vs.page
        };

        assert_eq!(click_label(Tab::Status, "Inspect pins & mux"), Some(Page::Pins));
        assert_eq!(click_label(Tab::Status, "Traffic Log"), Some(Page::Log));
        assert_eq!(
            click_label(Tab::Adapters, "TopScan"),
            Some(Page::Adapter("02:00:00:00:00:02".into()))
        );
        assert_eq!(
            click_label(Tab::Clients, "Mercedes DAS / Xentry"),
            Some(Page::Client("mercedes-das".into()))
        );
    }
}
