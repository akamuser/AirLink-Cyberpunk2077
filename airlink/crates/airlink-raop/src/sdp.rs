//! ANNOUNCE body (SDP) parsing.

#[derive(Debug, Clone, PartialEq)]
pub enum Codec {
    /// `a=fmtp:96` values after the payload type (11 numbers).
    Alac { fmtp: Vec<u32> },
    /// PCM big-endian 16-bit.
    L16 { rate: u32, channels: u8 },
    Other(String),
}

#[derive(Debug, Clone, Default)]
pub struct Announce {
    pub codec: Option<Codec>,
    pub rsaaeskey: Option<String>,
    pub aesiv: Option<String>,
    pub min_latency: Option<u32>,
    pub max_latency: Option<u32>,
    /// `o=` line (origin: user, session id, address). Part of the identity dump.
    pub origin: Option<String>,
    /// `s=` session name.
    pub session_name: Option<String>,
    /// `i=` session information; some senders put a device or user name here.
    pub info: Option<String>,
    /// `c=` connection line.
    pub connection: Option<String>,
}

impl Announce {
    pub fn parse(sdp: &str) -> Self {
        let mut a = Announce::default();
        let mut rtpmap: Option<String> = None;
        let mut fmtp: Option<Vec<u32>> = None;
        for line in sdp.lines() {
            let line = line.trim_end();
            if let Some(v) = line.strip_prefix("o=") {
                a.origin = Some(v.to_string());
            } else if let Some(v) = line.strip_prefix("s=") {
                a.session_name = Some(v.to_string());
            } else if let Some(v) = line.strip_prefix("i=") {
                a.info = Some(v.to_string());
            } else if let Some(v) = line.strip_prefix("c=") {
                a.connection = Some(v.to_string());
            } else if let Some(attr) = line.strip_prefix("a=") {
                let (k, v) = attr.split_once(':').unwrap_or((attr, ""));
                match k {
                    "rtpmap" => rtpmap = Some(v.to_string()),
                    "fmtp" => {
                        let mut it = v.split_whitespace();
                        it.next(); // payload type
                        fmtp = Some(it.filter_map(|x| x.parse().ok()).collect());
                    }
                    "rsaaeskey" => a.rsaaeskey = Some(v.trim().to_string()),
                    "aesiv" => a.aesiv = Some(v.trim().to_string()),
                    "min-latency" => a.min_latency = v.trim().parse().ok(),
                    "max-latency" => a.max_latency = v.trim().parse().ok(),
                    _ => {}
                }
            }
        }
        if let Some(map) = rtpmap {
            // "96 AppleLossless" or "96 L16/44100/2"
            let enc = map.split_whitespace().nth(1).unwrap_or("").to_string();
            a.codec = Some(if enc.eq_ignore_ascii_case("AppleLossless") {
                Codec::Alac { fmtp: fmtp.unwrap_or_default() }
            } else if let Some(rest) = enc.strip_prefix("L16") {
                let parts: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
                Codec::L16 {
                    rate: parts.first().and_then(|x| x.parse().ok()).unwrap_or(44100),
                    channels: parts.get(1).and_then(|x| x.parse().ok()).unwrap_or(2),
                }
            } else {
                Codec::Other(enc)
            });
        }
        a
    }
}

/// Frames per packet and sample rate for the session.
pub fn frame_params(codec: &Codec) -> (usize, u32) {
    match codec {
        Codec::Alac { fmtp } => (
            fmtp.first().copied().unwrap_or(352) as usize,
            fmtp.get(10).copied().unwrap_or(44100),
        ),
        Codec::L16 { rate, .. } => (352, *rate),
        Codec::Other(_) => (352, 44100),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ios_style_announce() {
        let sdp = "v=0\r\no=iTunes 3413821438 0 IN IP4 192.168.1.5\r\ns=iTunes\r\n\
c=IN IP4 192.168.1.5\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\n\
a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\na=rsaaeskey:AAAA\r\na=aesiv:BBBB\r\na=min-latency:11025\r\n";
        let a = Announce::parse(sdp);
        assert_eq!(
            a.codec,
            Some(Codec::Alac { fmtp: vec![352, 0, 16, 40, 10, 14, 2, 255, 0, 0, 44100] })
        );
        assert_eq!(a.rsaaeskey.as_deref(), Some("AAAA"));
        assert_eq!(a.min_latency, Some(11025));
        assert_eq!(a.session_name.as_deref(), Some("iTunes"));
    }

    #[test]
    fn parses_l16() {
        let a = Announce::parse("a=rtpmap:96 L16/44100/2\n");
        assert_eq!(a.codec, Some(Codec::L16 { rate: 44100, channels: 2 }));
    }
}
