//! Writes down what is said over mDNS about our own name: whether the goodbye really went out (TTL 0), and
//! whether the phone still looks for us. Only for the phone test (`airlink-rx --let-go-test`); sends nothing.

use crate::log;
use crate::rdns::read_name;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const PORT: u16 = 5353;

/// Listens in the background, for as long as the process runs. `instance`: the first part of our service name.
pub fn start(instance: &str) {
    let ours: Vec<SocketAddr> = (crate::mdns::host_label(), 0).to_socket_addrs().map(|a| a.collect()).unwrap_or_default();
    for v4 in [true, false] {
        let name = instance.to_lowercase();
        match group_socket(v4, &ours) {
            Ok(s) => drop(std::thread::spawn(move || listen(s, &name))),
            Err(e) => log!("mdns watch: not over {}: {e}", if v4 { "IPv4" } else { "IPv6" }),
        }
    }
}

/// Shares the port with Windows' own mDNS service, on every network of the PC.
fn group_socket(v4: bool, ours: &[SocketAddr]) -> io::Result<UdpSocket> {
    let (domain, any): (_, SocketAddr) = if v4 { (Domain::IPV4, (Ipv4Addr::UNSPECIFIED, PORT).into()) } else { (Domain::IPV6, (Ipv6Addr::UNSPECIFIED, PORT).into()) };
    let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    if !v4 {
        s.set_only_v6(true)?;
    }
    s.bind(&any.into())?;
    let mut joined = 0;
    for a in ours {
        let r = match a {
            SocketAddr::V4(a) if v4 => s.join_multicast_v4(&Ipv4Addr::new(224, 0, 0, 251), a.ip()),
            SocketAddr::V6(a) if !v4 && a.scope_id() != 0 => s.join_multicast_v6(&Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb), a.scope_id()),
            _ => continue,
        };
        joined += r.is_ok() as u32;
    }
    if joined == 0 { Err(io::Error::other("no network to listen on")) } else { Ok(s.into()) }
}

fn listen(s: UdpSocket, instance: &str) {
    // The same thing arrives once per network and is repeated: written once in 5 s.
    let mut said: Vec<(String, Instant)> = Vec::new();
    let mut buf = [0u8; 9000];
    loop {
        let Ok((n, from)) = s.recv_from(&mut buf) else {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        said.retain(|(_, t)| t.elapsed() < Duration::from_secs(5));
        for what in about(&buf[..n], instance) {
            let line = format!("mdns watch: {} {what}", from.ip());
            if !said.iter().any(|(l, _)| *l == line) {
                log!("{line}");
                said.push((line, Instant::now()));
            }
        }
    }
}

/// The questions and records of a message that are about this service (`instance` in small letters).
fn about(msg: &[u8], instance: &str) -> Vec<String> {
    let mut out = Vec::new();
    let _ = read(msg, instance, &mut out); // a broken message: what came before the break
    out
}

fn read(msg: &[u8], instance: &str, out: &mut Vec<String>) -> Option<()> {
    let u16_at = |p: usize| Some(u16::from_be_bytes(msg.get(p..p + 2)?.try_into().ok()?));
    let kind = |t: u16| match t {
        12 => "PTR".into(),
        16 => "TXT".into(),
        33 => "SRV".into(),
        255 => "ANY".into(),
        t => format!("type {t}"),
    };
    let ours = |n: &str| n.to_lowercase().contains(instance);
    let records = u16_at(6)? as usize + u16_at(8)? as usize + u16_at(10)? as usize;
    let mut pos = 12;
    for _ in 0..u16_at(4)? {
        let (name, p) = read_name(msg, pos)?;
        if ours(&name) {
            out.push(format!("asks for our {}", kind(u16_at(p)?)));
        }
        pos = p + 4;
    }
    for _ in 0..records {
        let (name, p) = read_name(msg, pos)?;
        let t = u16_at(p)?;
        let ttl = u32::from_be_bytes(msg.get(p + 4..p + 8)?.try_into().ok()?);
        let data = p + 10;
        if ours(&name) || (t == 12 && read_name(msg, data).is_some_and(|(n, _)| ours(&n))) {
            out.push(format!("says our {} with TTL {ttl}{}", kind(t), if ttl == 0 { " (goodbye)" } else { "" }));
        }
        pos = data + u16_at(p + 8)? as usize;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(n: &str) -> Vec<u8> {
        n.split('.').flat_map(|l| [&[l.len() as u8], l.as_bytes()].concat()).chain([0]).collect()
    }

    fn record(n: &str, kind: u16, ttl: u32, data: &[u8]) -> Vec<u8> {
        [&name(n)[..], &kind.to_be_bytes(), &[0x80, 1], &ttl.to_be_bytes(), &(data.len() as u16).to_be_bytes(), data].concat()
    }

    #[test]
    fn sees_goodbyes_and_questions_about_our_name_only() {
        const OURS: &str = "0A0B@AirLink Test._raop._tcp.local";
        let bye = [
            &[0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 2][..],
            &record("_raop._tcp.local", 12, 0, &name(OURS)),
            &record("_raop._tcp.local", 12, 0, &name("0C0D@Other._raop._tcp.local")),
            &record(OURS, 33, 0, &[0; 7]),
            &record(OURS, 16, 120, b"\x01x"),
        ]
        .concat();
        let want = ["says our PTR with TTL 0 (goodbye)", "says our SRV with TTL 0 (goodbye)", "says our TXT with TTL 120"];
        assert_eq!(about(&bye, "0a0b@airlink test"), want);
        assert_eq!(about(&bye[..bye.len() - 14], "0a0b@airlink test"), want[..2], "cut off");
        let question = [&[0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0][..], &name(OURS), &[0, 33, 0, 1]].concat();
        assert_eq!(about(&question, "0a0b@airlink test"), ["asks for our SRV"]);
        assert!(about(&question, "0c0d@other").is_empty() && about(b"x", "x").is_empty());
    }
}
