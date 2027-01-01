//! Fixture helper for the Lua tests (airlink/cet/tests/run.lua).
//!
//! `gen_fixtures gen <dir>`   writes state_*.json and cmds.jsonl built with airlink-proto.
//! `gen_fixtures check <dir>` parses what the Lua side wrote (cmds_lua.jsonl, game_lua.json)
//!                            with the real Rust types and fails on any mismatch.
use airlink_proto::*;
use std::{env, fs, path::PathBuf, process::exit};

fn main() {
    let a: Vec<String> = env::args().collect();
    if a.len() < 3 {
        eprintln!("usage: gen_fixtures gen|check <dir>");
        exit(2);
    }
    let dir = PathBuf::from(&a[2]);
    match a[1].as_str() {
        "gen" => generate(&dir),
        "check" => check(&dir),
        _ => exit(2),
    }
}

fn generate(dir: &PathBuf) {
    fs::create_dir_all(dir).unwrap();
    let playing = FileState {
        v: FILE_VERSION,
        t_ms: 1_800_000_000_000,
        seq: 42,
        track: Some(FileTrack {
            title: "Song \"Quoted\" \u{00e9}\u{4e2d}".into(),
            artist: "The Artist".into(),
            album: "Album".into(),
            source: "AirPlay: My iPhone".into(),
            playing: true,
            position_ms: Some(61_500),
            duration_ms: Some(200_000),
        }),
        lyrics: FileLyrics {
            cur: Some("Current line \\ with \"escapes\"".into()),
            next: Some("Next line".into()),
            shown: true,
            status: "Synced".into(),
            can_resync: true,
            ..Default::default()
        },
        approvals: vec![FileApproval { id: 7, label: "Bob's iPad".into(), seconds_left: 9 }],
        settings: FileSettings { mode: "ask".into(), receiver_name: "Night City Radio".into(), password_set: true, lyrics_enabled: true, local_audio: "auto".into(), ..Default::default() },
        bridge: "Game bridge: connected (game pid 123)".into(),
        bridge_status: "connected".into(),
        end: Some(42),
        search: None,
        lines: None,
    };
    let idle = FileState {
        v: FILE_VERSION,
        t_ms: 1_800_000_000_000,
        seq: 1,
        track: None,
        lyrics: FileLyrics { cur: None, next: None, shown: false, status: "No lyrics found".into(), can_resync: false, ..Default::default() },
        approvals: vec![],
        settings: FileSettings { mode: "open".into(), receiver_name: "".into(), password_set: false, lyrics_enabled: false, local_audio: "auto".into(), ..Default::default() },
        bridge: "".into(),
        bridge_status: "not_yet".into(),
        end: Some(1),
        search: None,
        lines: None,
    };
    fs::write(dir.join("state_playing.json"), serde_json::to_string(&playing).unwrap()).unwrap();
    fs::write(dir.join("state_idle.json"), serde_json::to_string(&idle).unwrap()).unwrap();
    let cmds = vec![
        FileCmd::Answer { id: 3, answer: Answer::Once },
        FileCmd::Answer { id: 4, answer: Answer::Always },
        FileCmd::Answer { id: 5, answer: Answer::Deny },
        FileCmd::Answer { id: 6, answer: Answer::Block },
        FileCmd::Resync,
        FileCmd::PlaceLine { place: 1_800_000_000_123, line: 2, ms: Some(61_500) },
        FileCmd::PlaceLine { place: 1_800_000_000_123, line: 0, ms: None },
        FileCmd::PlaceClear { place: 1_800_000_000_123 },
        FileCmd::WrongLyrics,
        FileCmd::SetMode { mode: "allowlist".into() },
        FileCmd::SetPassword { password: Some("p\"w\\x".into()) },
        FileCmd::SetPassword { password: None },
        FileCmd::SetName { name: "Night \"City\"".into() },
        FileCmd::Tuned { on: true },
        FileCmd::Tuned { on: false },
        FileCmd::Pause,
        FileCmd::Play,
        FileCmd::Next,
        FileCmd::Prev,
    ];
    // Lyrics without times: what "Place the lyrics" reads.
    let mut place = playing.clone();
    place.lyrics.estimated = true;
    place.lyrics.place = Some(FilePlace { id: 1_800_000_000_123, rev: 1_800_000_000_456, bars: "--0a5f".into(), bar_ms: 500, song_ms: 200_000, at_ms: Some(59_000) });
    let line = |ms, text: &str, mark, placed| FileLine { ms, text: text.into(), mark, placed };
    let lines = FileLines { rev: 1_800_000_000_456, lines: vec![line(14_000, "one \"two\"", true, false), line(30_000, "\u{4e2d}", false, true)], end: 1_800_000_000_456 };
    fs::write(dir.join("state_place.json"), serde_json::to_string(&place).unwrap()).unwrap();
    fs::write(dir.join("lines_place.json"), serde_json::to_string(&lines).unwrap()).unwrap();
    let mut s = String::new();
    for c in &cmds {
        s.push_str(&serde_json::to_string(c).unwrap());
        s.push('\n');
    }
    fs::write(dir.join("cmds.jsonl"), s).unwrap();
    println!("fixtures written to {}", dir.display());
}

fn check(dir: &PathBuf) {
    let want = fs::read_to_string(dir.join("cmds.jsonl")).unwrap();
    let got = fs::read_to_string(dir.join("cmds_lua.jsonl")).expect("cmds_lua.jsonl missing (run the Lua tests first)");
    let mut n = 0;
    for (w, g) in want.lines().zip(got.lines()) {
        let c = parse_file_cmd(g).unwrap_or_else(|e| panic!("Rust cannot parse Lua line {g:?}: {e}"));
        assert_eq!(c, parse_file_cmd(w).unwrap(), "{g}");
        n += 1;
    }
    assert_eq!(want.lines().count(), got.lines().count());
    for f in ["game_lua.json", "game_lua2.json", "game_lua_pocket.json"] {
        let g: GameState = serde_json::from_str(&fs::read_to_string(dir.join(f)).unwrap()).unwrap_or_else(|e| panic!("{f}: {e}"));
        println!("{f}: {g:?}");
    }
    let g: GameState = serde_json::from_str(&fs::read_to_string(dir.join("game_lua.json")).unwrap()).unwrap();
    assert!(g.in_vehicle && g.tuned && !g.pocket && g.radio_volume == 55.0 && g.master_volume == 80.0, "{g:?}");
    let p: GameState = serde_json::from_str(&fs::read_to_string(dir.join("game_lua_pocket.json")).unwrap()).unwrap();
    assert!(!p.in_vehicle && p.tuned && p.pocket && p.radio_volume == 30.0 && p.master_volume == 90.0, "{p:?}");
    println!("OK: {n} Lua command lines parsed by airlink-proto");
}
