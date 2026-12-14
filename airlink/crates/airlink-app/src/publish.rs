//! Turns engine snapshots into the companion -> game messages of HANDOFF
//! section 5. Pure: feed it snapshots, get the messages that changed.
//! Platform independent, so it is unit-tested without a pipe.

use crate::state::{PendingApproval, Snapshot, SourceKind};
use airlink_proto::{ListEntry, PcSession, Sender, ServerMsg};
use std::collections::HashMap;
use std::time::Instant;

/// Things the snapshot does not carry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extras {
    pub receiver_bound: bool,
    pub port: u16,
    pub name: String,
    /// Windows Firewall lets the AirPlay port through (or could not be checked).
    pub firewall_ok: bool,
    pub cover_path: Option<String>,
    pub allow: Vec<ListEntry>,
    pub block: Vec<ListEntry>,
}

#[derive(Default)]
pub struct Publisher {
    hello: Option<ServerMsg>,
    state: Option<ServerMsg>,
    meta: Option<ServerMsg>,
    lists: Option<ServerMsg>,
    pc: Option<ServerMsg>,
    line: Option<(Option<String>, Option<String>)>,
    notice: Option<String>,
    progress: Option<(i64, bool, Instant)>,
    approvals: HashMap<u64, PendingApproval>,
}

impl Publisher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything a client that just connected needs to catch up.
    pub fn sticky(&self) -> Vec<ServerMsg> {
        [&self.hello, &self.state, &self.meta, &self.pc, &self.lists].into_iter().flatten().cloned().collect()
    }

    pub fn step(&mut self, s: &Snapshot, x: &Extras, now: Instant) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        let put = |slot: &mut Option<ServerMsg>, m: ServerMsg, out: &mut Vec<ServerMsg>| {
            if slot.as_ref() != Some(&m) {
                *slot = Some(m.clone());
                out.push(m);
            }
        };

        put(&mut self.hello, ServerMsg::Hello { ver: airlink_proto::VERSION, port: x.port, name: x.name.clone(), fw: x.firewall_ok }, &mut out);

        let rx = match (&s.track, x.receiver_bound) {
            (Some(t), _) if t.playing => "playing",
            (Some(_), _) => "paused",
            (None, true) => "listening",
            (None, false) => "off",
        };
        let source = s.source.map(|k| match k {
            SourceKind::AirPlay => "airplay".to_string(),
            SourceKind::Pc => "pc".to_string(),
        });
        let sender = match (s.source, &s.airplay_label) {
            (Some(SourceKind::AirPlay), Some(l)) => Some(Sender { id: l.clone(), label: l.clone(), ip: String::new() }),
            _ => None,
        };
        put(&mut self.state, ServerMsg::State { rx: rx.into(), source, sender }, &mut out);

        let meta = match &s.track {
            Some(t) => ServerMsg::Meta { title: t.title.clone(), artist: t.artist.clone(), album: t.album.clone(), dur_ms: t.duration_ms, cover_path: x.cover_path.clone() },
            None => ServerMsg::Meta { title: String::new(), artist: String::new(), album: String::new(), dur_ms: None, cover_path: None },
        };
        put(&mut self.meta, meta, &mut out);

        // Progress: once a second while playing, at once on a state change or a seek.
        if let Some(t) = &s.track {
            if let Some(pos) = s.position_now(now) {
                let due = match self.progress {
                    None => true,
                    Some((p, playing, at)) => {
                        let expected = if playing { p + now.saturating_duration_since(at).as_millis() as i64 } else { p };
                        playing != t.playing || (pos - expected).abs() > 1500 || (t.playing && now.saturating_duration_since(at).as_millis() >= 1000)
                    }
                };
                if due {
                    self.progress = Some((pos, t.playing, now));
                    out.push(ServerMsg::Progress { pos_ms: pos, dur_ms: t.duration_ms, playing: t.playing });
                }
            }
        } else {
            self.progress = None;
        }

        let line = if s.lyric.shown { (s.lyric.cur.clone(), s.lyric.next.clone()) } else { (None, None) };
        if self.line.as_ref() != Some(&line) {
            self.line = Some(line.clone());
            out.push(ServerMsg::LyricsLine { cur: line.0, next: line.1, fade_ms: 150 });
        }

        // Approvals: new ones open, vanished ones close with a best-effort result.
        for a in &s.approvals {
            if !self.approvals.contains_key(&a.req_id) {
                out.push(ServerMsg::ApprovalRequest { req_id: a.req_id, label: a.label.clone(), ip: a.ip.clone(), timeout_ms: a.total.as_millis() as u64 });
                self.approvals.insert(a.req_id, a.clone());
            }
        }
        let gone: Vec<u64> = self.approvals.keys().filter(|id| !s.approvals.iter().any(|a| a.req_id == **id)).copied().collect();
        for id in gone {
            if let Some(a) = self.approvals.remove(&id) {
                let newest = s.access.recent.iter().find(|r| r.label == a.label).map(|r| r.result.as_str()).unwrap_or("");
                let result = if newest.starts_with("allowed") {
                    "allowed"
                } else if newest.starts_with("no answer") || now >= a.deadline {
                    "timeout"
                } else {
                    "denied"
                };
                out.push(ServerMsg::ApprovalClosed { req_id: id, result: result.into() });
            }
        }

        let pc = ServerMsg::PcSessions { list: s.pc_sessions.iter().map(|p| PcSession { id: p.id.clone(), label: p.label.clone() }).collect() };
        put(&mut self.pc, pc, &mut out);

        let recent = s.access.recent.iter().take(10).map(|r| format!("{} ({}): {}", r.label, r.ip, r.result)).collect();
        put(&mut self.lists, ServerMsg::Lists { allow: x.allow.clone(), block: x.block.clone(), recent }, &mut out);

        if s.notice != self.notice {
            self.notice = s.notice.clone();
            if let Some(n) = &s.notice {
                out.push(ServerMsg::Error { msg: n.clone() });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{TrackView};
    use std::time::Duration;

    fn track(playing: bool, pos: i64) -> TrackView {
        TrackView {
            title: "T".into(),
            artist: "A".into(),
            album: "B".into(),
            source: "AirPlay: x".into(),
            duration_ms: Some(200_000),
            position_ms: Some(pos),
            playing,
            cover: None,
        }
    }

    fn extras() -> Extras {
        Extras { receiver_bound: true, port: 5000, name: "N".into(), firewall_ok: true, ..Default::default() }
    }

    #[test]
    fn first_step_sends_the_catch_up_set_and_then_only_changes() {
        let mut p = Publisher::new();
        let t0 = Instant::now();
        let s = Snapshot::new();
        let first = p.step(&s, &extras(), t0);
        assert!(matches!(first[0], ServerMsg::Hello { port: 5000, fw: true, .. }));
        assert!(first.iter().any(|m| matches!(m, ServerMsg::State { rx, .. } if rx == "listening")));
        assert_eq!(p.sticky().len(), 5);
        let again = p.step(&s, &extras(), t0 + Duration::from_millis(100));
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn playing_track_gives_state_meta_and_paced_progress() {
        let mut p = Publisher::new();
        let t0 = Instant::now();
        let mut s = Snapshot::new();
        s.taken = t0;
        s.source = Some(SourceKind::AirPlay);
        s.airplay_label = Some("My iPhone".into());
        s.track = Some(track(true, 10_000));
        let m = p.step(&s, &extras(), t0);
        assert!(m.iter().any(|m| matches!(m, ServerMsg::State { rx, source: Some(src), sender: Some(_) } if rx == "playing" && src == "airplay")));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::Meta { title, .. } if title == "T")));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::Progress { playing: true, .. })));
        // 300 ms later: nothing new. A second later: a progress tick.
        assert!(!p.step(&s, &extras(), t0 + Duration::from_millis(300)).iter().any(|m| matches!(m, ServerMsg::Progress { .. })));
        assert!(p.step(&s, &extras(), t0 + Duration::from_millis(1100)).iter().any(|m| matches!(m, ServerMsg::Progress { .. })));
        // Pausing reports at once.
        s.track = Some(track(false, 12_000));
        let m = p.step(&s, &extras(), t0 + Duration::from_millis(1200));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::Progress { playing: false, .. })));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::State { rx, .. } if rx == "paused")));
    }

    #[test]
    fn lyric_lines_follow_the_gate() {
        let mut p = Publisher::new();
        let t0 = Instant::now();
        let mut s = Snapshot::new();
        p.step(&s, &extras(), t0);
        s.lyric.cur = Some("hello".into());
        assert!(!p.step(&s, &extras(), t0).iter().any(|m| matches!(m, ServerMsg::LyricsLine { .. })), "hidden lines are not sent");
        s.lyric.shown = true;
        let m = p.step(&s, &extras(), t0);
        assert!(m.iter().any(|m| matches!(m, ServerMsg::LyricsLine { cur: Some(c), .. } if c == "hello")));
        s.lyric.shown = false;
        let m = p.step(&s, &extras(), t0);
        assert!(m.iter().any(|m| matches!(m, ServerMsg::LyricsLine { cur: None, .. })));
    }

    #[test]
    fn approvals_open_and_close() {
        let mut p = Publisher::new();
        let t0 = Instant::now();
        let mut s = Snapshot::new();
        p.step(&s, &extras(), t0);
        s.approvals = vec![PendingApproval {
            req_id: 7,
            label: "Phone".into(),
            ip: "1.2.3.4".into(),
            mac: None,
            host: None,
            deadline: t0 + Duration::from_secs(12),
            total: Duration::from_secs(12),
            denials: 0,
            recommend_block: false,
        }];
        let m = p.step(&s, &extras(), t0);
        assert!(m.iter().any(|m| matches!(m, ServerMsg::ApprovalRequest { req_id: 7, timeout_ms: 12000, .. })));
        assert!(!p.step(&s, &extras(), t0).iter().any(|m| matches!(m, ServerMsg::ApprovalRequest { .. })));
        s.approvals.clear();
        let m = p.step(&s, &extras(), t0 + Duration::from_secs(2));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::ApprovalClosed { req_id: 7, result } if result == "denied")));
        // Gone only after the deadline: timeout.
        s.approvals = vec![PendingApproval { req_id: 8, label: "P".into(), ip: "i".into(), mac: None, host: None, deadline: t0, total: Duration::from_secs(12), denials: 0, recommend_block: false }];
        p.step(&s, &extras(), t0);
        s.approvals.clear();
        let m = p.step(&s, &extras(), t0 + Duration::from_secs(13));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::ApprovalClosed { req_id: 8, result } if result == "timeout")));
    }

    #[test]
    fn list_and_firewall_changes_are_announced() {
        let mut p = Publisher::new();
        let t0 = Instant::now();
        let s = Snapshot::new();
        p.step(&s, &extras(), t0);
        let mut x = extras();
        x.block.push(ListEntry { label: "bad".into(), mac: Some("AA-BB-CC-DD-EE-FF".into()), name_pattern: None });
        x.firewall_ok = false;
        let m = p.step(&s, &x, t0);
        assert!(m.iter().any(|m| matches!(m, ServerMsg::Lists { block, .. } if block.len() == 1)));
        assert!(m.iter().any(|m| matches!(m, ServerMsg::Hello { fw: false, .. })));
    }
}
