//! Minimal WAV (16-bit PCM) reader/writer for the offline test set.

use std::fs;
use std::io;
use std::path::Path;

/// Decoded audio: interleaved i16.
pub struct Wav {
    /// Interleaved samples.
    pub samples: Vec<i16>,
    /// Sample rate.
    pub rate: u32,
    /// Channels.
    pub channels: u16,
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_string())
}

/// Parse a 16-bit PCM WAV from bytes (tolerates extra chunks and a bogus data size).
pub fn parse(b: &[u8]) -> io::Result<Wav> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(bad("not a RIFF/WAVE file"));
    }
    let (mut rate, mut channels, mut bits) = (0u32, 0u16, 0u16);
    let mut pos = 12;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let size = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            channels = u16::from_le_bytes([b[body + 2], b[body + 3]]);
            rate = u32::from_le_bytes([b[body + 4], b[body + 5], b[body + 6], b[body + 7]]);
            bits = u16::from_le_bytes([b[body + 14], b[body + 15]]);
        } else if id == b"data" {
            if bits != 16 || channels == 0 || rate == 0 {
                return Err(bad("only 16-bit PCM supported"));
            }
            let end = body.saturating_add(size).min(b.len());
            let samples = b[body..end].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
            return Ok(Wav { samples, rate, channels });
        }
        pos = body.saturating_add(size).saturating_add(size & 1);
    }
    Err(bad("no data chunk"))
}

/// Read a WAV file.
pub fn read(path: &Path) -> io::Result<Wav> {
    parse(&fs::read(path)?)
}

/// Serialise a 16-bit PCM WAV.
pub fn encode(w: &Wav) -> Vec<u8> {
    let data = w.samples.len() * 2;
    let mut o = Vec::with_capacity(44 + data);
    o.extend_from_slice(b"RIFF");
    o.extend_from_slice(&((36 + data) as u32).to_le_bytes());
    o.extend_from_slice(b"WAVEfmt ");
    o.extend_from_slice(&16u32.to_le_bytes());
    o.extend_from_slice(&1u16.to_le_bytes());
    o.extend_from_slice(&w.channels.to_le_bytes());
    o.extend_from_slice(&w.rate.to_le_bytes());
    o.extend_from_slice(&(w.rate * w.channels as u32 * 2).to_le_bytes());
    o.extend_from_slice(&(w.channels * 2).to_le_bytes());
    o.extend_from_slice(&16u16.to_le_bytes());
    o.extend_from_slice(b"data");
    o.extend_from_slice(&(data as u32).to_le_bytes());
    for s in &w.samples {
        o.extend_from_slice(&s.to_le_bytes());
    }
    o
}

/// Write a WAV file.
pub fn write(path: &Path, w: &Wav) -> io::Result<()> {
    fs::write(path, encode(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_garbage() {
        let w = Wav { samples: vec![1, -2, 300, -32768, 32767, 0], rate: 44100, channels: 2 };
        let r = parse(&encode(&w)).unwrap();
        assert_eq!((r.rate, r.channels), (44100, 2));
        assert_eq!(r.samples, w.samples);
        assert!(parse(b"junk").is_err());
        assert!(parse(&[]).is_err());
        let mut b = encode(&w);
        b.truncate(40);
        assert!(parse(&b).is_err());
    }
}
