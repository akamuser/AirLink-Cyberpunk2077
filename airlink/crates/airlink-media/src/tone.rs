//! Tiny WASAPI render helper used only for self tests: plays a very quiet
//! sine on the default render device.

use crate::capture::{ComGuard, free_wfx};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

/// Render `freq_hz` at `dbfs` (e.g. -50.0) for `seconds` (max 10) on the
/// default render device (shared mode, device mix format).
pub fn emit_tone(freq_hz: f32, dbfs: f32, seconds: f32) -> Result<(), String> {
    let seconds = seconds.clamp(0.1, 10.0);
    let amp = 10f32.powf(dbfs.min(0.0) / 20.0);
    let _com = ComGuard::mta();
    // SAFETY: COM initialised above; all pointers below come from WASAPI
    // and are used within their documented lifetimes.
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("enumerator: {e}"))?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| format!("no render device: {e}"))?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| format!("activate: {e}"))?;
        let pf = client.GetMixFormat().map_err(|e| format!("mix format: {e}"))?;
        let f = std::ptr::read_unaligned(pf);
        let (tag, ch, rate, bits) = (f.wFormatTag, f.nChannels as usize, f.nSamplesPerSec, f.wBitsPerSample);
        let is_float = if tag == 0xFFFE {
            let ext = std::ptr::read_unaligned(pf as *const WAVEFORMATEXTENSIBLE);
            ext.SubFormat.data1 == 3
        } else {
            tag == 3
        };
        let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, pf, None);
        free_wfx(pf);
        init.map_err(|e| format!("Initialize: {e}"))?;
        if !(is_float && bits == 32) && bits != 16 {
            return Err(format!("unsupported mix format tag={tag} bits={bits}"));
        }
        let buf_frames = client.GetBufferSize().map_err(|e| format!("buffer size: {e}"))?;
        let render: IAudioRenderClient = client.GetService().map_err(|e| format!("render client: {e}"))?;
        let total = (rate as f32 * seconds) as u64;
        let mut written: u64 = 0;
        let w = std::f64::consts::TAU * freq_hz as f64 / rate as f64;
        let fill = |frames: u32, written: &mut u64| -> Result<(), String> {
            if frames == 0 {
                return Ok(());
            }
            let p = render.GetBuffer(frames).map_err(|e| format!("GetBuffer: {e}"))?;
            for i in 0..frames as usize {
                let v = amp * (w * (*written + i as u64) as f64).sin() as f32;
                for c in 0..ch {
                    if is_float && bits == 32 {
                        *(p as *mut f32).add(i * ch + c) = v;
                    } else {
                        *(p as *mut i16).add(i * ch + c) = (v * 32767.0) as i16;
                    }
                }
            }
            render.ReleaseBuffer(frames, 0).map_err(|e| format!("ReleaseBuffer: {e}"))?;
            *written += frames as u64;
            Ok(())
        };
        fill(buf_frames / 2, &mut written)?;
        client.Start().map_err(|e| format!("Start: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs_f32(seconds + 3.0);
        while written < total && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            let pad = client.GetCurrentPadding().map_err(|e| format!("padding: {e}"))?;
            let avail = buf_frames.saturating_sub(pad).min((total - written) as u32);
            fill(avail, &mut written)?;
        }
        let drain = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < drain && client.GetCurrentPadding().unwrap_or(0) > 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = client.Stop();
    }
    Ok(())
}
