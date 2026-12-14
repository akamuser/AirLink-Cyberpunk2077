//! The Access section of the window: summary, mode, speaker password,
//! receiver name, lyrics on/off and status lines (game bridge, firewall).
//!
//! The password edit box is only filled from the controller when the user
//! starts editing, hidden behind dots unless "Show" is ticked, and never
//! logged. Changes apply live: see `control.rs`.

use super::{App, approvals};
use crate::state::Snapshot;
use airlink_proto::LocalAudio;
use airlink_raop::access::Mode;
use eframe::egui::{self, Color32, RichText};

/// Edit buffers that live between frames.
#[derive(Default)]
pub struct Edit {
    pw: Option<String>,
    show_pw: bool,
    name: Option<String>,
}

pub fn panel(ui: &mut egui::Ui, snap: &Snapshot, app: &mut App) {
    let warn = Color32::from_rgb(240, 200, 90);
    if let Some(info) = app.wo.info.clone() {
        for (text, is_warn) in info() {
            if is_warn {
                ui.colored_label(warn, text);
            } else {
                ui.weak(text);
            }
        }
        ui.add_space(4.0);
    }
    approvals::access_summary(ui, snap);
    let Some(ctl) = app.wo.controller.clone() else { return };
    let view = ctl.view();
    ui.add_space(6.0);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());

        ui.horizontal_wrapped(|ui| {
            ui.weak("Who can connect:");
            for (m, label) in [(Mode::Ask, "Ask me"), (Mode::AllowListOnly, "Allow list only"), (Mode::Open, "Anyone")] {
                if ui.selectable_label(view.mode == m, label).clicked() && view.mode != m {
                    ctl.set_mode(m);
                }
            }
        });
        match view.mode {
            Mode::Open => {
                ui.colored_label(warn, "Anyone on this network can play audio into your game. Set a speaker password below.");
            }
            Mode::AllowListOnly => {
                ui.weak("Only devices on the allow list get in; everyone else is refused without a prompt.");
            }
            Mode::Ask => {
                ui.weak("An unknown device asks first; you allow or deny it here, in the tray or in the game.");
            }
        }

        ui.add_space(6.0);
        let current = view.password.clone().unwrap_or_default();
        let buf = app.access.pw.get_or_insert_with(|| current.clone());
        ui.horizontal(|ui| {
            ui.weak("Speaker password:");
            ui.add(egui::TextEdit::singleline(buf).password(!app.access.show_pw).desired_width(180.0).hint_text("none"));
            ui.checkbox(&mut app.access.show_pw, "Show");
        });
        let dirty = *buf != current;
        ui.horizontal(|ui| {
            if ui.add_enabled(dirty, egui::Button::new("Save password")).clicked() {
                ctl.set_password(Some(buf.clone()));
            }
            if ui.add_enabled(view.password.is_some() || !buf.is_empty(), egui::Button::new("Clear")).clicked() {
                buf.clear();
                ctl.set_password(None);
            }
            if !dirty {
                ui.weak(if view.password.is_some() { "Password is set: phones ask for it." } else { "No password." });
            } else {
                ui.colored_label(warn, "Not saved yet.");
            }
        });
        ui.weak("Applies at once, without a restart. The receiver is announced again so phones see \"password required\"; a phone that is already playing stays connected.");
        ui.weak("Why: names and MAC addresses can be faked on a shared network, the password cannot.");

        ui.add_space(6.0);
        let name = app.access.name.get_or_insert_with(|| view.name.clone());
        ui.horizontal(|ui| {
            ui.weak("Receiver name:");
            ui.add(egui::TextEdit::singleline(name).desired_width(180.0));
            if ui.add_enabled(*name != view.name && !name.trim().is_empty(), egui::Button::new("Rename")).clicked() {
                ctl.set_name(name);
            }
        });
        let mut lyrics = snap.lyrics_enabled;
        if ui.checkbox(&mut lyrics, "Show lyrics").changed() {
            ctl.set_lyrics(lyrics);
        }
        // Only where the audio thread runs (the companion; the debug window has none).
        if !view.local_info.status.is_empty() {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Play the radio on this PC:");
                for (m, label) in [(LocalAudio::Auto, "Auto"), (LocalAudio::Always, "Always"), (LocalAudio::Never, "Never")] {
                    if ui.selectable_label(view.local_audio == m, label).clicked() && view.local_audio != m {
                        ctl.set_local_audio(m);
                    }
                }
            });
            ui.weak(&view.local_info.status);
            ui.weak("Auto: only while the game says AirLink is the radio you listen to (in a vehicle, or on foot on the pocket radio) (always, when no game is running). PC sources are never replayed.");
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.weak("AirPlay port:");
            ui.monospace(if view.port == 0 { "-".to_string() } else { view.port.to_string() });
            ui.weak("Saved in:");
            ui.monospace(&view.saved_to);
        });
        if let Some(p) = &view.problem {
            ui.colored_label(Color32::from_rgb(240, 120, 100), RichText::new(p));
        }
    });
}
