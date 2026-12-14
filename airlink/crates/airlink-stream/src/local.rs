//! Local output: the same audio path as the HTTP stream, pulled by a sound card instead of the 10 ms clock.
//!
//! [`StreamHandle::open_local`](crate::StreamHandle::open_local) creates a second [`Pipeline`] (resampler,
//! jitter buffer, clock-drift controller) that receives every `push`, `flush` and `set_active` the HTTP
//! pipeline gets. The sound card's render thread calls [`LocalSource::pull`] for each device buffer, so the
//! drift controller sees the card's clock, not ours. The two pipelines are independent: an HTTP client, or
//! none, makes no difference to the local audio and the reverse.
//!
//! The phone's volume (AirPlay -30..0 dB) is applied here exactly as the HTTP clock does it.

use crate::gain::GainRamp;
use crate::pipeline::Pipeline;
use crate::server::{Shared, lock};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// Counters of the local pipeline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LocalStats {
    /// Audio waiting in the jitter buffer.
    pub buffer_ms: f64,
    /// False while (re)buffering.
    pub playing: bool,
    pub underruns: u64,
    pub overruns: u64,
    /// Clock-drift compensation applied to the resampler, ppm.
    pub drift_ppm: f64,
}

/// The pull side. Owned by the render thread; dropping it detaches the local pipeline from the stream.
pub struct LocalSource {
    pub(crate) pipe: Arc<Mutex<Pipeline>>,
    pub(crate) sh: Arc<Shared>,
    ramp: GainRamp,
    pcm: Vec<i16>,
    /// Frames the jitter buffer aims to hold, in ms (the part of the latency that is not the device's).
    target_ms: u32,
}

impl LocalSource {
    pub(crate) fn new(pipe: Arc<Mutex<Pipeline>>, sh: Arc<Shared>, target_ms: u32) -> Self {
        let g = f32::from_bits(sh.gain_bits.load(Ordering::Relaxed));
        Self { pipe, sh, ramp: GainRamp::new(g), pcm: Vec::new(), target_ms }
    }

    /// Fill `out` (interleaved stereo, 48 kHz, `f32` in -1..1) with the next `out.len() / 2` frames.
    /// Silence while rebuffering, inactive or starved. Holds the pipeline lock only for the pull itself
    /// (the AirPlay thread holds it for a few microseconds per packet), never blocks on anything else.
    pub fn pull(&mut self, out: &mut [f32]) {
        let frames = out.len() / 2;
        self.pcm.clear();
        lock(&self.pipe).pull(frames, &mut self.pcm);
        self.ramp.set_target(f32::from_bits(self.sh.gain_bits.load(Ordering::Relaxed)));
        self.ramp.process(&mut self.pcm);
        for (o, s) in out.iter_mut().zip(self.pcm.iter()) {
            *o = *s as f32 / 32768.0;
        }
        if out.len() % 2 == 1 {
            out[out.len() - 1] = 0.0;
        }
    }

    /// The jitter buffer's target fill in ms.
    pub fn target_ms(&self) -> u32 {
        self.target_ms
    }

    pub fn stats(&self) -> LocalStats {
        let a = lock(&self.pipe);
        LocalStats {
            buffer_ms: a.jitter.frames() as f64 * 1000.0 / crate::OUT_RATE as f64,
            playing: a.jitter.playing(),
            underruns: a.jitter.underruns,
            overruns: a.jitter.overruns,
            drift_ppm: a.drift.ppm(),
        }
    }
}

impl Drop for LocalSource {
    fn drop(&mut self) {
        let mut slot = lock(&self.sh.local);
        if slot.as_ref().is_some_and(|p| Arc::ptr_eq(p, &self.pipe)) {
            *slot = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OUT_RATE, StreamConfig, StreamServer};

    fn handle() -> crate::StreamHandle {
        StreamServer::start(StreamConfig { mp3_kbps: 0, ..Default::default() }).unwrap()
    }

    fn tone(frames: usize, rate: u32, start: usize) -> Vec<i16> {
        (start..start + frames)
            .flat_map(|k| {
                let s = (10000.0 * (std::f64::consts::TAU * 1000.0 * k as f64 / rate as f64).sin()) as i16;
                [s, s]
            })
            .collect()
    }

    /// Same pushes into the HTTP-path pipeline and the local one; at 0 ppm the local f32 output equals the
    /// i16 the clock thread would send, bit for bit (44.1 and 48 kHz input).
    #[test]
    fn local_pull_is_bit_exact_with_the_stream_pipeline() {
        for rate in [44100u32, 48000] {
            let h = handle();
            let mut local = h.open_local(100);
            let mut reference = Pipeline::new(OUT_RATE as usize / 10, OUT_RATE as usize * 4);
            let pkt = 352 * rate as usize / 44100;
            let mut sent = 0usize;
            let mut want: Vec<i16> = Vec::new();
            let mut got: Vec<f32> = Vec::new();
            let mut block = vec![0.0f32; 960];
            // Real-time-like: one 10 ms tick of input, one 10 ms pull, steady fill (no drift).
            let mut carry = 0.0f64;
            for _ in 0..600 {
                carry += rate as f64 * 0.01;
                while carry >= pkt as f64 {
                    carry -= pkt as f64;
                    let p = tone(pkt, rate, sent);
                    sent += pkt;
                    h.push(&p, rate, 2);
                    reference.push(&p, rate, 2);
                }
                reference.pull(480, &mut want);
                local.pull(&mut block);
                got.extend_from_slice(&block);
            }
            assert_eq!(got.len(), want.len());
            assert!(want.iter().any(|&v| v != 0), "the tone came through");
            let reference_ppm = reference.drift.ppm();
            let local_ppm = local.stats().drift_ppm;
            // Both controllers act on the same fill history here, so they agree; the point of the test is that
            // the audio path itself (resample, buffer, gain 1.0, i16 -> f32) changes nothing.
            assert_eq!(reference_ppm, local_ppm, "rate {rate}");
            let back: Vec<i16> = got.iter().map(|&v| (v * 32768.0) as i16).collect();
            assert_eq!(back, want, "rate {rate}: local pull differs from the stream path");
        }
    }

    #[test]
    fn local_is_independent_inactive_flush_and_detach() {
        let h = handle();
        let mut local = h.open_local(50);
        let mut out = vec![1.0f32; 960];
        h.push(&tone(4800, 48000, 0), 48000, 2);
        local.pull(&mut out); // 100 ms pushed >= 50 ms target: starts playing
        assert!(out.iter().any(|&v| v != 0.0));
        h.set_active(false);
        local.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0), "inactive gives silence");
        h.set_active(true);
        h.push(&tone(4800, 48000, 0), 48000, 2);
        h.flush();
        local.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0), "flush drops what was buffered");
        assert_eq!(local.stats().buffer_ms, 0.0);
        // Phone volume applies to the local path too (-6 dB is about half).
        h.set_gain_db(-6.0206);
        h.push(&tone(24000, 48000, 0), 48000, 2);
        let mut peak = 0.0f32;
        for i in 0..40 {
            local.pull(&mut out);
            if i < 10 {
                continue; // the 20 ms gain ramp
            }
            peak = peak.max(out.iter().fold(0.0f32, |m, v| m.max(v.abs())));
        }
        assert!((peak - 10000.0 / 32768.0 / 2.0).abs() < 0.01, "peak {peak}");
        // Dropping the source detaches it: pushes no longer fill an orphan.
        drop(local);
        assert!(lock(&h.sh.local).is_none());
        h.push(&tone(480, 48000, 0), 48000, 2);
        // A second open replaces the first.
        let a = h.open_local(50);
        let b = h.open_local(50);
        assert!(Arc::ptr_eq(lock(&h.sh.local).as_ref().unwrap(), &b.pipe));
        drop(a);
        assert!(lock(&h.sh.local).is_some(), "dropping the replaced source leaves the new one attached");
    }
}
