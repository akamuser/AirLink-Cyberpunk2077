//! Glue between the AirPlay receiver (`airlink-raop`) and the engine:
//! - [`EngineEvents`] implements the receiver's `Events`: decoded audio goes to
//!   the local stream and to the engine, metadata/progress/flush to the engine.
//! - [`BridgeApprover`] hands approval prompts to the engine (and so to the
//!   window) and waits for the answer.

use crate::engine::{send_audio, ApMsg, Chunk, Msg};
use crate::state::SourceKind;
use airlink_raop::access::{ApprovalAnswer, ApprovalRequest, Approver};
use airlink_raop::dmap::TrackMeta;
use airlink_raop::rtp::PcmSink;
use airlink_raop::server::{Events, SessionInfo};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The receiver's event sink. One per process; cheap to clone the senders.
pub struct EngineEvents {
    tx: SyncSender<Msg>,
    stream: Option<airlink_stream::StreamHandle>,
    /// The connection the engine was last told about.
    announced: Mutex<Option<u64>>,
    /// The connected phone sends no audio (see `PcmSink::no_audio`).
    no_audio: Arc<AtomicBool>,
}

impl EngineEvents {
    pub fn new(tx: SyncSender<Msg>, stream: Option<airlink_stream::StreamHandle>) -> Self {
        Self { tx, stream, announced: Mutex::new(None), no_audio: Arc::default() }
    }

    /// A phone is connected, but not one packet of its audio arrived.
    pub fn no_audio(&self) -> bool {
        self.no_audio.load(Relaxed)
    }

    fn send(&self, m: ApMsg) {
        // Control messages are rare; if the queue is full something is badly
        // wrong and dropping beats blocking the RTSP thread.
        let _ = self.tx.try_send(Msg::Ap(m));
    }

    /// Tell the engine about a connection the first time it is seen, so a
    /// metadata message that races the sink opening is not lost.
    fn announce(&self, s: &SessionInfo) {
        let mut a = lock(&self.announced);
        if *a != Some(s.conn_id) {
            *a = Some(s.conn_id);
            self.send(ApMsg::SessionStart { conn_id: s.conn_id, label: s.label.clone(), rate: s.rate });
        }
    }
}

struct EngineSink {
    tx: SyncSender<Msg>,
    stream: Option<airlink_stream::StreamHandle>,
    rate: u32,
    channels: u16,
    no_audio: Arc<AtomicBool>,
}

impl PcmSink for EngineSink {
    fn no_audio(&mut self, on: bool) {
        self.no_audio.store(on, Relaxed);
    }

    fn pcm(&mut self, samples: &[i16]) {
        if let Some(st) = &self.stream {
            st.push(samples, self.rate, self.channels);
        }
        // Dropping audio when the engine is far behind is fine: positions come
        // from the clock, not from counting samples.
        send_audio(&self.tx, Chunk { src: SourceKind::AirPlay, rate: self.rate, channels: self.channels, data: samples.to_vec() });
    }
}

impl Events for EngineEvents {
    fn open_sink(&self, s: &SessionInfo) -> Box<dyn PcmSink> {
        self.announce(s);
        if let Some(st) = &self.stream {
            st.flush(); // a new session starts clean
        }
        self.no_audio.store(false, Relaxed);
        Box::new(EngineSink { tx: self.tx.clone(), stream: self.stream.clone(), rate: s.rate, channels: s.channels, no_audio: self.no_audio.clone() })
    }

    fn metadata(&self, s: &SessionInfo, m: &TrackMeta) {
        self.announce(s);
        self.send(ApMsg::Metadata(m.clone()));
    }

    fn artwork(&self, s: &SessionInfo, mime: &str, data: &[u8]) {
        self.announce(s);
        let none = data.is_empty() || mime.contains("none");
        self.send(ApMsg::Artwork(if none { None } else { Some(Arc::new(data.to_vec())) }));
    }

    fn progress(&self, s: &SessionInfo, start: u32, cur: u32, end: u32) {
        self.announce(s);
        self.send(ApMsg::Progress { start, cur, end });
    }

    fn volume(&self, _s: &SessionInfo, db: f32) {
        if let Some(st) = &self.stream {
            st.set_gain_db(db);
        }
    }

    fn flush(&self, s: &SessionInfo, _rtptime: Option<u32>) {
        self.announce(s);
        self.send(ApMsg::Flush);
    }

    fn session_end(&self, s: &SessionInfo) {
        if let Some(st) = &self.stream {
            st.flush();
        }
        self.send(ApMsg::SessionEnd { conn_id: s.conn_id });
        let mut a = lock(&self.announced);
        if *a == Some(s.conn_id) {
            *a = None;
        }
    }
}

/// Approver that shows the prompt in the window: the request goes to the
/// engine, the answer comes back through `Cmd::Answer`. Create it before the
/// access gate, attach the engine's sender after `engine::start`.
#[derive(Default)]
pub struct BridgeApprover {
    tx: Mutex<Option<SyncSender<Msg>>>,
}

impl BridgeApprover {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, tx: SyncSender<Msg>) {
        *lock(&self.tx) = Some(tx);
    }
}

impl Approver for BridgeApprover {
    fn ask(&self, req: &ApprovalRequest) -> ApprovalAnswer {
        let Some(tx) = lock(&self.tx).clone() else { return ApprovalAnswer::Deny };
        let (reply, rx) = sync_channel(1);
        if tx.try_send(Msg::Approval { req: req.clone(), reply }).is_err() {
            return ApprovalAnswer::Deny;
        }
        match rx.recv_timeout(req.timeout + Duration::from_millis(500)) {
            Ok(a) => a,
            Err(RecvTimeoutError::Timeout) => ApprovalAnswer::Timeout,
            // The engine dropped the request (queue full, expired, stopped).
            Err(RecvTimeoutError::Disconnected) => ApprovalAnswer::Timeout,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    fn req(timeout: Duration) -> ApprovalRequest {
        ApprovalRequest {
            req_id: 7,
            label: "Phone".into(),
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mac: None,
            host: None,
            timeout,
            denials: 0,
            recommend_block: false,
        }
    }

    #[test]
    fn denies_without_engine() {
        assert_eq!(BridgeApprover::new().ask(&req(Duration::from_secs(1))), ApprovalAnswer::Deny);
    }

    #[test]
    fn answer_round_trip_and_timeout() {
        let (tx, rx) = sync_channel::<Msg>(4);
        let b = Arc::new(BridgeApprover::new());
        b.attach(tx);
        let b2 = b.clone();
        let h = std::thread::spawn(move || b2.ask(&req(Duration::from_secs(5))));
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            Msg::Approval { req, reply } => {
                assert_eq!(req.req_id, 7);
                reply.send(ApprovalAnswer::Always).unwrap();
            }
            _ => panic!("expected an approval"),
        }
        assert_eq!(h.join().unwrap(), ApprovalAnswer::Always);
        // Nobody answers: the engine side is dropped.
        let t0 = Instant::now();
        let h = std::thread::spawn(move || b.ask(&req(Duration::from_millis(200))));
        let m = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(m);
        assert_eq!(h.join().unwrap(), ApprovalAnswer::Timeout);
        assert!(t0.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn events_announce_session_once_and_forward() {
        let (tx, rx) = sync_channel::<Msg>(64);
        let ev = EngineEvents::new(tx, None);
        let info = SessionInfo {
            conn_id: 3,
            peer: "127.0.0.1:1".parse().unwrap(),
            label: "Phone".into(),
            dacp_id: None,
            codec: "ALAC".into(),
            rate: 44100,
            channels: 2,
        };
        ev.progress(&info, 0, 10, 100);
        ev.metadata(&info, &TrackMeta { title: Some("T".into()), ..Default::default() });
        let mut sink = ev.open_sink(&info);
        sink.pcm(&[1, 2, 3, 4]);
        sink.no_audio(true);
        assert!(ev.no_audio());
        sink.no_audio(false);
        assert!(!ev.no_audio());
        ev.artwork(&info, "image/none", &[]);
        ev.session_end(&info);
        let mut kinds = Vec::new();
        while let Ok(m) = rx.try_recv() {
            kinds.push(match m {
                Msg::Ap(ApMsg::SessionStart { conn_id, .. }) => format!("start{conn_id}"),
                Msg::Ap(ApMsg::Progress { .. }) => "progress".into(),
                Msg::Ap(ApMsg::Metadata(_)) => "meta".into(),
                Msg::Ap(ApMsg::Artwork(a)) => format!("art{}", a.is_some()),
                Msg::Ap(ApMsg::SessionEnd { .. }) => "end".into(),
                Msg::Audio(c) => format!("audio{}", c.data.len()),
                _ => "other".into(),
            });
        }
        assert_eq!(kinds, ["start3", "progress", "meta", "audio4", "artfalse", "end"]);
    }
}
