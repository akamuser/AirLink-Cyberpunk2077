//! Console approval prompt (Y/A/N/B on stdin), shared by `airlink-rx` and the
//! headless mode of the debug app.

use crate::access::{ApprovalAnswer, ApprovalRequest, Approver};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};


/// Reads answers from stdin on ONE dedicated thread. `ask` calls are
/// serialised by the receiver lock (a queue); lines typed while nothing is
/// being asked (for example after a timeout) are drained before the next
/// prompt, so a stale answer can never approve a later request.
pub struct ConsoleApprover {
    lines: Mutex<Receiver<String>>,
}

impl ConsoleApprover {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<String>();
        let _ = std::thread::Builder::new().name("stdin".into()).spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) | Err(_) => break, // stdin closed: nobody can answer
                    Ok(_) => {
                        if tx.send(line.trim().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { lines: Mutex::new(rx) }
    }
}

/// `y`, `a 7`, `N`, `b`: letter, optional request number.
pub fn parse_answer(line: &str) -> Option<(ApprovalAnswer, Option<u64>)> {
    let mut it = line.split_whitespace();
    let a = match it.next()?.to_ascii_lowercase().as_str() {
        "y" | "yes" | "once" => ApprovalAnswer::Once,
        "a" | "always" => ApprovalAnswer::Always,
        "n" | "no" | "deny" => ApprovalAnswer::Deny,
        "b" | "block" => ApprovalAnswer::Block,
        _ => return None,
    };
    let id = match it.next() {
        Some(t) => Some(t.trim_start_matches('#').parse().ok()?),
        None => None,
    };
    Some((a, id))
}

impl Approver for ConsoleApprover {
    fn ask(&self, req: &ApprovalRequest) -> ApprovalAnswer {
        let deadline = Instant::now() + req.timeout;
        // Queue behind an earlier prompt, but not past our own deadline.
        let rx = loop {
            match self.lines.try_lock() {
                Ok(g) => break g,
                Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return ApprovalAnswer::Timeout;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        while rx.try_recv().is_ok() {} // stale input
        let left = deadline.saturating_duration_since(Instant::now());
        eprintln!("\x07"); // beep: the phone is waiting for an answer
        eprintln!("=== ALLOW AIRPLAY SENDER? [#{}] === type Y, A, N or B and press Enter", req.req_id);
        eprintln!("  device : {}", req.label);
        eprintln!("  address: {}   host: {}", req.ip, req.host.as_deref().unwrap_or("-"));
        eprintln!("  MAC    : {} (this device on this Wi-Fi)", req.mac.as_deref().unwrap_or("unknown (cannot be remembered)"));
        if req.recommend_block {
            eprintln!("  denied {} times in a row: B (block) is recommended", req.denials);
        }
        eprintln!("  [Y] once   [A] always   [N] deny   [B] block   (answer within {:.0} s)", left.as_secs_f32());
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(line) => match parse_answer(&line) {
                    Some((a, None)) => return a,
                    Some((a, Some(id))) if id == req.req_id => return a,
                    Some((_, Some(id))) => eprintln!("(answer for #{id} ignored, current request is #{})", req.req_id),
                    None => eprintln!("(type Y, A, N or B)"),
                },
                Err(RecvTimeoutError::Timeout) => return ApprovalAnswer::Timeout,
                Err(RecvTimeoutError::Disconnected) => {
                    eprintln!("(stdin closed: no way to answer, treating as timeout)");
                    return ApprovalAnswer::Timeout;
                }
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_parse() {
        assert_eq!(parse_answer("y"), Some((ApprovalAnswer::Once, None)));
        assert_eq!(parse_answer("  A 7 "), Some((ApprovalAnswer::Always, Some(7))));
        assert_eq!(parse_answer("block #12"), Some((ApprovalAnswer::Block, Some(12))));
        assert_eq!(parse_answer("N"), Some((ApprovalAnswer::Deny, None)));
        assert_eq!(parse_answer("maybe"), None);
        assert_eq!(parse_answer("y x"), None);
        assert_eq!(parse_answer(""), None);
    }
}
