//! WAV header for an endless stream.

/// 44-byte canonical PCM WAV header for 48 kHz / 16-bit / stereo with both size
/// fields set to `size` (the RIFF size field is `size`, the data size is `size`).
pub fn endless_header(size: u32, rate: u32, channels: u16) -> [u8; 44] {
    let mut h = [0u8; 44];
    let block = channels * 2;
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&size.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * block as u32).to_le_bytes());
    h[32..34].copy_from_slice(&block.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&size.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_bytes() {
        let h = endless_header(0xFFFF_FFFF, 48000, 2);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[4..8], &[0xFF; 4]);
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(&h[16..20], &[16, 0, 0, 0]);
        assert_eq!(&h[20..24], &[1, 0, 2, 0]);
        assert_eq!(&h[24..28], &48000u32.to_le_bytes());
        assert_eq!(&h[28..32], &192000u32.to_le_bytes());
        assert_eq!(&h[32..36], &[4, 0, 16, 0]);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(&h[40..44], &[0xFF; 4]);
    }
}
