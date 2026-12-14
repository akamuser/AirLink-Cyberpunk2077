//! WASAPI capture: per-process loopback (Win10 2004+) and classic system
//! loopback. Read-only: nothing is muted or rerouted.

use std::mem::ManuallyDrop;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, Ref, implement};

/// Fixed capture format for `Pid` targets (and requested for system loopback).
pub const CAPTURE_RATE: u32 = 48_000;
pub const CAPTURE_CHANNELS: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    /// Process tree rooted at this PID (process loopback).
    Pid(u32),
    /// Everything the default render endpoint plays.
    SystemDefault,
}

/// Owned Win32 event handle.
pub(crate) struct OwnedEvent(HANDLE);
// SAFETY: a Win32 event handle may be used from any thread.
unsafe impl Send for OwnedEvent {}
// SAFETY: SetEvent/Wait on the same event handle are thread-safe.
unsafe impl Sync for OwnedEvent {}
impl OwnedEvent {
    pub(crate) fn new(manual: bool) -> Result<Self, String> {
        // SAFETY: no attributes, no name; returns a fresh handle.
        unsafe { CreateEventW(None, manual, false, None) }
            .map(OwnedEvent)
            .map_err(|e| format!("CreateEvent: {e}"))
    }
    pub(crate) fn set(&self) {
        // SAFETY: handle is valid for the lifetime of self.
        let _ = unsafe { SetEvent(self.0) };
    }
    pub(crate) fn handle(&self) -> HANDLE {
        self.0
    }
}
impl Drop for OwnedEvent {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it exactly once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// RAII COM initialisation for the current thread (MTA).
pub(crate) struct ComGuard(bool);
impl ComGuard {
    pub(crate) fn mta() -> ComGuard {
        // SAFETY: standard per-thread COM init; balanced in Drop only when
        // it succeeded (S_OK / S_FALSE).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ComGuard(hr.is_ok())
    }
}
impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Handler {
    done: Arc<OwnedEvent>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Handler_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        self.done.set();
        Ok(())
    }
}

pub(crate) fn wave_format_f32(rate: u32, channels: u16) -> WAVEFORMATEX {
    let block = channels * 4;
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * block as u32,
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Activate an `IAudioClient` that loops back the tree of `pid`.
fn activate_process_loopback(pid: u32) -> Result<IAudioClient, String> {
    // Heap-allocated: if activation times out we return while the async
    // operation might still read the blob, so on that path it is leaked
    // instead of freed (see below).
    let mut params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        ..Default::default()
    });
    params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
        TargetProcessId: pid,
        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    };
    let mut inner: PROPVARIANT_0_0_0 = PROPVARIANT_0_0_0::default();
    inner.blob = BLOB {
        cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        pBlobData: (&mut *params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
    };
    // PROPVARIANT implements Drop (PropVariantClear would free the blob
    // pointer, which is a stack address), so it is wrapped in ManuallyDrop
    // and intentionally never cleared. `params` outlives every use below.
    let pv = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: inner,
            }),
        },
    });

    let done = Arc::new(OwnedEvent::new(true)?);
    let handler: IActivateAudioInterfaceCompletionHandler = Handler { done: done.clone() }.into();
    // SAFETY: `pv` points to a valid blob (`params`) that lives until after
    // the call returns; ActivateAudioInterfaceAsync copies it. The handler
    // is a live COM object (agile by default in `#[implement]`).
    let op = unsafe {
        ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv as *const PROPVARIANT), &handler)
    }
    .map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;

    // SAFETY: valid event handle.
    let w = unsafe { WaitForSingleObject(done.handle(), 6000) };
    if w != WAIT_OBJECT_0 {
        // The operation may still complete later and touch `params`: leak it
        // (a few bytes, only on this rare path) rather than risk a use-after-free.
        std::mem::forget(params);
        return Err("process loopback activation timed out".into());
    }
    let mut hr = windows::core::HRESULT(0);
    let mut unk: Option<windows::core::IUnknown> = None;
    // SAFETY: out pointers reference live locals.
    unsafe { op.GetActivateResult(&mut hr, &mut unk) }.map_err(|e| format!("GetActivateResult: {e}"))?;
    hr.ok().map_err(|e| format!("process loopback activation failed (pid {pid}): {e}"))?;
    let unk = unk.ok_or("activation returned no interface")?;
    unk.cast::<IAudioClient>().map_err(|e| format!("cast IAudioClient: {e}"))
}

fn default_render_client() -> Result<IAudioClient, String> {
    // SAFETY: standard MMDevice enumeration, COM is initialised on this thread.
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("MMDeviceEnumerator: {e}"))?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("no default render device: {e}"))?;
        dev.Activate::<IAudioClient>(CLSCTX_ALL, None).map_err(|e| format!("Activate IAudioClient: {e}"))
    }
}

pub struct AppCapture {
    stop: Arc<OwnedEvent>,
    join: Option<JoinHandle<()>>,
    rate: u32,
    channels: u16,
}

impl AppCapture {
    /// Start capturing. `on_audio(interleaved_f32, rate, channels)` is called
    /// on the capture thread; keep it fast. Packets keep arriving while the
    /// target is silent (all-zero or flagged silent; observed 2026-12-13), but
    /// they carry no timestamps: count samples from capture start for timing.
    pub fn start(
        target: CaptureTarget,
        mut on_audio: impl FnMut(&[f32], u32, u16) + Send + 'static,
    ) -> Result<AppCapture, String> {
        let stop = Arc::new(OwnedEvent::new(true)?);
        let stop2 = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let join = std::thread::Builder::new()
            .name("airlink-capture".into())
            .spawn(move || {
                let r = catch_unwind(AssertUnwindSafe(|| {
                    capture_thread(target, &stop2, &ready_tx, &mut on_audio)
                }));
                match r {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        let _ = ready_tx.try_send(Err(e));
                    }
                    Err(_) => {
                        let _ = ready_tx.try_send(Err("capture thread panicked".into()));
                    }
                }
            })
            .map_err(|e| format!("spawn: {e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Ok(())) => Ok(AppCapture { stop, join: Some(join), rate: CAPTURE_RATE, channels: CAPTURE_CHANNELS }),
            Ok(Err(e)) => {
                stop.set();
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                stop.set();
                Err("capture start timed out".into())
            }
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }
    pub fn channels(&self) -> u16 {
        self.channels
    }
}

impl Drop for AppCapture {
    fn drop(&mut self) {
        self.stop.set();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn capture_thread(
    target: CaptureTarget,
    stop: &Arc<OwnedEvent>,
    ready: &mpsc::SyncSender<Result<(), String>>,
    on_audio: &mut (impl FnMut(&[f32], u32, u16) + Send),
) -> Result<(), String> {
    let _com = ComGuard::mta();
    let client = match target {
        CaptureTarget::Pid(pid) => activate_process_loopback(pid)?,
        CaptureTarget::SystemDefault => default_render_client()?,
    };
    let fmt = wave_format_f32(CAPTURE_RATE, CAPTURE_CHANNELS);
    let buf_ready = OwnedEvent::new(false)?;
    let base = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    // The device may refuse a format that is not its mix format unless
    // AUTOCONVERTPCM is set (needed for the system loopback; the process
    // loopback client accepts our format directly).
    let attempts: &[u32] = &[
        base,
        base | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | 0x0800_0000, /* SRC_DEFAULT_QUALITY */
    ];
    let mut last_err = String::new();
    let mut inited = false;
    let mut client = client;
    for (i, flags) in attempts.iter().enumerate() {
        // SAFETY: `fmt` outlives the call; Initialize copies it.
        let r = unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, *flags, 200_000, 0, &fmt, None) };
        match r {
            Ok(()) => {
                inited = true;
                break;
            }
            Err(e) => {
                last_err = format!("IAudioClient::Initialize: {e}");
                // A failed Initialize leaves the client unusable; re-activate.
                if i + 1 < attempts.len() {
                    client = match target {
                        CaptureTarget::Pid(pid) => activate_process_loopback(pid)?,
                        CaptureTarget::SystemDefault => default_render_client()?,
                    };
                }
            }
        }
    }
    if !inited {
        return Err(last_err);
    }
    // SAFETY: event handle is valid for the whole loop.
    unsafe { client.SetEventHandle(buf_ready.handle()) }.map_err(|e| format!("SetEventHandle: {e}"))?;
    // SAFETY: client is initialised.
    let cap: IAudioCaptureClient =
        unsafe { client.GetService() }.map_err(|e| format!("IAudioCaptureClient: {e}"))?;
    // SAFETY: client is initialised.
    unsafe { client.Start() }.map_err(|e| format!("Start: {e}"))?;
    let _ = ready.try_send(Ok(()));

    let handles = [stop.handle(), buf_ready.handle()];
    let mut silence: Vec<f32> = Vec::new();
    'outer: loop {
        // SAFETY: both handles are valid.
        let w = unsafe { WaitForMultipleObjects(&handles, false, 100) };
        if w == WAIT_OBJECT_0 {
            break;
        }
        loop {
            // SAFETY: `cap` is a valid initialised capture client.
            let n = match unsafe { cap.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => break 'outer, // device lost / invalidated
            };
            if n == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames: u32 = 0;
            let mut flags: u32 = 0;
            // SAFETY: out pointers reference live locals.
            if unsafe { cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }.is_err() {
                break 'outer;
            }
            let samples = frames as usize * CAPTURE_CHANNELS as usize;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
            let cb = catch_unwind(AssertUnwindSafe(|| {
                if silent || samples == 0 {
                    silence.clear();
                    silence.resize(samples, 0.0);
                    on_audio(&silence, CAPTURE_RATE, CAPTURE_CHANNELS);
                } else {
                    // SAFETY: WASAPI guarantees `frames` frames of our
                    // 32-bit float format at `data` until ReleaseBuffer;
                    // the buffer is 4-byte aligned for float data.
                    let s = unsafe { std::slice::from_raw_parts(data as *const f32, samples) };
                    on_audio(s, CAPTURE_RATE, CAPTURE_CHANNELS);
                }
            }));
            // SAFETY: releases exactly the frames obtained above.
            let _ = unsafe { cap.ReleaseBuffer(frames) };
            if cb.is_err() {
                break 'outer; // callback panicked: stop cleanly
            }
        }
    }
    // SAFETY: stop the stream before the client is dropped.
    let _ = unsafe { client.Stop() };
    Ok(())
}

/// Free a mix format returned by `GetMixFormat`.
pub(crate) fn free_wfx(p: *mut WAVEFORMATEX) {
    // SAFETY: the pointer came from GetMixFormat (CoTaskMemAlloc).
    unsafe { CoTaskMemFree(Some(p as *const _)) };
}
