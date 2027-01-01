//! RTSP header dump and per-connection sender identity (HANDOFF section 3.3,
//! open question 1).
//!
//! - `rtsp_dump.log`: every request and response head, verbatim, plus text bodies.
//! - `identity.jsonl`: one JSON object per connection with every identity
//!   candidate and every header name/value seen.

use crate::logx;
use crate::rtsp::{Request, Response};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

pub struct Dump {
    log: Mutex<File>,
    identity: Mutex<File>,
}

fn open_append(p: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(p)
}

fn is_text(content_type: Option<&str>, body: &[u8]) -> bool {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    (ct.starts_with("text/") || ct.contains("sdp") || ct.is_empty())
        && std::str::from_utf8(body).is_ok()
        && body.len() <= 16 * 1024
}

impl Dump {
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        Ok(Self {
            log: Mutex::new(open_append(&dir.join("rtsp_dump.log"))?),
            identity: Mutex::new(open_append(&dir.join("identity.jsonl"))?),
        })
    }

    pub fn note(&self, conn: u64, text: &str) {
        let mut f = self.log.lock().unwrap();
        let _ = writeln!(f, "## {} conn#{conn} {text}", logx::timestamp());
        let _ = f.flush();
    }

    pub fn request(&self, conn: u64, r: &Request) {
        let mut s = format!(">> {} conn#{conn}\n{} {} {}\n", logx::timestamp(), r.method, r.uri, r.version);
        for (k, v) in &r.headers {
            // The answer to the speaker password could be used to guess it.
            let v = if k.eq_ignore_ascii_case("Authorization") { "(left out)" } else { v.as_str() };
            s.push_str(&format!("{k}: {v}\n"));
        }
        if !r.body.is_empty() {
            if is_text(r.header("Content-Type"), &r.body) {
                s.push_str("\n");
                s.push_str(&String::from_utf8_lossy(&r.body));
                if !s.ends_with('\n') {
                    s.push('\n');
                }
            } else {
                let head: Vec<String> = r.body.iter().take(32).map(|b| format!("{b:02x}")).collect();
                s.push_str(&format!("\n[{} bytes body, first: {}]\n", r.body.len(), head.join(" ")));
            }
        }
        let mut f = self.log.lock().unwrap();
        let _ = writeln!(f, "{s}");
        let _ = f.flush();
    }

    pub fn response(&self, conn: u64, r: &Response) {
        let mut f = self.log.lock().unwrap();
        let _ = write!(f, "<< conn#{conn}\n{}", r.head_text().replace("\r\n", "\n"));
        if !r.body.is_empty() && std::str::from_utf8(&r.body).is_ok() {
            let _ = write!(f, "{}\n", String::from_utf8_lossy(&r.body));
        }
        let _ = writeln!(f);
        let _ = f.flush();
    }

    pub fn identity(&self, id: &Identity) {
        let line = id.to_json();
        let mut f = self.identity.lock().unwrap();
        let _ = writeln!(f, "{line}");
        let _ = f.flush();
        drop(f);
        self.note(id.conn_id, &format!("identity summary\n{}", id.summary()));
    }
}

/// Everything RTSP and mDNS tell us about the sender.
#[derive(Debug, Default, Clone)]
pub struct Identity {
    pub conn_id: u64,
    pub started: String,
    pub ended: String,
    pub peer: String,
    pub local: String,
    pub host_name: Option<String>,
    /// Sender MAC from ARP; on iOS the per-network private Wi-Fi address.
    pub peer_mac: Option<String>,
    pub sdp_origin: Option<String>,
    pub sdp_session: Option<String>,
    pub sdp_info: Option<String>,
    pub methods: Vec<String>,
    /// Lower-cased header name -> distinct values (capped).
    pub headers: BTreeMap<String, BTreeSet<String>>,
}

/// Headers that are the same on every request and carry no identity, and login data.
const BORING: &[&str] = &["authorization", "cseq", "content-length", "content-type", "rtp-info", "range", "transport", "session"];

impl Identity {
    pub fn observe(&mut self, r: &Request) {
        if !self.methods.contains(&r.method) {
            self.methods.push(r.method.clone());
        }
        for (k, v) in &r.headers {
            let key = k.to_ascii_lowercase();
            if BORING.contains(&key.as_str()) {
                continue;
            }
            let set = self.headers.entry(key).or_default();
            if set.len() < 8 {
                set.insert(v.chars().take(200).collect());
            }
        }
    }

    pub fn first(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).and_then(|s| s.iter().next()).map(|s| s.as_str())
    }

    pub fn dacp_id(&self) -> Option<&str> {
        self.first("DACP-ID")
    }

    /// Best human-readable label. iOS (AirPlay/980.77.1, 2026-12-13) sends no
    /// X-Apple-* headers but puts the device name in SDP `i=`.
    pub fn label(&self) -> String {
        self.first("X-Apple-Client-Name")
            .map(str::to_string)
            .or_else(|| self.sdp_info.clone().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.host_name.clone())
            .or_else(|| self.first("DACP-ID").map(|d| format!("DACP {d}")))
            .unwrap_or_else(|| self.peer.clone())
    }

    pub fn summary(&self) -> String {
        let row = |k: &str, v: Option<&str>| format!("  {k:<22} {}\n", v.unwrap_or("-"));
        let mut s = String::new();
        s += &row("peer", Some(&self.peer));
        s += &row("local", Some(&self.local));
        s += &row("DACP-ID", self.first("DACP-ID"));
        s += &row("Active-Remote", self.first("Active-Remote"));
        s += &row("X-Apple-Device-ID", self.first("X-Apple-Device-ID"));
        s += &row("X-Apple-Client-Name", self.first("X-Apple-Client-Name"));
        s += &row("User-Agent", self.first("User-Agent"));
        s += &row("Client-Instance", self.first("Client-Instance"));
        s += &row("reverse mDNS host", self.host_name.as_deref());
        s += &row("peer MAC", self.peer_mac.as_deref());
        s += &row("SDP o=", self.sdp_origin.as_deref());
        s += &row("SDP s=", self.sdp_session.as_deref());
        s += &row("SDP i=", self.sdp_info.as_deref());
        s += &row("methods", Some(&self.methods.join(",")));
        s += "  all non-trivial headers:\n";
        for (k, vs) in &self.headers {
            s += &format!("    {k}: {}\n", vs.iter().cloned().collect::<Vec<_>>().join(" | "));
        }
        s
    }

    pub fn to_json(&self) -> String {
        let mut o = String::from("{");
        let mut field = |k: &str, v: String| {
            if o.len() > 1 {
                o.push(',');
            }
            o.push_str(&format!("{}:{}", js(k), v));
        };
        let opt = |v: &Option<String>| v.as_deref().map(js).unwrap_or_else(|| "null".into());
        field("conn", self.conn_id.to_string());
        field("started", js(&self.started));
        field("ended", js(&self.ended));
        field("final", (!self.ended.is_empty()).to_string());
        field("peer", js(&self.peer));
        field("local", js(&self.local));
        field("label", js(&self.label()));
        field("dacpId", self.first("DACP-ID").map(js).unwrap_or("null".into()));
        field("deviceId", self.first("X-Apple-Device-ID").map(js).unwrap_or("null".into()));
        field("clientName", self.first("X-Apple-Client-Name").map(js).unwrap_or("null".into()));
        field("userAgent", self.first("User-Agent").map(js).unwrap_or("null".into()));
        field("hostName", opt(&self.host_name));
        field("peerMac", opt(&self.peer_mac));
        field("sdpOrigin", opt(&self.sdp_origin));
        field("sdpSession", opt(&self.sdp_session));
        field("sdpInfo", opt(&self.sdp_info));
        field("methods", format!("[{}]", self.methods.iter().map(|m| js(m)).collect::<Vec<_>>().join(",")));
        let headers = self
            .headers
            .iter()
            .map(|(k, vs)| format!("{}:[{}]", js(k), vs.iter().map(|v| js(v)).collect::<Vec<_>>().join(",")))
            .collect::<Vec<_>>()
            .join(",");
        field("headers", format!("{{{headers}}}"));
        o.push('}');
        o
    }
}

/// JSON string literal.
pub fn js(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}
