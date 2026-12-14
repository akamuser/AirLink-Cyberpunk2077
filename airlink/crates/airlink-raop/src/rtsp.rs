//! Minimal RTSP/1.0 request reader and response writer. Input comes from
//! strangers on the network, so every size is capped.

use std::io::{self, BufRead};

const MAX_LINE: usize = 8 * 1024;
const MAX_HEADERS: usize = 100;
const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub version: String,
    /// In the order received, names as sent.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_line_capped<R: BufRead>(r: &mut R) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let avail = r.fill_buf()?;
        if avail.is_empty() {
            return if buf.is_empty() { Ok(None) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&avail[..pos]);
            r.consume(pos + 1);
            break;
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        r.consume(n);
        if buf.len() > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "RTSP line too long"));
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    if buf.len() > MAX_LINE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "RTSP line too long"));
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// Reads one request. `Ok(None)` means the peer closed the connection cleanly.
pub fn read_request<R: BufRead>(r: &mut R) -> io::Result<Option<Request>> {
    // Skip stray blank lines between requests.
    let first = loop {
        match read_line_capped(r)? {
            None => return Ok(None),
            Some(l) if l.is_empty() => continue,
            Some(l) => break l,
        }
    };
    let mut parts = first.splitn(3, ' ');
    let method = parts.next().unwrap_or("").to_string();
    let uri = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("").to_string();
    if method.is_empty() || !version.contains('/') {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("bad request line: {first:?}")));
    }
    let mut headers = Vec::new();
    loop {
        let line = read_line_capped(r)?.ok_or(io::ErrorKind::UnexpectedEof)?;
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many headers"));
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut req = Request { method, uri, version, headers, body: Vec::new() };
    let len: usize = req.header("Content-Length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > MAX_BODY {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("body too large: {len}")));
    }
    req.body.resize(len, 0);
    r.read_exact(&mut req.body)?;
    Ok(Some(req))
}

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, reason: &'static str) -> Self {
        Self { status, reason, headers: Vec::new(), body: Vec::new() }
    }

    pub fn ok() -> Self {
        Self::new(200, "OK")
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.to_string(), v.into()));
        self
    }

    pub fn push_header(&mut self, k: &str, v: impl Into<String>) {
        self.headers.push((k.to_string(), v.into()));
    }

    pub fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers.push(("Content-Type".into(), content_type.into()));
        self.body = body;
        self
    }

    pub fn head_text(&self) -> String {
        let mut s = format!("RTSP/1.0 {} {}\r\n", self.status, self.reason);
        for (k, v) in &self.headers {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        if !self.body.is_empty() {
            s.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        s.push_str("\r\n");
        s
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.head_text().into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// Parses `Transport: RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=6001;timing_port=6002`.
pub fn transport_param(transport: &str, key: &str) -> Option<String> {
    transport.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k.trim().eq_ignore_ascii_case(key)).then(|| v.trim().to_string())
    })
}

/// Parses `RTP-Info: seq=1234;rtptime=5678`.
pub fn rtp_info(v: &str) -> (Option<u16>, Option<u32>) {
    let seq = transport_param(v, "seq").and_then(|x| x.parse().ok());
    let ts = transport_param(v, "rtptime").and_then(|x| x.parse().ok());
    (seq, ts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn reads_request_with_body() {
        let raw = b"ANNOUNCE rtsp://192.168.1.2/123 RTSP/1.0\r\nCSeq: 3\r\nContent-Type: application/sdp\r\nContent-Length: 4\r\nDACP-ID: ABC\r\n\r\nv=0\nOPTIONS * RTSP/1.0\r\nCSeq: 4\r\n\r\n";
        let mut r = BufReader::new(&raw[..]);
        let a = read_request(&mut r).unwrap().unwrap();
        assert_eq!(a.method, "ANNOUNCE");
        assert_eq!(a.header("dacp-id"), Some("ABC"));
        assert_eq!(a.body, b"v=0\n");
        let b = read_request(&mut r).unwrap().unwrap();
        assert_eq!(b.method, "OPTIONS");
        assert!(read_request(&mut r).unwrap().is_none());
    }

    #[test]
    fn parses_transport_and_rtp_info() {
        let t = "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port=6001;timing_port=6002";
        assert_eq!(transport_param(t, "control_port").as_deref(), Some("6001"));
        assert_eq!(rtp_info("seq=65535;rtptime=4000000000"), (Some(65535), Some(4_000_000_000)));
    }
}
