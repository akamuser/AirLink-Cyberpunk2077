//! Lyrics for AirLink: LRC parsing, LRCLIB client, name cleaning, lookup
//! pipeline, cache and match memory.
//!
//! Start with [`LyricsService`]. Every returned candidate is unconfirmed: the
//! caller decides (aligner, names and length, the user) before showing it.

pub mod clean;
mod estimate;
mod http;
pub mod lrc;
pub mod lrclib;
pub mod service;
pub mod store;
pub mod text;

pub use clean::{clean, is_ad, Cleaned, Tags};
pub use estimate::SungLine;
pub use http::NetError;
pub use lrc::{Line, Lyrics};
pub use service::{
    user_agent, Candidate, CandidateId, LookupResult, LyricsConfig, LyricsService, Origin, Status, TrackQuery,
};
