//! The pipe server of HANDOFF section 5: JSON lines on `\\.\pipe\airlink`.
//!
//! - Every client gets a writer thread behind a bounded queue, so a stuck
//!   client can never block the engine, the publisher or another client; a
//!   client whose queue overflows is dropped.
//! - A client that sends `ping` or `hello` is the game bridge. [`Ipc`] feeds
//!   its activity to a [`BridgeMonitor`]; when the bridge is gone for good
//!   (see `bridge.rs`) `on_lost` is called once.
//! - `ping` is answered with `pong` directly (not through the broadcast).
//! - Commands go to a [`Host`]; the server itself holds no app state.

use crate::bridge::{BridgeMonitor, BridgeStatus, BridgeTiming};
use crate::pipe::{self, LineReader, PipeConn, PipeServer};
use airlink_proto::{self as proto, ClientMsg, ServerMsg};
use airlink_raop::log;
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const CLIENT_QUEUE: usize = 256;
/// A client that sends this many unparsable lines is dropped.
const MAX_BAD_LINES: u32 = 20;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the pipe commands act on (implemented by the companion core).
pub trait Host: Send + Sync {
    fn answer(&self, req_id: u64, answer: proto::Answer);
    fn pc_control(&self, what: proto::Do);
    fn set(&self, key: &str, value: &serde_json::Value) -> Result<(), String>;
    fn list_edit(&self, list: &str, op: proto::ListOp, entry: &proto::ListEntry) -> Result<(), String>;
    fn show_window(&self);
    fn menu_open(&self, _open: bool) {}
    /// What a newly connected client needs to catch up.
    fn catch_up(&self) -> Vec<ServerMsg>;
}

/// Fan-out to the connected clients.
#[derive(Default)]
pub struct Hub {
    clients: Mutex<HashMap<u64, SyncSender<String>>>,
    next: AtomicU64,
}

impl Hub {
    pub fn broadcast(&self, m: &ServerMsg) {
        let line = proto::to_line(m);
        lock(&self.clients).retain(|id, tx| match tx.try_send(line.clone()) {
            Ok(()) => true,
            Err(_) => {
                log!("ipc: client #{id} is not keeping up or is gone; dropping it");
                false
            }
        });
    }

    pub fn client_count(&self) -> usize {
        lock(&self.clients).len()
    }

    fn add(&self) -> (u64, std::sync::mpsc::Receiver<String>, SyncSender<String>) {
        let id = self.next.fetch_add(1, SeqCst) + 1;
        let (tx, rx) = sync_channel(CLIENT_QUEUE);
        lock(&self.clients).insert(id, tx.clone());
        (id, rx, tx)
    }

    fn remove(&self, id: u64) {
        lock(&self.clients).remove(&id);
    }
}

pub struct Ipc {
    pub hub: Arc<Hub>,
    monitor: Arc<Mutex<BridgeMonitor>>,
    server: PipeServer,
    stop: Arc<AtomicBool>,
}

impl Ipc {
    /// Creates the pipe and starts serving. `on_lost` is called (once) when the
    /// bridge has been gone for the whole grace period and `exit_on_loss` is set.
    pub fn start(name: &str, host: Arc<dyn Host>, timing: BridgeTiming, exit_on_loss: bool, on_lost: Arc<dyn Fn() + Send + Sync>) -> io::Result<Ipc> {
        let hub = Arc::new(Hub::default());
        let monitor = Arc::new(Mutex::new(BridgeMonitor::new(timing, exit_on_loss)));
        let (h2, m2) = (hub.clone(), monitor.clone());
        let server = pipe::serve(name, Arc::new(move |conn| handle_client(conn, &h2, &m2, host.as_ref())))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (mon, st) = (monitor.clone(), stop.clone());
        let _ = std::thread::Builder::new().name("bridge-watch".into()).spawn(move || {
            while !st.load(SeqCst) {
                if lock(&mon).should_exit(Instant::now()) {
                    log!("bridge: lost and did not come back; closing AirLink");
                    on_lost();
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        Ok(Ipc { hub, monitor, server, stop })
    }

    pub fn bridge_status(&self) -> BridgeStatus {
        lock(&self.monitor).status(Instant::now())
    }

    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
        self.server.stop();
    }
}

impl Drop for Ipc {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_client(conn: Arc<PipeConn>, hub: &Arc<Hub>, monitor: &Arc<Mutex<BridgeMonitor>>, host: &dyn Host) {
    let (id, rx, tx) = hub.add();
    log!("ipc: client #{id} connected");
    // Writer thread: everything for this client goes through the queue.
    let wconn = conn.clone();
    let writer = std::thread::Builder::new().name(format!("pipe-writer-{id}")).spawn(move || {
        while let Ok(line) = rx.recv() {
            if let Err(e) = wconn.write_line(&line) {
                log!("ipc: write to a client failed ({e}); closing it");
                break;
            }
        }
        wconn.close();
    });
    for m in host.catch_up() {
        let _ = tx.try_send(proto::to_line(&m));
    }
    let mut is_bridge = false;
    let mut bad = 0u32;
    let mut lr = LineReader::default();
    let mut buf = [0u8; 4096];
    'read: loop {
        let n = match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let lines = match lr.feed(&buf[..n]) {
            Ok(l) => l,
            Err(e) => {
                log!("ipc: client #{id}: {e}; dropping it");
                break;
            }
        };
        for line in lines {
            let now = Instant::now();
            let msg = match proto::parse_client(&line) {
                Ok(m) => m,
                Err(e) => {
                    bad += 1;
                    let _ = tx.try_send(proto::to_line(&ServerMsg::Error { msg: format!("bad message: {e}") }));
                    if bad >= MAX_BAD_LINES {
                        log!("ipc: client #{id} sent too many bad lines; dropping it");
                        break 'read;
                    }
                    continue;
                }
            };
            match &msg {
                ClientMsg::Ping => {
                    is_bridge = true;
                    lock(monitor).heard(id, None, now);
                    let _ = tx.try_send(proto::to_line(&ServerMsg::Pong));
                    continue;
                }
                ClientMsg::Hello { pid, .. } => {
                    is_bridge = true;
                    lock(monitor).heard(id, *pid, now);
                    continue;
                }
                _ if is_bridge => lock(monitor).heard(id, None, now),
                _ => {}
            }
            dispatch(&msg, host, &tx);
        }
    }
    hub.remove(id);
    if is_bridge {
        lock(monitor).disconnected(id, Instant::now());
    }
    log!("ipc: client #{id} disconnected");
    conn.close();
    drop(tx);
    if let Ok(w) = writer {
        let _ = w.join();
    }
}

fn dispatch(msg: &ClientMsg, host: &dyn Host, tx: &SyncSender<String>) {
    let reply_err = |e: String| {
        let _ = tx.try_send(proto::to_line(&ServerMsg::Error { msg: e }));
    };
    match msg {
        ClientMsg::ApprovalAnswer { req_id, answer } => host.answer(*req_id, *answer),
        ClientMsg::Cmd { action } => host.pc_control(*action),
        ClientMsg::Set { key, value } => {
            if let Err(e) = host.set(key, value) {
                reply_err(e);
            }
        }
        ClientMsg::ListEdit { list, op, entry } => {
            if let Err(e) = host.list_edit(list, *op, entry) {
                reply_err(e);
            }
        }
        ClientMsg::Show => host.show_window(),
        ClientMsg::Ui { menu_open } => host.menu_open(*menu_open),
        // Accepted for forward compatibility; the companion has nothing to do yet.
        ClientMsg::Radio { .. } => {}
        ClientMsg::Ping | ClientMsg::Hello { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct TestHost {
        shown: AtomicUsize,
        answers: Mutex<Vec<(u64, proto::Answer)>>,
        sets: Mutex<Vec<String>>,
    }

    impl Host for TestHost {
        fn answer(&self, req_id: u64, a: proto::Answer) {
            lock(&self.answers).push((req_id, a));
        }
        fn pc_control(&self, _: proto::Do) {}
        fn set(&self, key: &str, _: &serde_json::Value) -> Result<(), String> {
            if key == "bad" {
                return Err("unknown key".into());
            }
            lock(&self.sets).push(key.into());
            Ok(())
        }
        fn list_edit(&self, _: &str, _: proto::ListOp, _: &proto::ListEntry) -> Result<(), String> {
            Ok(())
        }
        fn show_window(&self) {
            self.shown.fetch_add(1, SeqCst);
        }
        fn catch_up(&self) -> Vec<ServerMsg> {
            vec![ServerMsg::Hello { ver: 1, port: 5000, name: "T".into(), fw: true }]
        }
    }

    fn unique(tag: &str) -> String {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        format!(r"\\.\pipe\airlink-test-{tag}-{}-{n}", std::process::id())
    }

    fn timing(ms: u64) -> BridgeTiming {
        BridgeTiming { silence: Duration::from_millis(ms), reconnect: Duration::from_millis(ms) }
    }

    /// A fake bridge: connects, optionally pings every `every`, and reads lines in the background.
    struct FakeBridge {
        conn: Arc<PipeConn>,
        pongs: Arc<AtomicUsize>,
        lines: Arc<Mutex<Vec<String>>>,
    }

    impl FakeBridge {
        fn connect(name: &str) -> Self {
            let conn = pipe::connect(name, Duration::from_secs(3)).expect("connect");
            let (pongs, lines) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(Vec::new())));
            let (c, p, l) = (conn.clone(), pongs.clone(), lines.clone());
            std::thread::spawn(move || {
                let mut lr = LineReader::default();
                let mut b = [0u8; 1024];
                while let Ok(n) = c.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    for line in lr.feed(&b[..n]).unwrap_or_default() {
                        if line == r#"{"t":"pong"}"# {
                            p.fetch_add(1, SeqCst);
                        }
                        lock(&l).push(line);
                    }
                }
            });
            Self { conn, pongs, lines }
        }
        fn send(&self, m: &ClientMsg) {
            self.conn.write_line(&proto::to_line(m)).expect("send");
        }
        fn ping(&self) {
            self.send(&ClientMsg::Ping);
        }
    }

    impl Drop for FakeBridge {
        /// Closing the handle needs the reader thread to let go of its clone, so ask it to stop.
        fn drop(&mut self) {
            self.conn.close();
        }
    }

    fn start(name: &str, ms: u64, exit: bool) -> (Ipc, Arc<AtomicUsize>, Arc<TestHost>, Instant) {
        let lost = Arc::new(AtomicUsize::new(0));
        let l2 = lost.clone();
        let host = Arc::new(TestHost::default());
        let ipc = Ipc::start(name, host.clone(), timing(ms), exit, Arc::new(move || {
            l2.fetch_add(1, SeqCst);
        }))
        .expect("start");
        (ipc, lost, host, Instant::now())
    }

    fn wait_for(secs: u64, f: impl Fn() -> bool) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(secs) {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        f()
    }

    #[test]
    fn ping_is_answered_with_pong_and_status_follows() {
        let name = unique("pong");
        let (ipc, lost, _h, _) = start(&name, 500, true);
        assert_eq!(ipc.bridge_status(), BridgeStatus::NotYet);
        let b = FakeBridge::connect(&name);
        b.send(&ClientMsg::Hello { ver: 1, pid: Some(4321) });
        for _ in 0..3 {
            b.ping();
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 3), "pongs: {}", b.pongs.load(SeqCst));
        assert!(lock(&b.lines).iter().any(|l| l.contains("\"t\":\"hello\"")), "catch-up hello is sent on connect");
        assert_eq!(ipc.bridge_status().text(), "Game bridge: connected (game pid 4321)");
        assert_eq!(lost.load(SeqCst), 0);
    }

    #[test]
    fn a_non_bridge_client_never_triggers_the_exit() {
        let name = unique("monitor");
        let (ipc, lost, host, _) = start(&name, 200, true);
        let c = FakeBridge::connect(&name);
        c.send(&ClientMsg::Show);
        assert!(wait_for(2, || host.shown.load(SeqCst) == 1));
        c.send(&ClientMsg::ApprovalAnswer { req_id: 3, answer: proto::Answer::Deny });
        assert!(wait_for(2, || lock(&host.answers).len() == 1));
        drop(c);
        std::thread::sleep(Duration::from_millis(900));
        assert_eq!(lost.load(SeqCst), 0);
        assert_eq!(ipc.bridge_status(), BridgeStatus::NotYet);
    }

    #[test]
    fn bad_lines_get_an_error_reply_and_commands_report_failures() {
        let name = unique("bad");
        let (_ipc, _lost, _h, _) = start(&name, 500, true);
        let c = FakeBridge::connect(&name);
        c.conn.write_line("this is not json").unwrap();
        c.send(&ClientMsg::Set { key: "bad".into(), value: serde_json::json!(1) });
        assert!(wait_for(2, || lock(&c.lines).iter().filter(|l| l.contains("\"t\":\"error\"")).count() == 2));
    }

    #[test]
    fn disconnect_triggers_the_shutdown_after_the_grace_period() {
        let name = unique("disc");
        let (ipc, lost, _h, _) = start(&name, 300, true);
        let b = FakeBridge::connect(&name);
        b.ping();
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 1));
        let t0 = Instant::now();
        drop(b);
        assert!(wait_for(5, || lost.load(SeqCst) == 1));
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(250), "fired too early: {took:?}");
        assert!(took < Duration::from_millis(1500), "fired too late: {took:?}");
        assert_eq!(ipc.bridge_status(), BridgeStatus::Lost);
    }

    #[test]
    fn disconnect_with_the_real_three_second_rule() {
        let name = unique("real");
        let lost = Arc::new(AtomicUsize::new(0));
        let l2 = lost.clone();
        let _ipc = Ipc::start(&name, Arc::new(TestHost::default()), BridgeTiming::default(), true, Arc::new(move || {
            l2.fetch_add(1, SeqCst);
        }))
        .unwrap();
        let b = FakeBridge::connect(&name);
        b.ping();
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 1));
        let t0 = Instant::now();
        drop(b);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(lost.load(SeqCst), 0, "must wait for a reconnect for 3 s");
        assert!(wait_for(2, || lost.load(SeqCst) == 1));
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(2900) && took < Duration::from_millis(4500), "{took:?}");
    }

    #[test]
    fn a_reconnect_within_the_grace_period_cancels_the_shutdown() {
        let name = unique("recon");
        let (ipc, lost, _h, _) = start(&name, 400, true);
        let b = FakeBridge::connect(&name);
        b.ping();
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 1));
        drop(b);
        std::thread::sleep(Duration::from_millis(150));
        let b2 = FakeBridge::connect(&name);
        // Keep pinging well past the original deadline.
        for _ in 0..16 {
            b2.ping();
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(lost.load(SeqCst), 0);
        assert!(matches!(ipc.bridge_status(), BridgeStatus::Connected { .. }));
    }

    #[test]
    fn missing_pings_while_connected_also_trigger_the_shutdown() {
        let name = unique("silent");
        let (ipc, lost, _h, _) = start(&name, 300, true);
        let b = FakeBridge::connect(&name);
        b.ping();
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 1));
        let t0 = Instant::now();
        // The pipe stays open (b is alive) but silent.
        assert!(wait_for(5, || lost.load(SeqCst) == 1));
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(550) && took < Duration::from_millis(2000), "silence 300 + grace 300: {took:?}");
        assert_eq!(ipc.bridge_status(), BridgeStatus::Lost);
        drop(b);
    }

    #[test]
    fn no_bridge_exit_flag_keeps_the_app_alive() {
        let name = unique("noexit");
        let (ipc, lost, _h, _) = start(&name, 150, false);
        let b = FakeBridge::connect(&name);
        b.ping();
        assert!(wait_for(2, || b.pongs.load(SeqCst) == 1));
        drop(b);
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(lost.load(SeqCst), 0);
        assert_eq!(ipc.bridge_status(), BridgeStatus::Lost, "status is still reported");
    }

    #[test]
    fn broadcast_reaches_every_client_and_a_dead_one_is_dropped() {
        let name = unique("bc");
        let (ipc, _lost, _h, _) = start(&name, 2000, true);
        let a = FakeBridge::connect(&name);
        let b = FakeBridge::connect(&name);
        assert!(wait_for(2, || ipc.hub.client_count() == 2));
        ipc.hub.broadcast(&ServerMsg::Error { msg: "x".into() });
        assert!(wait_for(2, || lock(&a.lines).iter().any(|l| l.contains("\"x\"")) && lock(&b.lines).iter().any(|l| l.contains("\"x\""))));
        drop(b);
        assert!(wait_for(3, || ipc.hub.client_count() == 1));
    }
}
