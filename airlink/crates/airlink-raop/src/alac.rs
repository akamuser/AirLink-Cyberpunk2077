//! ALAC decoding through symphonia, configured from the SDP `a=fmtp` line.

use symphonia_codec_alac::AlacDecoder;
use symphonia_core::codecs::audio::well_known::CODEC_ID_ALAC;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

/// Builds the 24-byte ALACSpecificConfig ("magic cookie") from the 11 fmtp
/// numbers: frameLength compatibleVersion bitDepth pb mb kb numChannels maxRun
/// maxFrameBytes avgBitRate sampleRate.
pub fn magic_cookie(fmtp: &[u32]) -> Result<Vec<u8>, String> {
    if fmtp.len() < 11 {
        return Err(format!("ALAC fmtp needs 11 values, got {}", fmtp.len()));
    }
    let mut c = Vec::with_capacity(24);
    c.extend_from_slice(&fmtp[0].to_be_bytes());
    for &v in &fmtp[1..7] {
        c.push(v as u8);
    }
    c.extend_from_slice(&(fmtp[7] as u16).to_be_bytes());
    c.extend_from_slice(&fmtp[8].to_be_bytes());
    c.extend_from_slice(&fmtp[9].to_be_bytes());
    c.extend_from_slice(&fmtp[10].to_be_bytes());
    Ok(c)
}

pub struct Alac {
    dec: AlacDecoder,
    frame_len: u64,
    out: Vec<i16>,
}

impl Alac {
    pub fn new(fmtp: &[u32]) -> Result<Self, String> {
        let cookie = magic_cookie(fmtp)?;
        if fmtp[2] != 16 {
            return Err(format!("ALAC bit depth {} not supported (only 16)", fmtp[2]));
        }
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_ALAC).with_extra_data(cookie.into_boxed_slice());
        let dec = AlacDecoder::try_new(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("ALAC init: {e}"))?;
        Ok(Self { dec, frame_len: fmtp[0] as u64, out: Vec::new() })
    }

    /// Decodes one packet into interleaved s16 samples.
    pub fn decode(&mut self, data: &[u8]) -> Result<&[i16], String> {
        let pkt = PacketRef::new(0, Timestamp::new(0), Duration::from(self.frame_len), data);
        let buf = self.dec.decode_ref(&pkt).map_err(|e| format!("ALAC decode: {e}"))?;
        buf.copy_to_vec_interleaved::<i16>(&mut self.out);
        Ok(&self.out)
    }
}

/// Minimal MSB-first bit writer, used to build uncompressed ("escape") ALAC
/// frames for the loopback test sender.
pub struct BitWriter {
    pub bytes: Vec<u8>,
    nbits: usize,
}

impl BitWriter {
    pub fn new() -> Self {
        Self { bytes: Vec::new(), nbits: 0 }
    }

    pub fn put(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            if self.nbits % 8 == 0 {
                self.bytes.push(0);
            }
            if (value >> i) & 1 == 1 {
                let last = self.bytes.len() - 1;
                self.bytes[last] |= 0x80 >> (self.nbits % 8);
            }
            self.nbits += 1;
        }
    }
}

impl Default for BitWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// Encodes interleaved stereo s16 as one uncompressed ALAC frame (CPE + END).
pub fn encode_uncompressed_stereo(samples: &[i16], frame_len: usize) -> Vec<u8> {
    let n = samples.len() / 2;
    let mut w = BitWriter::new();
    w.put(1, 3); // CPE
    w.put(0, 4); // element instance
    w.put(0, 12); // unused
    w.put((n != frame_len) as u32, 1); // partial frame
    w.put(0, 2); // bytes shifted
    w.put(1, 1); // not compressed
    if n != frame_len {
        w.put(n as u32, 32);
    }
    for s in samples {
        w.put(*s as u16 as u32, 16);
    }
    w.put(7, 3); // END
    w.bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    const FMTP: [u32; 11] = [352, 0, 16, 40, 10, 14, 2, 255, 0, 0, 44100];

    #[test]
    fn uncompressed_frame_round_trips() {
        let mut dec = Alac::new(&FMTP).unwrap();
        let samples: Vec<i16> = (0..352 * 2).map(|i| (i as i16).wrapping_mul(97)).collect();
        let frame = encode_uncompressed_stereo(&samples, 352);
        assert_eq!(dec.decode(&frame).unwrap(), &samples[..]);
    }

    #[test]
    fn partial_frame_round_trips() {
        let mut dec = Alac::new(&FMTP).unwrap();
        let samples: Vec<i16> = (0..100 * 2).map(|i| -(i as i16) * 3).collect();
        let frame = encode_uncompressed_stereo(&samples, 352);
        assert_eq!(dec.decode(&frame).unwrap(), &samples[..]);
    }
}
