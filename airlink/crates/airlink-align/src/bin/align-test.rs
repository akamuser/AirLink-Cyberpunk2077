//! Offline runner: feeds every case in `tests/aligner/` through the streaming
//! API in 352-frame chunks and compares with `truth.json`.
//!
//! Usage: `align-test [--trace] [case_dir ...]`  (default: every dir under `tests/aligner`)

use airlink_align::{AlignOptions, Aligner, State, lrc, wavio};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn jfind<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\"");
    let i = s.find(&pat)? + pat.len();
    let rest = s[i..].trim_start().strip_prefix(':')?.trim_start();
    let end = if let Some(r) = rest.strip_prefix('"') { r.find('"').map(|e| e + 2)? } else { rest.find([',', '}'])? };
    Some(rest[..end].trim())
}
fn jnum(s: &str, k: &str) -> Option<f64> {
    jfind(s, k)?.parse().ok()
}
fn jstr(s: &str, k: &str) -> Option<String> {
    Some(jfind(s, k)?.trim_matches('"').to_string())
}

struct Truth {
    offset: f64,
    tempo: f64,
    offset_end: Option<f64>,
    edit_at: Option<f64>,
    expect_synced: bool,
    tempo_hint: bool,
    exp_dur: Option<u64>,
    lrc_dur: Option<u64>,
    true_candidate: i64,
    note: String,
    pos0: Option<f64>,
}

fn load_truth(p: &Path) -> Truth {
    let s = fs::read_to_string(p).unwrap_or_default();
    Truth {
        offset: jnum(&s, "offset_ms").unwrap_or(0.0),
        tempo: jnum(&s, "tempo").unwrap_or(1.0),
        offset_end: jnum(&s, "offset_end_ms"),
        edit_at: jnum(&s, "edit_at_ms"),
        expect_synced: jstr(&s, "expect").as_deref() != Some("not_confident"),
        tempo_hint: jfind(&s, "tempo_hint") == Some("true"),
        exp_dur: jnum(&s, "expected_duration_ms").map(|v| v as u64),
        lrc_dur: jnum(&s, "lyrics_duration_ms").map(|v| v as u64),
        true_candidate: jnum(&s, "true_candidate").map(|v| v as i64).unwrap_or(-1),
        note: jstr(&s, "note").unwrap_or_default(),
        pos0: jnum(&s, "source_pos_start_ms"),
    }
}

/// Mean |estimated - true| mapping error over the lines in `[lo, hi)` (true audio ms).
fn map_error(lines: &[(i64, String)], t: &Truth, off: f64, tempo: f64, est_off: f64, est_tempo: f64, lo: f64, hi: f64, after_edit: bool) -> Option<f64> {
    let (mut sum, mut n) = (0.0, 0);
    for (ms, text) in lines {
        if text.trim().is_empty() {
            continue;
        }
        let truth_t = *ms as f64 * tempo + off;
        // Edited cases: lines after the cut sit at offset_end; lines inside the cut are gone.
        if let (Some(oe), Some(cut)) = (t.offset_end, t.edit_at) {
            let pre = *ms as f64 * tempo + t.offset;
            let cut_end = cut + 20_000.0;
            if pre >= cut && pre < cut_end {
                continue;
            }
            let (tt, is_after) = if pre >= cut_end { (*ms as f64 * tempo + oe, true) } else { (pre, false) };
            if is_after != after_edit || tt < lo || tt >= hi {
                continue;
            }
            sum += ((*ms as f64 * est_tempo + est_off) - tt).abs();
            n += 1;
            continue;
        }
        if truth_t < lo || truth_t >= hi {
            continue;
        }
        sum += ((*ms as f64 * est_tempo + est_off) - truth_t).abs();
        n += 1;
    }
    if n == 0 { None } else { Some(sum / n as f64) }
}

struct Row {
    name: String,
    pass: bool,
    err_lock: Option<f64>,
    err_final: Option<f64>,
    lock_s: Option<f64>,
    lock_after_vox_s: Option<f64>,
    conf: f32,
    state: String,
    tempo: f32,
    offset: i64,
    wrong_conf_s: f64,
    ever_synced: bool,
    cand: String,
    xrt: f64,
    max_call_ms: f64,
    expect_synced: bool,
    audio_s: f64,
    reason: String,
}

fn run_case(dir: &Path, trace: bool, use_pos: bool) -> Option<Row> {
    let wav = wavio::read(&dir.join("audio.wav")).ok()?;
    let lines = lrc::parse(&fs::read_to_string(dir.join("lyrics.lrc")).ok()?);
    let mut t = load_truth(&dir.join("truth.json"));
    let pos0 = if use_pos { t.pos0 } else { None };
    if let Some(p) = pos0 {
        t.offset += p; // truth moves from the file clock to the song clock
    }
    let decoy = fs::read_to_string(dir.join("decoy.lrc")).map(|s| lrc::parse(&s)).unwrap_or_default();
    let opts = AlignOptions {
        tempo_hint: t.tempo_hint,
        expected_duration_ms: t.exp_dur,
        lyrics_duration_ms: t.lrc_dur,
        ..Default::default()
    };
    let mut al = Aligner::new(&lines, opts);
    let ch = wav.channels as usize;
    let chunk = 352 * ch;
    let dur_ms = (wav.samples.len() / ch) as f64 / wav.rate as f64 * 1000.0;
    let first_true_ms = lines.iter().find(|l| !l.1.trim().is_empty()).map(|l| l.0 as f64 * t.tempo + t.offset);

    let mut lock_s = None;
    let mut err_lock = None;
    let mut wrong = 0.0f64;
    let mut ever_synced = false;
    let mut total = std::time::Duration::ZERO;
    let mut max_call = 0.0f64;
    let mut pos = 0usize;
    let mut next_trace = 0.0;
    while pos < wav.samples.len() {
        let end = (pos + chunk).min(wav.samples.len());
        let t0 = Instant::now();
        let sp = pos0.map(|p0| (p0 + (pos / ch) as f64 / wav.rate as f64 * 1000.0) as i64);
        al.push_audio_i16(&wav.samples[pos..end], wav.rate, wav.channels, sp);
        let dt = t0.elapsed();
        total += dt;
        max_call = max_call.max(dt.as_secs_f64() * 1000.0);
        pos = end;
        let at_ms = (pos / ch) as f64 / wav.rate as f64 * 1000.0;
        let e = al.estimate();
        if e.state == State::Synced {
            ever_synced = true;
            let after = t.edit_at.is_some_and(|c| at_ms > c + 20_000.0);
            let (off, hi) = if after { (t.offset_end.unwrap_or(t.offset), dur_ms) } else { (t.offset, t.edit_at.unwrap_or(dur_ms)) };
            let err = map_error(&lines, &t, off, t.tempo, e.offset_ms as f64, e.tempo as f64, 0.0, hi, after);
            if lock_s.is_none() {
                lock_s = Some(at_ms / 1000.0);
                err_lock = err;
            }
            if err.is_some_and(|x| x > 500.0) && !(t.edit_at.is_some() && at_ms < t.edit_at.unwrap_or(0.0) + 60_000.0) {
                wrong += 352.0 / wav.rate as f64;
            }
        }
        if trace && at_ms >= next_trace {
            next_trace += 5000.0;
            let d = al.debug_curves();
            println!(
                "  t={:6.1}s state={:?} off={} tempo={:.3} conf={:.2} start={:?} fit(r,r2,rise,n)=({:.2},{:.2},{:.3},{}) pconf={:.2}",
                at_ms / 1000.0, e.state, e.offset_ms, e.tempo, e.confidence, e.audio_start_ms,
                d.last_fit.0, d.last_fit.1, d.last_fit.2, d.last_fit.3, d.correlation_conf
            );
        }
    }
    let e = al.estimate();
    if trace {
        let d = al.debug_curves();
        let m: Vec<String> = d.measured.iter().step_by(10).map(|v| format!("{v:.1}")).collect();
        let x: Vec<String> = d.expected.iter().step_by(10).map(|v| format!("{v:.0}")).collect();
        println!("  measured(last 30s, 0.5s step): {}", m.join(" "));
        println!("  expected                     : {}", x.join(" "));
        let best = d.correlation.iter().cloned().fold((0.0f32, -9.0f32), |a, b| if b.1 > a.1 { b } else { a });
        println!("  last profile best: offset {:.0} r {:.3} conf {:.2} voice_frac {:.2} fit(r,r2,rise,lines)={:?}", best.0, best.1, d.correlation_conf, d.voice_fraction, d.last_fit);
    }
    let hi = dur_ms;
    let (fin_off, lo) = match (t.offset_end, t.edit_at) {
        (Some(o), Some(c)) => (o, c + 1.0),
        _ => (t.offset, 0.0),
    };
    let err_final = map_error(&lines, &t, fin_off, t.tempo, e.offset_ms as f64, e.tempo as f64, lo, hi, t.offset_end.is_some());

    // Candidate selection: [lyrics, decoy].
    let mut cand = String::from("-");
    if t.true_candidate >= 0 && !decoy.is_empty() {
        let r = al.score_candidates(&[&lines, &decoy]);
        let best = if r[0].3 >= r[1].3 { 0 } else { 1 };
        cand = format!("{} ({:.2}/{:.2}) {}", best, r[0].3, r[1].3, if best == t.true_candidate { "ok" } else { "WRONG" });
    }
    let err_ok = if t.edit_at.is_some() {
        err_lock.is_some_and(|x| x <= 150.0) && err_final.is_some_and(|x| x <= 150.0)
    } else {
        err_final.is_some_and(|x| x <= 150.0)
    };
    let pass = if t.expect_synced { e.state == State::Synced && err_ok } else { !ever_synced && e.state != State::Synced };
    let mut name = dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    if t.pos0.is_some() {
        name.push_str(if use_pos { "+pos" } else { "-nopos" });
    }
    let _ = &t.note;
    Some(Row {
        name,
        pass,
        err_lock,
        err_final,
        lock_s,
        lock_after_vox_s: lock_s.zip(first_true_ms).map(|(l, f)| l - f / 1000.0),
        conf: e.confidence,
        state: format!("{:?}", e.state),
        tempo: e.tempo,
        offset: e.offset_ms,
        wrong_conf_s: wrong,
        ever_synced,
        cand,
        xrt: dur_ms / 1000.0 / total.as_secs_f64().max(1e-9),
        max_call_ms: max_call,
        expect_synced: t.expect_synced,
        audio_s: dur_ms / 1000.0,
        reason: e.reason.to_string(),
    })
}

fn f(v: Option<f64>, w: usize) -> String {
    match v {
        Some(x) => format!("{x:>w$.0}"),
        None => format!("{:>w$}", "-"),
    }
}

fn main() {
    let mut trace = false;
    let mut dirs: Vec<PathBuf> = Vec::new();
    for a in std::env::args().skip(1) {
        if a == "--trace" {
            trace = true;
        } else {
            dirs.push(PathBuf::from(a));
        }
    }
    if dirs.is_empty() {
        let root = PathBuf::from("tests/aligner");
        if let Ok(rd) = fs::read_dir(&root) {
            dirs = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("audio.wav").exists()).collect();
        }
        dirs.sort();
    }
    if dirs.is_empty() {
        eprintln!("no cases found (run align-gen first, from the workspace root)");
        std::process::exit(2);
    }
    let mut rows = Vec::new();
    for d in &dirs {
        if trace {
            println!("== {}", d.display());
        }
        let has_pos = fs::read_to_string(d.join("truth.json")).is_ok_and(|s| jnum(&s, "source_pos_start_ms").is_some());
        let variants: &[bool] = if has_pos { &[true, false] } else { &[false] };
        for &up in variants {
            match run_case(d, trace, up) {
                Some(r) => rows.push(r),
                None => eprintln!("skip {}: cannot load", d.display()),
            }
        }
    }
    println!(
        "{:<20} {:>4} {:>8} {:>8} {:>7} {:>7} {:>5} {:>7} {:>7} {:>5} {:>8} {:>6} {:>6}  {}",
        "case", "ok", "errLock", "errFinal", "lock_s", "afterV", "conf", "state", "offset", "tempo", "wrong_s", "xRT", "maxms", "candidates"
    );
    for r in &rows {
        println!(
            "{:<20} {:>4} {} {} {} {} {:>5.2} {:>7} {:>7} {:>5.3} {:>8.1} {:>6.0} {:>6.1}  {} {}",
            r.name,
            if r.pass { "PASS" } else { "FAIL" },
            f(r.err_lock, 8),
            f(r.err_final, 8),
            f(r.lock_s, 7),
            f(r.lock_after_vox_s, 7),
            r.conf,
            r.state,
            r.offset,
            r.tempo,
            r.wrong_conf_s,
            r.xrt,
            r.max_call_ms,
            r.cand,
            if r.state == "Unsure" || r.state == "Instrumental" { r.reason.clone() } else { String::new() },
        );
    }
    let synced: Vec<&Row> = rows.iter().filter(|r| r.expect_synced).collect();
    let within = synced.iter().filter(|r| r.pass).count();
    let neg: Vec<&Row> = rows.iter().filter(|r| !r.expect_synced).collect();
    let neg_ok = neg.iter().filter(|r| !r.ever_synced).count();
    let tot_audio: f64 = rows.iter().map(|r| r.audio_s).sum();
    println!(
        "\nsummary: {}/{} synced-expected cases within 150 ms ({:.0}%), {}/{} negative cases never confident; {:.0} s of audio",
        within,
        synced.len(),
        100.0 * within as f64 / synced.len().max(1) as f64,
        neg_ok,
        neg.len(),
        tot_audio
    );
    if rows.iter().any(|r| !r.pass) {
        std::process::exit(1);
    }
}
