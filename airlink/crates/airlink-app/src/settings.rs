//! `%APPDATA%\AirLink\settings.json`: the one settings file of the companion app.
//!
//! Keys: `receiver_name`, `password`, `mode` (ask|allowlist|open), `follow`
//! (auto|airplay|pc|folder), `music_folder`, `shuffle`, `lyrics_enabled`, `playout_ms`, `port` (RTSP),
//! `stream_port` and `local_audio` (auto|always|never: AirLink.exe plays the radio itself). Unknown keys are kept when the file is saved again, so
//! tools that know fewer keys (`airlink-latency` writes `playout_ms`) never
//! drop the others.
//!
//! The allow and block lists stay in `airlink-config.json` (owned by
//! `airlink_raop::access::Access`, which saves them atomically on every
//! change). On the first start with this file format (`version` < 1) the
//! access mode and speaker password are imported from that file
//! ([`Settings::migrate_from_access`]); nothing is deleted.
//!
//! The password is stored in clear text (RTSP Digest needs the secret itself)
//! and is never written to logs: `Debug` redacts it.

use crate::state::Follow;
use airlink_proto::LocalAudio;
use airlink_raop::access::{AccessConfig, Mode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Largest accepted value; the same clamp the engine applies.
pub const MAX_PLAYOUT_MS: i32 = 10_000;
/// Current file format.
pub const VERSION: u32 = 1;
pub const DEFAULT_NAME: &str = "Night City Radio";
pub const MAX_NAME_CHARS: usize = 60;
pub const MAX_PASSWORD_CHARS: usize = 64;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    pub playout_ms: Option<i32>,
    pub receiver_name: String,
    pub password: Option<String>,
    pub mode: Mode,
    pub follow: Follow,
    pub lyrics_enabled: bool,
    /// AirPlay (RTSP) port; the next free one is used when it is busy.
    pub port: u16,
    /// Local audio stream port the game plays.
    pub stream_port: u16,
    /// Whether AirLink.exe plays the AirPlay audio on this PC's output (an unknown value means `auto`).
    #[serde(deserialize_with = "lenient_local_audio")]
    pub local_audio: LocalAudio,
    /// The music folder for the folder source; `None` = `%USERPROFILE%\Music`.
    pub music_folder: Option<String>,
    /// Play the music folder in random order.
    pub shuffle: bool,
    /// Volume boost of AirLink's own output in dB (-12..12), and auto level.
    pub boost_db: f32,
    pub auto_level: bool,
    /// Ask phones to send the audio to the same port as the sync packets (for networks that block the other).
    pub shared_port: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 0,
            playout_ms: None,
            receiver_name: DEFAULT_NAME.into(),
            password: None,
            mode: Mode::Ask,
            // PC music by default: nothing listens on the network until the player picks the iPhone, so a
            // fresh install never triggers a Windows Firewall prompt.
            follow: Follow::Pc,
            lyrics_enabled: true,
            port: 5000,
            stream_port: 7000,
            local_audio: LocalAudio::Auto,
            music_folder: None,
            shuffle: false,
            boost_db: 0.0,
            auto_level: false,
            shared_port: false,
            extra: BTreeMap::new(),
        }
    }
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("receiver_name", &self.receiver_name)
            .field("password", &self.password.as_ref().map(|_| "<set>"))
            .field("mode", &self.mode)
            .field("follow", &self.follow)
            .field("lyrics_enabled", &self.lyrics_enabled)
            .field("playout_ms", &self.playout_ms)
            .field("port", &self.port)
            .field("stream_port", &self.stream_port)
            .field("local_audio", &self.local_audio)
            .field("music_folder", &self.music_folder)
            .field("shuffle", &self.shuffle)
            .field("boost_db", &self.boost_db)
            .field("auto_level", &self.auto_level)
            .field("shared_port", &self.shared_port)
            .finish()
    }
}

/// A typo in `local_audio` must not make the whole file unreadable: it falls back to `auto`.
fn lenient_local_audio<'de, D: serde::Deserializer<'de>>(d: D) -> Result<LocalAudio, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(v.as_str().and_then(|t| t.parse().ok()).unwrap_or_default())
}

/// `%APPDATA%\AirLink\` (also holds `lyrics\`, `logs\` and the access config).
pub fn data_dir() -> PathBuf {
    airlink_lyrics::store::default_dir().parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

/// `%APPDATA%\AirLink\settings.json`.
pub fn default_path() -> PathBuf {
    airlink_lyrics::store::default_dir()
        .parent()
        .map(|p| p.join("settings.json"))
        .unwrap_or_else(|| PathBuf::from("airlink-settings.json"))
}

/// `%APPDATA%\AirLink\airlink-config.json`: the access config (lists, strategy).
pub fn access_config_path() -> PathBuf {
    data_dir().join("airlink-config.json")
}

impl Settings {
    /// Reads the file. A missing file gives defaults silently; a broken one
    /// gives defaults, a `.bad` copy and a warning text.
    pub fn load(path: &Path) -> (Settings, Option<String>) {
        match std::fs::read_to_string(path) {
            Ok(t) => match Settings::parse(&t) {
                Ok(s) => (s, None),
                Err(e) => {
                    let mut bad = path.as_os_str().to_owned();
                    bad.push(".bad");
                    let kept = match std::fs::copy(path, PathBuf::from(&bad)) {
                        Ok(_) => "a copy was kept as .bad",
                        Err(_) => "no copy could be kept",
                    };
                    (Settings::default(), Some(format!("{}: {e} ({kept})", path.display())))
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Settings::default(), None),
            Err(e) => (Settings::default(), Some(format!("{}: {e}", path.display()))),
        }
    }

    /// Parses and normalizes (clamps numbers, trims names).
    pub fn parse(text: &str) -> Result<Settings, String> {
        let t = text.trim_start_matches('\u{feff}').trim();
        if !t.starts_with('{') {
            return Err("not a JSON object".into());
        }
        let mut s: Settings = serde_json::from_str(t).map_err(|e| e.to_string())?;
        s.normalize();
        Ok(s)
    }

    /// Brings every field into its valid range.
    pub fn normalize(&mut self) {
        self.playout_ms = self.playout_ms.map(|v| v.clamp(0, MAX_PLAYOUT_MS));
        let name: String = self.receiver_name.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect();
        self.receiver_name = if name.trim().is_empty() { DEFAULT_NAME.into() } else { name.trim().to_string() };
        self.password = self.password.take().map(|p| p.chars().take(MAX_PASSWORD_CHARS).collect::<String>()).filter(|p| !p.is_empty());
        self.port = self.port.max(1);
    }

    pub fn to_json(&self) -> String {
        let mut s = self.clone();
        s.normalize();
        s.version = VERSION;
        let mut j = serde_json::to_string_pretty(&s).unwrap_or_else(|_| "{}".into());
        j.push('\n');
        j
    }

    /// Atomic write (temp file and rename), creating the folder.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        airlink_lyrics::store::atomic_write(path, self.to_json().as_bytes())
    }

    /// First start with the new format: take mode and speaker password from
    /// the access config. Returns whether anything was imported.
    pub fn migrate_from_access(&mut self, cfg: &AccessConfig) -> bool {
        if self.version >= VERSION {
            return false;
        }
        self.version = VERSION;
        self.mode = cfg.mode;
        if self.password.is_none() {
            self.password = cfg.password.clone();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_clamp() {
        let s = Settings { playout_ms: Some(1234), ..Default::default() };
        let back = Settings::parse(&s.to_json()).unwrap();
        assert_eq!(back.playout_ms, Some(1234));
        assert_eq!(back.version, VERSION);
        assert_eq!(Settings::parse("{\"playout_ms\": 99999}").unwrap().playout_ms, Some(MAX_PLAYOUT_MS));
        assert_eq!(Settings::parse("{\"playout_ms\":-5}").unwrap().playout_ms, Some(0));
        assert_eq!(Settings::parse("\u{feff}{ \"other\": 1 }").unwrap().playout_ms, None);
    }

    #[test]
    fn the_old_playout_only_file_still_loads() {
        let s = Settings::parse("{\n  \"playout_ms\": 420\n}\n").unwrap();
        assert_eq!((s.playout_ms, s.version, s.receiver_name.as_str()), (Some(420), 0, DEFAULT_NAME));
    }

    #[test]
    fn unknown_keys_survive_a_save() {
        let s = Settings::parse(r#"{"playout_ms": 5, "future_key": {"a": [1,2]}}"#).unwrap();
        assert!(s.to_json().contains("future_key"));
    }

    #[test]
    fn bad_input_is_an_error_not_a_panic() {
        for t in ["", "[]", "{\"playout_ms\"}", "{\"playout_ms\": }", "{\"playout_ms\": -}", "{\"mode\": \"weird\"}", "{\"port\": 99999}"] {
            assert!(Settings::parse(t).is_err(), "{t:?}");
        }
        assert!(Settings::parse("{\"playout_ms\": \"x\"}").is_err());
    }

    #[test]
    fn local_audio_default_values_and_lenient_garbage() {
        assert_eq!(Settings::default().local_audio, LocalAudio::Auto);
        assert_eq!(Settings::parse(r#"{"local_audio":"never"}"#).unwrap().local_audio, LocalAudio::Never);
        assert_eq!(Settings::parse(r#"{"local_audio":"Always"}"#).unwrap().local_audio, LocalAudio::Always);
        for junk in [r#"{"local_audio":"loud"}"#, r#"{"local_audio":5}"#, r#"{"local_audio":null}"#] {
            assert_eq!(Settings::parse(junk).unwrap().local_audio, LocalAudio::Auto, "{junk}");
        }
        let s = Settings { local_audio: LocalAudio::Never, ..Default::default() };
        assert!(s.to_json().contains("\"local_audio\": \"never\""));
        assert_eq!(Settings::parse(&s.to_json()).unwrap().local_audio, LocalAudio::Never);
    }

    #[test]
    fn names_and_passwords_are_normalized() {
        let s = Settings::parse(&format!(r#"{{"receiver_name": "  \n ", "password": "{}"}}"#, "x".repeat(200))).unwrap();
        assert_eq!(s.receiver_name, DEFAULT_NAME);
        assert_eq!(s.password.unwrap().len(), MAX_PASSWORD_CHARS);
        assert_eq!(Settings::parse(r#"{"password": ""}"#).unwrap().password, None);
    }

    #[test]
    fn debug_never_shows_the_password() {
        let s = Settings { password: Some("hunter2".into()), ..Default::default() };
        assert!(!format!("{s:?}").contains("hunter2"));
    }

    #[test]
    fn migration_imports_mode_and_password_once() {
        let cfg = AccessConfig { mode: Mode::Open, password: Some("pw".into()), ..Default::default() };
        let mut s = Settings::parse(r#"{"playout_ms": 300}"#).unwrap();
        assert!(s.migrate_from_access(&cfg));
        assert_eq!((s.mode, s.password.as_deref(), s.playout_ms), (Mode::Open, Some("pw"), Some(300)));
        s.mode = Mode::Ask;
        assert!(!s.migrate_from_access(&cfg), "second start must not overwrite later edits");
        assert_eq!(s.mode, Mode::Ask);
    }

    #[test]
    fn file_load_save() {
        let dir = std::env::temp_dir().join(format!("airlink-settings-test-{}", std::process::id()));
        let p = dir.join("sub").join("settings.json");
        let (s, w) = Settings::load(&p);
        assert_eq!((s, w), (Settings::default(), None));
        Settings { playout_ms: Some(777), ..Default::default() }.save(&p).unwrap();
        assert_eq!(Settings::load(&p).0.playout_ms, Some(777));
        std::fs::write(&p, "garbage").unwrap();
        let (s, w) = Settings::load(&p);
        assert_eq!(s, Settings::default());
        assert!(w.is_some());
        assert!(dir.join("sub").join("settings.json.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
