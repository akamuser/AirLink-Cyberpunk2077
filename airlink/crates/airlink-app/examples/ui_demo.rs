//! The debug window on scripted fake snapshots, no engine.
//! `cargo run -p airlink-app --example ui_demo [start_seconds]`
//! The script loops every 70 s: lookup (0), synced (9-40), unsure (40-52), no lyrics (52+);
//! an approval appears at 8 s.

use airlink_app::ui::{fake::FakeSource, run_source};

fn main() {
    let start: f32 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(0.0);
    if let Err(e) = run_source(FakeSource::new(start)) {
        eprintln!("ui_demo: {e}");
        std::process::exit(1);
    }
}
