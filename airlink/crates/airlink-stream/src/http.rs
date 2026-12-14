//! Minimal, strict HTTP/1.x request-head parsing and response helpers.

use std::io::{self, Read};

/// Maximum accepted size of the request head (request line + headers).
pub const MAX_HEAD: usize = 8192;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Method {
    Get,
    Head,
}

#[derive(Debug, PartialEq, Eq)]
pub enum HttpError {
    BadRequest,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    HeadTooLarge,
    /// Peer closed or timed out before a full head arrived (no response is sent).
    Io,
}

impl HttpError {
    pub fn status(&self) -> (u16, &'static str) {
        match self {
            HttpError::BadRequest | HttpError::Io => (400, "Bad Request"),
            HttpError::Forbidden => (403, "Forbidden"),
            HttpError::NotFound => (404, "Not Found"),
            HttpError::MethodNotAllowed => (405, "Method Not Allowed"),
            HttpError::HeadTooLarge => (431, "Request Header Fields Too Large"),
        }
    }
}

/// Read until `\r\n\r\n`, never buffering more than `max` bytes (+ one read chunk is
/// not kept: the returned head is cut at the terminator).
pub fn read_head<R: Read>(r: &mut R, max: usize) -> Result<Vec<u8>, HttpError> {
    let mut buf: Vec<u8> = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    loop {
        let n = match r.read(&mut tmp) {
            Ok(0) => return Err(HttpError::Io),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(HttpError::Io),
        };
        let from = buf.len().saturating_sub(3);
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf[from..].windows(4).position(|w| w == b"\r\n\r\n") {
            let end = from + i + 4;
            if end > max {
                return Err(HttpError::HeadTooLarge);
            }
            buf.truncate(end);
            return Ok(buf);
        }
        if buf.len() > max {
            return Err(HttpError::HeadTooLarge);
        }
    }
}

fn host_ok(v: &str, port: u16) -> bool {
    let v = v.to_ascii_lowercase();
    let (host, p) = match v.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (v.as_str(), None),
    };
    if host != "127.0.0.1" && host != "localhost" {
        return false;
    }
    match p {
        None => true,
        Some(p) => !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>() == Ok(port),
    }
}

/// Parse and validate a request head (as returned by [`read_head`]).
///
/// Check order: syntax (400), Host/Origin (403), method (405), path (404).
/// Any `Origin` header is refused: browsers add it to cross-origin fetches, while
/// media players and FMOD never send one.
pub fn parse_request(head: &[u8], path: &str, port: u16) -> Result<Method, HttpError> {
    if head.len() > MAX_HEAD {
        return Err(HttpError::HeadTooLarge);
    }
    let text = std::str::from_utf8(head).map_err(|_| HttpError::BadRequest)?;
    let body = text.strip_suffix("\r\n\r\n").ok_or(HttpError::BadRequest)?;
    let mut lines = body.split("\r\n");
    let line = lines.next().ok_or(HttpError::BadRequest)?;
    let mut parts = line.split(' ');
    let (method, target, version) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) => (m, t, v),
        _ => return Err(HttpError::BadRequest),
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::BadRequest);
    }
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(HttpError::BadRequest);
    }
    if !target.starts_with('/') || target.bytes().any(|b| b < 0x21 || b == 0x7f) {
        return Err(HttpError::BadRequest);
    }
    let mut host: Option<&str> = None;
    let mut origin = false;
    for h in lines {
        if h.starts_with(' ') || h.starts_with('\t') {
            return Err(HttpError::BadRequest);
        }
        let (name, value) = h.split_once(':').ok_or(HttpError::BadRequest)?;
        if name.is_empty() || name.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(HttpError::BadRequest);
        }
        if name.eq_ignore_ascii_case("host") {
            if host.is_some() {
                return Err(HttpError::BadRequest);
            }
            host = Some(value.trim());
        } else if name.eq_ignore_ascii_case("origin") {
            origin = true;
        }
    }
    if origin {
        return Err(HttpError::Forbidden);
    }
    if let Some(h) = host {
        if !host_ok(h, port) {
            return Err(HttpError::Forbidden);
        }
    }
    let m = match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        _ => return Err(HttpError::MethodNotAllowed),
    };
    let req_path = target.split(['?', '#']).next().unwrap_or("");
    if req_path != path {
        return Err(HttpError::NotFound);
    }
    Ok(m)
}

/// Complete error response (always closes the connection).
pub fn error_response(code: u16, reason: &str) -> Vec<u8> {
    let allow = if code == 405 { "Allow: GET, HEAD\r\n" } else { "" };
    format!(
        "HTTP/1.1 {code} {reason}\r\n{allow}Content-Length: 0\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

/// Header of the 200 response for the stream (no Content-Length: endless body).
/// `content_type` is a fixed MIME type chosen by the caller (`audio/wav`, `audio/mpeg`).
pub fn ok_head(station_name: Option<&str>, content_type: &str) -> Vec<u8> {
    let mut s = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\nConnection: close\r\nAccept-Ranges: none\r\n",
    );
    if let Some(n) = station_name {
        let clean: String = n.chars().filter(|c| !c.is_control()).collect();
        s.push_str(&format!("icy-name: {clean}\r\n"));
    }
    s.push_str("\r\n");
    s.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(req: &str) -> Result<Method, HttpError> {
        parse_request(req.as_bytes(), "/airlink", 7099)
    }

    #[test]
    fn good_requests() {
        assert_eq!(p("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:7099\r\n\r\n"), Ok(Method::Get));
        assert_eq!(p("HEAD /airlink HTTP/1.1\r\nHost: localhost:7099\r\n\r\n"), Ok(Method::Head));
        assert_eq!(p("GET /airlink?x=1 HTTP/1.0\r\n\r\n"), Ok(Method::Get));
        assert_eq!(p("GET /airlink HTTP/1.1\r\nhost: LOCALHOST\r\nIcy-MetaData: 1\r\n\r\n"), Ok(Method::Get));
    }

    #[test]
    fn host_rules() {
        for h in ["evil.com", "127.0.0.1.evil.com", "localhost:80", "127.0.0.1:7098", "[::1]:7099", "127.0.0.1:", "0.0.0.0:7099", ""] {
            let r = p(&format!("GET /airlink HTTP/1.1\r\nHost: {h}\r\n\r\n"));
            assert_eq!(r, Err(HttpError::Forbidden), "host {h:?}");
        }
        assert_eq!(
            p("GET /airlink HTTP/1.1\r\nHost: localhost:7099\r\nHost: localhost:7099\r\n\r\n"),
            Err(HttpError::BadRequest)
        );
    }

    #[test]
    fn origin_rejected() {
        let r = p("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:7099\r\nOrigin: http://evil.com\r\n\r\n");
        assert_eq!(r, Err(HttpError::Forbidden));
        let r = p("GET /airlink HTTP/1.1\r\nHost: 127.0.0.1:7099\r\nOrigin: null\r\n\r\n");
        assert_eq!(r, Err(HttpError::Forbidden));
    }

    #[test]
    fn method_path_and_syntax() {
        assert_eq!(p("POST /airlink HTTP/1.1\r\n\r\n"), Err(HttpError::MethodNotAllowed));
        assert_eq!(p("GET /other HTTP/1.1\r\n\r\n"), Err(HttpError::NotFound));
        assert_eq!(p("GET /airlink/ HTTP/1.1\r\n\r\n"), Err(HttpError::NotFound));
        assert_eq!(p("GARBAGE\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(p("GET /airlink\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(p("GET /airlink HTTP/2\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(p("GET http://127.0.0.1/airlink HTTP/1.1\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(p("GET /airlink HTTP/1.1\r\nbad header\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(p("GET /airlink HTTP/1.1\r\n folded: x\r\n\r\n"), Err(HttpError::BadRequest));
        assert_eq!(parse_request(&[0xff, 0xfe, b'\r', b'\n', b'\r', b'\n'], "/airlink", 1), Err(HttpError::BadRequest));
        assert_eq!(parse_request(b"", "/airlink", 1), Err(HttpError::BadRequest));
    }

    #[test]
    fn oversize_head() {
        let mut big = b"GET /airlink HTTP/1.1\r\nX: ".to_vec();
        big.extend(std::iter::repeat_n(b'a', 20000));
        let mut c = io::Cursor::new(big);
        assert_eq!(read_head(&mut c, MAX_HEAD), Err(HttpError::HeadTooLarge));
        let mut c = io::Cursor::new(b"GET /airlink HTTP/1.1\r\nHost: x\r\n\r\nBODY".to_vec());
        assert_eq!(read_head(&mut c, MAX_HEAD).unwrap(), b"GET /airlink HTTP/1.1\r\nHost: x\r\n\r\n");
        let mut c = io::Cursor::new(b"GET /airl".to_vec());
        assert_eq!(read_head(&mut c, MAX_HEAD), Err(HttpError::Io));
    }

    #[test]
    fn responses() {
        let e = String::from_utf8(error_response(405, "Method Not Allowed")).unwrap();
        assert!(e.starts_with("HTTP/1.1 405") && e.contains("Allow: GET, HEAD"));
        let o = String::from_utf8(ok_head(Some("Air\r\nLink"), "audio/wav")).unwrap();
        assert!(o.contains("Content-Type: audio/wav") && o.contains("icy-name: AirLink\r\n") && o.ends_with("\r\n\r\n"));
        assert!(!o.contains("Content-Length"));
    }
}
