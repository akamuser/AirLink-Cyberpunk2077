//! Aligner graph: offset over time (colour = state), confidence below, and
//! optionally the measured vs expected curves. Drawn with the egui painter.

use super::App;
use crate::gate::{fmt_offset, HIGH_CONFIDENCE};
use crate::state::{GraphPt, Snapshot};
use eframe::egui::{self, pos2, Color32, Pos2, Rect, Shape, Stroke};

fn state_color(st: u8) -> Color32 {
    match st {
        0 => Color32::from_rgb(240, 200, 90),
        1 => Color32::from_rgb(110, 210, 130),
        2 => Color32::from_rgb(240, 100, 100),
        _ => Color32::from_rgb(190, 150, 230),
    }
}

fn state_name(st: u8) -> &'static str {
    match st {
        0 => "guessing",
        1 => "synced",
        2 => "unsure",
        _ => "instrumental",
    }
}

pub fn graph_panel(ui: &mut egui::Ui, s: &Snapshot, app: &mut App) {
    ui.heading("Aligner");
    ui.horizontal_wrapped(|ui| {
        for st in 0..4u8 {
            ui.colored_label(state_color(st), format!("\u{25CF} {}", state_name(st)));
        }
        ui.weak("(dim = not shown in game)");
        ui.checkbox(&mut app.show_curves, "Curves");
    });
    let g: &[GraphPt] = &s.graph;
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 150.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, Color32::from_gray(22));
    if g.len() < 2 {
        p.text(rect.center(), egui::Align2::CENTER_CENTER, "no measurements yet", egui::FontId::proportional(13.0), Color32::GRAY);
    } else {
        let (t0, t1) = (g[0].t_s, g[g.len() - 1].t_s.max(g[0].t_s + 1.0));
        let (mut lo, mut hi) = (f32::MAX, f32::MIN);
        for q in g {
            lo = lo.min(q.offset_ms);
            hi = hi.max(q.offset_ms);
        }
        let mid = (lo + hi) / 2.0;
        let half = ((hi - lo) / 2.0 * 1.2).max(250.0);
        let (ylo, yhi) = (mid - half, mid + half);

        let plot = Rect::from_min_max(rect.min + egui::vec2(52.0, 6.0), rect.max - egui::vec2(6.0, 6.0));
        let offs = Rect::from_min_max(plot.min, pos2(plot.max.x, plot.min.y + plot.height() * 0.68));
        let conf = Rect::from_min_max(pos2(plot.min.x, plot.min.y + plot.height() * 0.76), plot.max);
        let x = |t: f32| plot.min.x + (t - t0) / (t1 - t0) * plot.width();
        let yo = |v: f32| offs.max.y - (v - ylo) / (yhi - ylo) * offs.height();
        let yc = |c: f32| conf.max.y - c.clamp(0.0, 1.0) * conf.height();

        p.rect_filled(conf, 2.0, Color32::from_gray(28));
        let grid = Stroke::new(1.0, Color32::from_gray(50));
        p.line_segment([pos2(plot.min.x, yo(mid)), pos2(plot.max.x, yo(mid))], grid);
        let thr = yc(HIGH_CONFIDENCE);
        p.line_segment([pos2(conf.min.x, thr), pos2(conf.max.x, thr)], grid);
        let f = egui::FontId::monospace(10.0);
        p.text(pos2(rect.min.x + 4.0, offs.min.y), egui::Align2::LEFT_TOP, fmt_offset(yhi as i64), f.clone(), Color32::GRAY);
        p.text(pos2(rect.min.x + 4.0, offs.max.y), egui::Align2::LEFT_BOTTOM, fmt_offset(ylo as i64), f.clone(), Color32::GRAY);
        p.text(pos2(rect.min.x + 4.0, conf.min.y), egui::Align2::LEFT_TOP, "conf 1.0", f.clone(), Color32::GRAY);
        p.text(pos2(rect.min.x + 4.0, conf.max.y), egui::Align2::LEFT_BOTTOM, "0", f, Color32::GRAY);

        let dim = |c: Color32, shown: bool| if shown { c } else { c.gamma_multiply(0.4) };
        for pair in g.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let col = dim(state_color(b.state), b.shown);
            p.line_segment([pos2(x(a.t_s), yo(a.offset_ms)), pos2(x(b.t_s), yo(b.offset_ms))], Stroke::new(2.0, col));
            p.line_segment([pos2(x(a.t_s), yc(a.conf)), pos2(x(b.t_s), yc(b.conf))], Stroke::new(1.5, col));
        }
        if let Some(l) = g.last() {
            p.circle_filled(pos2(x(l.t_s), yo(l.offset_ms)), 3.5, state_color(l.state));
        }
        if let Some(pos) = resp.hover_pos().filter(|q| plot.contains(*q)) {
            let t = t0 + (pos.x - plot.min.x) / plot.width() * (t1 - t0);
            if let Some(q) = g.iter().min_by(|a, b| (a.t_s - t).abs().total_cmp(&(b.t_s - t).abs())) {
                p.vline(x(q.t_s), plot.y_range(), Stroke::new(1.0, Color32::from_gray(110)));
                resp.on_hover_text(format!("t {:.1} s  offset {}  conf {:.2}  {}{}", q.t_s, fmt_offset(q.offset_ms as i64), q.conf, state_name(q.state), if q.shown { "" } else { " (hidden)" }));
            }
        }
    }

    if app.show_curves {
        if let Some(c) = &s.curves {
            ui.add_space(4.0);
            ui.weak(format!("Measured vs expected onset curves (hop {} ms, confidence {:.2})", c.hop_ms, c.conf));
            let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 70.0), egui::Sense::hover());
            let p = ui.painter_at(rect);
            p.rect_filled(rect, 4.0, Color32::from_gray(22));
            let line = |v: &[f32], col: Color32, up: bool| {
                if v.len() < 2 {
                    return;
                }
                let mx = v.iter().cloned().fold(1e-6_f32, f32::max);
                let pts: Vec<Pos2> = v
                    .iter()
                    .enumerate()
                    .map(|(i, y)| {
                        let fx = rect.min.x + i as f32 / (v.len() - 1) as f32 * rect.width();
                        let h = (y / mx).clamp(0.0, 1.0) * (rect.height() / 2.0 - 4.0);
                        let base = if up { rect.center().y - 2.0 } else { rect.center().y + 2.0 };
                        pos2(fx, if up { base - h } else { base + h })
                    })
                    .collect();
                p.add(Shape::line(pts, Stroke::new(1.2, col)));
            };
            line(&c.measured, Color32::from_rgb(130, 190, 240), true);
            line(&c.expected, Color32::from_rgb(240, 160, 90), false);
            p.text(rect.min + egui::vec2(4.0, 2.0), egui::Align2::LEFT_TOP, "measured", egui::FontId::monospace(10.0), Color32::from_rgb(130, 190, 240));
            p.text(rect.min + egui::vec2(4.0, rect.height() - 2.0), egui::Align2::LEFT_BOTTOM, "expected", egui::FontId::monospace(10.0), Color32::from_rgb(240, 160, 90));
        }
    }
}
