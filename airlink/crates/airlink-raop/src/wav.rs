//! WAV writer that rewrites its header every couple of seconds, so the file is
//! playable even if the process is killed.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct WavWriter {
    w: BufWriter<File>,
    data_bytes: u64,
    last_fix: Instant,
}

impl WavWriter {
    pub fn create(path: &Path, rate: u32, channels: u16) -> io::Result<Self> {
        let mut w = BufWriter::new(File::create(path)?);
        let block = channels as u32 * 2;
        w.write_all(b"RIFF")?;
        w.write_all(&36u32.to_le_bytes())?;
        w.write_all(b"WAVEfmt ")?;
        w.write_all(&16u32.to_le_bytes())?;
        w.write_all(&1u16.to_le_bytes())?; // PCM
        w.write_all(&channels.to_le_bytes())?;
        w.write_all(&rate.to_le_bytes())?;
        w.write_all(&(rate * block).to_le_bytes())?;
        w.write_all(&(block as u16).to_le_bytes())?;
        w.write_all(&16u16.to_le_bytes())?;
        w.write_all(b"data")?;
        w.write_all(&0u32.to_le_bytes())?;
        Ok(Self { w, data_bytes: 0, last_fix: Instant::now() })
    }

    pub fn write(&mut self, samples: &[i16]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.w.write_all(&bytes)?;
        self.data_bytes += bytes.len() as u64;
        if self.last_fix.elapsed() > Duration::from_secs(2) {
            self.fix_header()?;
        }
        Ok(())
    }

    pub fn seconds(&self, rate: u32, channels: u16) -> f64 {
        self.data_bytes as f64 / (rate as f64 * channels as f64 * 2.0)
    }

    fn fix_header(&mut self) -> io::Result<()> {
        let data = self.data_bytes.min(u32::MAX as u64 - 36) as u32;
        self.w.flush()?;
        let f = self.w.get_mut();
        f.seek(SeekFrom::Start(4))?;
        f.write_all(&(36 + data).to_le_bytes())?;
        f.seek(SeekFrom::Start(40))?;
        f.write_all(&data.to_le_bytes())?;
        f.seek(SeekFrom::End(0))?;
        self.last_fix = Instant::now();
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<u64> {
        self.fix_header()?;
        self.w.flush()?;
        Ok(self.data_bytes)
    }
}
