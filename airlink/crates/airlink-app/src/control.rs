//! Live changes to the receiver: speaker password, access mode, receiver
//! name, lyrics on/off. Used by the window (both `airlink` and
//! `airlink-debug`), the IPC `set` message and the tray.
//!
//! - **Password and mode** apply at once: `Access` reads its config under a
//!   lock on every request, including the Digest check, so the very next
//!   RTSP request sees the new password. A sender that is already streaming
//!   stays connected.
//! - **mDNS TXT record:** the speaker password changes `pw=true/false` and
//!   a name change changes the instance name, so after either the
//!   advertisement is withdrawn (goodbye) and published again on a worker
//!   thread. Phones refresh within a few seconds. Neither the password nor
//!   its length is ever logged.
//! - **Persistence:** with a settings file (companion) every change is saved
//!   to `settings.json` by read-modify-write, so keys written meanwhile by
//!   `airlink-latency` are kept. Without one (`airlink-debug`) the password
//!   and mode are saved by `Access` in `airlink-config.json`, as before.

use crate::localaudio::{LocalInfo, LocalShared};
use crate::settings::{self, Settings};
use airlink_proto::LocalAudio;
use crate::state::Cmd;
use airlink_raop::access::{Access, Mode};
use airlink_raop::log;
use airlink_raop::mdns::{self, Advert, Backend, ServiceSpec};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How the receiver is advertised (fixed for the process; name and password change).
#[derive(Clone)]
pub struct AdvertParams {
    pub mac: [u8; 6],
    pub model: String,
    pub ip: Option<std::net::Ipv4Addr>,
    pub backend: Backend,
}

/// What the window shows and edits.
#[derive(Clone, Debug)]
pub struct ControlsView {
    pub name: String,
    pub mode: Mode,
    pub password: Option<String>,
    /// RTSP port actually bound (0 = no receiver).
    pub port: u16,
    pub saved_to: String,
    /// Whether AirLink plays the AirPlay audio on this PC (auto|always|never) and what it is doing.
    pub local_audio: LocalAudio,
    pub local_info: LocalInfo,
    /// Last problem worth showing (advertising failed, save failed).
    pub problem: Option<String>,
}

pub struct Controller {
    access: Arc<Access>,
    send_cmd: Box<dyn Fn(Cmd) + Send + Sync>,
    settings_path: Option<PathBuf>,
    /// Serializes the read-modify-write of settings.json.
    settings_lock: Mutex<()>,
    name: Mutex<String>,
    params: AdvertParams,
    port: AtomicU16,
    advert: Mutex<Option<Advert>>,
    pending: AtomicBool,
    closed: AtomicBool,
    problem: Mutex<Option<String>>,
    local: Arc<LocalShared>,
}

impl Controller {
    pub fn new(access: Arc<Access>, name: String, params: AdvertParams, settings_path: Option<PathBuf>, send_cmd: Box<dyn Fn(Cmd) + Send + Sync>) -> Arc<Self> {
        if settings_path.is_some() {
            // The password lives in settings.json, not in the access config file.
            access.set_scrub_password(true);
        }
        Arc::new(Self {
            access,
            send_cmd,
            settings_path,
            settings_lock: Mutex::new(()),
            name: Mutex::new(name),
            params,
            port: AtomicU16::new(0),
            advert: Mutex::new(None),
            pending: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            problem: Mutex::new(None),
            local: LocalShared::new(LocalAudio::Auto),
        })
    }

    pub fn access(&self) -> &Arc<Access> {
        &self.access
    }

    pub fn view(&self) -> ControlsView {
        let c = self.access.config();
        ControlsView {
            name: lock(&self.name).clone(),
            mode: c.mode,
            password: c.password,
            port: self.port.load(SeqCst),
            saved_to: self.settings_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "airlink-config.json".into()),
            local_audio: self.local.mode(),
            local_info: self.local.info(),
            problem: lock(&self.problem).clone(),
        }
    }

    pub fn name(&self) -> String {
        lock(&self.name).clone()
    }

    pub fn port(&self) -> u16 {
        self.port.load(SeqCst)
    }

    /// Folder of the settings file.
    pub fn settings_dir(&self) -> Option<PathBuf> {
        self.settings_path.as_ref().and_then(|p| p.parent()).map(|p| p.to_path_buf())
    }

    /// Read-modify-write of settings.json (no-op without a settings file).
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) {
        let Some(path) = &self.settings_path else { return };
        let _g = lock(&self.settings_lock);
        let (mut s, warn) = Settings::load(path);
        if let Some(w) = warn {
            log!("settings: WARNING {w}");
            // The file was unreadable (a .bad copy was kept): do not lose what is live.
            let c = self.access.config();
            s.mode = c.mode;
            s.password = c.password;
            s.receiver_name = lock(&self.name).clone();
        }
        f(&mut s);
        s.normalize();
        if let Err(e) = s.save(path) {
            log!("settings: cannot save {}: {e}", path.display());
            *lock(&self.problem) = Some(format!("Could not save the settings: {e}"));
        }
    }

    /// Publishes the receiver on the RTSP port actually bound. Called whenever the receiver starts.
    pub fn start_advert(self: &Arc<Self>, port: u16) {
        self.closed.store(false, SeqCst);
        self.port.store(port, SeqCst);
        self.pending.store(true, SeqCst);
        self.republish_now();
    }

    /// Empty string clears the password.
    pub fn set_password(self: &Arc<Self>, pw: Option<String>) {
        let pw = pw.map(|p| p.chars().take(settings::MAX_PASSWORD_CHARS).collect::<String>()).filter(|p| !p.is_empty());
        let changed = self.access.edit_config(|c| {
            let ch = c.password != pw;
            c.password = pw.clone();
            ch
        });
        self.update_settings(|s| s.password = pw.clone());
        log!("access: speaker password {}", if pw.is_some() { "set" } else { "cleared" });
        if changed {
            self.republish();
        }
    }

    pub fn set_mode(&self, m: Mode) {
        self.access.edit_config(|c| c.mode = m);
        self.update_settings(|s| s.mode = m);
        log!("access: mode {m:?}");
    }

    pub fn set_name(self: &Arc<Self>, name: &str) {
        let clean: String = name.chars().filter(|c| !c.is_control()).take(settings::MAX_NAME_CHARS).collect();
        let clean = clean.trim().to_string();
        if clean.is_empty() || clean == *lock(&self.name) {
            return;
        }
        *lock(&self.name) = clean.clone();
        self.update_settings(|s| s.receiver_name = clean.clone());
        log!("receiver name: {clean:?}");
        self.republish();
    }

    /// The local audio state shared with the audio thread (mode, status line).
    pub fn local(&self) -> &Arc<LocalShared> {
        &self.local
    }

    /// Changes and saves the `local_audio` setting; the audio thread follows within 100 ms.
    pub fn set_local_audio(&self, m: LocalAudio) {
        self.local.set_mode(m);
        self.update_settings(|s| s.local_audio = m);
        log!("local audio: {}", m.as_str());
    }

    pub fn set_lyrics(&self, on: bool) {
        (self.send_cmd)(Cmd::SetLyricsEnabled(on));
        self.update_settings(|s| s.lyrics_enabled = on);
    }

    /// Withdraws and publishes again on a worker thread (the Windows backend waits up to 0.5 s).
    pub fn republish(self: &Arc<Self>) {
        if self.port.load(SeqCst) == 0 {
            return; // no receiver
        }
        self.pending.store(true, SeqCst);
        let me = self.clone();
        let _ = std::thread::Builder::new().name("mdns-republish".into()).spawn(move || me.republish_now());
    }

    fn republish_now(&self) {
        let mut slot = lock(&self.advert);
        if self.closed.load(SeqCst) || !self.pending.swap(false, SeqCst) {
            return; // shut down, or a later run already did the work with the latest values
        }
        if let Some(mut a) = slot.take() {
            a.withdraw();
        }
        let name = lock(&self.name).clone();
        let has_pw = self.access.password().is_some();
        let mut spec = ServiceSpec::raop(&name, self.params.mac, self.port.load(SeqCst), &self.params.model, has_pw);
        spec.ip = self.params.ip;
        match mdns::advertise(&spec, self.params.backend) {
            Ok(a) => {
                log!("mdns backend: {} (name {name:?}, pw={has_pw})", a.backend_name());
                *slot = Some(a);
                *lock(&self.problem) = None;
            }
            Err(e) => {
                log!("mdns: advertising failed: {e}. Phones will not see the receiver.");
                *lock(&self.problem) = Some(format!("Phones cannot see the receiver: {e}"));
            }
        }
    }

    /// Sends the mDNS goodbye and stops re-publishing until the next [`start_advert`](Self::start_advert).
    /// Blocking (about a second at most).
    pub fn withdraw(&self) {
        self.closed.store(true, SeqCst);
        if let Some(mut a) = lock(&self.advert).take() {
            log!("mdns: goodbye (backend {})", a.backend_name());
            a.withdraw();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airlink_raop::access::{AccessConfig, ApprovalAnswer, FixedApprover, PeerLookup};
    use std::net::SocketAddr;
    use std::time::Duration;

    struct NoLookup;
    impl PeerLookup for NoLookup {
        fn mac(&self, _: SocketAddr) -> Option<String> {
            None
        }
        fn host(&self, _: SocketAddr) -> Option<String> {
            None
        }
    }

    fn controller(tag: &str, with_settings: bool) -> (Arc<Controller>, PathBuf, Arc<Mutex<Vec<String>>>) {
        let dir = std::env::temp_dir().join(format!("airlink-control-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let access = Arc::new(Access::new(
            AccessConfig::default(),
            Some(dir.join("airlink-config.json")),
            Arc::new(FixedApprover { answer: ApprovalAnswer::Once, delay: Duration::ZERO }),
            Arc::new(NoLookup),
        ));
        let cmds = Arc::new(Mutex::new(Vec::new()));
        let c2 = cmds.clone();
        let params = AdvertParams { mac: [1, 2, 3, 4, 5, 6], model: "T".into(), ip: None, backend: Backend::Off };
        let sp = with_settings.then(|| dir.join("settings.json"));
        let c = Controller::new(access, "Night City Radio".into(), params, sp, Box::new(move |c| lock(&c2).push(format!("{c:?}"))));
        (c, dir, cmds)
    }

    #[test]
    fn password_applies_live_and_goes_to_settings_not_the_access_file() {
        let (c, dir, _) = controller("pw", true);
        c.set_password(Some("s3cret".into()));
        assert_eq!(c.access().password().as_deref(), Some("s3cret"));
        let st = std::fs::read_to_string(dir.join("settings.json")).unwrap();
        assert!(st.contains("s3cret"));
        let ac = std::fs::read_to_string(dir.join("airlink-config.json")).unwrap();
        assert!(!ac.contains("s3cret"), "password must not be copied into the access config");
        c.set_password(Some(String::new()));
        assert_eq!(c.access().password(), None);
        assert!(!std::fs::read_to_string(dir.join("settings.json")).unwrap().contains("s3cret"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_settings_file_the_access_config_keeps_the_password() {
        let (c, dir, _) = controller("debugmode", false);
        c.set_password(Some("pw1".into()));
        c.set_mode(Mode::Open);
        let ac = std::fs::read_to_string(dir.join("airlink-config.json")).unwrap();
        assert!(ac.contains("pw1") && ac.contains("open"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mode_name_and_lyrics_changes_are_saved_and_keep_other_keys() {
        let (c, dir, cmds) = controller("misc", true);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"playout_ms": 321}"#).unwrap();
        c.set_mode(Mode::AllowListOnly);
        c.set_name("  Kitchen \n");
        c.set_lyrics(false);
        let (s, w) = Settings::load(&dir.join("settings.json"));
        assert_eq!(w, None);
        assert_eq!((s.mode, s.receiver_name.as_str(), s.lyrics_enabled, s.playout_ms), (Mode::AllowListOnly, "Kitchen", false, Some(321)));
        assert_eq!(c.name(), "Kitchen");
        assert_eq!(lock(&cmds).as_slice(), ["SetLyricsEnabled(false)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn republish_with_the_backend_off_is_harmless_and_withdraw_stops_it() {
        let (c, dir, _) = controller("republish", true);
        c.start_advert(5000);
        c.set_password(Some("x".into()));
        std::thread::sleep(Duration::from_millis(200));
        c.withdraw();
        c.set_password(None); // after shutdown: no new advert
        std::thread::sleep(Duration::from_millis(100));
        assert!(lock(&c.advert).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_settings_file_does_not_lose_the_live_password() {
        let (c, dir, _) = controller("corrupt", true);
        c.set_password(Some("keepme".into()));
        std::fs::write(dir.join("settings.json"), "{ broken").unwrap();
        c.set_lyrics(false);
        let (s, w) = Settings::load(&dir.join("settings.json"));
        assert_eq!(w, None);
        assert_eq!((s.password.as_deref(), s.lyrics_enabled), (Some("keepme"), false));
        assert!(dir.join("settings.json.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
