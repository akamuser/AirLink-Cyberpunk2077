//! WASAPI shared-mode render: plays audio on the default output device.
//!
//! One thread, event driven. The caller gives a `fill` callback; every device period the thread asks it
//! for exactly as many 48 kHz stereo `f32` frames as the device buffer has room for (pull model).
//! The callback runs on the render thread, not in a COM callback, but it still must not block for long.
//!
//! Format: 48 kHz stereo float is requested with `AUTOCONVERTPCM` (Windows converts to whatever the
//! device runs at). If the device refuses that, the mix format is used and [`Convert`] and the pack
//! functions below do the conversion (linear-interpolation rate change, channel fan-out, i16 or f32).
//!
//! Device changes: an `IMMNotificationClient` signals "default render device changed" and a 2 s poll of
//! the default endpoint id is the safety net; `AUDCLNT_E_DEVICE_INVALIDATED` and every other WASAPI error
//! in the loop also close the stream and re-open the (new) default device. While there is no device the
//! thread keeps calling `fill` at real-time pace and throws the audio away, so the caller's timing
//! (jitter buffer, drift control) stays continuous.
//!
//! Latency: [`RenderStats::latency_ms`] = `IAudioClient::GetStreamLatency` + the frames we keep queued
//! in the device buffer (two device periods, capped at the buffer size).
//!
//! Shutdown: `Drop` sets a stop event and joins the thread (bounded to 3 s; a thread stuck inside
//! WASAPI is then left to finish on its own, it only holds its own COM objects).

use crate::capture::{ComGuard, OwnedEvent, free_wfx, wave_format_f32};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, WaitForMultipleObjects};
use windows::core::{PCWSTR, implement, w};

/// The rate and layout of the audio the callback produces.
pub const RENDER_RATE: u32 = 48_000;

/// Poll the default endpoint id this often (safety net behind the notification client).
const DEVICE_POLL: Duration = Duration::from_secs(2);
/// Retry interval while no device can be opened.
const RETRY: Duration = Duration::from_secs(1);
/// Frames asked from the callback per call when the device is missing.
const IDLE_CHUNK: usize = 480;

/// Counters and state shared with the owner; all lock-free except the error text.
#[derive(Default)]
struct Shared {
    open: AtomicBool,
    latency_bits: AtomicU32,
    device_rate: AtomicU32,
    converted: AtomicBool,
    reopens: AtomicU32,
    underruns: AtomicU64,
    fills: AtomicU64,
    failed: AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl Shared {
    fn error(&self, e: String) {
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(e);
    }
}

/// A snapshot of the render state.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct RenderStats {
    /// A device is open and playing (silence counts).
    pub open: bool,
    /// Stream latency plus queued buffer, in ms; 0 while no device is open.
    pub latency_ms: f32,
    /// Native rate of the open stream (48000 when Windows converts for us).
    pub device_rate: u32,
    /// True when we convert ourselves (the device refused 48 kHz stereo float).
    pub converted: bool,
    /// Times the stream was closed because the device changed or was lost, and opened again.
    pub reopens: u32,
    /// Event wake-ups that found the device buffer empty (an audible glitch).
    pub underruns: u64,
    /// Calls made to the fill callback.
    pub fills: u64,
    /// The callback panicked: the thread stopped.
    pub failed: bool,
    /// The last problem, if any (kept after it is fixed).
    pub last_error: Option<String>,
}

/// The running render thread. Dropping it stops the audio.
pub struct Renderer {
    stop: Arc<OwnedEvent>,
    shared: Arc<Shared>,
    join: Option<JoinHandle<()>>,
    done: mpsc::Receiver<()>,
}

impl Renderer {
    /// Start the thread. `fill` gets interleaved stereo 48 kHz `f32` to fill (its length is
    /// `2 * frames`); whatever it leaves is played, so write every sample. Returns at once: a missing
    /// device is retried every second (see [`Renderer::wait_open`]).
    pub fn start(fill: impl FnMut(&mut [f32]) + Send + 'static) -> Result<Renderer, String> {
        let stop = Arc::new(OwnedEvent::new(true)?);
        let shared = Arc::new(Shared::default());
        let (done_tx, done) = mpsc::channel();
        let (s2, sh2) = (stop.clone(), shared.clone());
        let join = std::thread::Builder::new()
            .name("airlink-render".into())
            .spawn(move || {
                let mut fill = fill;
                let r = catch_unwind(AssertUnwindSafe(|| render_thread(&s2, &sh2, &mut fill)));
                if r.is_err() {
                    sh2.failed.store(true, Relaxed);
                    sh2.error("render thread panicked".into());
                }
                sh2.open.store(false, Relaxed);
                let _ = done_tx.send(());
            })
            .map_err(|e| format!("spawn: {e}"))?;
        Ok(Renderer { stop, shared, join: Some(join), done })
    }

    /// Wait until a device is open. False on timeout (no device, or it keeps failing).
    pub fn wait_open(&self, timeout: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < timeout {
            if self.shared.open.load(Relaxed) {
                return true;
            }
            if self.shared.failed.load(Relaxed) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.shared.open.load(Relaxed)
    }

    pub fn stats(&self) -> RenderStats {
        let s = &self.shared;
        RenderStats {
            open: s.open.load(Relaxed),
            latency_ms: f32::from_bits(s.latency_bits.load(Relaxed)),
            device_rate: s.device_rate.load(Relaxed),
            converted: s.converted.load(Relaxed),
            reopens: s.reopens.load(Relaxed),
            underruns: s.underruns.load(Relaxed),
            fills: s.fills.load(Relaxed),
            failed: s.failed.load(Relaxed),
            last_error: s.last_error.lock().unwrap_or_else(|p| p.into_inner()).clone(),
        }
    }

    /// Stream latency plus buffer in ms while a device is open.
    pub fn latency_ms(&self) -> Option<f32> {
        let s = self.stats();
        (s.open && s.latency_ms > 0.0).then_some(s.latency_ms)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.stop.set();
        if let Some(j) = self.join.take() {
            if self.done.recv_timeout(Duration::from_secs(3)).is_ok() {
                let _ = j.join();
            }
            // else: stuck in a driver call; the thread owns everything it uses (the stop event is
            // kept alive by its Arc), so leaving it is safe.
        }
    }
}

/// Opens the stream, plays silence for `ms`, closes it. For a self test that makes no sound.
pub fn probe_default_device(ms: u32) -> Result<RenderStats, String> {
    let r = Renderer::start(|out| out.fill(0.0))?;
    if !r.wait_open(Duration::from_secs(5)) {
        let s = r.stats();
        return Err(s.last_error.unwrap_or_else(|| "no render device opened within 5 s".into()));
    }
    std::thread::sleep(Duration::from_millis(ms as u64));
    Ok(r.stats())
}

// --------------------------------------------------------------- notifications

#[implement(IMMNotificationClient)]
struct Notifier {
    changed: Arc<OwnedEvent>,
}

impl IMMNotificationClient_Impl for Notifier_Impl {
    fn OnDeviceStateChanged(&self, _id: &PCWSTR, _state: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.changed.set();
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _id: &PCWSTR, _key: &windows::Win32::Foundation::PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------------ the thread

/// Why a stream ended.
enum End {
    Stop,
    /// Device changed, lost or errored: open the default device again.
    Reopen(String),
}

/// An opened stream.
struct Stream {
    client: IAudioClient,
    render: IAudioRenderClient,
    dev_id: String,
    rate: u32,
    channels: usize,
    int16: bool,
    converted: bool,
    buffer_frames: u32,
    target_fill: u32,
    latency_ms: f32,
    events: OwnedEvent,
}

fn wait(handles: &[windows::Win32::Foundation::HANDLE], ms: u32) -> WAIT_EVENT {
    // SAFETY: the handles are valid events owned by the caller for the whole call.
    unsafe { WaitForMultipleObjects(handles, false, ms) }
}

fn device_id(en: &IMMDeviceEnumerator) -> Result<(IMMDevice, String), String> {
    // SAFETY: COM is initialised on this thread; the id string is freed after copying.
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| format!("no default render device: {e}"))?;
        let id = dev.GetId().map_err(|e| format!("GetId: {e}"))?;
        let s = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok((dev, s))
    }
}

fn open_stream(en: &IMMDeviceEnumerator) -> Result<Stream, String> {
    let (dev, dev_id) = device_id(en)?;
    let events = OwnedEvent::new(false)?;
    // SAFETY: standard WASAPI initialisation; every pointer passed lives past its call.
    unsafe {
        let activate = || dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Activate IAudioClient: {e}"));
        let mut client = activate()?;
        let fmt = wave_format_f32(RENDER_RATE, 2);
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let (mut rate, mut channels, mut int16, mut converted) = (RENDER_RATE, 2usize, false, false);
        if let Err(first) = client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &fmt, None) {
            // A failed Initialize leaves the client unusable: take a fresh one and use the mix format.
            client = activate()?;
            let pf = client.GetMixFormat().map_err(|e| format!("GetMixFormat: {e}"))?;
            let f = std::ptr::read_unaligned(pf);
            let is_float = if f.wFormatTag == 0xFFFE {
                std::ptr::read_unaligned(pf as *const WAVEFORMATEXTENSIBLE).SubFormat.data1 == 3
            } else {
                f.wFormatTag == 3
            };
            let (r, c, bits, tag) = (f.nSamplesPerSec, f.nChannels as usize, f.wBitsPerSample, f.wFormatTag);
            if !((is_float && bits == 32) || (bits == 16 && !is_float)) || c == 0 || r == 0 {
                free_wfx(pf);
                return Err(format!("48 kHz float refused ({first}); mix format unsupported (tag {tag:#x}, {bits} bit, {c} ch)"));
            }
            let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 0, 0, pf, None);
            free_wfx(pf);
            init.map_err(|e| format!("Initialize (48 kHz float: {first}; mix format: {e})"))?;
            (rate, channels, int16, converted) = (r, c, !is_float, true);
        }
        client.SetEventHandle(events.handle()).map_err(|e| format!("SetEventHandle: {e}"))?;
        let render: IAudioRenderClient = client.GetService().map_err(|e| format!("IAudioRenderClient: {e}"))?;
        let buffer_frames = client.GetBufferSize().map_err(|e| format!("GetBufferSize: {e}"))?;
        let stream_latency = client.GetStreamLatency().unwrap_or(0).max(0) as f64 / 10_000.0; // 100 ns -> ms
        let mut period = 0i64;
        let _ = client.GetDevicePeriod(Some(&mut period), None);
        let period_frames = if period > 0 { (period as f64 * rate as f64 / 1e7).ceil() as u32 } else { rate / 100 };
        let target_fill = (period_frames * 2).clamp(1, buffer_frames.max(1));
        let latency_ms = (stream_latency + target_fill as f64 * 1000.0 / rate as f64) as f32;
        Ok(Stream { client, render, dev_id, rate, channels, int16, converted, buffer_frames, target_fill, latency_ms, events })
    }
}

fn render_thread(stop: &Arc<OwnedEvent>, sh: &Shared, fill: &mut (dyn FnMut(&mut [f32]) + Send)) {
    let _com = ComGuard::mta();
    let mut task = 0u32;
    // SAFETY: plain call; the handle is reverted at the end of this function.
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok();
    let changed = match OwnedEvent::new(false) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            sh.error(e);
            return;
        }
    };
    // SAFETY: COM is initialised.
    let en: IMMDeviceEnumerator = match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
        Ok(e) => e,
        Err(e) => {
            sh.error(format!("MMDeviceEnumerator: {e}"));
            return;
        }
    };
    let notifier: IMMNotificationClient = Notifier { changed: changed.clone() }.into();
    // SAFETY: the client object stays alive until it is unregistered below.
    let registered = unsafe { en.RegisterEndpointNotificationCallback(&notifier) }.is_ok();
    let mut had_stream = false;
    loop {
        if wait(&[stop.handle()], 0) == WAIT_OBJECT_0 {
            break;
        }
        match open_stream(&en) {
            Ok(st) => {
                sh.device_rate.store(st.rate, Relaxed);
                sh.converted.store(st.converted, Relaxed);
                sh.latency_bits.store(st.latency_ms.to_bits(), Relaxed);
                if had_stream {
                    sh.reopens.fetch_add(1, Relaxed);
                }
                had_stream = true;
                sh.open.store(true, Relaxed);
                let end = run_stream(&st, &en, stop, &changed, sh, fill);
                sh.open.store(false, Relaxed);
                sh.latency_bits.store(0, Relaxed);
                // SAFETY: stop before the COM objects are dropped.
                unsafe {
                    let _ = st.client.Stop();
                    let _ = st.client.Reset();
                }
                match end {
                    End::Stop => break,
                    End::Reopen(why) => sh.error(format!("re-opening the output: {why}")),
                }
                if idle(stop, &changed, sh, Duration::from_millis(150), fill) {
                    break;
                }
            }
            Err(e) => {
                sh.error(e);
                if idle(stop, &changed, sh, RETRY, fill) {
                    break;
                }
            }
        }
        if sh.failed.load(Relaxed) {
            break;
        }
    }
    if registered {
        // SAFETY: unregisters the client registered above.
        unsafe {
            let _ = en.UnregisterEndpointNotificationCallback(&notifier);
        }
    }
    if let Some(h) = mmcss {
        // SAFETY: handle from AvSetMmThreadCharacteristicsW.
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
}

/// No device: keep pulling the callback at real-time pace and discard. True when asked to stop.
fn idle(stop: &OwnedEvent, changed: &OwnedEvent, sh: &Shared, dur: Duration, fill: &mut (dyn FnMut(&mut [f32]) + Send)) -> bool {
    let t0 = Instant::now();
    let mut last = t0;
    let mut owed = 0.0f64;
    let mut buf = vec![0.0f32; IDLE_CHUNK * 2];
    while t0.elapsed() < dur {
        let w = wait(&[stop.handle(), changed.handle()], 10);
        if w == WAIT_OBJECT_0 {
            return true;
        }
        if w.0 == WAIT_OBJECT_0.0 + 1 {
            return false; // the default device changed: try again now
        }
        let now = Instant::now();
        owed += (now - last).as_secs_f64() * RENDER_RATE as f64;
        last = now;
        while owed >= IDLE_CHUNK as f64 {
            owed -= IDLE_CHUNK as f64;
            if catch_unwind(AssertUnwindSafe(|| fill(&mut buf))).is_err() {
                sh.failed.store(true, Relaxed);
                sh.error("the fill callback panicked".into());
                return true;
            }
        }
        owed = owed.min(RENDER_RATE as f64); // never burst after a stall
    }
    false
}

fn run_stream(st: &Stream, en: &IMMDeviceEnumerator, stop: &OwnedEvent, changed: &OwnedEvent, sh: &Shared, fill: &mut (dyn FnMut(&mut [f32]) + Send)) -> End {
    let mut conv = Convert::new(st.rate);
    let mut stereo: Vec<f32> = Vec::new();
    let mut packf: Vec<f32> = Vec::new();
    let mut packi: Vec<i16> = Vec::new();
    let mut next_poll = Instant::now() + DEVICE_POLL;
    let mut started = false;
    let handles = [stop.handle(), changed.handle(), st.events.handle()];
    loop {
        // Pull audio for the free space; the very first pass fills the queue before Start.
        // SAFETY: all calls below are on the stream's own live COM objects; the buffer pointer is only
        // used between GetBuffer and ReleaseBuffer, for exactly `n` frames.
        unsafe {
            let padding = match st.client.GetCurrentPadding() {
                Ok(p) => p,
                Err(e) => return End::Reopen(format!("GetCurrentPadding: {e}")),
            };
            if started && padding == 0 {
                sh.underruns.fetch_add(1, Relaxed);
            }
            let n = st.target_fill.saturating_sub(padding).min(st.buffer_frames.saturating_sub(padding));
            if n > 0 {
                let p = match st.render.GetBuffer(n) {
                    Ok(p) => p,
                    Err(e) => return End::Reopen(format!("GetBuffer: {e}")),
                };
                let frames = n as usize;
                stereo.clear();
                let r = catch_unwind(AssertUnwindSafe(|| {
                    conv.produce(frames, &mut |b: &mut [f32]| {
                        sh.fills.fetch_add(1, Relaxed);
                        fill(b)
                    }, &mut stereo)
                }));
                if r.is_err() {
                    // Release silence, then stop for good: the callback is broken.
                    std::ptr::write_bytes(p, 0, frames * st.channels * if st.int16 { 2 } else { 4 });
                    let _ = st.render.ReleaseBuffer(n, 0);
                    sh.failed.store(true, Relaxed);
                    sh.error("the fill callback panicked".into());
                    return End::Stop;
                }
                if st.int16 {
                    pack_i16(&stereo, st.channels, &mut packi);
                    std::ptr::copy_nonoverlapping(packi.as_ptr() as *const u8, p, packi.len() * 2);
                } else {
                    pack_f32(&stereo, st.channels, &mut packf);
                    std::ptr::copy_nonoverlapping(packf.as_ptr() as *const u8, p, packf.len() * 4);
                }
                if let Err(e) = st.render.ReleaseBuffer(n, 0) {
                    return End::Reopen(format!("ReleaseBuffer: {e}"));
                }
            }
            if !started {
                if let Err(e) = st.client.Start() {
                    return End::Reopen(format!("Start: {e}"));
                }
                started = true;
            }
        }
        let w = wait(&handles, 500);
        if w == WAIT_OBJECT_0 {
            return End::Stop;
        }
        if w.0 == WAIT_OBJECT_0.0 + 1 {
            return End::Reopen("the default output device changed".into());
        }
        if w != WAIT_TIMEOUT && w.0 != WAIT_OBJECT_0.0 + 2 {
            return End::Reopen(format!("wait failed ({})", w.0));
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + DEVICE_POLL;
            match device_id(en) {
                Ok((_, id)) if id != st.dev_id => return End::Reopen("the default output device changed (poll)".into()),
                Ok(_) => {}
                Err(e) => return End::Reopen(e),
            }
        }
    }
}

// ------------------------------------------------------------ pure conversion

/// Turns 48 kHz stereo pulls into `out_frames` stereo frames at the device rate.
/// Equal rates are a straight copy (bit exact); otherwise linear interpolation.
pub struct Convert {
    step: f64,
    frac: f64,
    src: Vec<f32>,
    chunk: Vec<f32>,
}

impl Convert {
    pub fn new(device_rate: u32) -> Self {
        Self { step: RENDER_RATE as f64 / device_rate.max(1) as f64, frac: 0.0, src: Vec::new(), chunk: vec![0.0; IDLE_CHUNK * 2] }
    }

    /// Appends exactly `out_frames` stereo frames to `out` (cleared by the caller if wanted).
    pub fn produce(&mut self, out_frames: usize, fill: &mut dyn FnMut(&mut [f32]), out: &mut Vec<f32>) {
        if self.step == 1.0 {
            let at = out.len();
            out.resize(at + out_frames * 2, 0.0);
            fill(&mut out[at..]);
            return;
        }
        for _ in 0..out_frames {
            let idx = self.frac as usize;
            while self.src.len() / 2 < idx + 2 {
                self.chunk.iter_mut().for_each(|s| *s = 0.0);
                fill(&mut self.chunk);
                self.src.extend_from_slice(&self.chunk);
            }
            let t = (self.frac - idx as f64) as f32;
            for c in 0..2 {
                let (a, b) = (self.src[idx * 2 + c], self.src[idx * 2 + 2 + c]);
                out.push(a + (b - a) * t);
            }
            self.frac += self.step;
        }
        let used = self.frac as usize;
        self.src.drain(..(used * 2).min(self.src.len()));
        self.frac -= used as f64;
    }
}

fn clean(x: f32) -> f32 {
    if x.is_finite() { x.clamp(-1.0, 1.0) } else { 0.0 }
}

/// Stereo to `channels` interleaved f32: mono is the average, more than two get L and R on the first two.
/// NaN and infinity become 0, everything is limited to +-1.
pub fn pack_f32(stereo: &[f32], channels: usize, out: &mut Vec<f32>) {
    out.clear();
    for f in stereo.chunks_exact(2) {
        let (l, r) = (clean(f[0]), clean(f[1]));
        match channels {
            0 => {}
            1 => out.push((l + r) * 0.5),
            c => {
                out.push(l);
                out.push(r);
                out.extend(std::iter::repeat_n(0.0, c - 2));
            }
        }
    }
}

/// Same as [`pack_f32`] into 16-bit integers.
pub fn pack_i16(stereo: &[f32], channels: usize, out: &mut Vec<i16>) {
    let mut tmp = Vec::new();
    pack_f32(stereo, channels, &mut tmp);
    out.clear();
    out.extend(tmp.iter().map(|&v| (v * 32767.0).round() as i16));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp_fill(counter: &mut f32) -> impl FnMut(&mut [f32]) + '_ {
        move |b: &mut [f32]| {
            for f in b.chunks_exact_mut(2) {
                f[0] = *counter;
                f[1] = -*counter;
                *counter += 1.0;
            }
        }
    }

    #[test]
    fn same_rate_is_a_bit_exact_copy() {
        let mut c = Convert::new(48_000);
        let mut n = 0.0;
        let mut out = Vec::new();
        c.produce(5, &mut ramp_fill(&mut n), &mut out);
        c.produce(3, &mut ramp_fill(&mut n), &mut out);
        let want: Vec<f32> = (0..8).flat_map(|i| [i as f32, -(i as f32)]).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn rate_conversion_follows_a_ramp_and_keeps_the_ratio() {
        // 44.1 kHz device: 441 out frames consume 480 source frames. A ramp stays a ramp.
        let mut c = Convert::new(44_100);
        let mut n = 0.0;
        let mut out = Vec::new();
        for _ in 0..10 {
            c.produce(441, &mut ramp_fill(&mut n), &mut out);
        }
        let l: Vec<f32> = out.chunks(2).map(|f| f[0]).collect();
        for (i, v) in l.iter().enumerate() {
            let want = i as f32 * 48_000.0 / 44_100.0;
            assert!((v - want).abs() < 0.01 * (1.0 + want * 1e-4), "frame {i}: {v} vs {want}");
        }
        // Pulled no more than a chunk ahead.
        assert!(n <= 4410.0 * 48_000.0 / 44_100.0 + 2.0 * IDLE_CHUNK as f32, "{n}");
        // Up-conversion (device 96 kHz) interpolates between samples.
        let mut c = Convert::new(96_000);
        let mut n = 0.0;
        let mut out = Vec::new();
        c.produce(8, &mut ramp_fill(&mut n), &mut out);
        let l: Vec<f32> = out.chunks(2).map(|f| f[0]).collect();
        assert_eq!(l, [0.0, 0.5, 1.0, 1.5, 2.0, 2.5, 3.0, 3.5]);
    }

    #[test]
    fn packing_layouts_and_sanitising() {
        let st = [0.5, -0.5, f32::NAN, f32::INFINITY, 3.0, -3.0];
        let mut o = Vec::new();
        pack_f32(&st, 2, &mut o);
        assert_eq!(o, [0.5, -0.5, 0.0, 0.0, 1.0, -1.0]);
        pack_f32(&st, 6, &mut o);
        assert_eq!(o.len(), 18);
        assert_eq!(&o[..6], &[0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);
        pack_f32(&st, 1, &mut o);
        assert_eq!(o, [0.0, 0.0, 0.0]);
        let mut i = Vec::new();
        pack_i16(&st, 2, &mut i);
        assert_eq!(i, [16384, -16384, 0, 0, 32767, -32767]);
    }

    /// WASAPI open and close with silence only: no sound. Needs a render device, so it only runs
    /// with `AIRLINK_RENDER_TEST=1 cargo test -p airlink-media -- --ignored render_open_close`.
    #[test]
    #[ignore]
    fn render_open_close_silence() {
        if std::env::var("AIRLINK_RENDER_TEST").is_err() {
            eprintln!("skipped: set AIRLINK_RENDER_TEST=1");
            return;
        }
        let s = probe_default_device(300).expect("open the default render device");
        eprintln!("{s:?}");
        assert!(s.open && s.latency_ms > 0.0 && s.latency_ms < 1000.0, "{s:?}");
        assert!(s.fills > 0, "{s:?}");
        // Twice in a row: the first close must leave nothing behind.
        let s = probe_default_device(100).expect("open again");
        assert!(s.open, "{s:?}");
    }
}
