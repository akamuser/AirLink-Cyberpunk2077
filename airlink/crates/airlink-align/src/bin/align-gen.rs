//! Generates the synthetic test cases into `tests/aligner/<case>/`.
//! Usage: `align-gen [out_dir [seed_shift]]` (default `tests/aligner`; a seed shift makes a fresh set
//! of the same cases, handy as a held-out check after tuning).

use airlink_align::{lrc, synth, wavio};
use std::fs;
use std::path::{Path, PathBuf};

struct Case {
    name: &'static str,
    note: &'static str,
    spec: synth::Spec,
    lrc: Vec<(i64, String)>,
    tempo_hint: bool,
    durations: bool,
    expect: &'static str,
    offset_end: Option<i64>,
    edit_at_ms: Option<i64>,
}

fn main() {
    let out: PathBuf = std::env::args().nth(1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("tests/aligner"));
    let sa: u64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let l1 = synth::make_lyrics(11 + sa, 12_000);
    let decoy = synth::make_lyrics_styled(97 + sa, 9_000, 1);
    let mk = |seed: u64| synth::Spec::base(l1.clone(), seed + sa);
    let mut cases: Vec<Case> = Vec::new();
    let l1c = l1.clone();
    let add = |cases: &mut Vec<Case>, name: &'static str, note: &'static str, spec: synth::Spec| {
        cases.push(Case {
            name,
            note,
            lrc: l1c.clone(),
            spec,
            tempo_hint: false,
            durations: false,
            expect: "synced",
            offset_end: None,
            edit_at_ms: None,
        });
    };
    add(&mut cases, "basic", "no shift", mk(1));
    {
        let mut s = mk(2);
        s.offset_ms = 5000;
        s.bed_start_ms = 5000;
        s.secs = 135.0;
        add(&mut cases, "silent_intro5", "5 s of digital silence before the music", s);
    }
    {
        let mut s = mk(3);
        s.offset_ms = 12_000;
        s.secs = 142.0;
        add(&mut cases, "long_intro12", "12 s longer instrumental intro than the LRC version", s);
    }
    {
        let mut s = mk(4);
        s.offset_ms = -8000;
        s.secs = 122.0;
        add(&mut cases, "trimmed_intro", "8 s shorter intro than the LRC version (negative offset)", s);
    }
    {
        let mut s = mk(5);
        s.offset_ms = 8000;
        s.bed_start_ms = 7000;
        s.spoken = Some((0, 6000));
        s.secs = 138.0;
        add(&mut cases, "spoken_intro", "6 s spoken, voice-like intro without music, then the song", s);
    }
    {
        // A longer song (two halves) so that there is plenty of audio after the cut.
        let mut long = l1.clone();
        long.extend(synth::make_lyrics(21 + sa, 128_000));
        let mut s = synth::Spec::base(long.clone(), 6 + sa);
        s.offset_ms = 3000;
        s.secs = 250.0;
        s.cut = Some((70_000, 90_000));
        add(&mut cases, "radio_edit", "20 s cut at audio 70 s: offset 3000 before, -17000 after", s);
        let c = cases.last_mut().unwrap();
        c.lrc = long;
        c.offset_end = Some(-17_000);
        c.edit_at_ms = Some(70_000);
    }
    {
        let mut s = mk(7);
        s.tempo = 1.0 / 1.15;
        s.offset_ms = 2000;
        s.secs = 125.0;
        add(&mut cases, "speedup_1.15", "sped up x1.15 (tempo factor 0.8696), tempo_hint", s);
        cases.last_mut().unwrap().tempo_hint = true;
    }
    {
        let mut s = mk(8);
        s.tempo = 1.0 / 0.85;
        s.offset_ms = 1000;
        s.secs = 165.0;
        add(&mut cases, "slow_0.85", "slowed x0.85 (tempo factor 1.1765), tempo_hint", s);
        cases.last_mut().unwrap().tempo_hint = true;
    }
    {
        let mut s = mk(9);
        s.tempo = 1.0 / 1.15;
        s.offset_ms = 3500;
        s.secs = 125.0;
        add(&mut cases, "speedup_dur", "sped up x1.15, found through duration ratio only (no hint)", s);
        cases.last_mut().unwrap().durations = true;
    }
    {
        let mut s = mk(10);
        s.offset_ms = 4000;
        s.gain_db = -34.0;
        s.quiet = Some((50_000, 75_000, -18.0));
        s.secs = 135.0;
        add(&mut cases, "quiet", "whole mix at about -40 dBFS, one passage 18 dB quieter", s);
    }
    {
        let mut s = mk(12);
        s.voice = false;
        s.offset_ms = 2000;
        add(&mut cases, "instrumental", "no voice at all, lyrics supplied: must not be confident", s);
        cases.last_mut().unwrap().expect = "not_confident";
    }
    {
        let mut s = mk(13);
        s.offset_ms = 2000;
        add(&mut cases, "wrong_lyrics", "sung lyrics differ from the LRC supplied: must end Unsure", s);
        let c = cases.last_mut().unwrap();
        c.lrc = decoy.clone();
        c.expect = "not_confident";
    }
    {
        let mut s = mk(14);
        s.offset_ms = 2500;
        add(&mut cases, "wrong_lyrics_tempo", "as wrong_lyrics but tempo search enabled", s);
        let c = cases.last_mut().unwrap();
        c.lrc = decoy.clone();
        c.expect = "not_confident";
        c.tempo_hint = true;
    }
    {
        let mut s = mk(15);
        s.rate = 48000;
        s.offset_ms = 3200;
        add(&mut cases, "rate48k", "48 kHz source, +3.2 s", s);
    }
    {
        let mut s = mk(16);
        s.rate = 48000;
        s.offset_ms = 27_000;
        s.secs = 160.0;
        add(&mut cases, "long_intro27", "27 s offset: outside the +-15 s window, needs the widened search", s);
    }

    for c in cases {
        let dir = out.join(c.name);
        fs::create_dir_all(&dir).expect("mkdir");
        let audio = synth::render(&c.spec);
        let w = wavio::Wav { samples: synth::to_i16(&audio), rate: c.spec.rate, channels: 2 };
        wavio::write(&dir.join("audio.wav"), &w).expect("wav");
        fs::write(dir.join("lyrics.lrc"), lrc::format(&c.lrc)).expect("lrc");
        fs::write(dir.join("decoy.lrc"), lrc::format(if c.expect == "synced" { &decoy } else { &l1 })).expect("decoy");
        let mut j = format!(
            "{{ \"offset_ms\": {}, \"tempo\": {:.5}, \"note\": \"{}\", \"expect\": \"{}\", \"tempo_hint\": {}",
            c.spec.offset_ms, c.spec.tempo, c.note, c.expect, c.tempo_hint
        );
        if c.durations {
            j.push_str(&format!(
                ", \"expected_duration_ms\": {}, \"lyrics_duration_ms\": 130000",
                (c.spec.secs * 1000.0) as i64
            ));
        }
        if let (Some(o), Some(e)) = (c.offset_end, c.edit_at_ms) {
            j.push_str(&format!(", \"offset_end_ms\": {o}, \"edit_at_ms\": {e}"));
        }
        let tc = match (c.expect, c.name.starts_with("wrong_lyrics")) {
            ("synced", _) => 0,
            (_, true) => 1,
            _ => -1,
        };
        j.push_str(&format!(", \"true_candidate\": {tc} }}\n"));
        fs::write(dir.join("truth.json"), j).expect("truth");
        println!("wrote {}", Path::new(&dir).display());
    }
}
