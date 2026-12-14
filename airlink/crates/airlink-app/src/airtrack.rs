//! AirPlay track and position tracking (HANDOFF 3.3 "Step 1 result"):
//! DMAP metadata, `progress:` RTP stamps, play state from `caps`, FLUSH.

use crate::clock::SongClock;
use airlink_raop::dmap::TrackMeta;
use std::time::{Duration, Instant};

/// Digital silence this long counts as "paused" when the sender never said
/// otherwise (no `caps`).
pub const SILENCE_PAUSE_MS: f64 = 2_000.0;
/// Digital silence this long counts as "paused" even while `caps` says playing: a paused iPhone keeps
/// the stream open and sends silence (seen 2026-12-14: the song timer and lyrics kept running).
pub const SILENCE_PAUSE_PLAYING_MS: f64 = 4_000.0;
/// A `caps` = playing this soon after `caps` = paused is the second copy iOS sends of every metadata
/// update (seen 2026-12-14: `caps=2` then `caps=1` 18 ms later on pause), not a resume.
const CAPS_ECHO: Duration = Duration::from_millis(1_000);
/// No audio packets at all for this long counts as "paused", whatever `caps`
/// said before: an iPhone stops sending audio when paused and may not send a
/// new `caps` (seen 2026-12-14: lyrics kept running after a pause on the phone).
pub const STARVED_PAUSE: Duration = Duration::from_secs(2);
/// A progress message this recent survives a track change that follows it
/// (iOS may send `progress:` before the metadata of the new track).
const PROGRESS_KEEP: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct AirTracker {
    pub meta: TrackMeta,
    clock: SongClock,
    rate: u32,
    caps: Option<u8>,
    /// When `caps` last became 2 (paused).
    paused_at: Option<Instant>,
    silence_ms: f64,
    /// Arrival of the last audio chunk (silent or not).
    last_audio: Option<Instant>,
    /// No audio for [`STARVED_PAUSE`] (set by [`AirTracker::tick`]).
    starved: bool,
    last_progress: Option<Instant>,
    progress_duration_ms: Option<i64>,
    /// Incremented for every new track.
    pub generation: u64,
}

fn same_track(cur: &TrackMeta, new: &TrackMeta) -> bool {
    if cur.persistent_id.is_some() && new.persistent_id.is_some() {
        return cur.persistent_id == new.persistent_id;
    }
    let differs = |a: &Option<String>, b: &Option<String>| matches!((a, b), (Some(x), Some(y)) if x != y);
    !(differs(&cur.title, &new.title) || differs(&cur.artist, &new.artist))
}

fn has_identity(m: &TrackMeta) -> bool {
    m.persistent_id.is_some() || m.title.is_some()
}

impl AirTracker {
    pub fn new(now: Instant, rate: u32) -> Self {
        Self {
            meta: TrackMeta::default(),
            clock: SongClock::new(now),
            rate: rate.max(8000),
            caps: None,
            paused_at: None,
            silence_ms: 0.0,
            last_audio: None,
            starved: false,
            last_progress: None,
            progress_duration_ms: None,
            generation: 0,
        }
    }

    /// Metadata message. Returns true when it starts a new track.
    pub fn on_metadata(&mut self, m: &TrackMeta, now: Instant) -> bool {
        let mut new_track = false;
        if has_identity(m) {
            if !has_identity(&self.meta) || !same_track(&self.meta, m) {
                new_track = true;
                self.meta = TrackMeta::default();
                self.generation += 1;
                self.progress_duration_ms = None;
                self.silence_ms = 0.0;
                let recent = self.last_progress.is_some_and(|p| now.saturating_duration_since(p) <= PROGRESS_KEEP);
                if !recent {
                    self.clock.clear(now);
                    self.last_progress = None;
                }
            }
            // Merge: a later message may carry fewer fields.
            macro_rules! merge {
                ($f:ident) => {
                    if m.$f.is_some() {
                        self.meta.$f = m.$f.clone();
                    }
                };
            }
            merge!(title);
            merge!(artist);
            merge!(album);
            merge!(album_artist);
            merge!(genre);
            merge!(composer);
            merge!(duration_ms);
            merge!(persistent_id);
        }
        if let Some(c) = m.play_state {
            let echo = c == 1 && self.caps == Some(2) && !new_track && self.paused_at.is_some_and(|p| now.saturating_duration_since(p) < CAPS_ECHO);
            if !echo {
                if c == 2 && self.caps != Some(2) {
                    self.paused_at = Some(now);
                }
                self.caps = Some(c);
            }
        }
        self.clock.set_duration(self.duration_ms());
        self.sync_run(now);
        new_track
    }

    /// `progress: start/cur/end` (RTP timestamps).
    pub fn on_progress(&mut self, start: u32, cur: u32, end: u32, now: Instant) {
        let rate = self.rate as i64;
        let span = |a: u32, b: u32| {
            let d = b.wrapping_sub(a);
            if d > i32::MAX as u32 { 0 } else { d as i64 * 1000 / rate }
        };
        let dur = span(start, end);
        self.progress_duration_ms = (dur > 0 && dur < 24 * 3600 * 1000).then_some(dur);
        self.clock.set_duration(self.duration_ms());
        let mut pos = span(start, cur);
        if let Some(d) = self.duration_ms() {
            pos = pos.min(d); // after a reconnect cur can exceed end
        }
        self.last_progress = Some(now);
        self.clock.set(pos, now, !self.paused());
    }

    /// RTSP FLUSH: the position is unknown until the next `progress:`.
    pub fn on_flush(&mut self, now: Instant) {
        self.clock.clear(now);
        self.last_progress = None;
    }

    /// One chunk of decoded audio: `frames` frames, `silent` if all zero.
    pub fn on_audio(&mut self, frames: usize, silent: bool, now: Instant) {
        let was_paused = self.paused();
        self.last_audio = Some(now);
        self.starved = false;
        if silent {
            self.silence_ms += frames as f64 * 1000.0 / self.rate as f64;
        } else {
            self.silence_ms = 0.0;
        }
        if !was_paused && self.paused() && silent {
            // Paused by silence: freeze where the silence began, not now.
            let began = now.checked_sub(Duration::from_secs_f64(self.silence_ms / 1000.0)).unwrap_or(now);
            self.clock.set_running(false, began);
        } else {
            self.sync_run(now);
        }
    }

    /// Call regularly (every engine tick): notices that audio stopped arriving.
    pub fn tick(&mut self, now: Instant) {
        if self.starved {
            return;
        }
        if let Some(t) = self.last_audio
            && now.saturating_duration_since(t) >= STARVED_PAUSE
        {
            self.starved = true;
            // Freeze where the audio stopped, not 2 s later.
            self.clock.set_running(false, t);
        }
    }

    /// No audio for 2 s, or DMAP `caps` (2 = paused, 1 = playing); without
    /// `caps`, 2 s of digital silence; with `caps` = playing, 4 s of digital silence.
    pub fn paused(&self) -> bool {
        if self.starved {
            return true;
        }
        match self.caps {
            Some(2) => true,
            Some(1) => self.silence_ms >= SILENCE_PAUSE_PLAYING_MS,
            _ => self.silence_ms >= SILENCE_PAUSE_MS,
        }
    }

    fn sync_run(&mut self, now: Instant) {
        self.clock.set_running(!self.paused(), now);
    }

    pub fn duration_ms(&self) -> Option<i64> {
        self.meta.duration_ms.map(|d| d as i64).filter(|&d| d > 0).or(self.progress_duration_ms)
    }

    pub fn position(&self, now: Instant) -> Option<i64> {
        self.clock.pos(now)
    }

    pub fn clock_running(&self) -> bool {
        self.clock.is_running()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(title: &str, artist: &str) -> TrackMeta {
        TrackMeta { title: Some(title.into()), artist: Some(artist.into()), ..Default::default() }
    }

    #[test]
    fn progress_gives_position_and_clamps() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        assert!(a.on_metadata(&meta("Song", "Band"), t0));
        a.on_progress(1000, 1000 + 44100 * 30, 1000 + 44100 * 200, t0);
        assert_eq!(a.position(t0), Some(30_000));
        assert_eq!(a.duration_ms(), Some(200_000));
        assert_eq!(a.position(t0 + Duration::from_secs(2)), Some(32_000));
        // after a reconnect cur can be beyond end
        a.on_progress(1000, 1000 + 44100 * 400, 1000 + 44100 * 200, t0);
        assert_eq!(a.position(t0), Some(200_000));
        // RTP wrap
        let start = u32::MAX - 100;
        a.on_progress(start, start.wrapping_add(44100 * 5), start.wrapping_add(44100 * 100), t0);
        assert_eq!(a.position(t0), Some(5_000));
    }

    #[test]
    fn caps_pause_and_resume_keep_position() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("S", "A") }, t0);
        a.on_progress(0, 44100 * 10, 44100 * 100, t0);
        let t1 = t0 + Duration::from_secs(3);
        assert!(!a.on_metadata(&TrackMeta { play_state: Some(2), ..meta("S", "A") }, t1));
        assert!(a.paused());
        assert_eq!(a.position(t1 + Duration::from_secs(20)), Some(13_000));
        let t2 = t0 + Duration::from_secs(30);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("S", "A") }, t2);
        assert_eq!(a.position(t2 + Duration::from_secs(1)), Some(14_000));
    }

    /// The iPhone pause of 2026-12-14: `caps=2` and 18 ms later a second copy with `caps=1`, then the
    /// stream stays open with digital silence.
    #[test]
    fn iphone_pause_echo_and_silence_stop_the_clock() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("Bluff", "Nico Play") }, t0);
        a.on_progress(0, 44100 * 60, 44100 * 197, t0);
        let t1 = t0 + Duration::from_secs(10);
        a.on_metadata(&TrackMeta { play_state: Some(2), ..meta("Bluff", "Nico Play") }, t1);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("Bluff", "Nico Play") }, t1 + Duration::from_millis(18));
        assert!(a.paused(), "the caps=1 copy right after caps=2 is not a resume");
        assert_eq!(a.position(t1 + Duration::from_secs(30)), Some(70_000));
        // A real resume later is.
        let t2 = t1 + Duration::from_secs(40);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("Bluff", "Nico Play") }, t2);
        assert!(!a.paused());
        assert_eq!(a.position(t2 + Duration::from_secs(1)), Some(71_000));
    }

    #[test]
    fn long_digital_silence_pauses_even_when_caps_says_playing() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("S", "A") }, t0);
        a.on_progress(0, 0, 44100 * 200, t0);
        // 10 s of music, then silence in 100 ms chunks.
        a.on_audio(4410, false, t0 + Duration::from_secs(10));
        let mut t = t0 + Duration::from_secs(10);
        for _ in 0..30 {
            t += Duration::from_millis(100);
            a.on_audio(4410, true, t);
            assert!(!a.paused(), "3 s of silence is still music");
        }
        for _ in 0..15 {
            t += Duration::from_millis(100);
            a.on_audio(4410, true, t);
        }
        assert!(a.paused(), "4.5 s of silence while 'playing' is a pause");
        let p = a.position(t + Duration::from_secs(60)).unwrap();
        assert!((9_900..=10_200).contains(&p), "frozen where the silence began: {p}");
        // Sound again: running.
        a.on_audio(4410, false, t + Duration::from_secs(1));
        assert!(!a.paused());
    }

    #[test]
    fn caps_only_message_is_not_a_new_track_and_new_title_is() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        assert!(a.on_metadata(&meta("S", "A"), t0));
        assert!(!a.on_metadata(&meta("S", "A"), t0));
        assert!(!a.on_metadata(&TrackMeta { play_state: Some(2), ..Default::default() }, t0));
        assert_eq!(a.meta.title.as_deref(), Some("S"));
        assert!(a.on_metadata(&meta("T", "A"), t0));
        assert_eq!(a.generation, 2);
        let mut p = meta("S", "A");
        p.persistent_id = Some(7);
        let mut q = meta("S2", "A");
        q.persistent_id = Some(7);
        assert!(a.on_metadata(&p, t0)); // title differs from "T"
        assert!(!a.on_metadata(&q, t0)); // same persistent id
    }

    #[test]
    fn new_track_clears_stale_position_but_keeps_fresh_progress() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&meta("S", "A"), t0);
        a.on_progress(0, 44100 * 50, 44100 * 100, t0);
        let t1 = t0 + Duration::from_secs(20);
        assert!(a.on_metadata(&meta("T", "A"), t1));
        assert_eq!(a.position(t1), None);
        // progress first, then metadata
        a.on_progress(0, 0, 44100 * 100, t1);
        assert!(a.on_metadata(&meta("U", "A"), t1 + Duration::from_millis(300)));
        assert_eq!(a.position(t1 + Duration::from_millis(300)), Some(300));
    }

    #[test]
    fn flush_clears_and_silence_pauses_sooner_without_caps() {
        let t0 = Instant::now();
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&meta("S", "A"), t0);
        a.on_progress(0, 0, 44100 * 100, t0);
        for _ in 0..8 {
            a.on_audio(44100 / 2, true, t0);
        }
        assert!(a.paused(), "4 s of digital silence without caps");
        a.on_audio(352, false, t0);
        assert!(!a.paused());
        a.on_metadata(&TrackMeta { play_state: Some(1), ..Default::default() }, t0);
        for _ in 0..7 {
            a.on_audio(44100 / 2, true, t0);
        }
        assert!(!a.paused(), "with caps=1, 3.5 s of silence is still music");
        a.on_audio(44100, true, t0);
        assert!(a.paused(), "with caps=1, 4.5 s of silence is a pause (a paused iPhone sends silence)");
        a.on_flush(t0);
        assert_eq!(a.position(t0), None);
    }

    #[test]
    fn no_audio_for_2s_pauses_even_with_caps_playing() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut a = AirTracker::new(t0, 44100);
        a.on_metadata(&TrackMeta { play_state: Some(1), ..meta("S", "A") }, t0);
        a.on_progress(0, 44100 * 10, 44100 * 100, t0); // at 10 s
        a.on_audio(352, false, at(1_000));
        a.tick(at(2_900));
        assert!(!a.paused(), "1.9 s without audio is still playing");
        a.tick(at(3_000));
        assert!(a.paused(), "the phone stopped sending audio");
        // Frozen where the audio stopped (11.0 s), not where the pause was noticed.
        assert_eq!(a.position(at(9_000)), Some(11_000));
        // Audio comes back: running again from there.
        a.on_audio(352, false, at(20_000));
        assert!(!a.paused());
        assert_eq!(a.position(at(21_000)), Some(12_000));
    }
}
