//! Lyrics aligner: listens to the audio and measures how synced lyrics (LRC)
//! must be shifted (and possibly time-stretched) to match what is heard.
//!
//! ```text
//! shown lyric time = LRC time x tempo + offset   (+ playoutDelay, added by the caller)
//! ```
//!
//! See [`Aligner`] for the API and `README.md` for the algorithm.

pub mod aligner;
pub mod corr;
pub mod dsp;
pub mod expected;
pub mod glide;
pub mod lrc;
pub mod soundmap;
pub mod synth;
pub mod wavio;

pub use aligner::{AlignOptions, Aligner, DebugCurves, Estimate, Reason, State};
