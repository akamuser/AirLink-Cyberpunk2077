//! AirPlay 1 (RAOP) audio receiver for Night City AirLink.
//! Clean-room implementation of the method described in
//! `Leonida/_research/AirPlay_method.md` section 3.

pub mod logx;
pub mod access;
pub mod alac;
pub mod console;
pub mod crypto;
pub mod dacp;
pub mod digest;
pub mod dmap;
pub mod dump;
pub mod mdns;
pub mod rdns;
pub mod rtp;
pub mod rtsp;
pub mod sdp;
pub mod server;
pub mod watch;
pub mod wav;
