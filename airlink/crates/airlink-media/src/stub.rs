//! Non-Windows stub: everything reports "unsupported".

use crate::types::*;
use std::sync::mpsc::Receiver;

const UNSUPPORTED: &str = "unsupported on this platform";

pub const CAPTURE_RATE: u32 = 48_000;
pub const CAPTURE_CHANNELS: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTarget {
    Pid(u32),
    SystemDefault,
}

pub struct MediaWatcher {
    events: Receiver<MediaEvent>,
}

impl MediaWatcher {
    pub fn start() -> Result<MediaWatcher, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn events(&self) -> &Receiver<MediaEvent> {
        &self.events
    }
    pub fn sessions(&self) -> Vec<SessionInfo> {
        Vec::new()
    }
    pub fn now_playing(&self, _s: &Selection) -> Option<NowPlaying> {
        None
    }
    pub fn control(&self, _s: &Selection, _c: Control) -> Result<bool, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn play(&self, s: &Selection) -> Result<bool, String> {
        self.control(s, Control::Play)
    }
    pub fn pause(&self, s: &Selection) -> Result<bool, String> {
        self.control(s, Control::Pause)
    }
    pub fn toggle(&self, s: &Selection) -> Result<bool, String> {
        self.control(s, Control::Toggle)
    }
    pub fn next(&self, s: &Selection) -> Result<bool, String> {
        self.control(s, Control::Next)
    }
    pub fn previous(&self, s: &Selection) -> Result<bool, String> {
        self.control(s, Control::Previous)
    }
}

pub struct AppCapture;

impl AppCapture {
    pub fn start(
        _target: CaptureTarget,
        _on_audio: impl FnMut(&[f32], u32, u16) + Send + 'static,
    ) -> Result<AppCapture, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn rate(&self) -> u32 {
        CAPTURE_RATE
    }
    pub fn channels(&self) -> u16 {
        CAPTURE_CHANNELS
    }
}

pub fn list_processes() -> Vec<ProcEntry> {
    Vec::new()
}
pub fn pid_for_session(_s: &SessionInfo) -> Option<u32> {
    None
}
pub fn pid_for_exe(_exe: &str) -> Option<u32> {
    None
}
pub fn emit_tone(_f: f32, _dbfs: f32, _secs: f32) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

pub const RENDER_RATE: u32 = 48_000;

#[derive(Clone, Debug, PartialEq, Default)]
pub struct RenderStats {
    pub open: bool,
    pub latency_ms: f32,
    pub device_rate: u32,
    pub converted: bool,
    pub reopens: u32,
    pub underruns: u64,
    pub fills: u64,
    pub failed: bool,
    pub last_error: Option<String>,
}

pub struct Renderer;

impl Renderer {
    pub fn start(_fill: impl FnMut(&mut [f32]) + Send + 'static) -> Result<Renderer, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn wait_open(&self, _t: std::time::Duration) -> bool {
        false
    }
    pub fn stats(&self) -> RenderStats {
        RenderStats::default()
    }
    pub fn latency_ms(&self) -> Option<f32> {
        None
    }
}

pub fn probe_default_device(_ms: u32) -> Result<RenderStats, String> {
    Err(UNSUPPORTED.into())
}
