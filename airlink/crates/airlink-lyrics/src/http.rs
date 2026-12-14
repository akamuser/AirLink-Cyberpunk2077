//! Small blocking HTTP layer: native-tls (Windows SChannel), timeouts,
//! response size cap, minimum gap between requests (rate limit).

use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Network failure classes the pipeline reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// HTTP 429. Do not retry now.
    RateLimited { retry_after_s: Option<u64> },
    /// HTTP 5xx.
    Server(u16),
    /// Any other unexpected status (not 404).
    Status(u16),
    /// DNS, connect, TLS, timeout.
    Transport(String),
    /// Response bigger than the cap.
    TooLarge,
    /// Body was not the expected JSON.
    Parse(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::RateLimited { retry_after_s } => write!(f, "rate limited (retry after {retry_after_s:?} s)"),
            NetError::Server(c) => write!(f, "server error {c}"),
            NetError::Status(c) => write!(f, "unexpected HTTP status {c}"),
            NetError::Transport(e) => write!(f, "network error: {e}"),
            NetError::TooLarge => write!(f, "response too large"),
            NetError::Parse(e) => write!(f, "bad response: {e}"),
        }
    }
}

impl std::error::Error for NetError {}

/// Response of a request that reached the server.
pub(crate) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

pub(crate) struct Http {
    agent: ureq::Agent,
    gap: Duration,
    last: Mutex<Option<Instant>>,
    max_body: usize,
}

impl Http {
    pub fn new(user_agent: &str, gap: Duration, max_body: usize) -> Http {
        let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
        let config = ureq::Agent::config_builder()
            .tls_config(tls)
            .user_agent(user_agent)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .max_redirects(2)
            .build();
        Http { agent: ureq::Agent::new_with_config(config), gap, last: Mutex::new(None), max_body }
    }

    /// Blocks until at least `gap` has passed since the previous request.
    fn throttle(&self) {
        let mut last = match self.last.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(prev) = *last {
            let el = prev.elapsed();
            if el < self.gap {
                std::thread::sleep(self.gap - el);
            }
        }
        *last = Some(Instant::now());
    }

    pub fn get(&self, url: &str) -> Result<Reply, NetError> {
        self.throttle();
        let resp = self.agent.get(url).call().map_err(|e| NetError::Transport(e.to_string()))?;
        self.finish(resp)
    }

    fn finish(&self, resp: ureq::http::Response<ureq::Body>) -> Result<Reply, NetError> {
        let status = resp.status().as_u16();
        let retry_after_s = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        let mut body = Vec::new();
        let mut reader = resp.into_body().into_reader().take(self.max_body as u64 + 1);
        reader.read_to_end(&mut body).map_err(|e| NetError::Transport(e.to_string()))?;
        if body.len() > self.max_body {
            return Err(NetError::TooLarge);
        }
        match status {
            429 => Err(NetError::RateLimited { retry_after_s }),
            500..=599 => Err(NetError::Server(status)),
            _ => Ok(Reply { status, body }),
        }
    }
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
pub(crate) fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding() {
        assert_eq!(enc("Mariela!?"), "Mariela%21%3F");
        assert_eq!(enc("a b&c"), "a%20b%26c");
        assert_eq!(enc("\u{7c73}"), "%E7%B1%B3");
        assert_eq!(enc("AZaz09-._~"), "AZaz09-._~");
    }

    #[test]
    fn error_display() {
        assert!(NetError::Server(503).to_string().contains("503"));
    }
}
