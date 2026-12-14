//! AirLink companion app (HANDOFF step 4): wires the AirPlay receiver, the PC
//! media watcher, the lyrics service and the aligner together, and shows the
//! result in a debug window (feature `gui`) or on the console (headless).
//!
//! Module ownership while being built (2026-12-13):
//! - `state`, `gate`: shared contract between engine and UI.
//! - `engine` and its helpers: engine work.
//! - `ui` (feature `gui`): window work. Reads only `state` and `EngineHandle`.

pub mod airplay;
pub mod airtrack;
pub mod bridge;
pub mod clock;
#[cfg(windows)]
pub mod companion;
pub mod control;
pub mod engine;
pub mod fileipc;
pub mod folder;
pub mod firewall;
pub mod gate;
pub mod latency;
pub mod localaudio;
#[cfg(windows)]
pub mod ipc;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod lifetime;
pub mod publish;
#[cfg(windows)]
pub mod runtime;
#[cfg(windows)]
pub mod shell;
pub mod settings;
pub mod state;

#[cfg(feature = "gui")]
pub mod ui;
