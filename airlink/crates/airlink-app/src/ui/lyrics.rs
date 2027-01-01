//! Lyrics panel and manual search.

use super::{fmt_ms, App};
use crate::gate::{confidence_label, fmt_offset, AlignKind, StatusKind, Timing};
use crate::state::{Cmd, Snapshot};
use eframe::egui::{self, Color32, RichText};

pub fn status_color(k: StatusKind) -> Color32 {
    match k {
        StatusKind::Synced => Color32::from_rgb(110, 210, 130),
        StatusKind::SongPosition | StatusKind::Estimated => Color32::from_rgb(130, 190, 240),
        StatusKind::Searching | StatusKind::Checking | StatusKind::Waiting => Color32::from_rgb(240, 200, 90),
        StatusKind::NotFound | StatusKind::Error => Color32::from_rgb(240, 100, 100),
        StatusKind::Instrumental | StatusKind::TextOnly | StatusKind::Hidden => Color32::from_rgb(190, 150, 230),
        StatusKind::Idle => Color32::GRAY,
    }
}

pub fn align_name(a: AlignKind) -> &'static str {
    match a {
        AlignKind::None => "none",
        AlignKind::Guessing => "guessing",
        AlignKind::Synced => "synced",
        AlignKind::Unsure => "unsure",
        AlignKind::Instrumental => "instrumental",
    }
}

pub fn lyrics_panel(ui: &mut egui::Ui, s: &Snapshot, app: &mut App) {
    let l = &s.lyric;
    ui.heading("Lyrics");
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(&l.status).color(status_color(l.kind)).strong().size(15.0));
        if let Some(t) = l.timing {
            ui.weak(match t {
                Timing::Aligned => "(aligned to audio)",
                Timing::SongPosition => "(song position)",
                Timing::Estimated => "(estimated)",
            });
        }
    });
    if !l.detail.is_empty() {
        ui.weak(&l.detail);
    }

    // Lines
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_min_height(86.0);
        ui.set_width(ui.available_width());
        if l.hidden {
            ui.label(RichText::new("Lyrics hidden by you").italics().weak());
        } else if l.shown {
            match &l.cur {
                Some(c) => ui.label(RichText::new(c).size(26.0).strong()),
                None => ui.label(RichText::new("...").size(26.0).weak()),
            };
            if let Some(n) = &l.next {
                ui.label(RichText::new(n).size(16.0).color(Color32::from_gray(130)));
            }
        } else {
            ui.label(RichText::new("(gate closed: nothing is shown in game)").weak());
            if let Some(c) = &l.cur {
                ui.label(RichText::new(c).size(16.0).color(Color32::from_gray(90)));
            }
        }
    });

    ui.horizontal_wrapped(|ui| {
        stat(ui, "Align", align_name(l.align).to_string());
        stat(ui, "Offset", l.offset_ms.map(fmt_offset).unwrap_or_else(|| "-".into()));
        stat(ui, "Confidence", format!("{:.2} ({})", l.confidence, confidence_label(l.confidence)));
        stat(ui, "Tempo", format!("{:.4}", l.tempo));
        stat(ui, "LRC time", l.lrc_ms.map(fmt_ms).unwrap_or_else(|| "-".into()));
        stat(ui, "Candidates", l.candidates.to_string());
    });
    for w in &l.warnings {
        ui.colored_label(Color32::from_rgb(240, 170, 80), format!("Warning: {w}"));
    }

    ui.horizontal(|ui| {
        if ui.add_enabled(l.can_resync, egui::Button::new("Re-sync now")).clicked() {
            app.src.cmd(Cmd::Resync);
        }
        if ui.button("Wrong lyrics").clicked() {
            app.src.cmd(Cmd::WrongLyrics);
        }
        let label = if l.hidden { "Show" } else { "Hide" };
        if ui.button(label).clicked() {
            app.src.cmd(Cmd::Hide(!l.hidden));
        }
        if ui.button("Search again").clicked() {
            app.src.cmd(Cmd::SearchAgain);
        }
    });

    if let Some(p) = &l.plain_text {
        ui.checkbox(&mut app.show_plain, "Show plain text (no timing)");
        if app.show_plain {
            egui::ScrollArea::vertical().max_height(120.0).id_salt("plain").show(ui, |ui| {
                ui.label(p.as_str());
            });
        }
    }

    ui.add_space(4.0);
    let mut v = app.manual_edit.unwrap_or(s.manual_ms);
    let r = ui.add(egui::Slider::new(&mut v, -3_000..=3_000).suffix(" ms").text("Manual offset"));
    if r.changed() {
        app.manual_edit = Some(v);
        app.src.cmd(Cmd::SetManualMs(v));
    } else if !r.dragged() && !r.has_focus() && s.manual_ms == v {
        app.manual_edit = None;
    }
    let mut p = app.playout_edit.unwrap_or(s.playout_ms);
    let r = ui.add(egui::Slider::new(&mut p, 0..=10_000).suffix(" ms").text("Playout delay"));
    if r.changed() {
        app.playout_edit = Some(p);
        app.src.cmd(Cmd::SetPlayoutMs(p));
    } else if !r.dragged() && !r.has_focus() && s.playout_ms == p {
        app.playout_edit = None;
    }
}

fn stat(ui: &mut egui::Ui, k: &str, v: String) {
    ui.label(RichText::new(format!("{k}:")).weak());
    ui.label(RichText::new(v).monospace());
    ui.add_space(6.0);
}

pub fn search_panel(ui: &mut egui::Ui, s: &Snapshot, app: &mut App) {
    // Prefill from the current track once per track.
    if let Some(t) = &s.track {
        let key = format!("{}\u{1}{}", t.artist, t.title);
        if app.prefilled_for != key {
            app.prefilled_for = key;
            app.search_artist = t.artist.clone();
            app.search_title = t.title.clone();
        }
    }
    ui.heading("Manual search");
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut app.search_artist).hint_text("Artist").desired_width(150.0));
        ui.add(egui::TextEdit::singleline(&mut app.search_title).hint_text("Title").desired_width(190.0));
        if ui.add_enabled(!s.search_busy(), egui::Button::new("Search")).clicked() {
            app.src.cmd(Cmd::Search(format!("{} {}", app.search_artist, app.search_title)));
        }
        if s.search_busy() {
            ui.spinner();
        }
        if s.lyric.picked && ui.button("Back to automatic lyrics").clicked() {
            app.src.cmd(Cmd::AutoLyrics);
        }
    });
    let Some(search) = s.search.as_ref().filter(|x| !x.hits.is_empty()) else {
        if !s.search_busy() {
            ui.weak("No results listed");
        }
        return;
    };
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        for h in &search.hits {
            ui.horizontal(|ui| {
                if ui.small_button("Use").clicked() {
                    app.src.cmd(Cmd::PickResult { search: search.id, id: h.id.clone() });
                }
                ui.label(format!("{} - {}", h.artist, h.title));
                if let Some(d) = h.duration_ms {
                    ui.weak(fmt_ms(d as i64));
                }
                if h.synced {
                    ui.colored_label(Color32::from_rgb(110, 210, 130), "synced");
                } else {
                    ui.colored_label(Color32::from_rgb(190, 150, 230), "text only");
                }
            });
        }
    });
}
