//! airlink-pipe-test: a stand-in for the game bridge. Connects to the AirLink
//! pipe, prints every event line, and sends commands, so the protocol can be
//! tested without the game.
//!
//! ```text
//! airlink-pipe-test [--pipe \\.\pipe\airlink] [--ping] [--pid N] [--secs N]
//!                   [--send "<command>"]...
//! ```
//! - `--ping`: act as the bridge: send `hello` (with `--pid`, default this
//!   process) and a `ping` every second. AirLink treats this client as the
//!   game bridge and closes itself when it disappears for more than 3 s
//!   (unless started with `--no-bridge-exit`).
//! - `--send`: commands to send once connected (also typed on stdin, one per line).
//! - `--secs N`: leave after N seconds.
//!
//! Commands: `answer <reqId> once|always|deny|block`, `cmd play|pause|next|prev`,
//! `set <key> <value>` (value is JSON, or plain text), `list <allow|block> add|remove|move <mac-or-pattern> [label]`,
//! `ui open|closed`, `show`, `ping`, or a raw JSON line (starting with `{`).

use airlink_app::pipe::{self, LineReader};
use airlink_proto::{self as proto, Answer, ClientMsg, Do, ListEntry, ListOp};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

struct Args {
    pipe: String,
    ping: bool,
    pid: u32,
    secs: Option<u64>,
    send: Vec<String>,
}

fn usage() -> ! {
    eprintln!("usage: airlink-pipe-test [--pipe NAME] [--ping] [--pid N] [--secs N] [--send COMMAND]...\nsee the top of src/bin/airlink-pipe-test.rs for the commands");
    std::process::exit(2)
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args { pipe: proto::PIPE_NAME.into(), ping: false, pid: std::process::id(), secs: None, send: Vec::new() };
    let mut it = argv;
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{k} needs a value"));
        match k.as_str() {
            "--pipe" => a.pipe = val()?,
            "--ping" => a.ping = true,
            "--pid" => a.pid = val()?.parse().map_err(|_| "--pid: not a number".to_string())?,
            "--secs" => a.secs = Some(val()?.parse().map_err(|_| "--secs: not a number".to_string())?),
            "--send" => a.send.push(val()?),
            "-h" | "--help" => usage(),
            _ => return Err(format!("unknown option {k:?}")),
        }
    }
    Ok(a)
}

/// One typed command -> a message.
fn parse_command(line: &str) -> Result<ClientMsg, String> {
    let line = line.trim();
    if line.starts_with('{') {
        return proto::parse_client(line);
    }
    let mut w = line.split_whitespace();
    match w.next() {
        Some("ping") => Ok(ClientMsg::Ping),
        Some("show") => Ok(ClientMsg::Show),
        Some("answer") => {
            let id = w.next().ok_or("answer <reqId> once|always|deny|block")?.parse().map_err(|_| "reqId: not a number")?;
            let answer = match w.next() {
                Some("once") => Answer::Once,
                Some("always") => Answer::Always,
                Some("deny") => Answer::Deny,
                Some("block") => Answer::Block,
                _ => return Err("answer <reqId> once|always|deny|block".into()),
            };
            Ok(ClientMsg::ApprovalAnswer { req_id: id, answer })
        }
        Some("cmd") => {
            let action = match w.next() {
                Some("play") => Do::Play,
                Some("pause") => Do::Pause,
                Some("next") => Do::Next,
                Some("prev") => Do::Prev,
                _ => return Err("cmd play|pause|next|prev".into()),
            };
            Ok(ClientMsg::Cmd { action })
        }
        Some("set") => {
            let key = w.next().ok_or("set <key> <value>")?.to_string();
            let rest: Vec<&str> = w.collect();
            if rest.is_empty() {
                return Err("set <key> <value>".into());
            }
            let text = rest.join(" ");
            let value = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
            Ok(ClientMsg::Set { key, value })
        }
        Some("ui") => Ok(ClientMsg::Ui { menu_open: matches!(w.next(), Some("open")) }),
        Some("list") => {
            let list = w.next().ok_or("list <allow|block> add|remove|move <mac-or-pattern> [label]")?.to_string();
            let op = match w.next() {
                Some("add") => ListOp::Add,
                Some("remove") => ListOp::Remove,
                Some("move") => ListOp::Move,
                _ => return Err("list <allow|block> add|remove|move <mac-or-pattern> [label]".into()),
            };
            let key = w.next().ok_or("missing the MAC address or name pattern")?;
            let label = w.collect::<Vec<_>>().join(" ");
            let entry = if key.contains('*') || key.chars().any(|c| c.is_alphabetic() && !c.is_ascii_hexdigit()) {
                ListEntry { label, mac: None, name_pattern: Some(key.to_string()) }
            } else {
                ListEntry { label, mac: Some(key.to_string()), name_pattern: None }
            };
            Ok(ClientMsg::ListEdit { list, op, entry })
        }
        _ => Err(format!("unknown command {line:?}")),
    }
}

fn main() {
    let a = parse_args(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("{e}");
        usage()
    });
    let conn = match pipe::connect(&a.pipe, Duration::from_secs(5)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cannot connect: {e}");
            std::process::exit(1);
        }
    };
    println!("connected to {}", a.pipe);
    let done = Arc::new(AtomicBool::new(false));

    // Reader: print every event line.
    let (c, d) = (conn.clone(), done.clone());
    let reader = std::thread::spawn(move || {
        let mut lr = LineReader::default();
        let mut b = [0u8; 4096];
        loop {
            match c.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => match lr.feed(&b[..n]) {
                    Ok(lines) => lines.iter().for_each(|l| println!("< {l}")),
                    Err(e) => {
                        eprintln!("protocol error: {e}");
                        break;
                    }
                },
            }
        }
        println!("pipe closed");
        d.store(true, SeqCst);
    });

    let send = |m: &ClientMsg| {
        let l = proto::to_line(m);
        println!("> {l}");
        if let Err(e) = conn.write_line(&l) {
            eprintln!("send failed: {e}");
        }
    };
    if a.ping {
        send(&ClientMsg::Hello { ver: proto::VERSION, pid: Some(a.pid) });
    }
    for s in &a.send {
        match parse_command(s) {
            Ok(m) => send(&m),
            Err(e) => eprintln!("{s:?}: {e}"),
        }
    }

    // Typed commands (stdin may be closed or empty: then this thread just ends).
    let (c2, d2) = (conn.clone(), done.clone());
    std::thread::spawn(move || {
        let mut line = String::new();
        while !d2.load(SeqCst) && std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
            match parse_command(&line) {
                Ok(m) => {
                    let l = proto::to_line(&m);
                    println!("> {l}");
                    let _ = c2.write_line(&l);
                }
                Err(e) => eprintln!("{e}"),
            }
            line.clear();
        }
    });

    let t0 = Instant::now();
    let mut last_ping = Instant::now() - Duration::from_secs(5);
    while !done.load(SeqCst) && a.secs.is_none_or(|s| t0.elapsed() < Duration::from_secs(s)) {
        if a.ping && last_ping.elapsed() >= Duration::from_millis(proto::PING_EVERY_MS) {
            last_ping = Instant::now();
            if conn.write_line(&proto::to_line(&ClientMsg::Ping)).is_err() {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    conn.close();
    let _ = reader.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command("answer 17 once").unwrap(), ClientMsg::ApprovalAnswer { req_id: 17, answer: Answer::Once });
        assert_eq!(parse_command("cmd next").unwrap(), ClientMsg::Cmd { action: Do::Next });
        assert_eq!(parse_command("ping").unwrap(), ClientMsg::Ping);
        assert_eq!(parse_command("show").unwrap(), ClientMsg::Show);
        assert_eq!(parse_command("ui open").unwrap(), ClientMsg::Ui { menu_open: true });
        assert_eq!(parse_command(r#"set mode "open""#).unwrap(), ClientMsg::Set { key: "mode".into(), value: serde_json::json!("open") });
        assert_eq!(parse_command("set receiverName Kitchen Radio").unwrap(), ClientMsg::Set { key: "receiverName".into(), value: serde_json::json!("Kitchen Radio") });
        assert_eq!(parse_command("set lyrics false").unwrap(), ClientMsg::Set { key: "lyrics".into(), value: serde_json::json!(false) });
        assert!(matches!(parse_command("list block add *Karaoke* Loud one").unwrap(), ClientMsg::ListEdit { entry: ListEntry { name_pattern: Some(_), mac: None, .. }, .. }));
        assert!(matches!(parse_command("list allow add DA-A1-19-0C-55-7E Phone").unwrap(), ClientMsg::ListEdit { entry: ListEntry { mac: Some(_), .. }, .. }));
        assert_eq!(parse_command(r#"{"t":"ping"}"#).unwrap(), ClientMsg::Ping);
        for bad in ["", "answer", "answer x once", "answer 1 maybe", "cmd", "set k", "list", "dance"] {
            assert!(parse_command(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn options() {
        let a = parse_args(["--ping", "--pid", "9", "--secs", "3", "--send", "show", "--pipe", "x"].iter().map(|s| s.to_string())).unwrap();
        assert!(a.ping && a.pid == 9 && a.secs == Some(3) && a.send == ["show"] && a.pipe == "x");
        assert!(parse_args(["--bogus".to_string()].into_iter()).is_err());
        assert!(parse_args(["--secs".to_string()].into_iter()).is_err());
    }
}
