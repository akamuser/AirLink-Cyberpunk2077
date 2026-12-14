//! Diagnostic: how well does each feature correlate with the true expected curve?
//! Usage: features <case_dir>
use airlink_align::{dsp::Frontend, expected, lrc, wavio};
use std::path::PathBuf;

fn pearson(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len()) as f64;
    let (ma, mb) = (a.iter().map(|&x| x as f64).sum::<f64>() / n, b.iter().map(|&x| x as f64).sum::<f64>() / n);
    let (mut sab, mut saa, mut sbb) = (0.0, 0.0, 0.0);
    for i in 0..n as usize {
        let (x, y) = (a[i] as f64 - ma, b[i] as f64 - mb);
        sab += x * y;
        saa += x * x;
        sbb += y * y;
    }
    sab / (saa * sbb).sqrt().max(1e-12)
}

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).expect("case dir"));
    let w = wavio::read(&dir.join("audio.wav")).unwrap();
    let lines = lrc::parse(&std::fs::read_to_string(dir.join("lyrics.lrc")).unwrap());
    let truth = std::fs::read_to_string(dir.join("truth.json")).unwrap();
    let off: f64 = truth.split("\"offset_ms\":").nth(1).unwrap().split(',').next().unwrap().trim().parse().unwrap();
    let mut fe = Frontend::new();
    let mut f = Vec::new();
    for c in w.samples.chunks(704) {
        fe.push_with(c.len(), |i| c[i] as f32 / 32768.0, w.rate, w.channels, |b| f.push(b));
    }
    let iv = expected::intervals(&lines, expected::LINE_CAP_MS);
    let e = expected::render(&iv, 1.0, off, 0.0, f.len());
    let col = |g: &dyn Fn(&airlink_align::dsp::BinFeature) -> f32| f.iter().map(g).collect::<Vec<f32>>();
    if let Some(out) = std::env::args().nth(2) {
        let mut t = String::new();
        for (i, b) in f.iter().enumerate() {
            t.push_str(&format!("{},{},{},{},{}\n", b.level_db, b.centre_db, b.centre_frac, b.flux, e[i]));
        }
        std::fs::write(out, t).unwrap();
    }
    let mut vc = airlink_align::aligner::VoiceCurve::default();
    let v0: Vec<f32> = f.iter().map(|b| vc.push(b)).collect();
    let v: Vec<f32> = (0..v0.len()).map(|i| { let lo = i.saturating_sub(3); let hi = (i + 4).min(v0.len()); v0[lo..hi].iter().sum::<f32>() / (hi - lo) as f32 }).collect();
    println!("voice curve  r = {:+.3}", pearson(&v, &e));
    let mut px = airlink_align::corr::Prefix::new();
    px.fill(0.0, v.iter().copied());
    for (nm, c) in [("truth", off), ("zero", 0.0), ("-34s", -34000.0)] {
        let r = airlink_align::corr::search(&px, &iv, &airlink_align::corr::SearchSpec { center_ms: c, range_ms: if nm == "-34s" { 12000.0 } else { 15000.0 }, tempo_range: None, fixed_tempo: 1.0 });
        println!("search around {nm}: off {:.0} r {:.3} r2 {:.3} conf {:.2} rise {:.3} rise_n {:.2} lines {}", r.offset_ms, r.r, r.score2, r.conf, r.rise, r.rise_n, r.lines);
        let (rt, n) = px.edge_score(&iv, 1.0, off, 8.0);
        println!("   at true offset: rise {:.3} rise_n {:.2} lines {n}", rt, rt / px.std());
    }
    // wide scan
    let mut pts: Vec<(f64, f64, f64)> = Vec::new();
    let mut b = -48000.0;
    while b <= 30000.0 {
        pts.push((b, px.pearson(&iv, 1.0, b).0, px.edge_score(&iv, 1.0, b, 8.0).0));
        b += 100.0;
    }
    let mut peaks: Vec<(f64, f64, f64)> = (1..pts.len() - 1).filter(|&i| pts[i].1 >= pts[i - 1].1 && pts[i].1 >= pts[i + 1].1).map(|i| pts[i]).collect();
    peaks.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
    println!("top pearson peaks (offset, r, rise): {:?}", &peaks[..peaks.len().min(6)].iter().map(|p| (p.0 as i64, (p.1 * 1000.0).round() / 1000.0, (p.2 * 1000.0).round() / 1000.0)).collect::<Vec<_>>());
    let mut ed = pts.clone();
    ed.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap());
    println!("top edge (offset, r, rise): {:?}", &ed[..6].iter().map(|p| (p.0 as i64, (p.1 * 1000.0).round() / 1000.0, (p.2 * 1000.0).round() / 1000.0)).collect::<Vec<_>>());
    {
        let n = pts.len() as f64;
        let stat = |f: &dyn Fn(&(f64, f64, f64)) -> f64| {
            let m = pts.iter().map(f).sum::<f64>() / n;
            let sd = (pts.iter().map(|p| (f(p) - m).powi(2)).sum::<f64>() / n).sqrt();
            (m, sd)
        };
        let (mr, sr) = stat(&|p| p.1);
        let (me, se) = stat(&|p| p.2);
        let sc: Vec<(f64, f64, f64, f64)> = pts.iter().map(|p| (p.0, (p.1 - mr) / sr, (p.2 - me) / se, (p.1 - mr) / sr + (p.2 - me) / se)).collect();
        let mut pk: Vec<_> = (1..sc.len() - 1).filter(|&i| sc[i].3 >= sc[i - 1].3 && sc[i].3 >= sc[i + 1].3).map(|i| sc[i]).collect();
        pk.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap());
        println!("top combined (offset, zr, ze, sum): {:?}", pk.iter().take(5).map(|p| (p.0 as i64, (p.1 * 10.0).round() / 10.0, (p.2 * 10.0).round() / 10.0, (p.3 * 10.0).round() / 10.0)).collect::<Vec<_>>());
    }
    for (name, v) in [
        ("level_db", col(&|b| b.level_db)),
        ("centre_db", col(&|b| b.centre_db)),
        ("centre_frac", col(&|b| b.centre_frac)),
        ("flux", col(&|b| b.flux)),
    ] {
        println!("{name:12} r = {:+.3}", pearson(&v, &e));
    }
}
