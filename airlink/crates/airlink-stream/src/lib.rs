//! Local HTTP audio stream for the RadioExt station.
//!
//! The AirPlay receiver pushes decoded PCM (44.1 kHz s16 stereo, in bursts of 352
//! frames) with [`StreamHandle::push`]. This crate resamples it to 48 kHz, keeps
//! it in a jitter buffer and a clock thread emits it at exactly real time as an
//! endless 48 kHz / s16le / stereo WAV on `http://127.0.0.1:<port>/airlink`.
//!
//! # Latency budget
//!
//! Time from the phone's "this sample plays now" to the speaker:
//!
//! * AirPlay sender lead: the iPhone sends audio ~1.75 s before it should play, and
//!   the receiver (`playoutDelay` in the RAOP crate) normally holds packets until
//!   their play time. If the receiver forwards packets as they arrive instead, this
//!   1.75 s is part of the delay.
//! * This crate's jitter buffer: `target_ms` (default 300 ms) is held after start
//!   and after every underrun; the steady-state fill stays close to it.
//! * HTTP/TCP: negligible on loopback, but the player buffers: FMOD and VLC
//!   typically want 0.5 to 2 s before starting playback.
//!
//! Total is roughly `1.75 s (if not compensated) + target_ms + player prebuffer`.
//! The lyrics `playoutDelay` constant must be measured end to end (HANDOFF step 5);
//! `stream-test` prints a "beep at T" line per second for doing this in VLC.
//!
//! # Clock drift
//!
//! The phone and the PC do not run at exactly the same rate (up to roughly +-200 ppm), so a plain
//! buffer would slowly fill or drain. A slow PI controller watches the smoothed jitter-buffer fill and
//! nudges the resampler ratio by at most +-500 ppm (at most 20 ppm per second, which is
//! 0.03 cent per second: inaudible) so the fill stays at `target_ms`. It resets on flush, deactivation, underrun
//! and after 2 s without audio. The current correction is [`StreamStats::drift_ppm`].
//!
//! # Local output
//!
//! [`StreamHandle::open_local`] gives a [`LocalSource`] for the sound card (the CET edition plays the radio
//! itself): a second pipeline fed by the same pushes, pulled by the card's render thread, so drift
//! compensation follows the card's clock. See `local.rs`.
//!
//! # MP3
//!
//! `http://127.0.0.1:<port>/airlink.mp3` serves the same audio as endless MPEG-1
//! Layer III CBR (default 192 kbps, 48 kHz, `Content-Type: audio/mpeg`, no length,
//! no ICY metadata). Each connection has its own encoder (pure Rust
//! `audio2mp3-core`), so a reconnecting client always starts at a frame boundary.
//! Encoding adds about one frame (24 ms) plus the codec delay (~1100 samples, 23 ms).
//! RadioExt/FMOD documents MP3 streams, so this is the one the station uses.
//!
//! # Endless WAV
//!
//! The header is the canonical 44-byte PCM header with RIFF size and data size both
//! `0xFFFFFFFF` (what ffmpeg writes to unseekable outputs and what most players read
//! as "unknown length"). It is configurable via [`StreamConfig::endless_size`] in
//! case FMOD prefers another value (for example `0x7FFFFFFF`).

mod drift;
mod gain;
mod http;
mod jitter;
mod local;
mod mp3;
mod pipeline;
mod resample;
mod server;
mod wav;

pub use local::{LocalSource, LocalStats};
pub use server::{StreamConfig, StreamHandle, StreamServer, StreamStats};
pub use gain::db_to_linear;
pub use resample::Resampler;
pub use wav::endless_header;

/// Output sample rate of the stream.
pub const OUT_RATE: u32 = 48_000;
