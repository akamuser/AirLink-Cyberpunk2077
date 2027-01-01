//! Debug CLI for airlink-lyrics.
//!
//!   lyrics-cli --clean "<raw title>" [--uploader X]
//!   lyrics-cli --artist A --title T [--duration S] [--album A] [--app X] [--at mm:ss] [--dir PATH]
//!   lyrics-cli --search --artist A --title T         (manual search, up to 8 results)

use airlink_lyrics::{clean, LyricsConfig, LyricsService, Status, TrackQuery};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn parse_time_ms(s: &str) -> Option<i64> {
    let (m, sec) = match s.split_once(':') {
        Some((m, sec)) => (m.parse::<f64>().ok()?, sec.parse::<f64>().ok()?),
        None => (0.0, s.parse::<f64>().ok()?),
    };
    let ms = (m * 60.0 + sec) * 1000.0;
    ms.is_finite().then_some(ms.round() as i64)
}

fn fmt_ms(ms: i64) -> String {
    format!("{}:{:02}.{:03}", ms / 60_000, (ms / 1000) % 60, ms % 1000)
}

fn usage() {
    eprintln!("usage:\n  lyrics-cli --clean \"<raw title>\" [--uploader X]\n  lyrics-cli --artist A --title T [--duration S] [--album A] [--app X] [--at mm:ss] [--dir PATH]\n  lyrics-cli --search --artist A --title T");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || flag(&args, "--help") || flag(&args, "-h") {
        usage();
        return;
    }

    if let Some(raw) = arg(&args, "--clean") {
        let c = clean(&raw, arg(&args, "--uploader").as_deref());
        println!("raw title        : {raw}");
        println!("artist candidates: {:?}", c.artist_candidates);
        println!("title            : {}", c.title);
        println!("title variants   : {:?}", c.title_variants);
        println!("tags             : {:?}", c.tags);
        return;
    }

    let title = arg(&args, "--title").unwrap_or_default();
    let artist = arg(&args, "--artist");
    if title.is_empty() {
        usage();
        std::process::exit(2);
    }
    let cfg = LyricsConfig {
        dir: arg(&args, "--dir").map(Into::into),
        ..LyricsConfig::default()
    };
    let svc = LyricsService::new(cfg);

    if flag(&args, "--search") {
        let v = svc.search_text(&format!("{} {title}", artist.as_deref().unwrap_or("")), None).unwrap_or_else(|e| {
            println!("error: {e}");
            Vec::new()
        });
        println!("{} result(s)", v.len());
        for c in &v {
            println!(
                "  {} score {:.2} | {} - {} | album {:?} | {} | synced={} plain={} instrumental={}",
                c.id.as_str(),
                c.score,
                c.artist,
                c.title,
                c.album,
                c.duration_ms.map(|d| fmt_ms(d as i64)).unwrap_or_else(|| "?".into()),
                c.lyrics.synced,
                c.lyrics.plain.is_some(),
                c.lyrics.instrumental
            );
        }
        return;
    }

    let duration_ms = arg(&args, "--duration").and_then(|d| d.parse::<f64>().ok()).filter(|d| d.is_finite() && *d > 0.0).map(|d| (d * 1000.0).round() as u64);
    let q = TrackQuery { app: arg(&args, "--app").unwrap_or_else(|| "cli".into()), title, artist, album: arg(&args, "--album"), duration_ms };
    let started = std::time::Instant::now();
    let r = svc.lookup(&q);
    println!("source key : {}", r.source_key);
    println!("status     : {:?}   ({} ms)", r.status, started.elapsed().as_millis());
    println!("cleaned    : artists {:?} | title {:?} | variants {:?} | tags {:?}", r.cleaned.artist_candidates, r.cleaned.title, r.cleaned.title_variants, r.cleaned.tags);
    if let (Some(o), Some(id)) = (r.remembered_offset_ms, &r.remembered_id) {
        println!("remembered : {} offset {o} ms tempo {:?}", id.as_str(), r.remembered_tempo);
    }
    for w in &r.warnings {
        println!("warning    : {w}");
    }
    let at = arg(&args, "--at").and_then(|t| parse_time_ms(&t));
    for (i, c) in r.candidates.iter().enumerate() {
        println!(
            "#{} {} score {:.2} {:?} | {} - {} | album {:?} | {} | synced={} lines={}",
            i + 1,
            c.id.as_str(),
            c.score,
            c.origin,
            c.artist,
            c.title,
            c.album,
            c.duration_ms.map(|d| fmt_ms(d as i64)).unwrap_or_else(|| "?".into()),
            c.lyrics.synced,
            c.lyrics.lines.len()
        );
        if let Some(t) = c.lyrics.first_text_ms() {
            println!("     first text at {}", fmt_ms(t));
        }
        for l in c.lyrics.preview(3) {
            println!("     | {l}");
        }
        if let (Some(t), true) = (at, i == 0 && c.lyrics.synced) {
            let (cur, next) = c.lyrics.line_at(t);
            println!("     at {}: cur {:?} | next {:?}", fmt_ms(t), cur.map(|l| (&l.text, l.t_ms)), next.map(|l| (&l.text, l.t_ms)));
        }
    }
    if matches!(r.status, Status::NotFound) && r.warnings.is_empty() {
        println!("(nothing found)");
    }
}
