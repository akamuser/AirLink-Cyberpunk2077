//! The debug window (egui). Reads only `state` and a `Source` (the real
//! `EngineHandle`, or `fake::FakeSource` for the demo).

mod access;
mod approvals;
pub mod fake;
mod graph;
mod lyrics;
mod playing;

use crate::control::Controller;
use crate::engine::EngineHandle;
use crate::state::{Cmd, Snapshot};
use eframe::egui;
use std::sync::Arc;
use std::time::Duration;

/// What the window needs from the engine. Implemented by `EngineHandle` and by
/// the scripted `fake::FakeSource`.
pub trait Source: Send + Sync {
    fn snapshot(&self) -> Arc<Snapshot>;
    fn cmd(&self, c: Cmd);
    fn set_repaint(&self, f: Arc<dyn Fn() + Send + Sync>);
}

impl Source for EngineHandle {
    fn snapshot(&self) -> Arc<Snapshot> {
        EngineHandle::snapshot(self)
    }
    fn cmd(&self, c: Cmd) {
        EngineHandle::cmd(self, c)
    }
    fn set_repaint(&self, f: Arc<dyn Fn() + Send + Sync>) {
        EngineHandle::set_repaint(self, f)
    }
}

/// Status lines shown in the Access section: (text, is a warning).
pub type InfoFn = Arc<dyn Fn() -> Vec<(String, bool)> + Send + Sync>;

/// What differs between the debug window and the companion window.
#[derive(Clone)]
pub struct WindowOpts {
    pub title: String,
    /// Live receiver settings (password, mode, name, lyrics). `None` hides the editor.
    pub controller: Option<Arc<Controller>>,
    /// Extra status lines (game bridge, firewall).
    pub info: Option<InfoFn>,
    /// Closing the window hides it (the tray brings it back) instead of ending the app.
    pub hide_on_close: bool,
    pub start_hidden: bool,
    /// Called when the window is closed for real (not with `hide_on_close`).
    pub on_close: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for WindowOpts {
    fn default() -> Self {
        Self { title: "AirLink debug".into(), controller: None, info: None, hide_on_close: false, start_hidden: false, on_close: None }
    }
}

/// Run the window until it is closed. Blocks the calling (main) thread.
pub fn run(engine: Arc<EngineHandle>) -> Result<(), String> {
    run_with(engine, WindowOpts::default())
}

/// Same, with options (the debug tool passes its controller, the companion much more).
pub fn run_with(engine: Arc<EngineHandle>, opts: WindowOpts) -> Result<(), String> {
    let r = run_source_with(engine.clone(), opts);
    engine.shutdown();
    r
}

/// Same window on any `Source` (does not shut anything down).
pub fn run_source(src: Arc<dyn Source>) -> Result<(), String> {
    run_source_with(src, WindowOpts::default())
}

pub fn run_source_with(src: Arc<dyn Source>, wo: WindowOpts) -> Result<(), String> {
    let mut vp = egui::ViewportBuilder::default().with_title(wo.title.clone()).with_inner_size([1100.0, 760.0]).with_min_inner_size([760.0, 520.0]);
    if wo.start_hidden {
        vp = vp.with_visible(false);
    }
    let opts = eframe::NativeOptions { viewport: vp, ..Default::default() };
    let title = wo.title.clone();
    eframe::run_native(
        &title,
        opts,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            src.set_repaint(Arc::new(move || ctx.request_repaint()));
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(App::new(src, wo)))
        }),
    )
    .map_err(|e| e.to_string())
}

/// Per-window state that is not part of the snapshot.
pub(crate) struct App {
    src: Arc<dyn Source>,
    cover: playing::CoverCache,
    search_artist: String,
    search_title: String,
    /// Track the search fields were last prefilled from.
    prefilled_for: String,
    manual_edit: Option<i32>,
    playout_edit: Option<i32>,
    show_curves: bool,
    show_plain: bool,
    wo: WindowOpts,
    access: access::Edit,
}

impl App {
    fn new(src: Arc<dyn Source>, wo: WindowOpts) -> Self {
        Self {
            src,
            cover: Default::default(),
            search_artist: String::new(),
            search_title: String::new(),
            prefilled_for: String::new(),
            manual_edit: None,
            playout_edit: None,
            show_curves: true,
            show_plain: false,
            wo,
            access: Default::default(),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.wo.hide_on_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else if let Some(f) = &self.wo.on_close {
                f();
            }
        }
        let snap = self.src.snapshot();
        if snap.is_live() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        if !snap.approvals.is_empty() {
            egui::Panel::top("approvals").show(ui, |ui| {
                approvals::pending(ui, &snap, &*self.src);
            });
        }
        egui::Panel::bottom("footer").show(ui, |ui| footer(ui, &snap));

        egui::CentralPanel::default().show(ui, |ui| {
            // Each column scrolls on its own, bounded by the space the panels
            // above and below leave, so nothing is cut off at the bottom.
            ui.columns(2, |cols| {
                let (l, r) = cols.split_at_mut(1);
                let (l, r) = (&mut l[0], &mut r[0]);
                egui::ScrollArea::vertical().id_salt("left_col").auto_shrink([false, false]).show(l, |l| {
                    playing::now_playing(l, &snap, self);
                    l.add_space(8.0);
                    playing::source_panel(l, &snap, &*self.src);
                    l.add_space(8.0);
                    graph::graph_panel(l, &snap, self);
                });
                egui::ScrollArea::vertical().id_salt("right_col").auto_shrink([false, false]).show(r, |r| {
                    lyrics::lyrics_panel(r, &snap, self);
                    r.add_space(8.0);
                    lyrics::search_panel(r, &snap, self);
                    r.add_space(8.0);
                    access::panel(r, &snap, self);
                });
            });
        });
    }
}

fn footer(ui: &mut egui::Ui, s: &Snapshot) {
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.weak("Stream:");
        ui.monospace(if s.stream.is_empty() { "-" } else { &s.stream });
        ui.separator();
        ui.weak("Lyrics dir:");
        ui.monospace(if s.lyrics_dir.is_empty() { "-" } else { &s.lyrics_dir });
    });
    if let Some(n) = &s.notice {
        ui.colored_label(egui::Color32::from_rgb(240, 200, 90), n);
    }
    ui.add_space(2.0);
}

pub(crate) fn fmt_ms(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}
