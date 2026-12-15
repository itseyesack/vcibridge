//! VCI Bridge tray app (Windows and macOS): a tray icon with a native menu,
//! and a native (egui) flyout anchored to the icon that hides when it loses
//! focus (optional). No browser engine anywhere.
//!
//!   left-click    toggle the flyout: Status · Pins · Settings · Log
//!   right-click   native menu: adapters, connect/disconnect, pin mux,
//!                 rescan, open, quit
//!
//! The manager (vcibridge-manager) stays the headless service J2534
//! applications talk to. This app only uses its local HTTP API, and starts
//! it (with `--no-tray`) if nothing answers.
//!
//! Flags: `--show` opens the flyout at startup (Start-menu shortcut). A
//! second launch hands `--show` to the running instance and exits.
//! `--launch-at-login on|off` sets the login item and exits.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod autostart;
mod icon;
mod notify;
mod obd_port;
mod prefs;
mod shots;
mod theme;
mod views;

use api::{b, mac_norm, s, Api};
use eframe::egui::{self, Pos2, Vec2, ViewportCommand};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use views::{Tab, ViewState};

const W: f32 = 380.0;
const H: f32 = 560.0;
/// Single-instance lock and "show yourself" channel (localhost only).
const INSTANCE_ADDR: &str = "127.0.0.1:25342";

enum Ev {
    /// Left click on the icon, with the icon's screen rect (physical px).
    Click(tray_icon::Rect),
    Menu(String),
    Show,
}

struct TrayApp {
    api: Api,
    tray: Option<TrayIcon>,
    events: Receiver<Ev>,
    visible: bool,
    had_focus: bool,
    hidden_at: Instant,
    /// When the flyout last lost focus (a tray click steals it first).
    blurred_at: Instant,
    prefs: prefs::Prefs,
    /// State changes that become desktop notifications (flyout closed).
    watch: notify::Watch,
    menu_sig: String,
    icon_state: Option<icon::State>,
    tip: String,
    tab: Tab,
    vs: ViewState,
    options_requested: bool,
    pending_show: Option<Instant>,
}

/// On top only while it hides itself on click-away; otherwise it's a normal
/// window other windows can cover (a tray click brings it back to front).
fn level_for(p: &prefs::Prefs) -> egui::WindowLevel {
    if p.hide_on_blur { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal }
}

/// A usable icon rect: laid out, and on macOS inside the menu bar.
fn rect_ok(r: &tray_icon::Rect) -> bool {
    r.size.width > 0 && r.size.height > 0 && (!cfg!(target_os = "macos") || r.position.y < 200.0)
}

fn main() -> eframe::Result {
    // `--launch-at-login on|off`: set the login item and exit (installers,
    // scripts). The Settings toggle does the same.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--launch-at-login") {
        let on = args.get(i + 1).map(|v| v == "on").unwrap_or(true);
        match autostart::set(on) {
            Ok(()) => println!("launch at login: {}", if autostart::is_enabled() { "on" } else { "off" }),
            Err(e) => {
                eprintln!("launch at login: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if let Some(i) = args.iter().position(|a| a == "--capture-shots") {
        let dir = args.get(i + 1).map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("/tmp/vcibridge_shots"));
        return shots::run(dir);
    }
    let show = args.iter().any(|a| a == "--show");
    let instance = match TcpListener::bind(INSTANCE_ADDR) {
        Ok(l) => l,
        Err(_) => {
            // Already running: pass on --show, then leave.
            if show {
                if let Ok(mut s) = TcpStream::connect_timeout(&INSTANCE_ADDR.parse().unwrap(), Duration::from_millis(500)) {
                    let _ = s.write_all(b"show\n");
                }
            }
            return Ok(());
        }
    };

    let prefs = prefs::Prefs::load();
    let viewport = egui::ViewportBuilder::default()
        .with_title("VCI Bridge")
        .with_inner_size([W, H])
        .with_resizable(false)
        .with_decorations(false)
        .with_visible(false)
        .with_taskbar(false)
        .with_window_level(level_for(&prefs));
    let mut opts = eframe::NativeOptions { viewport, ..Default::default() };
    #[cfg(target_os = "macos")]
    {
        opts.event_loop_builder = Some(Box::new(|b| {
            use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
            // Menu-bar app: no Dock icon, no app menu.
            b.with_activation_policy(ActivationPolicy::Accessory).with_default_menu(false);
        }));
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &mut opts;

    eframe::run_native(
        "VCI Bridge",
        opts,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            theme::apply(&ctx);
            let (tx, rx) = channel();
            let api = Api::new(ctx.clone());
            let starter = api.clone();
            std::thread::spawn(move || starter.ensure_manager());
            api.spawn_poller();
            spawn_instance_listener(instance, tx.clone(), ctx.clone());
            install_event_handlers(tx.clone(), ctx.clone());
            notify::init();
            if show {
                let _ = tx.send(Ev::Show);
            }
            let first = icon::tray_icon(icon::State::ManagerDown);
            #[cfg(target_os = "macos")]
            let builder = TrayIconBuilder::new().with_icon_templated(first); // the menu bar tints it
            #[cfg(not(target_os = "macos"))]
            let builder = TrayIconBuilder::new().with_icon(first);
            let tray = builder
                .with_tooltip("VCI Bridge")
                .with_menu(Box::new(build_menu(None, false, false)))
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| format!("tray icon: {e}"))?;
            Ok(Box::new(TrayApp {
                api,
                tray: Some(tray),
                events: rx,
                visible: false,
                had_focus: false,
                hidden_at: Instant::now() - Duration::from_secs(10),
                blurred_at: Instant::now() - Duration::from_secs(10),
                prefs: prefs.clone(),
                watch: notify::Watch::default(),
                menu_sig: String::new(),
                icon_state: None,
                tip: String::new(),
                tab: Tab::Adapters,
                vs: ViewState::default(),
                options_requested: false,
                pending_show: None,
            }))
        }),
    )
}

/// Tray and menu events arrive on other threads (or inside the native
/// event loop); queue them and wake `logic()`.
fn install_event_handlers(tx: Sender<Ev>, ctx: egui::Context) {
    let (tx2, ctx2) = (tx.clone(), ctx.clone());
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, rect, .. } = e {
            let _ = tx2.send(Ev::Click(rect));
            ctx2.request_repaint();
        }
    }));
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let _ = tx.send(Ev::Menu(e.id.0));
        ctx.request_repaint();
    }));
}

fn spawn_instance_listener(l: TcpListener, tx: Sender<Ev>, ctx: egui::Context) {
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = [0u8; 16];
            let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
            if let Ok(n) = s.read(&mut buf) {
                if buf[..n].starts_with(b"show") {
                    let _ = tx.send(Ev::Show);
                    ctx.request_repaint();
                }
            }
        }
    });
}

/// The right-click menu, rebuilt whenever what it shows changes.
fn build_menu(st: Option<&Value>, reachable: bool, busy: bool) -> Menu {
    let m = Menu::new();
    let conn = st.map(views::is_connected).unwrap_or(false);
    let mode = st.map(|v| s(v, "mode")).unwrap_or("");
    let label = st.map(|v| s(v, "active_label")).filter(|l| !l.is_empty()).unwrap_or("VCI");
    let head = if !reachable {
        "Manager not running".to_string()
    } else if busy {
        "Working…".to_string()
    } else if mode == "mock" {
        "Bench simulator".to_string()
    } else if conn {
        format!("{label} · connected")
    } else {
        "Not connected".to_string()
    };
    let _ = m.append(&MenuItem::new(head, false, None));
    let _ = m.append(&PredefinedMenuItem::separator());
    let ads: Vec<&Value> = st.map(|v| api::arr(v, "adapters").iter().filter(|a| !s(a, "mac").is_empty()).collect()).unwrap_or_default();
    if ads.is_empty() {
        let _ = m.append(&MenuItem::new("No adapters: pair one, then Rescan", false, None));
    }
    for a in &ads {
        let title = format!("{}  {}", s(a, "label"), s(a, "name"));
        let item = CheckMenuItem::with_id(format!("connect:{}", s(a, "mac")), title, reachable && !busy, b(a, "connected"), None);
        let _ = m.append(&item);
    }
    let _ = m.append(&PredefinedMenuItem::separator());
    let toggle = if conn {
        "Disconnect".to_string()
    } else {
        let last = st.and_then(|v| ads.iter().find(|a| mac_norm(s(a, "mac")) == mac_norm(s(v, "last_adapter"))));
        last.map(|a| format!("Connect {}", s(a, "label"))).unwrap_or_else(|| "Connect".into())
    };
    let _ = m.append(&MenuItem::with_id("toggle", toggle, reachable && !busy, None));
    if conn && mode == "hardware" && st.map(|v| b(v, "pin_mux")).unwrap_or(false) {
        let cur = st.and_then(|v| v.get("pin_override")).and_then(Value::as_str).map(str::to_uppercase);
        let sub = Submenu::new("Pin Mux", true);
        for (v, t) in views::MENU_PIN_PRESETS {
            let checked = if *v == "auto" { cur.is_none() } else { cur.as_deref() == Some(&v.to_uppercase()[..]) };
            let _ = sub.append(&CheckMenuItem::with_id(format!("pins:{v}"), t, true, checked, None));
        }
        let _ = m.append(&sub);
    }
    let _ = m.append(&MenuItem::with_id("rescan", "Rescan Adapters", reachable && !busy, None));
    let _ = m.append(&PredefinedMenuItem::separator());
    let _ = m.append(&MenuItem::with_id("open", "Open VCI Bridge", true, None));
    if !reachable {
        let _ = m.append(&MenuItem::with_id("start", "Start Manager", true, None));
    }
    let _ = m.append(&MenuItem::with_id("quit", "Quit VCI Bridge", true, None));
    m
}

impl TrayApp {
    fn show_at(&mut self, ctx: &egui::Context, rect: Option<tray_icon::Rect>) {
        let rect = rect.filter(rect_ok).or_else(|| self.tray.as_ref().and_then(|t| t.rect()).filter(rect_ok));
        let (ppp, monitor) = ctx.input(|i| (i.viewport().native_pixels_per_point.unwrap_or(1.0), i.viewport().monitor_size));
        let pos = match rect {
            Some(r) => {
                let x = r.position.x as f32 / ppp;
                let y = r.position.y as f32 / ppp;
                let (w, h) = (r.size.width as f32 / ppp, r.size.height as f32 / ppp);
                let mid = monitor.map(|m| m.y / 2.0).unwrap_or(300.0);
                // Icon near the top (macOS menu bar, top taskbar): open below
                // it. Otherwise (Windows taskbar at the bottom): above it.
                let top = if y < mid { y + h + 6.0 } else { y - H - 6.0 };
                let mut left = x + w / 2.0 - W / 2.0;
                if let Some(m) = monitor {
                    left = left.min(m.x - W - 8.0);
                }
                Pos2::new(left.max(8.0), top.max(8.0))
            }
            None => {
                let m = monitor.unwrap_or(Vec2::new(1280.0, 800.0));
                let top = if cfg!(target_os = "macos") { 30.0 } else { m.y - H - 60.0 };
                Pos2::new(m.x - W - 12.0, top)
            }
        };
        #[cfg(target_os = "macos")]
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            objc2_app_kit::NSApplication::sharedApplication(mtm).unhideWithoutActivation();
        }
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.visible = true;
        self.had_focus = false;
        {
            let mut sh = self.api.lock();
            sh.fast = true;
            sh.poke = true;
        }
        // Smart default tab on open: Status when connected, Adapters when offline,
        // unless the user currently has a sub-page/popover open or is on Clients.
        let conn = self.api.lock().status.as_ref().map(views::is_connected).unwrap_or(false);
        if self.vs.page.is_none() && self.vs.popover.is_none() && self.tab != Tab::Clients {
            self.tab = if conn { Tab::Status } else { Tab::Adapters };
        }
        self.vs.last_connected = Some(conn);
        self.vs.overflow_open = false;
        self.api.load_options();
        self.api.load_clients();
    }

    fn hide(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        // macOS: give focus back to the app the user was in, and stop being
        // the active app (macOS doesn't show banners for the active app).
        #[cfg(target_os = "macos")]
        if let Some(mtm) = objc2::MainThreadMarker::new() {
            objc2_app_kit::NSApplication::sharedApplication(mtm).hide(None);
        }
        self.visible = false;
        self.hidden_at = Instant::now();
        self.api.lock().fast = false;
    }

    fn on_menu(&mut self, id: &str) {
        let conn = self.api.lock().status.as_ref().map(views::is_connected).unwrap_or(false);
        match id {
            "toggle" if conn => self.api.post("/api/disconnect", None),
            "toggle" => self.api.post("/api/connect-serial", Some("Connecting…")),
            "rescan" => self.api.post("/api/scan", None),
            "open" => self.pending_show = Some(Instant::now()),
            "start" => {
                let a = self.api.clone();
                std::thread::spawn(move || a.ensure_manager());
            }
            "quit" => {
                // Ends the manager too, like the old trays did.
                let _ = api::request(&self.api.addr, "POST", "/api/shutdown", None, Duration::from_secs(2));
                drop(self.tray.take()); // remove the icon now (Windows leaves a ghost otherwise)
                std::process::exit(0);
            }
            other => {
                if let Some(mac) = other.strip_prefix("connect:") {
                    let label = self
                        .api
                        .lock()
                        .status
                        .as_ref()
                        .and_then(|st| api::arr(st, "adapters").iter().find(|a| s(a, "mac") == mac).map(|a| s(a, "label").to_string()))
                        .unwrap_or_else(|| "adapter".into());
                    self.api.post(format!("/api/connect-adapter?key={}", api::enc(mac)), Some(&format!("Connecting {label}…")));
                } else if let Some(v) = other.strip_prefix("pins:") {
                    self.api.post(format!("/api/pin-override?pins={v}"), None);
                }
            }
        }
        // Check items toggle themselves when clicked; rebuild to show the real state.
        self.menu_sig.clear();
    }

    /// Icon, tooltip, macOS title and menu follow the manager's state.
    fn sync_tray(&mut self) {
        let (st, reachable, busy) = {
            let sh = self.api.lock();
            (sh.status.clone(), sh.reachable, sh.busy.is_some())
        };
        let Some(tray) = self.tray.as_ref() else { return };
        let conn = st.as_ref().map(views::is_connected).unwrap_or(false);
        let state = if !reachable {
            icon::State::ManagerDown
        } else if conn {
            icon::State::Connected
        } else {
            icon::State::Idle
        };
        if self.icon_state != Some(state) {
            let img = icon::tray_icon(state);
            #[cfg(target_os = "macos")]
            let _ = tray.set_icon_templated(Some(img));
            #[cfg(not(target_os = "macos"))]
            let _ = tray.set_icon(Some(img));
            self.icon_state = Some(state);
        }
        let mv = st.as_ref().map(|v| api::n(v, "vbatt_mv")).unwrap_or(0);
        let label = st.as_ref().map(|v| s(v, "active_label").to_string()).filter(|l| !l.is_empty()).unwrap_or("VCI".into());
        let tip = if !reachable {
            "VCI Bridge: manager not running".to_string()
        } else if conn {
            format!("VCI Bridge: {label} connected{}", if mv > 0 { format!(" ({:.1} V)", mv as f32 / 1000.0) } else { String::new() })
        } else {
            "VCI Bridge: not connected".to_string()
        };
        if tip != self.tip {
            let _ = tray.set_tooltip(Some(&tip));
            #[cfg(target_os = "macos")]
            tray.set_title(if conn && mv > 0 { Some(format!("{:.1}V", mv as f32 / 1000.0)) } else { None::<String> });
            self.tip = tip;
        }
        // Menu signature: everything the menu shows (not the voltage, so an
        // open menu isn't replaced every poll).
        let mut sig = format!("{reachable}|{busy}");
        if let Some(v) = &st {
            sig.push_str(&format!("|{}|{}|{}|{}|{:?}", s(v, "mode"), s(v, "active_label"), s(v, "last_adapter"), b(v, "pin_mux"), v.get("pin_override")));
            for a in api::arr(v, "adapters") {
                sig.push_str(&format!("|{}{}{}", s(a, "mac"), s(a, "name"), b(a, "connected")));
            }
        }
        if sig != self.menu_sig {
            tray.set_menu(Some(Box::new(build_menu(st.as_ref(), reachable, busy))));
            self.menu_sig = sig;
        }
    }
}

impl eframe::App for TrayApp {
    /// Runs every pass, also while the flyout is hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Ev::Click(rect) => {
                    let focused = ctx.input(|i| i.viewport().focused) == Some(true)
                        || self.blurred_at.elapsed() < Duration::from_millis(400);
                    if self.visible && focused {
                        self.hide(ctx);
                    } else if self.visible {
                        // Open but behind other windows: bring it back.
                        ctx.send_viewport_cmd(ViewportCommand::Focus);
                    } else if self.hidden_at.elapsed() > Duration::from_millis(400) {
                        // (A click that just took focus away already hid it.)
                        self.show_at(ctx, Some(rect));
                    }
                }
                Ev::Show => self.pending_show = Some(Instant::now()),
                Ev::Menu(id) => self.on_menu(&id),
            }
        }
        // Shows not tied to a click wait until the icon has a real position
        // (right after launch the status item isn't laid out yet).
        if let Some(t0) = self.pending_show {
            let rect = self.tray.as_ref().and_then(|t| t.rect()).filter(rect_ok);
            if rect.is_some() || t0.elapsed() > Duration::from_millis(1500) {
                self.pending_show = None;
                self.show_at(ctx, rect);
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        if self.visible {
            let (focused, close) = ctx.input(|i| (i.viewport().focused, i.viewport().close_requested()));
            if close {
                // Alt+F4 / Cmd+W hide the flyout; Quit is in the menu.
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.hide(ctx);
            } else if focused == Some(true) {
                self.had_focus = true;
            } else if focused == Some(false) && self.had_focus {
                self.had_focus = false;
                self.blurred_at = Instant::now();
                if self.prefs.hide_on_blur {
                    self.hide(ctx);
                }
            }
        }
        self.sync_tray();
        let due = {
            let sh = self.api.lock();
            self.watch.update(sh.reachable, sh.status.as_ref(), sh.error.as_deref())
        };
        if self.prefs.notifications && !self.visible {
            for (title, body) in due {
                notify::send(&title, &body);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // Escape peels off overlays first (overflow menu → popover → sub-page),
        // and only hides the flyout when at a root tab.
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.vs.overflow_open {
                self.vs.overflow_open = false;
            } else if self.vs.popover.is_some() {
                self.vs.popover = None;
            } else if self.vs.page.is_some() {
                self.vs.page = None;
            } else {
                self.hide(&ctx);
                return;
            }
        }
        let (st, reachable, busy, error, starting, opts, clients_data, client_cfg, client_notice) = {
            let sh = self.api.lock();
            (
                sh.status.clone(),
                sh.reachable,
                sh.busy.clone(),
                sh.error.clone(),
                sh.starting_manager.is_some_and(|t| t.elapsed() < Duration::from_secs(20)),
                sh.options.clone(),
                sh.clients.clone(),
                sh.client_config.clone(),
                sh.client_notice.clone(),
            )
        };
        let conn = st.as_ref().map(views::is_connected).unwrap_or(false);
        if self.vs.last_connected != Some(conn) {
            self.vs.last_connected = Some(conn);
            if self.tab != Tab::Clients {
                self.tab = if conn { Tab::Status } else { Tab::Adapters };
            }
        }
        if !conn && matches!(self.vs.page, Some(views::Page::Pins)) {
            self.vs.page = None;
        }
        if (opts.is_none() || clients_data.is_none()) && reachable && !self.options_requested {
            self.options_requested = true;
            self.api.load_options();
            self.api.load_clients();
        }

        let mut actions = views::UiActions::default();
        let pad = |l: i8, r: i8, t: i8, b: i8| egui::Margin { left: l, right: r, top: t, bottom: b };
        egui::Panel::top("hdr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 10, 10)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                views::header(ui, st.as_ref(), reachable);
                ui.add_space(8.0);
                views::nav_bar(ui, st.as_ref(), &mut self.tab, &mut self.vs, &self.prefs, &self.api);
            });
        egui::Panel::bottom("ftr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 7, 7)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                ui.horizontal(|ui| {
                    let clients = st.as_ref().map(|v| api::n(v, "clients")).unwrap_or(0);
                    let active_lbl = st.as_ref().map(|v| s(v, "active_client_label")).unwrap_or("");
                    let (c, t) = if !reachable {
                        (theme::AMBER, "Manager not running".to_string())
                    } else if clients > 0 && !active_lbl.is_empty() {
                        (theme::GREEN, format!("{active_lbl} connected"))
                    } else if clients == 1 {
                        (theme::GREEN, "1 J2534 client connected".to_string())
                    } else if clients > 1 {
                        (theme::GREEN, format!("{clients} J2534 clients connected"))
                    } else {
                        (theme::IDLE, "Waiting for a J2534 application".to_string())
                    };
                    theme::dot(ui, c, 3.5);
                    ui.label(egui::RichText::new(t).size(11.0).color(theme::MUTED));
                    let mv = st
                        .as_ref()
                        .filter(|v| reachable && views::is_connected(v))
                        .map(|v| api::n(v, "vbatt_mv"))
                        .unwrap_or(0);
                    if mv > 0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let volts = mv as f32 / 1000.0;
                            let vcol = if volts >= 12.0 { theme::GREEN } else { theme::AMBER };
                            ui.label(
                                egui::RichText::new(format!("{volts:.2} V"))
                                    .monospace()
                                    .size(11.0)
                                    .strong()
                                    .color(vcol),
                            );
                        });
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(egui::Margin::ZERO))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    egui::Frame::new().inner_margin(pad(14, 14, 10, 14)).show(ui, |ui| {
                        theme::lock_width(ui);
                        views::notices(ui, &self.api, reachable, busy.as_deref(), error.as_deref(), starting);
                        let is_busy = busy.is_some() || !reachable;
                        if !views::render_page(
                            ui,
                            &self.api,
                            st.as_ref(),
                            opts.as_ref(),
                            clients_data.as_ref(),
                            client_cfg.as_ref(),
                            client_notice.as_deref(),
                            is_busy,
                            self.tab,
                            &mut self.prefs,
                            &mut self.vs,
                            &mut actions,
                        ) {
                            let Some(st) = st.as_ref() else { return };
                            match self.tab {
                                Tab::Status => {
                                    views::status_tab(ui, &self.api, st, is_busy, &self.prefs, &mut self.tab, &mut self.vs);
                                }
                                Tab::Adapters => {
                                    views::adapters_tab(ui, &self.api, st, is_busy, &self.prefs, &mut self.vs);
                                }
                                Tab::Clients => {
                                    views::clients_tab(
                                        ui,
                                        &self.api,
                                        st,
                                        clients_data.as_ref(),
                                        &self.prefs,
                                        &mut self.vs,
                                    );
                                }
                            }
                        }
                    });
                });
            });

        // Floating overflow popover and compact modal popovers (Bench / Serial)
        let is_busy = busy.is_some() || !reachable;
        views::overflow_popover(
            &ctx,
            &self.api,
            st.as_ref(),
            reachable,
            is_busy,
            &mut self.prefs,
            &mut self.vs,
            &mut actions,
        );
        views::render_popover(&ctx, &self.api, st.as_ref(), is_busy, &mut self.vs);

        if actions.prefs_changed {
            self.prefs.save();
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level_for(&self.prefs)));
        }
        if actions.reload_options {
            self.api.load_options();
        }
        if actions.reload_clients {
            self.api.load_clients();
        }
        if actions.quit {
            self.on_menu("quit");
        }

        // A crisp edge around the borderless window.
        let r = ctx.content_rect();
        ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("window-edge")))
            .rect_stroke(r, 0.0, egui::Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
        // Busy spinner and live values: keep repainting while visible.
        if busy.is_some() || starting {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
}
