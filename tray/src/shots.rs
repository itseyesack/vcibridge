//! Automated screenshot runner (`vcibridge-tray --capture-shots <dir>`).
//! Renders representative flyout views using fixture state, captures each via
//! `egui::Context::request_screenshot`, writes PPM files (zero extra deps),
//! and exits cleanly.

use crate::api::Api;
use crate::prefs::Prefs;
use crate::theme;
use crate::views::{self, Page, Popover, Tab, UiActions, ViewState};
use eframe::egui::{self, Margin, ViewportCommand};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

struct Shot {
    name: &'static str,
    tab: Tab,
    page: Option<Page>,
    popover: Option<Popover>,
    overflow: bool,
    advanced: bool,
    busy: Option<&'static str>,
    mode: &'static str,
    connected: bool,
}

fn shot_list() -> Vec<Shot> {
    vec![
        Shot { name: "01_status_connected", tab: Tab::Status, page: None, popover: None, overflow: false, advanced: false, busy: None, mode: "hardware", connected: true },
        Shot { name: "02_adapters_connecting", tab: Tab::Adapters, page: None, popover: None, overflow: false, advanced: false, busy: Some("Connecting AP2500…"), mode: "disconnected", connected: false },
        Shot { name: "03_clients", tab: Tab::Clients, page: None, popover: None, overflow: false, advanced: false, busy: None, mode: "hardware", connected: true },
        Shot { name: "04_overflow", tab: Tab::Status, page: None, popover: None, overflow: true, advanced: true, busy: None, mode: "hardware", connected: true },
        Shot { name: "05_page_pins", tab: Tab::Status, page: Some(Page::Pins), popover: None, overflow: false, advanced: true, busy: None, mode: "hardware", connected: true },
        Shot { name: "06_page_client_das", tab: Tab::Clients, page: Some(Page::Client("mercedes-das".into())), popover: None, overflow: false, advanced: true, busy: None, mode: "hardware", connected: true },
        Shot { name: "07_page_adapter", tab: Tab::Adapters, page: Some(Page::Adapter("02:00:00:00:00:01".into())), popover: None, overflow: false, advanced: false, busy: None, mode: "hardware", connected: true },
        Shot { name: "08_page_settings", tab: Tab::Status, page: Some(Page::Settings), popover: None, overflow: false, advanced: true, busy: None, mode: "hardware", connected: true },
        Shot { name: "09_popover_bench", tab: Tab::Adapters, page: None, popover: Some(Popover::Bench), overflow: false, advanced: false, busy: None, mode: "hardware", connected: true },
    ]
}

fn write_ppm(path: &std::path::Path, img: &egui::ColorImage) {
    let [w, h] = img.size;
    let mut out = Vec::with_capacity(32 + w * h * 3);
    out.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
    for px in &img.pixels {
        out.push(px.r());
        out.push(px.g());
        out.push(px.b());
    }
    let _ = std::fs::write(path, out);
}

struct ShotRunner {
    dir: PathBuf,
    api: Api,
    shots: Vec<Shot>,
    idx: usize,
    shot_started_at: Instant,
    waiting: bool,
    done_flag: Arc<AtomicBool>,
    tab: Tab,
    vs: ViewState,
    prefs: Prefs,
    opts: Value,
    clients: Value,
    ccfg: Value,
}

impl ShotRunner {
    fn load_current(&mut self) {
        if let Some(sh) = self.shots.get(self.idx) {
            self.tab = sh.tab;
            self.vs = ViewState {
                page: sh.page.clone(),
                popover: sh.popover,
                overflow_open: sh.overflow,
                ..Default::default()
            };
            self.vs.log_open.insert(7);
            self.prefs = Prefs {
                advanced_mode: sh.advanced,
                ..Default::default()
            };
            self.shot_started_at = Instant::now();
            self.waiting = false;
        }
    }
}

impl eframe::App for ShotRunner {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.waiting {
            if self.done_flag.load(Ordering::SeqCst) {
                self.done_flag.store(false, Ordering::SeqCst);
                self.idx += 1;
                if self.idx >= self.shots.len() {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
                self.load_current();
            } else {
                ctx.request_repaint();
            }
        }

        let Some(sh) = self.shots.get(self.idx) else {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        };

        let st = views::fixtures::status(sh.mode, sh.connected);
        let pad = |l: i8, r: i8, t: i8, b: i8| Margin { left: l, right: r, top: t, bottom: b };
        let mut actions = UiActions::default();

        egui::Panel::top("hdr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 10, 10)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                views::header(ui, Some(&st), true);
                ui.add_space(8.0);
                views::nav_bar(ui, Some(&st), &mut self.tab, &mut self.vs, &self.prefs, &self.api);
            });
        egui::Panel::bottom("ftr")
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(pad(14, 14, 7, 7)))
            .show_separator_line(true)
            .show(ui, |ui| {
                theme::lock_width(ui);
                ui.horizontal(|ui| {
                    theme::dot(ui, theme::GREEN, 3.5);
                    ui.label(egui::RichText::new("Mercedes DAS / Xentry connected").size(11.0).color(theme::MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new("12.64 V").monospace().size(11.0).strong().color(theme::GREEN));
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin::ZERO))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    egui::Frame::new().inner_margin(pad(14, 14, 10, 14)).show(ui, |ui| {
                        theme::lock_width(ui);
                        views::notices(ui, &self.api, true, sh.busy, None, false);
                        let is_busy = sh.busy.is_some();
                        if !views::render_page(
                            ui,
                            &self.api,
                            Some(&st),
                            Some(&self.opts),
                            Some(&self.clients),
                            Some(&self.ccfg),
                            None,
                            is_busy,
                            self.tab,
                            &mut self.prefs,
                            &mut self.vs,
                            &mut actions,
                        ) {
                            match self.tab {
                                Tab::Status => views::status_tab(ui, &self.api, &st, is_busy, &self.prefs, &mut self.tab, &mut self.vs),
                                Tab::Adapters => views::adapters_tab(ui, &self.api, &st, is_busy, &self.prefs, &mut self.vs),
                                Tab::Clients => views::clients_tab(ui, &self.api, &st, Some(&self.clients), &self.prefs, &mut self.vs),
                            }
                        }
                    });
                });
            });

        views::overflow_popover(&ctx, &self.api, Some(&st), true, sh.busy.is_some(), &mut self.prefs, &mut self.vs, &mut actions);
        views::render_popover(&ctx, &self.api, Some(&st), sh.busy.is_some(), &mut self.vs);

        let r = ctx.content_rect();
        ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("window-edge")))
            .rect_stroke(r, 0.0, egui::Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);

        // Wait wall-clock >= 320 ms so 150-180 ms ease-out animations reach 1.0 cleanly.
        if !self.waiting && self.shot_started_at.elapsed() >= Duration::from_millis(320) {
            self.waiting = true;
            let out_path = self.dir.join(format!("{}.ppm", sh.name));
            let done = self.done_flag.clone();
            let c2 = ctx.clone();
            ctx.request_screenshot(move |img| {
                write_ppm(&out_path, &img);
                done.store(true, Ordering::SeqCst);
                c2.request_repaint();
            });
        }
        ctx.request_repaint();
    }
}

pub fn run(dir: PathBuf) -> eframe::Result {
    let _ = std::fs::create_dir_all(&dir);
    let viewport = egui::ViewportBuilder::default()
        .with_title("VCI Bridge Shots")
        .with_inner_size([380.0, 560.0])
        .with_resizable(false)
        .with_decorations(false)
        .with_visible(true);
    let opts = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "VCI Bridge Shots",
        opts,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            theme::apply(&ctx);
            let mut r = ShotRunner {
                dir,
                api: Api::new(ctx),
                shots: shot_list(),
                idx: 0,
                shot_started_at: Instant::now(),
                waiting: false,
                done_flag: Arc::new(AtomicBool::new(false)),
                tab: Tab::Status,
                vs: ViewState::default(),
                prefs: Prefs::default(),
                opts: views::fixtures::options(),
                clients: views::fixtures::clients(),
                ccfg: views::fixtures::client_config(),
            };
            r.load_current();
            Ok(Box::new(r))
        }),
    )
}
