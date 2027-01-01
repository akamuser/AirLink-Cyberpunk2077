//! Runs the AirLink companion inside the game process: no AirLink.exe, no second process. Headless: no window and no tray icon; the CET menu is the user interface.
//!
//! - Settings, lyrics and logs stay in `%APPDATA%\AirLink` (the same files AirLink.exe uses).
//! - The Lua mod folder is `<dll dir>\cyber_engine_tweaks\mods\AirLink`.
//! - It ends with the game: the phone is let go when the game's window is gone ([`window`]), and the
//!   OS ends our threads with the process. Nothing here may end the process: the exit callback only logs.
//! - Another AirLink already running (AirLink.exe started by hand) keeps the single-instance mutex;
//!   then nothing starts here and the pipe heartbeat ties that one to the game instead.
//!
//! Test hooks (environment, set only by tests/load.rs): `AIRLINK_INPROC_TEST=1` turns off the
//! network receiver, the PC media watcher and the sound output; `AIRLINK_INPROC_TEST=receiver` leaves
//! the receiver on, on loopback only and not advertised. Either way the "game window" is an invisible
//! one of the class [`TEST_WINDOW`]. `AIRLINK_DATA_DIR` / `AIRLINK_INSTANCE` / `AIRLINK_PIPE` keep a
//! test run apart from a real AirLink.

use crate::{log, window};
use airlink_app::bridge::BridgeTiming;
use airlink_app::companion::{Companion, Options};
use airlink_app::runtime::{self, SingleInstance};
use airlink_app::settings;
use airlink_proto as proto;
use airlink_raop::mdns::Backend;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|s| !s.is_empty())
}

/// What asi-host makes.
const TEST_WINDOW: &str = "Static";

/// The Lua mod folder next to the DLL (CET's mods live under `plugins\cyber_engine_tweaks`).
pub fn lua_dir(dir: &Path) -> Option<PathBuf> {
    let d = dir.join("cyber_engine_tweaks").join("mods").join("AirLink");
    d.is_dir().then_some(d)
}

/// What [`start`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Started,
    /// An AirLink (started by hand) already runs: only the pipe heartbeat is needed.
    OtherRunning,
    /// Could not start (logged).
    Failed,
}

/// Starts the companion on the calling thread (it spawns its own threads and returns).
pub fn start(dir: &Path) -> Outcome {
    let test = env("AIRLINK_INPROC_TEST");
    let data_dir = env("AIRLINK_DATA_DIR").map(PathBuf::from).unwrap_or_else(settings::data_dir);
    match runtime::init_logging(&data_dir.join("logs")) {
        Ok(p) => {
            airlink_raop::log!("AirLink {} starting inside the game (pid {}); log {}", env!("CARGO_PKG_VERSION"), std::process::id(), p.display());
            log::line(&format!("in-process: log {}", p.display()));
        }
        Err(e) => log::line(&format!("in-process: cannot open the log in {}: {e}", data_dir.display())),
    }
    let mutex = env("AIRLINK_INSTANCE").unwrap_or_else(|| runtime::MUTEX_NAME.to_string());
    let single = match SingleInstance::acquire(&mutex) {
        Ok(Some(s)) => s,
        Ok(None) => {
            log::line("in-process: another AirLink is already running; using that one");
            airlink_raop::log!("another AirLink is already running; not starting a second one inside the game");
            return Outcome::OtherRunning;
        }
        Err(e) => {
            log::line(&format!("in-process: single-instance mutex failed ({e}); starting anyway"));
            match SingleInstance::acquire(&format!("{mutex}-fallback")) {
                Ok(Some(s)) => s,
                _ => return Outcome::Failed,
            }
        }
    };
    // Held for the life of the game.
    std::mem::forget(single);

    let mut o = Options::defaults(Box::new(|clean| {
        // Never end the game: AirLink just stays stopped until the next game start.
        airlink_raop::log!("AirLink stopped inside the game (clean: {clean}); the game keeps running");
        log::line("in-process: stopped");
    }));
    o.data_dir = data_dir;
    o.pipe_name = env("AIRLINK_PIPE").unwrap_or_else(|| proto::PIPE_NAME.to_string());
    o.timing = BridgeTiming::default();
    // We are the game: a lost pipe means nothing here.
    o.exit_on_bridge_loss = false;
    o.lua_dir = lua_dir(dir);
    if let Some(t) = &test {
        o.airplay = t == "receiver";
        o.pc = false;
        o.local_audio = false;
        o.loopback = true;
        o.mdns = Backend::Off;
    }
    if o.lua_dir.is_none() {
        log::line(&format!("in-process: no CET mod folder at {}; the Lua mod will not see AirLink", dir.join("cyber_engine_tweaks\\mods\\AirLink").display()));
    }
    match Companion::start(o) {
        Ok(c) => {
            log::line("in-process: AirLink started inside the game");
            // Lives as long as the game.
            std::mem::forget(Arc::clone(&c));
            window::watch(test.map(|_| TEST_WINDOW), move |there| {
                airlink_raop::log!("{}", if there { "the game has a window again" } else { "the game's window is gone: letting the phone go" });
                c.game_window(there);
            });
            Outcome::Started
        }
        Err(e) => {
            log::line(&format!("in-process: cannot start: {e}"));
            airlink_raop::log!("cannot start inside the game: {e}");
            Outcome::Failed
        }
    }
}
