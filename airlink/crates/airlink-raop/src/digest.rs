//! RTSP Digest authentication for the AirPlay 1 speaker password (`pw=true`).
//!
//! This is the classic RFC 2069 form that iOS and shairport-sync use, without
//! `qop`: `response = MD5(HA1 ":" nonce ":" HA2)`, `HA1 = MD5(user ":" realm ":"
//! password)`, `HA2 = MD5(method ":" uri)`. The realm is `raop`; the username
//! is whatever the client sends (iOS does not make it meaningful).
//!
//! Known vector (the qop-less example of RFC 2617 section 3.5, recomputed with `md5sum`):
//! user `Mufasa`, realm `testrealm@host.com`, password `Circle Of Life`,
//! nonce `dcd98b7102dd2f0e8b11d0f600bfb0c093`, `GET /dir/index.html`
//! -> `670fd8c2df070c60b045671b8b24ff02`.

use md5::{Digest, Md5};

pub const REALM: &str = "raop";
const MAX_FIELD: usize = 512;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn md5_hex(s: &str) -> String {
    hex(&Md5::digest(s.as_bytes()))
}

/// The expected response value.
pub fn compute_response(user: &str, realm: &str, password: &str, nonce: &str, method: &str, uri: &str) -> String {
    let ha1 = md5_hex(&format!("{user}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("{method}:{uri}"));
    md5_hex(&format!("{ha1}:{nonce}:{ha2}"))
}

/// Compares in time independent of where the first difference is.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A fresh random nonce (32 hex chars), or `None` if the OS RNG fails.
pub fn new_nonce() -> Option<String> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).ok()?;
    Some(hex(&b))
}

pub fn challenge_header(nonce: &str) -> String {
    format!("Digest realm=\"{REALM}\", nonce=\"{nonce}\"")
}

/// Client side (test sender): the nonce out of `Digest realm="raop", nonce="..."`.
pub fn parse_challenge_nonce(h: &str) -> Option<String> {
    let c = parse_authorization(h)?;
    Some(c.nonce).filter(|n| !n.is_empty())
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Credentials {
    pub username: String,
    pub realm: String,
    pub nonce: String,
    pub uri: String,
    pub response: String,
}

/// Parses `Digest username="x", realm="raop", nonce="..", uri="..", response=".."`.
/// Quoted values may contain commas. Fields are capped; unknown ones ignored.
pub fn parse_authorization(value: &str) -> Option<Credentials> {
    let rest = value.trim();
    let (scheme, rest) = rest.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("digest") {
        return None;
    }
    let mut c = Credentials::default();
    let mut chars = rest.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(ch) if ch.is_whitespace() || *ch == ',') {
            chars.next();
        }
        let mut key = String::new();
        while let Some(&ch) = chars.peek() {
            if ch == '=' || ch == ',' {
                break;
            }
            key.push(ch);
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut val = String::new();
        if chars.peek() == Some(&'=') {
            chars.next();
            if chars.peek() == Some(&'"') {
                chars.next();
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                val.push(n);
                            }
                        }
                        _ => val.push(ch),
                    }
                    if val.len() > MAX_FIELD {
                        return None;
                    }
                }
            } else {
                while let Some(&ch) = chars.peek() {
                    if ch == ',' {
                        break;
                    }
                    val.push(ch);
                    chars.next();
                    if val.len() > MAX_FIELD {
                        return None;
                    }
                }
            }
        }
        let val = val.trim().to_string();
        match key.trim().to_ascii_lowercase().as_str() {
            "username" => c.username = val,
            "realm" => c.realm = val,
            "nonce" => c.nonce = val,
            "uri" => c.uri = val,
            "response" => c.response = val,
            _ => {}
        }
    }
    Some(c)
}

/// Checks an `Authorization` header against the password for the nonce this
/// connection issued. The nonce, realm and URI must match what we expect.
pub fn verify(auth_header: &str, password: &str, expected_nonce: &str, method: &str, request_uri: &str) -> bool {
    let Some(c) = parse_authorization(auth_header) else { return false };
    if c.nonce != expected_nonce || (!c.realm.is_empty() && c.realm != REALM) || c.response.len() != 32 {
        return false;
    }
    // The URI in the header must be the one on the request line.
    let uri = if c.uri.is_empty() { request_uri } else { &c.uri };
    if uri != request_uri {
        return false;
    }
    let want = compute_response(&c.username, REALM, password, expected_nonce, method, request_uri);
    ct_eq(want.as_bytes(), c.response.to_ascii_lowercase().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "dcd98b7102dd2f0e8b11d0f600bfb0c093";

    #[test]
    fn rfc2069_vector() {
        let r = compute_response("Mufasa", "testrealm@host.com", "Circle Of Life", NONCE, "GET", "/dir/index.html");
        assert_eq!(r, "670fd8c2df070c60b045671b8b24ff02");
    }

    fn header(user: &str, nonce: &str, uri: &str, resp: &str) -> String {
        format!("Digest username=\"{user}\", realm=\"raop\", nonce=\"{nonce}\", uri=\"{uri}\", response=\"{resp}\"")
    }

    #[test]
    fn verifies_good_and_bad() {
        let resp = compute_response("iTunes", REALM, "hunter2", NONCE, "OPTIONS", "*");
        assert!(verify(&header("iTunes", NONCE, "*", &resp), "hunter2", NONCE, "OPTIONS", "*"));
        assert!(verify(&header("iTunes", NONCE, "*", &resp.to_uppercase()), "hunter2", NONCE, "OPTIONS", "*"));
        assert!(!verify(&header("iTunes", NONCE, "*", &resp), "wrong", NONCE, "OPTIONS", "*"));
        assert!(!verify(&header("iTunes", NONCE, "*", &resp), "hunter2", NONCE, "ANNOUNCE", "*"));
        assert!(!verify(&header("iTunes", "other", "*", &resp), "hunter2", NONCE, "OPTIONS", "*"));
        assert!(!verify(&header("iTunes", NONCE, "rtsp://x/1", &resp), "hunter2", NONCE, "OPTIONS", "*"));
        assert!(!verify("Basic abc", "hunter2", NONCE, "OPTIONS", "*"));
        assert!(!verify("Digest", "hunter2", NONCE, "OPTIONS", "*"));
    }

    #[test]
    fn parser_handles_junk_and_commas() {
        let c = parse_authorization("Digest username=\"a,b\", nonce=abc, uri=\"x\\\"y\", response=\"r").unwrap();
        assert_eq!((c.username.as_str(), c.nonce.as_str(), c.uri.as_str()), ("a,b", "abc", "x\"y"));
        assert!(parse_authorization("Digest =,=,\"").is_some());
        let long = format!("Digest username=\"{}\"", "a".repeat(5000));
        assert!(parse_authorization(&long).is_none());
    }

    #[test]
    fn nonce_is_random_hex() {
        let (a, b) = (new_nonce().unwrap(), new_nonce().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(ct_eq(b"abc", b"abc") && !ct_eq(b"abc", b"abd") && !ct_eq(b"abc", b"ab"));
    }
}
