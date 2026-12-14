//! PC media sources for AirLink: Windows media sessions (SMTC) and per-app
//! audio capture (WASAPI process loopback). See README.md.

mod types;
pub use types::*;

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod procs;
#[cfg(windows)]
mod render;
#[cfg(windows)]
mod smtc;
#[cfg(windows)]
mod tone;

#[cfg(windows)]
pub use capture::{AppCapture, CAPTURE_CHANNELS, CAPTURE_RATE, CaptureTarget};
#[cfg(windows)]
pub use procs::{list_processes, pid_for_exe, pid_for_session};
#[cfg(windows)]
pub use render::{Convert, RENDER_RATE, RenderStats, Renderer, probe_default_device};
#[cfg(windows)]
pub use smtc::MediaWatcher;
#[cfg(windows)]
pub use tone::emit_tone;

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::*;
