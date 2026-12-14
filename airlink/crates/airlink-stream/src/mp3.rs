//! Per-client MP3 encoding of the 48 kHz s16 stereo PCM ticks.
//!
//! One encoder per connection: a client that (re)connects always starts at a clean
//! frame boundary with an empty bit reservoir, and encoding runs on the client's own
//! thread, never on the clock thread.

use audio2mp3_core::{Bitrate, EncoderConfig, Error, Mp3Encoder};

/// Bitrates the encoder supports (kbps).
pub const BITRATES: [u16; 8] = [64, 96, 128, 160, 192, 224, 256, 320];

/// Streaming encoder fed with little-endian s16 interleaved stereo bytes.
pub struct Mp3Stream {
    enc: Mp3Encoder,
    pcm: Vec<i16>,
    out: Vec<u8>,
}

impl Mp3Stream {
    /// `kbps` must be one of [`BITRATES`].
    pub fn new(rate: u32, kbps: u16) -> Result<Self, Error> {
        let bitrate = Bitrate::from_kbps(kbps)?;
        let enc = Mp3Encoder::new(EncoderConfig { sample_rate: rate, channels: 2, bitrate })?;
        Ok(Self { enc, pcm: Vec::new(), out: Vec::new() })
    }

    /// Encode a block of PCM bytes (whole i16 samples; a trailing odd byte is ignored).
    /// Returns the MP3 bytes completed so far: empty until a full 1152-frame is available.
    pub fn encode(&mut self, le_bytes: &[u8]) -> Result<&[u8], Error> {
        self.pcm.clear();
        self.pcm.extend(le_bytes.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
        self.out.clear();
        self.enc.encode(&self.pcm, &mut self.out)?;
        Ok(&self.out)
    }
}
