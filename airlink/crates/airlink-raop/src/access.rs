//! Access control (HANDOFF 3.3): who may send audio to this receiver.
//!
//! Identity facts (measured on iOS, AirPlay/980.77.1): the DACP-ID changes
//! every session, so it is never stored. The stable key is the sender's MAC
//! from ARP (iOS private Wi-Fi address, fixed per network). Device names
//! (SDP `i=`, reverse-mDNS host) are spoofable: they may BLOCK (pattern) but
//! never ALLOW. A sender whose MAC is unknown is never auto-allowed.
//!
//! The decision logic lives here and is independent of sockets so it can be
//! unit-tested; `server.rs` calls it once per TCP connection.

use crate::log;
use crate::logx;
use crate::rdns;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Poison-tolerant lock: a panic in another thread must not take access
/// control down with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ------------------------------------------------------------------ config

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    /// Unknown senders trigger an approval prompt.
    #[default]
    #[serde(rename = "ask")]
    Ask,
    /// Only senders on the allow list (by MAC) get in; no prompts.
    #[serde(rename = "allowlist")]
    AllowListOnly,
    /// Everybody except the block list.
    #[serde(rename = "open")]
    Open,
}

impl std::str::FromStr for Mode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "ask" => Ok(Mode::Ask),
            "allowlist" | "allow-list" | "allowlistonly" => Ok(Mode::AllowListOnly),
            "open" => Ok(Mode::Open),
            _ => Err(format!("unknown mode {s:?} (ask|allowlist|open)")),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Strategy {
    /// Do not answer the first request until the user decided.
    #[default]
    #[serde(rename = "hold")]
    Hold,
    /// Answer 403 at once; if the user allows, the next connection passes.
    #[serde(rename = "retry")]
    RejectThenRetry,
}

impl std::str::FromStr for Strategy {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "hold" => Ok(Strategy::Hold),
            "retry" | "rejectthenretry" => Ok(Strategy::RejectThenRetry),
            _ => Err(format!("unknown strategy {s:?} (hold|retry)")),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Entry {
    pub label: String,
    /// Normalized `AA-BB-CC-DD-EE-FF`.
    pub mac: Option<String>,
    /// Glob with `*`, case-insensitive; matched against device and host name.
    /// Only meaningful on the block list.
    pub name_pattern: Option<String>,
    pub added: String,
}

mod secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;
    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(d.as_secs())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        // Bounded: a hold longer than two minutes is pointless (iOS gives up).
        Ok(Duration::from_secs(u64::deserialize(d)?.clamp(1, 120)))
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct AccessConfig {
    pub mode: Mode,
    /// Speaker password (RTSP Digest). Stored in clear: Digest needs it.
    pub password: Option<String>,
    pub allow: Vec<Entry>,
    pub block: Vec<Entry>,
    pub approval_strategy: Strategy,
    #[serde(rename = "hold_timeout_secs", with = "secs")]
    pub hold_timeout: Duration,
}

impl Default for AccessConfig {
    fn default() -> Self {
        Self {
            mode: Mode::Ask,
            password: None,
            allow: Vec::new(),
            block: Vec::new(),
            approval_strategy: Strategy::Hold,
            hold_timeout: Duration::from_secs(12),
        }
    }
}

impl AccessConfig {
    /// Missing file -> defaults. Corrupt file -> a `.bad` copy is kept, the
    /// problem is returned as a warning, and defaults are used.
    pub fn load(path: &Path) -> (Self, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => return (Self::default(), Some(format!("cannot read {}: {e}; using defaults", path.display()))),
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(mut c) => {
                c.allow.iter_mut().chain(c.block.iter_mut()).for_each(|e| {
                    e.mac = e.mac.as_deref().and_then(normalize_mac);
                });
                c.password = c.password.filter(|p| !p.is_empty());
                (c, None)
            }
            Err(e) => {
                let mut bad = path.as_os_str().to_owned();
                bad.push(".bad");
                let mut bad = PathBuf::from(bad);
                if bad.exists() {
                    bad = PathBuf::from(format!("{}-{}", bad.display(), logx::compact_ts()));
                }
                let kept = match std::fs::copy(path, &bad) {
                    Ok(_) => format!("copy kept at {}", bad.display()),
                    Err(ce) => format!("could not keep a copy: {ce}"),
                };
                (Self::default(), Some(format!("config {} is corrupt ({e}); {kept}; using defaults", path.display())))
            }
        }
    }

    /// Atomic: write a temp file next to the target, then rename over it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }
}

/// `da:a1:19:0c:55:7e`, `DA-A1-...`, `daa1190c557e` -> `DA-A1-19-0C-55-7E`.
pub fn normalize_mac(s: &str) -> Option<String> {
    let hex: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).map(|b| b.to_ascii_uppercase()).collect();
    if hex.len() != 12 {
        return None;
    }
    let parts: Vec<&str> = hex.chunks(2).filter_map(|c| std::str::from_utf8(c).ok()).collect();
    Some(parts.join("-"))
}

fn fold_char(c: char) -> impl Iterator<Item = char> {
    // iOS names use the curly apostrophe; users type the straight one.
    let c = if c == '\u{2019}' || c == '\u{2018}' { '\'' } else { c };
    c.to_lowercase()
}

/// Case-insensitive glob with `*` (any run of characters, including none).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().flat_map(fold_char).collect();
    let t: Vec<char> = text.chars().flat_map(fold_char).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while let Some(tc) = t.get(ti) {
        match p.get(pi) {
            Some('*') => {
                star = Some(pi);
                pi += 1;
                mark = ti;
            }
            Some(pc) if pc == tc => {
                pi += 1;
                ti += 1;
            }
            _ => match star {
                Some(s) => {
                    pi = s + 1;
                    mark += 1;
                    ti = mark;
                }
                None => return false,
            },
        }
    }
    while p.get(pi) == Some(&'*') {
        pi += 1;
    }
    pi == p.len()
}

// ------------------------------------------------------------------ sender

/// What we know about the other end of a connection.
#[derive(Debug, Clone)]
pub struct Sender {
    pub ip: IpAddr,
    pub mac: Option<String>,
    pub host: Option<String>,
    /// Device name from SDP `i=` (only known from ANNOUNCE on).
    pub name: Option<String>,
    /// Per-session id: log only.
    pub dacp_id: Option<String>,
}

impl Sender {
    /// Rate-limit / retry-window key: MAC when known, else IP.
    pub fn key(&self) -> String {
        match &self.mac {
            Some(m) => format!("mac:{m}"),
            None => format!("ip:{}", self.ip),
        }
    }

    pub fn label(&self) -> String {
        let clean = |s: &String| -> String { s.chars().filter(|c| !c.is_control()).take(80).collect() };
        self.name
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .or(self.host.as_ref())
            .map(clean)
            .unwrap_or_else(|| self.ip.to_string())
    }
}

// ----------------------------------------------------------------- lookups

/// Where MAC and host name come from. Injectable so tests need no network.
pub trait PeerLookup: Send + Sync {
    fn mac(&self, peer: SocketAddr) -> Option<String>;
    fn host(&self, peer: SocketAddr) -> Option<String>;
}

/// ARP / IPv6 neighbour discovery + reverse mDNS. Loopback has neither.
pub struct SystemLookup;

impl PeerLookup for SystemLookup {
    fn mac(&self, peer: SocketAddr) -> Option<String> {
        if peer.ip().is_loopback() {
            return None;
        }
        rdns::peer_mac(peer).as_deref().and_then(normalize_mac)
    }

    fn host(&self, peer: SocketAddr) -> Option<String> {
        if peer.ip().is_loopback() {
            return None;
        }
        rdns::reverse_lookup(peer, Duration::from_millis(1500))
    }
}

/// A value that arrives later from a background lookup; `wait_until` blocks
/// (bounded) until it is there.
#[derive(Default)]
pub struct Slot {
    st: Mutex<(bool, Option<String>)>,
    cv: Condvar,
}

impl Slot {
    pub fn set(&self, v: Option<String>) {
        *lock(&self.st) = (true, v);
        self.cv.notify_all();
    }

    pub fn get(&self) -> Option<String> {
        lock(&self.st).1.clone()
    }

    /// Waits until done or `deadline`; returns whether it is done.
    pub fn wait_until(&self, deadline: Instant) -> bool {
        let mut g = lock(&self.st);
        while !g.0 {
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else {
                return false;
            };
            g = self.cv.wait_timeout(g, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        true
    }
}

// ---------------------------------------------------------------- approval

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    Once,
    Always,
    Deny,
    Block,
    Timeout,
}

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub req_id: u64,
    pub label: String,
    pub ip: IpAddr,
    pub mac: Option<String>,
    pub host: Option<String>,
    pub timeout: Duration,
    /// Consecutive denials of this sender so far.
    pub denials: u32,
    /// After 3 denials in a row the UI should recommend Block.
    pub recommend_block: bool,
}

/// Asks the user. Implementations must return within `req.timeout`.
pub trait Approver: Send + Sync {
    fn ask(&self, req: &ApprovalRequest) -> ApprovalAnswer;
}

/// TEST ONLY: answers automatically after `delay`.
pub struct FixedApprover {
    pub answer: ApprovalAnswer,
    pub delay: Duration,
}

impl Approver for FixedApprover {
    fn ask(&self, req: &ApprovalRequest) -> ApprovalAnswer {
        if self.delay >= req.timeout {
            std::thread::sleep(req.timeout);
            return ApprovalAnswer::Timeout;
        }
        std::thread::sleep(self.delay);
        self.answer
    }
}

// ------------------------------------------------------------ rate limiting

pub const PROMPT_GAP: Duration = Duration::from_secs(30);
pub const RETRY_WINDOW: Duration = Duration::from_secs(60);
const RECENT_MAX: usize = 20;
const MAP_MAX: usize = 1000;

#[derive(Default, Debug)]
struct KeyState {
    last_prompt: Option<Instant>,
    pending: bool,
    denials: u32,
}

/// At most one prompt per key per `gap`; counts consecutive denials.
#[derive(Debug)]
pub struct RateLimiter {
    map: HashMap<String, KeyState>,
    gap: Duration,
}

impl RateLimiter {
    pub fn new(gap: Duration) -> Self {
        Self { map: HashMap::new(), gap }
    }

    /// `Some(denials so far)` if a prompt may start now; `None` if one is
    /// running or the last one was less than `gap` ago.
    pub fn begin(&mut self, key: &str, now: Instant) -> Option<u32> {
        if self.map.len() >= MAP_MAX {
            // Strangers can make up keys (IPs, MACs): keep the map bounded.
            let gap = self.gap;
            self.map.retain(|_, s| s.pending || s.last_prompt.is_some_and(|t| now.saturating_duration_since(t) < gap));
            if self.map.len() >= MAP_MAX {
                self.map.retain(|_, s| s.pending);
            }
        }
        let st = self.map.entry(key.to_string()).or_default();
        if st.pending || st.last_prompt.is_some_and(|t| now.saturating_duration_since(t) < self.gap) {
            return None;
        }
        st.pending = true;
        st.last_prompt = Some(now);
        Some(st.denials)
    }

    pub fn finish(&mut self, key: &str, answer: ApprovalAnswer) {
        let st = self.map.entry(key.to_string()).or_default();
        st.pending = false;
        match answer {
            ApprovalAnswer::Deny => st.denials = st.denials.saturating_add(1),
            ApprovalAnswer::Once | ApprovalAnswer::Always => st.denials = 0,
            ApprovalAnswer::Block => {}
            // Nobody answered (player away, window hidden): the phone's next
            // attempt may prompt again. Each prompt waits its full timeout, so
            // a retrying sender still gets at most one prompt per timeout.
            ApprovalAnswer::Timeout => st.last_prompt = None,
        }
    }

    /// A denial that did not come from a prompt (wrong password).
    pub fn record_denial(&mut self, key: &str) {
        if self.map.len() < MAP_MAX || self.map.contains_key(key) {
            let st = self.map.entry(key.to_string()).or_default();
            st.denials = st.denials.saturating_add(1);
        }
    }

    pub fn denials(&self, key: &str) -> u32 {
        self.map.get(key).map_or(0, |s| s.denials)
    }
}

#[derive(Debug, Clone)]
pub struct Attempt {
    pub label: String,
    pub ip: IpAddr,
    pub mac: Option<String>,
    pub time: String,
    pub result: String,
}

// ------------------------------------------------------------------- gate

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow(&'static str),
    /// On the block list: 403, no prompt.
    Blocked(String),
    /// Allow-list-only mode and not on the list: 403, silently.
    Closed,
    /// Unknown sender in Ask mode.
    Ask,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Approval {
    Answer(ApprovalAnswer),
    /// A prompt for this sender is running or ran less than 30 s ago.
    RateLimited,
}

struct State {
    cfg: AccessConfig,
    limiter: RateLimiter,
    retry: HashMap<String, Instant>,
    recent: VecDeque<Attempt>,
}

pub struct Access {
    st: Mutex<State>,
    path: Option<PathBuf>,
    approver: Arc<dyn Approver>,
    lookup: Arc<dyn PeerLookup>,
    next_req: AtomicU64,
    /// When set, the password is left out of the config file (the caller keeps it elsewhere).
    scrub_password: AtomicBool,
}

impl Access {
    pub fn new(cfg: AccessConfig, path: Option<PathBuf>, approver: Arc<dyn Approver>, lookup: Arc<dyn PeerLookup>) -> Self {
        let st = State { cfg, limiter: RateLimiter::new(PROMPT_GAP), retry: HashMap::new(), recent: VecDeque::new() };
        Self { st: Mutex::new(st), path, approver, lookup, next_req: AtomicU64::new(1), scrub_password: AtomicBool::new(false) }
    }

    pub fn lookup(&self) -> &Arc<dyn PeerLookup> {
        &self.lookup
    }

    pub fn config(&self) -> AccessConfig {
        lock(&self.st).cfg.clone()
    }

    pub fn password(&self) -> Option<String> {
        lock(&self.st).cfg.password.clone()
    }

    pub fn recent_attempts(&self) -> Vec<Attempt> {
        lock(&self.st).recent.iter().cloned().collect()
    }

    /// Live change of the configuration (mode, speaker password, lists, ...).
    /// Takes effect on the next request (every request reads the config under
    /// the lock, including the Digest check) and is saved at once. Never logs
    /// the password.
    pub fn edit_config<R>(&self, f: impl FnOnce(&mut AccessConfig) -> R) -> R {
        let mut st = lock(&self.st);
        let r = f(&mut st.cfg);
        st.cfg.password = st.cfg.password.take().filter(|p| !p.is_empty());
        self.save_locked(&st);
        r
    }

    /// Keep the speaker password out of the config file (the companion stores it in settings.json).
    pub fn set_scrub_password(&self, on: bool) {
        self.scrub_password.store(on, Relaxed);
    }

    fn save_locked(&self, st: &State) {
        if let Some(p) = &self.path {
            let r = if self.scrub_password.load(Relaxed) && st.cfg.password.is_some() {
                let mut c = st.cfg.clone();
                c.password = None;
                c.save(p)
            } else {
                st.cfg.save(p)
            };
            if let Err(e) = r {
                log!("access: cannot save {}: {e}", p.display());
            }
        }
    }

    fn record(st: &mut State, s: &Sender, result: &str) {
        if st.recent.len() >= RECENT_MAX {
            st.recent.pop_front();
        }
        st.recent.push_back(Attempt {
            label: s.label(),
            ip: s.ip,
            mac: s.mac.clone(),
            time: logx::timestamp(),
            result: result.to_string(),
        });
    }

    /// Block wins over allow. A block entry matches by MAC or by name pattern
    /// against the device name and the host name.
    fn blocked_by(cfg: &AccessConfig, s: &Sender) -> Option<String> {
        cfg.block.iter().find_map(|e| {
            if let (Some(m), Some(sm)) = (&e.mac, &s.mac) {
                if m == sm {
                    return Some(format!("MAC {m} ({})", e.label));
                }
            }
            let pat = e.name_pattern.as_deref()?;
            [s.name.as_deref(), s.host.as_deref()]
                .into_iter()
                .flatten()
                .any(|n| glob_match(pat, n))
                .then(|| format!("name pattern {pat:?} ({})", e.label))
        })
    }

    /// Allow entries match by MAC only: names are spoofable.
    fn allowed_by_mac(cfg: &AccessConfig, s: &Sender) -> bool {
        s.mac.as_ref().is_some_and(|sm| cfg.allow.iter().any(|e| e.mac.as_ref() == Some(sm)))
    }

    /// Cheap block check, repeated at ANNOUNCE once the device name is known.
    pub fn is_blocked(&self, s: &Sender) -> Option<String> {
        Self::blocked_by(&lock(&self.st).cfg, s)
    }

    pub fn decide(&self, s: &Sender) -> Verdict {
        self.decide_at(s, Instant::now())
    }

    pub fn decide_at(&self, s: &Sender, now: Instant) -> Verdict {
        let mut st = lock(&self.st);
        if let Some(why) = Self::blocked_by(&st.cfg, s) {
            Self::record(&mut st, s, &format!("blocked by {why}"));
            return Verdict::Blocked(why);
        }
        if st.cfg.mode == Mode::Open {
            return Verdict::Allow("open mode");
        }
        if Self::allowed_by_mac(&st.cfg, s) {
            return Verdict::Allow("allow list (MAC)");
        }
        if st.cfg.mode == Mode::AllowListOnly {
            Self::record(&mut st, s, "refused (allow-list-only)");
            return Verdict::Closed;
        }
        st.retry.retain(|_, t| now.saturating_duration_since(*t) < RETRY_WINDOW);
        if st.retry.contains_key(&s.key()) {
            return Verdict::Allow("approved a moment ago (retry window)");
        }
        Verdict::Ask
    }

    /// Runs one approval prompt (blocking, up to `timeout`) and applies the
    /// answer: Always -> allow entry (needs a MAC), Block -> block entry.
    /// Once and Always also open the 60 s retry window.
    pub fn request_approval(&self, s: &Sender, timeout: Duration) -> Approval {
        let key = s.key();
        let denials = {
            let mut st = lock(&self.st);
            match st.limiter.begin(&key, Instant::now()) {
                Some(d) => d,
                None => {
                    Self::record(&mut st, s, "rate-limited (no prompt)");
                    return Approval::RateLimited;
                }
            }
        };
        let req = ApprovalRequest {
            req_id: self.next_req.fetch_add(1, Relaxed),
            label: s.label(),
            ip: s.ip,
            mac: s.mac.clone(),
            host: s.host.clone(),
            timeout,
            denials,
            recommend_block: denials >= 3,
        };
        let answer = self.approver.ask(&req);
        let mut st = lock(&self.st);
        st.limiter.finish(&key, answer);
        let label = s.label();
        let now = logx::timestamp();
        let result = match answer {
            ApprovalAnswer::Once => "allowed once",
            ApprovalAnswer::Always if s.mac.is_none() => {
                log!("access: MAC unknown, cannot remember {label:?}; treating Always as Once");
                "allowed once (MAC unknown)"
            }
            ApprovalAnswer::Always => {
                st.cfg.allow.push(Entry { label: label.clone(), mac: s.mac.clone(), name_pattern: None, added: now });
                self.save_locked(&st);
                "allowed always"
            }
            ApprovalAnswer::Deny => "denied",
            ApprovalAnswer::Timeout => "no answer (timeout)",
            ApprovalAnswer::Block => {
                // A name containing `*` would turn into a wildcard: never
                // build a pattern from it.
                let pat = [s.name.as_deref(), s.host.as_deref()]
                    .into_iter()
                    .flatten()
                    .find(|n| !n.is_empty() && !n.contains('*'))
                    .map(str::to_string);
                if s.mac.is_none() && pat.is_none() {
                    log!("access: neither MAC nor a usable name for {label:?}; cannot block permanently");
                } else {
                    st.cfg.block.push(Entry {
                        label: label.clone(),
                        mac: s.mac.clone(),
                        name_pattern: if s.mac.is_some() { None } else { pat },
                        added: now,
                    });
                    self.save_locked(&st);
                }
                "blocked"
            }
        };
        if matches!(answer, ApprovalAnswer::Once | ApprovalAnswer::Always) {
            st.retry.insert(key, Instant::now());
        }
        Self::record(&mut st, s, result);
        log!("access: {label:?} ({}): {result}", s.ip);
        Approval::Answer(answer)
    }

    /// Adds a line to the recent-attempts ring (gate refusals).
    pub fn note(&self, s: &Sender, result: &str) {
        Self::record(&mut lock(&self.st), s, result);
    }

    /// Wrong speaker password: counts like a denial for the prompt logic.
    pub fn note_bad_password(&self, s: &Sender) {
        let mut st = lock(&self.st);
        st.limiter.record_denial(&s.key());
        Self::record(&mut st, s, "wrong password");
    }

    pub fn denials(&self, s: &Sender) -> u32 {
        lock(&self.st).limiter.denials(&s.key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoLookup;
    impl PeerLookup for NoLookup {
        fn mac(&self, _: SocketAddr) -> Option<String> {
            None
        }
        fn host(&self, _: SocketAddr) -> Option<String> {
            None
        }
    }

    const PHONE: &str = "DA-A1-19-0C-55-7E";

    fn sender(mac: Option<&str>, name: Option<&str>) -> Sender {
        Sender {
            ip: "192.168.1.50".parse().unwrap(),
            mac: mac.map(str::to_string),
            host: Some("My-iPhone.local".into()),
            name: name.map(str::to_string),
            dacp_id: None,
        }
    }

    fn entry(mac: Option<&str>, pat: Option<&str>) -> Entry {
        Entry { label: "t".into(), mac: mac.map(str::to_string), name_pattern: pat.map(str::to_string), added: String::new() }
    }

    fn access(cfg: AccessConfig, ans: ApprovalAnswer) -> Access {
        Access::new(cfg, None, Arc::new(FixedApprover { answer: ans, delay: Duration::ZERO }), Arc::new(NoLookup))
    }

    #[test]
    fn glob() {
        assert!(glob_match("*iphone*", "Alex\u{2019}s iPhone"));
        assert!(glob_match("alex's *", "Alex\u{2019}s iPhone"));
        assert!(glob_match("*", ""));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
        assert!(glob_match("exact", "EXACT"));
        assert!(!glob_match("exact", "exact "));
        assert!(!glob_match("", "x"));
        assert!(glob_match("**a**", "bab"));
    }

    #[test]
    fn mac_normalizing() {
        assert_eq!(normalize_mac("da:a1:19:0c:55:7e").as_deref(), Some(PHONE));
        assert_eq!(normalize_mac("daa1190c557e").as_deref(), Some(PHONE));
        assert_eq!(normalize_mac("daa119"), None);
    }

    #[test]
    fn block_wins_over_allow() {
        let cfg = AccessConfig {
            allow: vec![entry(Some(PHONE), None)],
            block: vec![entry(Some(PHONE), None)],
            ..Default::default()
        };
        let a = access(cfg, ApprovalAnswer::Once);
        assert!(matches!(a.decide(&sender(Some(PHONE), None)), Verdict::Blocked(_)));
    }

    #[test]
    fn block_by_name_pattern_on_name_or_host() {
        let cfg = AccessConfig { mode: Mode::Open, block: vec![entry(None, Some("*evil*"))], ..Default::default() };
        let a = access(cfg, ApprovalAnswer::Once);
        assert!(matches!(a.decide(&sender(None, Some("Evil Phone"))), Verdict::Blocked(_)));
        assert_eq!(a.decide(&sender(None, Some("Nice Phone"))), Verdict::Allow("open mode"));
        let mut s = sender(None, None);
        s.host = Some("the-evil-laptop.local".into());
        assert!(matches!(a.decide(&s), Verdict::Blocked(_)));
    }

    #[test]
    fn allow_is_mac_only() {
        let cfg = AccessConfig { allow: vec![entry(Some(PHONE), None), entry(None, Some("*"))], ..Default::default() };
        let a = access(cfg, ApprovalAnswer::Once);
        assert_eq!(a.decide(&sender(Some(PHONE), None)), Verdict::Allow("allow list (MAC)"));
        // Unknown MAC: never auto-allowed, even with a name pattern on the allow list.
        assert_eq!(a.decide(&sender(None, Some("My iPhone"))), Verdict::Ask);
        assert_eq!(a.decide(&sender(Some("00-11-22-33-44-55"), None)), Verdict::Ask);
    }

    #[test]
    fn allowlist_only_never_asks() {
        let cfg = AccessConfig { mode: Mode::AllowListOnly, allow: vec![entry(Some(PHONE), None)], ..Default::default() };
        let a = access(cfg, ApprovalAnswer::Once);
        assert_eq!(a.decide(&sender(Some("00-11-22-33-44-55"), None)), Verdict::Closed);
        assert_eq!(a.decide(&sender(Some(PHONE), None)), Verdict::Allow("allow list (MAC)"));
    }

    #[test]
    fn always_and_block_persist_in_config() {
        let a = access(AccessConfig::default(), ApprovalAnswer::Always);
        let s = sender(Some(PHONE), Some("My iPhone"));
        assert_eq!(a.request_approval(&s, Duration::from_secs(1)), Approval::Answer(ApprovalAnswer::Always));
        assert_eq!(a.config().allow.len(), 1);
        assert_eq!(a.decide(&s), Verdict::Allow("allow list (MAC)"));

        let b = access(AccessConfig::default(), ApprovalAnswer::Block);
        let mut s = sender(None, Some("Rude*"));
        s.host = None;
        b.request_approval(&s, Duration::from_secs(1));
        assert!(b.config().block.is_empty(), "wildcard names are never turned into patterns");
        let b = access(AccessConfig::default(), ApprovalAnswer::Block);
        let s = sender(None, Some("Rude Phone"));
        b.request_approval(&s, Duration::from_secs(1));
        assert_eq!(b.config().block[0].name_pattern.as_deref(), Some("Rude Phone"));
        assert!(matches!(b.decide(&s), Verdict::Blocked(_)));
    }

    #[test]
    fn always_without_mac_is_once() {
        let a = access(AccessConfig::default(), ApprovalAnswer::Always);
        let s = sender(None, Some("X"));
        a.request_approval(&s, Duration::from_secs(1));
        assert!(a.config().allow.is_empty());
    }

    #[test]
    fn rate_limiter() {
        let t0 = Instant::now();
        let mut rl = RateLimiter::new(Duration::from_secs(30));
        assert_eq!(rl.begin("k", t0), Some(0));
        assert_eq!(rl.begin("k", t0 + Duration::from_secs(1)), None, "pending");
        rl.finish("k", ApprovalAnswer::Deny);
        assert_eq!(rl.begin("k", t0 + Duration::from_secs(10)), None, "too soon");
        assert_eq!(rl.begin("k", t0 + Duration::from_secs(31)), Some(1));
        rl.finish("k", ApprovalAnswer::Deny);
        rl.record_denial("k");
        assert_eq!(rl.begin("k", t0 + Duration::from_secs(70)), Some(3));
        rl.finish("k", ApprovalAnswer::Once);
        assert_eq!(rl.denials("k"), 0);
        assert_eq!(rl.begin("other", t0), Some(0));
    }

    #[test]
    fn recommend_block_after_three_denials() {
        struct Capture(Mutex<Vec<bool>>);
        impl Approver for Capture {
            fn ask(&self, r: &ApprovalRequest) -> ApprovalAnswer {
                lock(&self.0).push(r.recommend_block);
                ApprovalAnswer::Deny
            }
        }
        let cap = Arc::new(Capture(Mutex::new(Vec::new())));
        let a = Access::new(AccessConfig::default(), None, cap.clone(), Arc::new(NoLookup));
        let s = sender(Some(PHONE), None);
        for _ in 0..3 {
            a.note_bad_password(&s);
        }
        assert_eq!(a.denials(&s), 3);
        a.request_approval(&s, Duration::from_secs(1));
        assert_eq!(*lock(&cap.0), vec![true]);
        assert_eq!(a.request_approval(&s, Duration::from_secs(1)), Approval::RateLimited);
        assert_eq!(a.recent_attempts().len(), 5);
    }

    #[test]
    fn retry_window_expires() {
        let a = access(AccessConfig::default(), ApprovalAnswer::Once);
        let s = sender(Some(PHONE), None);
        assert_eq!(a.decide(&s), Verdict::Ask);
        a.request_approval(&s, Duration::from_secs(1));
        let now = Instant::now();
        assert!(matches!(a.decide_at(&s, now + Duration::from_secs(30)), Verdict::Allow(_)));
        assert_eq!(a.decide_at(&s, now + Duration::from_secs(61)), Verdict::Ask);
    }

    #[test]
    fn recent_ring_is_bounded() {
        let a = access(AccessConfig { mode: Mode::AllowListOnly, ..Default::default() }, ApprovalAnswer::Once);
        for _ in 0..50 {
            a.decide(&sender(None, None));
        }
        assert_eq!(a.recent_attempts().len(), 20);
    }

    #[test]
    fn fixed_approver_times_out() {
        let f = FixedApprover { answer: ApprovalAnswer::Once, delay: Duration::from_secs(5) };
        let r = ApprovalRequest {
            req_id: 1,
            label: String::new(),
            ip: "10.0.0.1".parse().unwrap(),
            mac: None,
            host: None,
            timeout: Duration::from_millis(20),
            denials: 0,
            recommend_block: false,
        };
        assert_eq!(f.ask(&r), ApprovalAnswer::Timeout);
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("airlink-access-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn config_round_trip_and_defaults() {
        let d = tmpdir("rt");
        let p = d.join("c.json");
        let (c, w) = AccessConfig::load(&p);
        assert!(w.is_none());
        assert_eq!(c, AccessConfig::default());
        let c = AccessConfig {
            mode: Mode::AllowListOnly,
            password: Some("pw".into()),
            allow: vec![entry(Some(PHONE), None)],
            block: vec![entry(None, Some("*x*"))],
            approval_strategy: Strategy::RejectThenRetry,
            hold_timeout: Duration::from_secs(20),
        };
        c.save(&p).unwrap();
        assert!(!d.join("c.json.tmp").exists());
        let (back, w) = AccessConfig::load(&p);
        assert!(w.is_none());
        assert_eq!(back, c);
        // Partial file: other fields default.
        std::fs::write(&p, r#"{"mode":"open"}"#).unwrap();
        assert_eq!(AccessConfig::load(&p).0.mode, Mode::Open);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_config_is_kept_as_bad() {
        let d = tmpdir("bad");
        let p = d.join("c.json");
        std::fs::write(&p, "{ not json").unwrap();
        let (c, w) = AccessConfig::load(&p);
        assert_eq!(c, AccessConfig::default());
        assert!(w.unwrap().contains("corrupt"));
        assert_eq!(std::fs::read_to_string(d.join("c.json.bad")).unwrap(), "{ not json");
        std::fs::write(&p, r#"{"mode":"weird"}"#).unwrap();
        AccessConfig::load(&p);
        assert!(std::fs::read_dir(&d).unwrap().count() >= 3, "second bad copy must not overwrite the first");
        assert_eq!(std::fs::read_to_string(d.join("c.json.bad")).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn slot_waits_and_times_out() {
        let s = Arc::new(Slot::default());
        assert!(!s.wait_until(Instant::now() + Duration::from_millis(20)));
        let s2 = s.clone();
        std::thread::spawn(move || s2.set(Some("x".into())));
        assert!(s.wait_until(Instant::now() + Duration::from_secs(2)));
        assert_eq!(s.get().as_deref(), Some("x"));
    }

    #[test]
    fn timeout_does_not_start_the_cooldown() {
        let mut r = RateLimiter::new(Duration::from_secs(30));
        let t0 = Instant::now();
        assert!(r.begin("k", t0).is_some());
        r.finish("k", ApprovalAnswer::Timeout);
        assert!(r.begin("k", t0 + Duration::from_secs(1)).is_some(), "unanswered prompt must not block the retry");
        r.finish("k", ApprovalAnswer::Deny);
        assert!(r.begin("k", t0 + Duration::from_secs(2)).is_none(), "a denial starts the 30 s cooldown");
    }

    #[test]
    fn live_edit_changes_password_and_mode_and_scrubs_the_file() {
        let d = std::env::temp_dir().join(format!("airlink-access-edit-{}", std::process::id()));
        let p = d.join("c.json");
        let a = Access::new(AccessConfig::default(), Some(p.clone()), Arc::new(FixedApprover { answer: ApprovalAnswer::Once, delay: Duration::ZERO }), Arc::new(NoLookup));
        assert_eq!(a.password(), None);
        a.edit_config(|c| c.password = Some("secret".into()));
        assert_eq!(a.password().as_deref(), Some("secret"), "visible to the very next request");
        assert!(std::fs::read_to_string(&p).unwrap().contains("secret"));
        a.set_scrub_password(true);
        a.edit_config(|c| c.mode = Mode::Open);
        assert_eq!(a.config().mode, Mode::Open);
        assert_eq!(a.password().as_deref(), Some("secret"), "scrubbing is for the file only");
        assert!(!std::fs::read_to_string(&p).unwrap().contains("secret"));
        a.edit_config(|c| c.password = Some(String::new()));
        assert_eq!(a.password(), None, "an empty password means none");
        let _ = std::fs::remove_dir_all(&d);
    }
}
