//! Windows System Media Transport Controls watcher (WinRT).
//!
//! One worker thread (MTA) owns every WinRT object. WinRT events
//! (`SessionsChanged`, `CurrentSessionChanged`, and per session
//! `MediaPropertiesChanged`, `PlaybackInfoChanged`,
//! `TimelinePropertiesChanged`) only *wake* the worker; the worker then
//! re-reads everything. It also wakes every 250 ms regardless, so a lost or
//! late event costs at most 250 ms. Media properties are re-read when the
//! event fired, and at least every 3 s as a safety net.

use crate::types::*;
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Foundation::{AsyncStatus, IAsyncOperation, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as WStatus,
};
use windows::Storage::Streams::{Buffer, DataReader, InputStreamOptions};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::RuntimeType;

const TICK: Duration = Duration::from_millis(250);
const PROPS_REFRESH: Duration = Duration::from_secs(3);
/// After a track change the cover is checked again for this long (every second):
/// browsers often publish the new title first and the new cover a moment later,
/// so the first fetch can still return the previous song's image.
const THUMB_SETTLE: Duration = Duration::from_secs(12);
const THUMB_SETTLE_REFRESH: Duration = Duration::from_secs(1);
const ASYNC_TIMEOUT: Duration = Duration::from_secs(4);
const EVENT_QUEUE: usize = 256;

enum Msg {
    Wake,
    Stop,
    Cmd(Selection, Control, SyncSender<Result<bool, String>>),
}

#[derive(Default)]
struct SessState {
    info: Option<SessionInfo>,
    title: String,
    artist: String,
    album: String,
    album_artist: String,
    track_number: u32,
    status: Option<PlaybackStatus>,
    timeline: Option<Timeline>,
    tracker: PositionTracker,
    thumb: Option<Arc<Vec<u8>>>,
    thumb_version: u64,
}

#[derive(Default)]
struct State {
    /// In SMTC order.
    sessions: Vec<SessState>,
}

struct Shared {
    state: Mutex<State>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct MediaWatcher {
    shared: Arc<Shared>,
    tx: SyncSender<Msg>,
    events: Receiver<MediaEvent>,
    join: Option<JoinHandle<()>>,
}

impl MediaWatcher {
    /// Start the watcher thread. Fails (with a message) when SMTC is not
    /// available (older Windows, service not running).
    pub fn start() -> Result<MediaWatcher, String> {
        let shared = Arc::new(Shared { state: Mutex::new(State::default()) });
        let (tx, rx) = mpsc::sync_channel::<Msg>(64);
        let (ev_tx, ev_rx) = mpsc::sync_channel::<MediaEvent>(EVENT_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker_shared = shared.clone();
        let wake_tx = tx.clone();
        let join = std::thread::Builder::new()
            .name("airlink-smtc".into())
            .spawn(move || {
                let r = catch_unwind(AssertUnwindSafe(|| {
                    worker(worker_shared, rx, wake_tx, ev_tx, ready_tx.clone())
                }));
                if r.is_err() {
                    let _ = ready_tx.try_send(Err("smtc worker panicked".into()));
                }
            })
            .map_err(|e| format!("cannot spawn smtc thread: {e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(MediaWatcher { shared, tx, events: ev_rx, join: Some(join) }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = tx.try_send(Msg::Stop);
                Err("timed out starting the media session manager".into())
            }
        }
    }

    /// Event stream. The queue is bounded (256); when nobody drains it the
    /// newest events are dropped, the snapshot API stays correct.
    pub fn events(&self) -> &Receiver<MediaEvent> {
        &self.events
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        lock(&self.shared.state).sessions.iter().filter_map(|s| s.info.clone()).collect()
    }

    pub fn now_playing(&self, selection: &Selection) -> Option<NowPlaying> {
        let st = lock(&self.shared.state);
        let s = select(&st, selection)?;
        let info = s.info.as_ref()?;
        let now_unix = unix_ms_now();
        let status = s.status.unwrap_or(PlaybackStatus::Stopped);
        let playing = status.is_playing();
        let (duration_ms, position_ms, updated) = match &s.timeline {
            Some(tl) => (
                tl.duration_ms(),
                Some(tl.estimate_ms(now_unix, playing)),
                (tl.last_updated_unix_ms > 0)
                    .then(|| UNIX_EPOCH + Duration::from_millis(tl.last_updated_unix_ms as u64)),
            ),
            None => (None, None, None),
        };
        Some(NowPlaying {
            session_id: info.id.clone(),
            title: s.title.clone(),
            artist: s.artist.clone(),
            album: s.album.clone(),
            album_artist: s.album_artist.clone(),
            track_number: s.track_number,
            duration_ms,
            position_ms,
            position_updated: updated,
            position_at: Instant::now(),
            playing,
            status,
            thumbnail: s.thumb.clone(),
            thumbnail_version: s.thumb_version,
        })
    }

    /// Send a control command. Returns `Ok(true)` when the app accepted it.
    pub fn control(&self, selection: &Selection, c: Control) -> Result<bool, String> {
        let (rtx, rrx) = mpsc::sync_channel(1);
        self.tx
            .try_send(Msg::Cmd(selection.clone(), c, rtx))
            .map_err(|e| format!("command queue: {e}"))?;
        rrx.recv_timeout(Duration::from_secs(8)).map_err(|_| "command timed out".to_string())?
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

impl Drop for MediaWatcher {
    fn drop(&mut self) {
        // The queue may be full; the worker also exits when it disconnects.
        let _ = self.tx.try_send(Msg::Stop);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn unix_ms_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn select<'a>(st: &'a State, sel: &Selection) -> Option<&'a SessState> {
    match sel {
        Selection::Session(id) => st
            .sessions
            .iter()
            .find(|s| s.info.as_ref().is_some_and(|i| &i.id == id)),
        Selection::Auto => {
            let playing = |s: &&SessState| s.status == Some(PlaybackStatus::Playing);
            let current = |s: &&SessState| s.info.as_ref().is_some_and(|i| i.is_current);
            st.sessions
                .iter()
                .filter(playing)
                .find(current)
                .or_else(|| st.sessions.iter().find(playing))
                .or_else(|| st.sessions.iter().find(current))
                .or_else(|| st.sessions.first())
        }
    }
}

// ---------------------------------------------------------------------
// worker
// ---------------------------------------------------------------------

struct Live {
    session: Session,
    dirty: Arc<AtomicBool>,
    tokens: [i64; 3],
    last_props: Option<Instant>,
    /// Re-check the cover until then (see [`THUMB_SETTLE`]).
    thumb_settle_until: Option<Instant>,
}

impl Live {
    fn detach(&self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.tokens[0]);
        let _ = self.session.RemovePlaybackInfoChanged(self.tokens[1]);
        let _ = self.session.RemoveTimelinePropertiesChanged(self.tokens[2]);
    }
}

fn wake(tx: &SyncSender<Msg>) {
    // Full queue means a wake is already pending.
    if let Err(TrySendError::Disconnected(_)) = tx.try_send(Msg::Wake) {}
}

fn emit(ev: &SyncSender<MediaEvent>, e: MediaEvent) {
    let _ = ev.try_send(e);
}

fn worker(
    shared: Arc<Shared>,
    rx: Receiver<Msg>,
    wake_tx: SyncSender<Msg>,
    ev: SyncSender<MediaEvent>,
    ready: SyncSender<Result<(), String>>,
) {
    // SAFETY: plain COM/WinRT apartment init on our own thread. An error
    // (already initialised with another mode) is not fatal.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

    let manager = match Manager::RequestAsync().map_err(|e| e.to_string()).and_then(|op| wait(&op)) {
        Ok(m) => m,
        Err(e) => {
            let _ = ready.try_send(Err(format!("SMTC manager unavailable: {e}")));
            return;
        }
    };

    let w1 = wake_tx.clone();
    let t_sessions = manager
        .SessionsChanged(&TypedEventHandler::new(move |_, _| {
            wake(&w1);
            Ok(())
        }))
        .ok();
    let w2 = wake_tx.clone();
    let t_current = manager
        .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            wake(&w2);
            Ok(())
        }))
        .ok();

    let mut live: HashMap<String, Live> = HashMap::new();
    refresh(&manager, &shared, &mut live, &wake_tx, &ev);
    let _ = ready.try_send(Ok(()));

    loop {
        match rx.recv_timeout(TICK) {
            Ok(Msg::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Msg::Cmd(sel, c, reply)) => {
                let r = run_command(&shared, &live, &sel, c);
                let _ = reply.try_send(r);
            }
            Ok(Msg::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // Coalesce pending wakes; keep commands.
        loop {
            match rx.try_recv() {
                Ok(Msg::Stop) => {
                    cleanup(&manager, t_sessions, t_current, &live);
                    return;
                }
                Ok(Msg::Cmd(sel, c, reply)) => {
                    let r = run_command(&shared, &live, &sel, c);
                    let _ = reply.try_send(r);
                }
                Ok(Msg::Wake) => {}
                Err(_) => break,
            }
        }
        let r = catch_unwind(AssertUnwindSafe(|| {
            refresh(&manager, &shared, &mut live, &wake_tx, &ev)
        }));
        if r.is_err() {
            eprintln!("airlink-media: refresh panicked, continuing");
        }
    }
    cleanup(&manager, t_sessions, t_current, &live);
}

fn cleanup(manager: &Manager, ts: Option<i64>, tc: Option<i64>, live: &HashMap<String, Live>) {
    if let Some(t) = ts {
        let _ = manager.RemoveSessionsChanged(t);
    }
    if let Some(t) = tc {
        let _ = manager.RemoveCurrentSessionChanged(t);
    }
    for l in live.values() {
        l.detach();
    }
}

fn run_command(
    shared: &Shared,
    live: &HashMap<String, Live>,
    sel: &Selection,
    c: Control,
) -> Result<bool, String> {
    let id = {
        let st = lock(&shared.state);
        select(&st, sel).and_then(|s| s.info.as_ref().map(|i| i.id.clone()))
    }
    .ok_or_else(|| "no such session".to_string())?;
    let l = live.get(&id).ok_or_else(|| "session gone".to_string())?;
    let s = &l.session;
    let r = match c {
        Control::Play => s.TryPlayAsync(),
        Control::Pause => s.TryPauseAsync(),
        Control::Toggle => s.TryTogglePlayPauseAsync(),
        Control::Next => s.TrySkipNextAsync(),
        Control::Previous => s.TrySkipPreviousAsync(),
    };
    let op = r.map_err(|e| e.to_string())?;
    wait(&op)
}

/// Wait for a WinRT async operation with a timeout (polls the status; the
/// built-in `join()` has no timeout and an unresponsive app would hang us).
fn wait<T: RuntimeType + 'static>(op: &IAsyncOperation<T>) -> Result<T, String> {
    let t0 = Instant::now();
    loop {
        match op.Status().map_err(|e| e.to_string())? {
            AsyncStatus::Started => {
                if t0.elapsed() > ASYNC_TIMEOUT {
                    let _ = op.Cancel();
                    return Err("async operation timed out".into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            AsyncStatus::Completed => return op.GetResults().map_err(|e| e.to_string()),
            other => return Err(format!("async operation ended with {other:?}")),
        }
    }
}

fn map_status(s: WStatus) -> PlaybackStatus {
    match s {
        WStatus::Closed => PlaybackStatus::Closed,
        WStatus::Opened => PlaybackStatus::Opened,
        WStatus::Changing => PlaybackStatus::Changing,
        WStatus::Stopped => PlaybackStatus::Stopped,
        WStatus::Playing => PlaybackStatus::Playing,
        WStatus::Paused => PlaybackStatus::Paused,
        _ => PlaybackStatus::Stopped,
    }
}

fn attach(session: &Session, wake_tx: &SyncSender<Msg>) -> Option<Live> {
    let dirty = Arc::new(AtomicBool::new(true));
    let (w, d) = (wake_tx.clone(), dirty.clone());
    let t0 = session
        .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
            d.store(true, Ordering::Relaxed);
            wake(&w);
            Ok(())
        }))
        .ok()?;
    let w = wake_tx.clone();
    let t1 = session
        .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            wake(&w);
            Ok(())
        }))
        .ok()?;
    let w = wake_tx.clone();
    let t2 = session
        .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
            wake(&w);
            Ok(())
        }))
        .ok()?;
    Some(Live {
        session: session.clone(),
        dirty,
        tokens: [t0, t1, t2],
        last_props: None,
        thumb_settle_until: None,
    })
}

fn refresh(
    manager: &Manager,
    shared: &Shared,
    live: &mut HashMap<String, Live>,
    wake_tx: &SyncSender<Msg>,
    ev: &SyncSender<MediaEvent>,
) {
    let current_id = manager
        .GetCurrentSession()
        .ok()
        .and_then(|s| s.SourceAppUserModelId().ok())
        .map(|h| hs(&h));

    // Enumerate.
    let mut order: Vec<(String, Session)> = Vec::new();
    if let Ok(list) = manager.GetSessions() {
        let n = list.Size().unwrap_or(0);
        for i in 0..n.min(64) {
            if let Ok(s) = list.GetAt(i)
                && let Ok(id) = s.SourceAppUserModelId()
            {
                let id = hs(&id);
                if !order.iter().any(|(x, _)| *x == id) {
                    order.push((id, s));
                }
            }
        }
    }

    let mut sessions_changed = false;
    // Removed sessions.
    let present: HashSet<&str> = order.iter().map(|(i, _)| i.as_str()).collect();
    let gone: Vec<String> = live.keys().filter(|k| !present.contains(k.as_str())).cloned().collect();
    for g in gone {
        if let Some(l) = live.remove(&g) {
            l.detach();
        }
        sessions_changed = true;
    }
    // New sessions.
    for (id, s) in &order {
        if !live.contains_key(id) {
            if let Some(l) = attach(s, wake_tx) {
                live.insert(id.clone(), l);
                sessions_changed = true;
            }
        } else if let Some(l) = live.get_mut(id) {
            // The session object may have been replaced behind the same id.
            if l.session != *s {
                l.detach();
                if let Some(nl) = attach(s, wake_tx) {
                    *l = nl;
                }
            }
        }
    }

    let mut new_state: Vec<SessState> = Vec::with_capacity(order.len());
    let mut events: Vec<MediaEvent> = Vec::new();
    // Take the previous states out so we can update them without holding
    // the lock during WinRT calls.
    let mut old: HashMap<String, SessState> = {
        let mut st = lock(&shared.state);
        std::mem::take(&mut st.sessions)
            .into_iter()
            .filter_map(|s| s.info.clone().map(|i| (i.id, s)))
            .collect()
    };
    // (ids in `old` that are no longer present were handled above)

    for (id, session) in &order {
        let Some(l) = live.get_mut(id) else { continue };
        let mut st = old.remove(id).unwrap_or_default();

        // Playback status.
        let status = session
            .GetPlaybackInfo()
            .and_then(|p| p.PlaybackStatus())
            .map(map_status)
            .unwrap_or(PlaybackStatus::Stopped);
        if st.status != Some(status) {
            if st.status.is_some() {
                events.push(MediaEvent::PlaybackChanged {
                    session_id: id.clone(),
                    playing: status.is_playing(),
                });
            }
            st.status = Some(status);
        }
        let playing = status.is_playing();

        // Media properties.
        let settling = l.thumb_settle_until.is_some_and(|t| Instant::now() < t);
        let refresh = if settling { THUMB_SETTLE_REFRESH } else { PROPS_REFRESH };
        let due = l.last_props.is_none_or(|t| t.elapsed() >= refresh);
        let dirty = l.dirty.swap(false, Ordering::Relaxed);
        if dirty || due {
            l.last_props = Some(Instant::now());
            if let Ok(op) = session.TryGetMediaPropertiesAsync()
                && let Ok(props) = wait(&op)
            {
                let g = |r: windows::core::Result<windows::core::HSTRING>| {
                    r.map(|h| hs(&h)).unwrap_or_default()
                };
                let title = g(props.Title());
                let artist = g(props.Artist());
                let album = g(props.AlbumTitle());
                let changed = title != st.title || artist != st.artist || album != st.album;
                st.album_artist = g(props.AlbumArtist());
                st.track_number = props.TrackNumber().unwrap_or(0).max(0) as u32;
                if changed {
                    st.title = title;
                    st.artist = artist;
                    st.album = album;
                    st.tracker.reset();
                    st.timeline = None;
                    l.thumb_settle_until = Some(Instant::now() + THUMB_SETTLE);
                    events.push(MediaEvent::TrackChanged { session_id: id.clone() });
                }
                // The cover is read on every refresh, not only when the title changes:
                // players publish it late (browsers), or keep the previous song's
                // picture for a while (Spotify after an ad). A failed read keeps
                // the current picture; "no cover" from the player clears it.
                if let Ok(new_thumb) = fetch_thumbnail(&props) {
                    let differs = match (&new_thumb, &st.thumb) {
                        (Some(a), Some(b)) => a.as_slice() != b.as_slice(),
                        (None, None) => false,
                        _ => true,
                    };
                    if differs {
                        st.thumb = new_thumb.map(Arc::new);
                        st.thumb_version = st.thumb_version.wrapping_add(1);
                    }
                }
            }
        }

        // Timeline.
        if let Ok(t) = session.GetTimelineProperties() {
            let ms = |r: windows::core::Result<windows::Foundation::TimeSpan>| {
                r.map(|v| v.duration / 10_000).unwrap_or(0)
            };
            let tl = Timeline {
                start_ms: ms(t.StartTime()),
                end_ms: ms(t.EndTime()),
                position_ms: ms(t.Position()),
                last_updated_unix_ms: t
                    .LastUpdatedTime()
                    .map(|d| filetime_ticks_to_unix_ms(d.universal_time))
                    .unwrap_or(0),
            };
            if let Some(seek) = st.tracker.observe(tl, playing, unix_ms_now()) {
                st.timeline = Some(tl);
                events.push(MediaEvent::TimelineChanged { session_id: id.clone() });
                if seek {
                    events.push(MediaEvent::Seek {
                        session_id: id.clone(),
                        position_ms: tl.estimate_ms(unix_ms_now(), playing),
                    });
                }
            }
        }

        let is_current = current_id.as_deref() == Some(id.as_str());
        let new_info = SessionInfo {
            id: id.clone(),
            label: label_for_aumid(id),
            status,
            is_current,
        };
        if let Some(old_info) = &st.info
            && old_info.is_current != is_current
        {
            sessions_changed = true;
        }
        st.info = Some(new_info);
        new_state.push(st);
    }

    lock(&shared.state).sessions = new_state;
    if sessions_changed {
        emit(ev, MediaEvent::SessionsChanged);
    }
    for e in events {
        emit(ev, e);
    }
}

/// `Ok(None)`: the player has no cover (or one too big to keep). `Err`: the read
/// failed this time; the caller keeps the picture it has.
fn fetch_thumbnail(props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties) -> Result<Option<Vec<u8>>, ()> {
    let Ok(r) = props.Thumbnail() else { return Ok(None) };
    let stream = wait(&r.OpenReadAsync().map_err(|_| ())?).map_err(|_| ())?;
    let size = stream.Size().map_err(|_| ())?;
    if size == 0 || size as usize > MAX_THUMBNAIL_BYTES {
        let _ = stream.Close();
        return Ok(None);
    }
    let read = || -> Option<Vec<u8>> {
        let buf = Buffer::Create(size as u32).ok()?;
        let ibuf = stream.ReadAsync(&buf, size as u32, InputStreamOptions::None).ok()?;
        let ibuf = wait_progress(&ibuf).ok()?;
        let reader = DataReader::FromBuffer(&ibuf).ok()?;
        let n = reader.UnconsumedBufferLength().ok()? as usize;
        if n == 0 || n > MAX_THUMBNAIL_BYTES {
            return None;
        }
        let mut bytes = vec![0u8; n];
        reader.ReadBytes(&mut bytes).ok()?;
        Some(bytes)
    };
    let bytes = read();
    let _ = stream.Close();
    bytes.map(Some).ok_or(())
}

fn wait_progress<T: RuntimeType + 'static, P: RuntimeType + 'static>(
    op: &windows::Foundation::IAsyncOperationWithProgress<T, P>,
) -> Result<T, String> {
    let t0 = Instant::now();
    loop {
        match op.Status().map_err(|e| e.to_string())? {
            AsyncStatus::Started => {
                if t0.elapsed() > ASYNC_TIMEOUT {
                    let _ = op.Cancel();
                    return Err("async operation timed out".into());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            AsyncStatus::Completed => return op.GetResults().map_err(|e| e.to_string()),
            other => return Err(format!("async operation ended with {other:?}")),
        }
    }
}

fn hs(h: &windows::core::HSTRING) -> String {
    h.to_string_lossy()
}
