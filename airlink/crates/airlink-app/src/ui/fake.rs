//! A scripted `Source` for the demo (`examples/ui_demo.rs`): no engine, fake
//! snapshots on a 70 s loop (lookup, synced lyrics with a growing graph, a
//! pending approval, search hits, unsure, no lyrics).

use super::Source;
use crate::gate::{AlignKind, StatusKind, Timing};
use crate::state::*;
use airlink_raop::access::{ApprovalAnswer, Attempt};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const LINES: [&str; 8] = [
    "Neon rain on the overpass tonight",
    "Chrome and static in the city light",
    "Hold the line, don't let the signal fade",
    "Every heartbeat is a trade",
    "Wake me up when the skyline burns",
    "Every road is a wire that turns",
    "Take me down to the Afterlife",
    "Leave the ghosts, keep the knife",
];
const LOOP_S: f32 = 70.0;
const DURATION_MS: i64 = 254_000;

#[derive(Default)]
struct Ctl {
    follow_set: Option<Follow>,
    pc_sel: Option<String>,
    manual: i32,
    playout: i32,
    hidden: bool,
    answered_at: Option<f32>,
    search_started: Option<Instant>,
    picked: Option<String>,
    log: Vec<String>,
}

pub struct FakeSource {
    shared: Arc<Mutex<Arc<Snapshot>>>,
    ctl: Arc<Mutex<Ctl>>,
    repaint: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl FakeSource {
    /// `start_s`: where in the 70 s script to begin (to look at a given state).
    pub fn new(start_s: f32) -> Arc<Self> {
        let shared = Arc::new(Mutex::new(Arc::new(Snapshot::new())));
        let ctl: Arc<Mutex<Ctl>> = Arc::default();
        let repaint: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::default();
        let cover = Arc::new(make_cover());
        let t_begin = Instant::now();
        {
            let (shared, ctl, repaint) = (shared.clone(), ctl.clone(), repaint.clone());
            std::thread::spawn(move || loop {
                let t = start_s + t_begin.elapsed().as_secs_f32();
                let snap = scene(t, &mut ctl.lock().unwrap(), &cover);
                *shared.lock().unwrap() = Arc::new(snap);
                if let Some(f) = repaint.lock().unwrap().clone() {
                    f();
                }
                std::thread::sleep(Duration::from_millis(50));
            });
        }
        Arc::new(Self { shared, ctl, repaint })
    }
}

impl Source for FakeSource {
    fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.lock().unwrap().clone()
    }
    fn cmd(&self, c: Cmd) {
        let mut k = self.ctl.lock().unwrap();
        eprintln!("[demo] cmd {c:?}");
        match c {
            Cmd::SetFollow(f) => k.follow_set = Some(f),
            Cmd::SelectPc(s) => k.pc_sel = s,
            Cmd::Hide(h) => k.hidden = h,
            Cmd::SetManualMs(v) => k.manual = v,
            Cmd::SetPlayoutMs(v) => k.playout = v,
            Cmd::Search { .. } | Cmd::SearchAgain => {
                k.search_started = Some(Instant::now());
                k.picked = None;
            }
            Cmd::PickResult { id, .. } => k.picked = Some(id),
            Cmd::Answer { answer, .. } => {
                k.answered_at = Some(0.0);
                k.log.push(format!("{answer:?}"));
            }
            _ => {}
        }
    }
    fn set_repaint(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.repaint.lock().unwrap() = Some(f);
    }
}

fn make_cover() -> Vec<u8> {
    let img = image::RgbaImage::from_fn(240, 240, |x, y| {
        let (fx, fy) = (x as f32 / 240.0, y as f32 / 240.0);
        let d = ((fx - 0.5).powi(2) + (fy - 0.5).powi(2)).sqrt();
        let ring = if (d * 14.0).fract() < 0.5 { 1.0 } else { 0.55 };
        image::Rgba([(250.0 * fx * ring) as u8, (60.0 + 60.0 * fy) as u8, (220.0 * (1.0 - fx) * ring) as u8, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).expect("png");
    out.into_inner()
}

fn graph_until(t: f32, unsure_from: f32) -> Vec<GraphPt> {
    let mut v = Vec::new();
    let mut s = 0.0;
    while s <= t {
        let synced = s > 4.0;
        let jitter = (s * 1.7).sin() * 25.0 + (s * 0.4).cos() * 40.0;
        let (state, conf, off) = if s >= unsure_from {
            (2, 0.25 + 0.1 * (s * 2.0).sin().abs(), 1380.0 + 400.0 * (s * 0.9).sin())
        } else if synced {
            (1, (0.5 + (s - 4.0) * 0.05).min(0.93), 1350.0 + jitter)
        } else {
            (0, 0.2 + s * 0.08, 900.0 + s * 110.0 + jitter * 3.0)
        };
        v.push(GraphPt { t_s: s, offset_ms: off, conf, state, shown: state == 1 || s > 6.0 && state != 2 });
        s += 0.5;
    }
    v
}

fn scene(t_abs: f32, k: &mut Ctl, cover: &Arc<Vec<u8>>) -> Snapshot {
    let t = t_abs % LOOP_S;
    let mut s = Snapshot::new();
    s.follow = k.follow_set.unwrap_or(Follow::Auto);
    s.source = Some(SourceKind::AirPlay);
    s.airplay_label = Some("My iPhone".into());
    s.airplay_playing = true;
    s.pc_available = true;
    s.pc_selected = k.pc_sel.clone();
    s.pc_sessions = vec![
        PcSessionView { id: "Spotify.exe".into(), label: "Spotify".into(), status: "paused".into(), current: false },
        PcSessionView { id: "chrome".into(), label: "Chrome (YouTube)".into(), status: "playing".into(), current: false },
    ];
    s.capture = "Capturing AirPlay stream, 44.1 kHz, buffer 150 ms".into();
    s.manual_ms = k.manual;
    s.playout_ms = k.playout;
    s.stream = "http://192.168.1.20:8123/stream.mp3".into();
    s.lyrics_dir = "D:\\Games\\Cyberpunk 2077\\airlink\\lyrics".into();
    s.notice = Some("Demo data: nothing here is real.".into());
    s.access = AccessView {
        mode: "Ask".into(),
        password: false,
        allowed: 3,
        blocked: 1,
        recent: vec![
            Attempt { label: "My iPhone".into(), ip: "192.168.1.44".parse().unwrap(), mac: None, time: "21:04:11".into(), result: "allowed (always)".into() },
            Attempt { label: "Unknown".into(), ip: "192.168.1.77".parse().unwrap(), mac: Some("aa:bb:cc:11:22:33".into()), time: "20:41:52".into(), result: "denied".into() },
            Attempt { label: "Unknown".into(), ip: "192.168.1.78".parse().unwrap(), mac: None, time: "19:12:03".into(), result: "blocked".into() },
        ],
    };

    let (mut title, mut artist) = ("Mariela!?".to_string(), "Chek".to_string());
    let mut lyric = LyricView::idle("Nothing playing");
    let play_t = (t - 3.0).max(0.0);
    let mut unsure_from = f32::MAX;
    let mut has_track = true;
    let mut graph_t = 0.0;
    if t < 3.0 {
        lyric = LyricView::idle("Looking up lyrics...");
        lyric.kind = StatusKind::Searching;
    } else if t < 40.0 {
        let line = ((play_t / 4.0) as usize).min(LINES.len() - 1);
        graph_t = play_t;
        lyric.kind = if t < 9.0 { StatusKind::Checking } else { StatusKind::Synced };
        lyric.status = if t < 9.0 { "Checking the audio...".into() } else { "Synced to the audio".into() };
        lyric.shown = t >= 9.0;
        lyric.timing = if t >= 9.0 { Some(Timing::Aligned) } else { None };
        lyric.align = if t < 9.0 { AlignKind::Guessing } else { AlignKind::Synced };
        lyric.cur = Some(LINES[line].into());
        lyric.next = LINES.get(line + 1).map(|x| x.to_string());
        lyric.detail = "Chek - Mariela!? (4:14, lrclib:1234)".into();
        lyric.offset_ms = Some(1350 + (play_t * 0.5).sin().mul_add(30.0, 0.0) as i64);
        lyric.confidence = (0.3 + play_t * 0.05).min(0.93);
        lyric.tempo = 1.0003;
        lyric.lrc_ms = Some((play_t * 1000.0) as i64 + 20_000);
        lyric.candidates = 3;
        lyric.can_resync = true;
        lyric.hidden = k.hidden;
        if t > 30.0 {
            lyric.warnings.push("Tempo drift 0.03% (live version?)".into());
        }
    } else if t < 52.0 {
        graph_t = 37.0;
        unsure_from = 30.0 + (t - 40.0);
        graph_t += t - 40.0;
        lyric.kind = StatusKind::Hidden;
        lyric.status = "Not sure: lyrics hidden".into();
        lyric.align = AlignKind::Unsure;
        lyric.confidence = 0.27;
        lyric.detail = "Chek - Mariela!? (4:14, lrclib:1234)".into();
        lyric.candidates = 3;
        lyric.can_resync = true;
        lyric.cur = Some(LINES[3].into());
        lyric.plain_text = Some(Arc::new(LINES.join("\n")));
        lyric.warnings.push("Offset jumped 4 times in 10 s".into());
    } else {
        title = "Unnamed Field Recording".into();
        artist = "Uploader 4421".into();
        lyric = LyricView::idle("No lyrics found");
        lyric.kind = StatusKind::NotFound;
        lyric.candidates = 0;
        lyric.can_resync = false;
        has_track = true;
    }
    let (dur, pos) = if t >= 52.0 { (None, None) } else { (Some(DURATION_MS), Some((play_t * 1000.0) as i64 + 20_000)) };
    if has_track {
        s.track = Some(TrackView {
            title,
            artist,
            album: if t >= 52.0 { String::new() } else { "Mariela (Single)".into() },
            source: "AirPlay: My iPhone".into(),
            duration_ms: dur,
            position_ms: pos,
            playing: true,
            cover: if t >= 52.0 { None } else { Some(CoverView { version: 1, bytes: cover.clone() }) },
        });
    }
    s.lyric = lyric;
    if graph_t > 0.0 {
        s.graph = Arc::new(graph_until(graph_t, unsure_from));
        let n = 120;
        let shift = 9.0;
        let expected: Vec<f32> = (0..n).map(|i| if (i % 17) < 3 { 1.0 } else { 0.1 + 0.05 * (i as f32 * 0.7).sin().abs() }).collect();
        let measured: Vec<f32> = (0..n)
            .map(|i| {
                let j = (i as f32 - shift).max(0.0) as usize;
                expected[j % n] * 0.8 + 0.15 * ((i as f32 * 1.9).sin() * (i as f32 * 0.31).cos()).abs()
            })
            .collect();
        s.curves = Some(Arc::new(Curves { t0_ms: 0, hop_ms: 50, measured, expected, conf: s.lyric.confidence }));
    }

    // Approval: shows up at t = 8 s for 25 s unless answered; recommend_block once denied before.
    if (8.0..33.0).contains(&t) && k.answered_at.is_none() {
        s.approvals.push(PendingApproval {
            req_id: 7,
            label: "Living Room iPad".into(),
            ip: "192.168.1.91".into(),
            mac: Some("3c:22:fb:0a:91:5e".into()),
            host: Some("iPad-Living.lan".into()),
            deadline: Instant::now() + Duration::from_secs_f32(33.0 - t),
            total: Duration::from_secs(25),
            denials: 2,
            recommend_block: true,
        });
    }
    if !(8.0..33.0).contains(&t) {
        k.answered_at = None;
    }

    // Search: busy for 1.5 s after a request, then hits. Also pre-filled at 44 s.
    let busy = k.search_started.map(|i| i.elapsed() < Duration::from_millis(1500)).unwrap_or(false);
    if busy {
        s.search = Some(Arc::new(SearchView { id: 1, state: SearchState::Busy, hits: Vec::new() }));
    } else if k.search_started.is_some() || (44.0..52.0).contains(&t) {
        let hit = |id: &str, artist: &str, title: &str, ms: u64, synced: bool| SearchHit {
            id: id.into(),
            title: title.into(),
            artist: artist.into(),
            album: String::new(),
            duration_ms: Some(ms),
            synced,
            text: true,
        };
        let hits = vec![
            hit("lrclib:1", "Chek", "Mariela!?", 254_000, true),
            hit("lrclib:2", "Chek", "Mariela!? (Live)", 301_000, true),
            hit("lrclib:3", "Chek feat. Ana", "Mariela (Remix)", 212_000, false),
        ];
        s.search = Some(Arc::new(SearchView { id: 1, state: SearchState::Done, hits }));
        if let Some(id) = &k.picked {
            s.notice = Some(format!("Picked {id}"));
        }
    }
    let _ = ApprovalAnswer::Once;
    s
}
