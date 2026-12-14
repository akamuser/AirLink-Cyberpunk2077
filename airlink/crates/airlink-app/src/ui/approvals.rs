//! Access approvals (HANDOFF 3.3) and the access summary.

use super::Source;
use crate::state::{Cmd, PendingApproval, Snapshot};
use airlink_raop::access::ApprovalAnswer;
use eframe::egui::{self, Color32, RichText};
use std::time::Instant;

pub fn pending(ui: &mut egui::Ui, s: &Snapshot, src: &dyn Source) {
    // Only the first request is shown in full (it is also the one the keys
    // answer); the rest wait their turn. No scroll area: the banner must never
    // clip its own buttons.
    if let Some(a) = s.approvals.first() {
        one(ui, a, src);
    }
    if s.approvals.len() > 1 {
        ui.weak(format!("+{} more request(s) waiting", s.approvals.len() - 1));
    }
    // Same keys as the in-game prompt, applied to the first pending request.
    if let Some(a) = s.approvals.first() {
        let k = ui.input(|i| {
            [(egui::Key::Y, ApprovalAnswer::Once), (egui::Key::A, ApprovalAnswer::Always), (egui::Key::N, ApprovalAnswer::Deny), (egui::Key::B, ApprovalAnswer::Block)]
                .into_iter()
                .find(|(k, _)| i.key_pressed(*k))
        });
        if let Some((_, ans)) = k {
            if !ui.memory(|m| m.focused().is_some()) {
                src.cmd(Cmd::Answer { req_id: a.req_id, answer: ans });
            }
        }
    }
}

fn one(ui: &mut egui::Ui, a: &PendingApproval, src: &dyn Source) {
    let accent = if a.recommend_block { Color32::from_rgb(240, 100, 100) } else { Color32::from_rgb(240, 200, 90) };
    egui::Frame::new().fill(accent.gamma_multiply(0.18)).stroke(egui::Stroke::new(2.0, accent)).corner_radius(6.0).inner_margin(10.0).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let left = a.deadline.saturating_duration_since(Instant::now());
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} wants to stream to this PC", a.label)).size(17.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(format!("{:.0} s left", left.as_secs_f32().ceil())).monospace().color(accent).strong());
            });
        });
        ui.horizontal(|ui| {
            let answer = |ui: &mut egui::Ui, text: &str, ans: ApprovalAnswer, key: &str, col: Option<Color32>| {
                let mut b = egui::Button::new(RichText::new(format!("{text} ({key})")).strong());
                if let Some(c) = col {
                    b = b.fill(c.gamma_multiply(0.45));
                }
                if ui.add(b).clicked() {
                    src.cmd(Cmd::Answer { req_id: a.req_id, answer: ans });
                }
            };
            answer(ui, "Allow once", ApprovalAnswer::Once, "Y", Some(Color32::from_rgb(70, 170, 100)));
            answer(ui, "Always", ApprovalAnswer::Always, "A", Some(Color32::from_rgb(70, 130, 200)));
            answer(ui, "Deny", ApprovalAnswer::Deny, "N", None);
            answer(ui, "Block", ApprovalAnswer::Block, "B", Some(Color32::from_rgb(200, 70, 70)));
        });
        let mut who = format!("IP {}", a.ip);
        if let Some(m) = &a.mac {
            who += &format!("   MAC {m}");
        }
        if let Some(h) = &a.host {
            who += &format!("   host {h}");
        }
        ui.label(RichText::new(who).monospace());
        if a.denials > 0 {
            ui.label(format!("Denied {} time(s) before", a.denials));
        }
        if a.recommend_block {
            ui.colored_label(accent, "Repeated attempts: blocking is recommended.");
        }
        let frac = if a.total.is_zero() { 0.0 } else { (left.as_secs_f32() / a.total.as_secs_f32()).clamp(0.0, 1.0) };
        ui.add(egui::ProgressBar::new(frac).desired_height(6.0).fill(accent));
    });
}

pub fn access_summary(ui: &mut egui::Ui, s: &Snapshot) {
    ui.heading("Access");
    let a = &s.access;
    ui.horizontal_wrapped(|ui| {
        ui.weak("Mode:");
        ui.label(if a.mode.is_empty() { "-" } else { &a.mode });
        ui.weak("Password:");
        ui.label(if a.password { "yes" } else { "no" });
        ui.weak("Allowed:");
        ui.label(a.allowed.to_string());
        ui.weak("Blocked:");
        ui.label(a.blocked.to_string());
    });
    if a.recent.is_empty() {
        ui.weak("No recent attempts");
        return;
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::Grid::new("attempts").num_columns(4).striped(true).show(ui, |ui| {
            for t in a.recent.iter().take(8) {
                ui.monospace(&t.time);
                ui.label(&t.label);
                ui.monospace(t.ip.to_string());
                ui.label(&t.result);
                ui.end_row();
            }
        });
    });
}
