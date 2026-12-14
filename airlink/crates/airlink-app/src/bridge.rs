//! Health of the game bridge (the RED4ext DLL that connects to the pipe).
//!
//! The bridge sends `{"t":"ping"}` about once a second. This module is the
//! pure state machine (clock passed in, no threads) that turns pings and
//! disconnects into a status and a "shut down now" decision:
//!
//! - **Not connected yet:** no bridge has ever pinged. Never closes AirLink
//!   (`--game-pid` / `--follow-game` cover that case).
//! - **Connected:** at least one bridge client was heard from within
//!   [`BridgeTiming::silence`].
//! - **Lost:** a bridge was connected once, but its pipe closed or it has been
//!   silent for `silence`. If nothing comes back within
//!   [`BridgeTiming::reconnect`] the app must shut down.
//!
//! Both periods are 3 s ([`SILENCE`], [`RECONNECT`]); tests use shorter ones.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// No message or ping for this long: the bridge counts as lost.
pub const SILENCE: Duration = Duration::from_secs(3);
/// A lost bridge may come back within this long before AirLink closes.
pub const RECONNECT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug)]
pub struct BridgeTiming {
    pub silence: Duration,
    pub reconnect: Duration,
}

impl Default for BridgeTiming {
    fn default() -> Self {
        Self { silence: SILENCE, reconnect: RECONNECT }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeStatus {
    NotYet,
    Connected { pid: Option<u32> },
    Lost,
}

impl BridgeStatus {
    /// Text for the window and the tray tooltip.
    pub fn text(&self) -> String {
        match self {
            BridgeStatus::NotYet => "Game bridge: not connected yet".into(),
            BridgeStatus::Connected { pid: Some(p) } => format!("Game bridge: connected (game pid {p})"),
            BridgeStatus::Connected { pid: None } => "Game bridge: connected".into(),
            BridgeStatus::Lost => "Game bridge: lost".into(),
        }
    }
}

pub struct BridgeMonitor {
    timing: BridgeTiming,
    enabled: bool,
    ever: bool,
    /// Open bridge clients: last time heard.
    clients: HashMap<u64, Instant>,
    pid: Option<u32>,
    /// When the last bridge client's pipe closed.
    last_gone: Option<Instant>,
}

impl BridgeMonitor {
    /// `enabled = false` (`--no-bridge-exit`) keeps the status but never asks to exit.
    pub fn new(timing: BridgeTiming, enabled: bool) -> Self {
        Self { timing, enabled, ever: false, clients: HashMap::new(), pid: None, last_gone: None }
    }

    /// Any message (ping included) from a bridge client.
    pub fn heard(&mut self, client: u64, pid: Option<u32>, now: Instant) {
        self.ever = true;
        if pid.is_some() {
            self.pid = pid;
        }
        self.clients.insert(client, now);
    }

    /// A client's pipe closed. Unknown (non-bridge) clients are ignored.
    pub fn disconnected(&mut self, client: u64, now: Instant) {
        if self.clients.remove(&client).is_some() {
            self.last_gone = Some(now);
        }
    }

    /// When the bridge counts as lost (None while connected or never seen).
    fn lost_at(&self) -> Option<Instant> {
        if !self.ever {
            return None;
        }
        let silent_at = self.clients.values().max().map(|t| *t + self.timing.silence);
        match (silent_at, self.last_gone) {
            (Some(s), _) => Some(s), // someone is still connected: lost when it falls silent
            (None, Some(g)) => Some(g),
            (None, None) => None,
        }
    }

    pub fn status(&self, now: Instant) -> BridgeStatus {
        match self.lost_at() {
            None if !self.ever => BridgeStatus::NotYet,
            Some(l) if now >= l => BridgeStatus::Lost,
            _ => BridgeStatus::Connected { pid: self.pid },
        }
    }

    /// True once the bridge has been lost for the whole reconnect period.
    pub fn should_exit(&self, now: Instant) -> bool {
        self.enabled && self.lost_at().is_some_and(|l| now >= l + self.timing.reconnect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn mon() -> (BridgeMonitor, Instant) {
        (BridgeMonitor::new(BridgeTiming { silence: ms(300), reconnect: ms(300) }, true), Instant::now())
    }

    #[test]
    fn never_closes_before_a_bridge_connected() {
        let (m, t0) = mon();
        assert_eq!(m.status(t0 + Duration::from_secs(600)), BridgeStatus::NotYet);
        assert!(!m.should_exit(t0 + Duration::from_secs(600)));
    }

    #[test]
    fn pings_keep_it_connected() {
        let (mut m, t0) = mon();
        m.heard(1, Some(4242), t0);
        for i in 1..20 {
            m.heard(1, None, t0 + ms(100 * i));
        }
        let now = t0 + ms(2000);
        assert_eq!(m.status(now), BridgeStatus::Connected { pid: Some(4242) });
        assert!(!m.should_exit(now));
        assert_eq!(m.status(now).text(), "Game bridge: connected (game pid 4242)");
    }

    #[test]
    fn disconnect_then_no_reconnect_exits_after_the_grace_period() {
        let (mut m, t0) = mon();
        m.heard(1, None, t0);
        m.disconnected(1, t0 + ms(100));
        assert_eq!(m.status(t0 + ms(150)), BridgeStatus::Lost);
        assert!(!m.should_exit(t0 + ms(399)));
        assert!(m.should_exit(t0 + ms(401)));
    }

    #[test]
    fn reconnect_within_the_grace_period_cancels_the_exit() {
        let (mut m, t0) = mon();
        m.heard(1, None, t0);
        m.disconnected(1, t0 + ms(100));
        m.heard(2, None, t0 + ms(300));
        assert!(!m.should_exit(t0 + ms(500)));
        assert_eq!(m.status(t0 + ms(500)), BridgeStatus::Connected { pid: None });
        // Later loss starts a fresh grace period.
        m.disconnected(2, t0 + ms(600));
        assert!(!m.should_exit(t0 + ms(800)));
        assert!(m.should_exit(t0 + ms(901)));
    }

    #[test]
    fn silence_while_still_connected_also_exits() {
        let (mut m, t0) = mon();
        m.heard(1, None, t0);
        assert_eq!(m.status(t0 + ms(299)), BridgeStatus::Connected { pid: None });
        assert_eq!(m.status(t0 + ms(301)), BridgeStatus::Lost);
        assert!(!m.should_exit(t0 + ms(599)));
        assert!(m.should_exit(t0 + ms(601)));
    }

    #[test]
    fn a_second_client_keeps_it_alive_and_other_clients_are_ignored() {
        let (mut m, t0) = mon();
        m.heard(1, None, t0);
        m.heard(2, None, t0);
        m.disconnected(1, t0 + ms(50));
        m.disconnected(99, t0 + ms(60)); // a monitor client that never pinged
        m.heard(2, None, t0 + ms(250));
        assert!(!m.should_exit(t0 + ms(700)));
        assert!(m.should_exit(t0 + ms(251 + 300 + 300)));
    }

    #[test]
    fn disabled_never_exits_but_reports() {
        let mut m = BridgeMonitor::new(BridgeTiming { silence: ms(10), reconnect: ms(10) }, false);
        let t0 = Instant::now();
        m.heard(1, None, t0);
        assert_eq!(m.status(t0 + ms(100)), BridgeStatus::Lost);
        assert!(!m.should_exit(t0 + Duration::from_secs(60)));
    }
}
