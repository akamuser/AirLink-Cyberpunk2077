//! AirLink.exe: the companion app (HANDOFF section 3).
//!
//! No console window in release builds; logs go to `%APPDATA%\AirLink\logs\`.
//!
//! ```text
//! airlink [--game-pid N | --follow-game [--follow-timeout-secs N]] [--show]
//!         [--no-bridge-exit] [--headless] [--run-secs N]
//!         [--no-pc] [--no-airplay] [--loopback] [--mdns auto|windows|mdns-sd|off]
//!         [--lua-dir DIR] [--port N] [--stream-port N] [--pipe-name NAME] [--instance-name NAME] [--data-dir DIR]
//! ```
//! - `--game-pid N`: exit (cleanly, within 2 s) when that process ends.
//! - `--follow-game`: wait for `Cyberpunk2077.exe`, then behave like `--game-pid`.
//!   With `--follow-timeout-secs N` also exit when the game has not started after N seconds (default: never).
//! - Linked to the game (either flag) the window starts hidden: tray only. `--show` overrides.
//! - `--no-bridge-exit`: do not close when the game bridge disappears (development).
//! - `--headless`: no window and no tray (tests). `--run-secs N`: quit by itself.
//! - `--lua-dir DIR`: the CET mod folder for the file IPC with the Lua mod (`state.json`, `cmd.jsonl`,
//!   `game.json`). Default: `<exe dir>\..\cyber_engine_tweaks\mods\AirLink` when that folder exists.
//! - The remaining options are for tests: `--loopback` listens on 127.0.0.1 only, `--data-dir` and
//!   `--pipe-name` / `--instance-name` keep a test run apart from a real AirLink.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use airlink_app::bridge::BridgeTiming;
use airlink_app::companion::{Companion, Options, TrayHost};
use airlink_app::runtime::{self, SingleInstance};
use airlink_app::{pipe, settings, shell};
use airlink_proto::{self as proto, ClientMsg};
use airlink_raop::log;
use airlink_raop::mdns::Backend;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const GAME_EXE: &str = "Cyberpunk2077.exe";

#[derive(Debug, Default, PartialEq)]
struct Args {
    game_pid: Option<u32>,
    follow_game: bool,
    follow_timeout: Option<u64>,
    show: bool,
    no_bridge_exit: bool,
    headless: bool,
    run_secs: Option<u64>,
    no_pc: bool,
    no_airplay: bool,
    loopback: bool,
    mdns: Option<Backend>,
    port: Option<u16>,
    stream_port: Option<u16>,
    pipe_name: Option<String>,
    instance_name: Option<String>,
    data_dir: Option<PathBuf>,
    lua_dir: Option<PathBuf>,
}

fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = argv;
    while let Some(k) = it.next() {
        let mut val = || it.next().ok_or_else(|| format!("{k} needs a value"));
        let num = |s: String| s.parse::<u64>().map_err(|_| format!("{k}: not a number: {s:?}"));
        match k.as_str() {
            "--game-pid" => a.game_pid = Some(num(val()?)?.try_into().map_err(|_| "--game-pid: too large".to_string())?),
            "--follow-game" => a.follow_game = true,
            "--follow-timeout-secs" => a.follow_timeout = Some(num(val()?)?),
            "--show" => a.show = true,
            "--no-bridge-exit" => a.no_bridge_exit = true,
            "--headless" => a.headless = true,
            "--run-secs" => a.run_secs = Some(num(val()?)?.max(1)),
            "--no-pc" => a.no_pc = true,
            "--no-airplay" => a.no_airplay = true,
            "--loopback" => a.loopback = true,
            "--mdns" => a.mdns = Some(val()?.parse()?),
            "--port" => a.port = Some(num(val()?)?.clamp(1, 65535) as u16),
            "--stream-port" => a.stream_port = Some(num(val()?)?.min(65535) as u16),
            "--pipe-name" => a.pipe_name = Some(val()?),
            "--instance-name" => a.instance_name = Some(val()?),
            "--data-dir" => a.data_dir = Some(PathBuf::from(val()?)),
            "--lua-dir" => a.lua_dir = Some(PathBuf::from(val()?)),
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if a.game_pid.is_some() && a.follow_game {
        return Err("--game-pid and --follow-game exclude each other".into());
    }
    if a.follow_timeout.is_some() && !a.follow_game {
        return Err("--follow-timeout-secs needs --follow-game".into());
    }
    Ok(a)
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            // No console in release: the log is the only place; also stderr for debug builds.
            eprintln!("airlink: {e}");
            let _ = runtime::init_logging(&settings::data_dir().join("logs"));
            log!("bad command line: {e}");
            std::process::exit(2);
        }
    };
    let data_dir = args.data_dir.clone().unwrap_or_else(settings::data_dir);
    match runtime::init_logging(&data_dir.join("logs")) {
        Ok(p) => log!("AirLink {} starting; log {}", env!("CARGO_PKG_VERSION"), p.display()),
        Err(e) => eprintln!("cannot open the log file: {e}"),
    }
    let pipe_name = args.pipe_name.clone().unwrap_or_else(|| proto::PIPE_NAME.to_string());

    // One instance only: a second start asks the first to show its window.
    let mutex = args.instance_name.clone().unwrap_or_else(|| runtime::MUTEX_NAME.to_string());
    let _single = match SingleInstance::acquire(&mutex) {
        Ok(Some(s)) => s,
        Ok(None) => {
            log!("another AirLink is already running; asking it to show its window");
            match pipe::connect(&pipe_name, Duration::from_secs(3)) {
                Ok(c) => {
                    let _ = c.write_line(&proto::to_line(&ClientMsg::Show));
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => log!("could not reach the running AirLink: {e}"),
            }
            return;
        }
        Err(e) => {
            log!("cannot create the single-instance mutex: {e}; continuing");
            // Without the mutex we still run, but two copies could fight over the ports.
            SingleInstance::acquire(&format!("{mutex}-fallback")).ok().flatten().unwrap_or_else(|| std::process::exit(1))
        }
    };

    let mut o = Options::defaults(Box::new(|_clean| std::process::exit(0)));
    o.data_dir = data_dir.clone();
    o.pipe_name = pipe_name;
    o.timing = BridgeTiming::default();
    o.exit_on_bridge_loss = !args.no_bridge_exit;
    o.pc = !args.no_pc;
    o.airplay = !args.no_airplay;
    o.loopback = args.loopback;
    o.mdns = args.mdns.unwrap_or(Backend::Auto);
    o.port = args.port;
    o.stream_port = args.stream_port;
    o.lua_dir = args.lua_dir.clone().or_else(|| std::env::current_exe().ok().and_then(|e| airlink_app::fileipc::default_lua_dir(&e)));
    if !args.headless {
        o.show_window = Arc::new(|| {
            shell::show_main_window();
        });
    }
    let comp = match Companion::start(o) {
        Ok(c) => c,
        Err(e) => {
            log!("cannot start: {e}");
            std::process::exit(1);
        }
    };

    // Tie our life to the game.
    if let Some(pid) = args.game_pid {
        runtime::watch_game(pid, comp.gate.clone());
    } else if args.follow_game {
        runtime::follow_game(|| airlink_media::pid_for_exe(GAME_EXE), Duration::from_secs(1), args.follow_timeout.map(Duration::from_secs), comp.gate.clone());
    }
    if let Some(s) = args.run_secs {
        let g = comp.gate.clone();
        let _ = std::thread::Builder::new().name("run-secs".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(s));
            g.request("--run-secs elapsed");
        });
    }
    {
        let g = comp.gate.clone();
        let _ = ctrlc::set_handler(move || g.request("Ctrl+C"));
    }

    if args.headless {
        log!("headless: no window, no tray");
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    if let Err(e) = shell::start(Arc::new(TrayHost(comp.clone()))) {
        log!("tray: cannot start: {e}");
    }
    let linked = args.game_pid.is_some() || args.follow_game;
    let c2 = comp.clone();
    let opts = airlink_app::ui::WindowOpts {
        title: shell::WINDOW_TITLE.into(),
        controller: Some(comp.ctl.clone()),
        info: Some(Arc::new(move || c2.info_lines())),
        hide_on_close: true,
        start_hidden: linked && !args.show && !comp.first_run,
        on_close: None,
    };
    log!("window: {}", if opts.start_hidden { "hidden, open it from the tray" } else { "shown" });
    if let Err(e) = airlink_app::ui::run_with(comp.eng.clone(), opts) {
        // No window (no GPU / driver problem): keep running as a tray-only app.
        log!("window: {e}; running with the tray icon only");
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
    // The window loop ended without a shutdown request (should not happen with hide_on_close).
    comp.gate.request("the window loop ended");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Result<Args, String> {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn options() {
        let a = p(&["--follow-game", "--follow-timeout-secs", "90", "--show", "--no-bridge-exit"]).unwrap();
        assert!(a.follow_game && a.show && a.no_bridge_exit && a.follow_timeout == Some(90));
        assert_eq!(p(&["--game-pid", "1234"]).unwrap().game_pid, Some(1234));
        assert!(p(&["--game-pid", "1", "--follow-game"]).is_err());
        assert!(p(&["--follow-timeout-secs", "5"]).is_err());
        assert!(p(&["--game-pid"]).is_err());
        assert!(p(&["--game-pid", "x"]).is_err());
        assert!(p(&["--bogus"]).is_err());
        assert_eq!(p(&[]).unwrap(), Args::default());
        assert_eq!(p(&["--lua-dir", "x"]).unwrap().lua_dir, Some(PathBuf::from("x")));
        let t = p(&["--headless", "--loopback", "--mdns", "off", "--port", "5555", "--stream-port", "0", "--data-dir", "x", "--run-secs", "3"]).unwrap();
        assert!(t.headless && t.loopback && t.mdns == Some(Backend::Off) && t.port == Some(5555) && t.stream_port == Some(0) && t.run_secs == Some(3));
    }
}
