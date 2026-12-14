//! Now playing and source panels.

use super::{fmt_ms, App, Source};
use crate::state::{Cmd, Follow, PcControl, Snapshot};
use eframe::egui::{self, Color32, RichText};
use std::sync::Arc;
use std::time::Instant;

#[derive(Default)]
pub struct CoverCache {
    /// The image bytes the texture was made from. Kept (not only a version
    /// number) because every source counts versions on its own: switching from
    /// one app or phone to another can land on the same number. Holding the Arc
    /// also means its address cannot be reused by a different image.
    shown: Option<(u64, Arc<Vec<u8>>)>,
    tex: Option<egui::TextureHandle>,
}

impl CoverCache {
    fn update(&mut self, ctx: &egui::Context, s: &Snapshot) {
        let cv = s.track.as_ref().and_then(|t| t.cover.as_ref());
        match cv {
            None => {
                self.shown = None;
                self.tex = None;
            }
            Some(c) if !self.shown.as_ref().is_some_and(|(v, b)| *v == c.version && Arc::ptr_eq(b, &c.bytes)) => {
                self.shown = Some((c.version, c.bytes.clone()));
                // A huge or broken cover must neither stall the window nor exceed
                // the GPU texture limit: shrink anything over 1024 px.
                let decoded = if c.bytes.len() > 16 * 1024 * 1024 { None } else { image::load_from_memory(&c.bytes).ok() };
                self.tex = decoded.filter(|img| img.width() > 0 && img.height() > 0).map(|img| {
                    let img = if img.width() > 1024 || img.height() > 1024 { img.thumbnail(1024, 1024) } else { img };
                    let rgba = img.to_rgba8();
                    let size = [rgba.width() as usize, rgba.height() as usize];
                    ctx.load_texture("cover", egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()), Default::default())
                });
            }
            _ => {}
        }
    }
}

pub fn now_playing(ui: &mut egui::Ui, s: &Snapshot, app: &mut App) {
    app.cover.update(ui.ctx(), s);
    ui.heading("Now playing");
    let Some(t) = &s.track else {
        ui.weak("Nothing playing");
        return;
    };
    ui.horizontal(|ui| {
        let side = 128.0;
        match &app.cover.tex {
            Some(tex) => {
                ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(side, side)).corner_radius(6.0));
            }
            None => {
                let (r, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
                ui.painter().rect_filled(r, 6.0, Color32::from_gray(40));
                ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, "no cover", egui::FontId::proportional(13.0), Color32::GRAY);
            }
        }
        ui.vertical(|ui| {
            ui.label(RichText::new(&t.title).size(20.0).strong());
            ui.label(RichText::new(&t.artist).size(15.0));
            if !t.album.is_empty() {
                ui.weak(&t.album);
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.weak("Source:");
                ui.label(&t.source);
            });
            ui.label(if t.playing { "Playing" } else { "Paused" });
        });
    });
    ui.add_space(4.0);
    let pos = s.position_now(Instant::now());
    let frac = match (pos, t.duration_ms) {
        (Some(p), Some(d)) if d > 0 => (p as f32 / d as f32).clamp(0.0, 1.0),
        _ => 0.0,
    };
    let text = match (pos, t.duration_ms) {
        (Some(p), Some(d)) => format!("{} / {}", fmt_ms(p), fmt_ms(d)),
        (Some(p), None) => fmt_ms(p),
        _ => "position unknown".to_string(),
    };
    ui.add(egui::ProgressBar::new(frac).text(text));
}

pub fn source_panel(ui: &mut egui::Ui, s: &Snapshot, src: &dyn Source) {
    ui.heading("Source");
    ui.horizontal(|ui| {
        ui.weak("Follow:");
        for (f, name) in [(Follow::Auto, "Auto"), (Follow::AirPlay, "AirPlay"), (Follow::Pc, "PC"), (Follow::Folder, "Folder")] {
            if ui.selectable_label(s.follow == f, name).clicked() && s.follow != f {
                src.cmd(Cmd::SetFollow(f));
            }
        }
    });
    ui.horizontal(|ui| {
        ui.weak("AirPlay:");
        match (&s.airplay_label, s.airplay_playing) {
            (Some(l), true) => ui.colored_label(Color32::from_rgb(110, 210, 130), format!("{l} (playing)")),
            (Some(l), false) => ui.label(format!("{l} (idle)")),
            (None, _) => ui.weak("no sender"),
        };
    });
    ui.horizontal(|ui| {
        ui.weak("PC:");
        if !s.pc_available {
            ui.weak("media watcher off");
        } else if s.pc_sessions.is_empty() {
            ui.weak("no media sessions");
        } else {
            ui.label(format!("{} session(s)", s.pc_sessions.len()));
        }
    });
    if s.pc_available {
        let cur = match &s.pc_selected {
            None => "Auto".to_string(),
            Some(id) => s.pc_sessions.iter().find(|p| &p.id == id).map(|p| p.label.clone()).unwrap_or_else(|| id.clone()),
        };
        ui.horizontal(|ui| {
            ui.weak("Session:");
            egui::ComboBox::from_id_salt("pc_session").selected_text(cur).width(220.0).show_ui(ui, |ui| {
                if ui.selectable_label(s.pc_selected.is_none(), "Auto").clicked() {
                    src.cmd(Cmd::SelectPc(None));
                }
                for p in &s.pc_sessions {
                    let txt = format!("{}{} [{}]", if p.current { "> " } else { "" }, p.label, p.status);
                    if ui.selectable_label(s.pc_selected.as_deref() == Some(p.id.as_str()), txt).clicked() {
                        src.cmd(Cmd::SelectPc(Some(p.id.clone())));
                    }
                }
            });
        });
        ui.horizontal(|ui| {
            for (c, name) in [(PcControl::Prev, "Prev"), (PcControl::Play, "Play"), (PcControl::Pause, "Pause"), (PcControl::Next, "Next")] {
                if ui.button(name).clicked() {
                    src.cmd(Cmd::PcControl(c));
                }
            }
        });
    }
    ui.horizontal_wrapped(|ui| {
        ui.weak("Capture:");
        ui.label(if s.capture.is_empty() { "-" } else { &s.capture });
    });
}
