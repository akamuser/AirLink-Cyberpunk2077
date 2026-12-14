//! One-shot reverse mDNS lookup (PTR for `x.x.x.x.in-addr.arpa`), used to show
//! a sender's host name, e.g. `Someones-iPhone.local`.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

fn arpa_name(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.{}.in-addr.arpa", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return arpa_name(IpAddr::V4(v4));
            }
            let mut s = String::new();
            for b in v6.octets().iter().rev() {
                s.push_str(&format!("{:x}.{:x}.", b & 0xf, b >> 4));
            }
            s + "ip6.arpa"
        }
    }
}

fn build_query(name: &str, id: u16) -> Vec<u8> {
    let mut q = Vec::new();
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&12u16.to_be_bytes()); // PTR
    q.extend_from_slice(&0x8001u16.to_be_bytes()); // IN, unicast response wanted
    q
}

/// Reads a (possibly compressed) DNS name at `pos`; returns name and the
/// position after it.
fn read_name(msg: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *msg.get(pos)? as usize;
        if len == 0 {
            end.get_or_insert(pos + 1);
            return Some((labels.join("."), end.unwrap()));
        }
        if len & 0xC0 == 0xC0 {
            let ptr = ((len & 0x3F) << 8) | *msg.get(pos + 1)? as usize;
            end.get_or_insert(pos + 2);
            pos = ptr;
            continue;
        }
        let label = msg.get(pos + 1..pos + 1 + len)?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        pos += 1 + len;
    }
    None
}

fn parse_ptr_answer(msg: &[u8]) -> Option<String> {
    if msg.len() < 12 {
        return None;
    }
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qd {
        let (_, p) = read_name(msg, pos)?;
        pos = p + 4;
    }
    for _ in 0..an {
        let (_, p) = read_name(msg, pos)?;
        let rtype = u16::from_be_bytes([*msg.get(p)?, *msg.get(p + 1)?]);
        let rdlen = u16::from_be_bytes([*msg.get(p + 8)?, *msg.get(p + 9)?]) as usize;
        let rdata = p + 10;
        if rtype == 12 {
            return read_name(msg, rdata).map(|(n, _)| n);
        }
        pos = rdata + rdlen;
    }
    None
}

/// Asks both the multicast group and the host itself. Returns e.g.
/// `Someones-iPhone.local`.
pub fn reverse_lookup(ip: IpAddr, timeout: Duration) -> Option<String> {
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    let (bind, group): (SocketAddr, SocketAddr) = match ip {
        IpAddr::V4(_) => ("0.0.0.0:0".parse().unwrap(), "224.0.0.251:5353".parse().unwrap()),
        IpAddr::V6(_) => ("[::]:0".parse().unwrap(), "[ff02::fb]:5353".parse().unwrap()),
    };
    let sock = UdpSocket::bind(bind).ok()?;
    let id = (std::process::id() as u16) ^ 0x5a5a;
    let q = build_query(&arpa_name(ip), id);
    let _ = sock.send_to(&q, SocketAddr::new(ip, 5353));
    let _ = sock.send_to(&q, group);
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        sock.set_read_timeout(Some(left)).ok()?;
        match sock.recv_from(&mut buf) {
            Ok((n, _)) => {
                if let Some(name) = parse_ptr_answer(&buf[..n]) {
                    return Some(name);
                }
            }
            Err(_) => break,
        }
    }
    None
}

/// The sender's link-layer (MAC) address via ARP, IPv4 on the local subnet
/// only. iOS uses a per-network "private Wi-Fi address" (locally administered
/// bit set), which stays fixed on one network unless the user picks
/// "Rotating". Returns e.g. `DA-A1-19-0C-55-7E`.
#[cfg(windows)]
pub fn peer_mac(ip: IpAddr) -> Option<String> {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => v6.to_ipv4_mapped()?,
    };
    if v4.is_loopback() {
        return None;
    }
    if let Some(m) = neighbor_cache_mac(v4) {
        return Some(m);
    }
    // Not cached: ask the network (can take ~2 s if the phone's Wi-Fi dozes).
    let mut mac = [0u8; 8];
    let mut len: u32 = mac.len() as u32;
    let dest = u32::from_ne_bytes(v4.octets());
    let rc = unsafe {
        windows::Win32::NetworkManagement::IpHelper::SendARP(dest, 0, mac.as_mut_ptr() as *mut _, &mut len)
    };
    if rc != 0 || len == 0 {
        return None;
    }
    Some(mac[..len as usize].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join("-"))
}

/// Reads Windows' neighbour (ARP) cache without sending anything: instant.
/// The sender just opened a TCP connection to us, so its entry is normally there.
#[cfg(windows)]
fn neighbor_cache_mac(v4: std::net::Ipv4Addr) -> Option<String> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIpNetTable2, MIB_IPNET_TABLE2};
    use windows::Win32::Networking::WinSock::AF_INET;
    let want = u32::from_ne_bytes(v4.octets());
    let mut table: *mut MIB_IPNET_TABLE2 = std::ptr::null_mut();
    // SAFETY: on success the OS returns a table we own until FreeMibTable;
    // rows are read only within NumEntries.
    unsafe {
        if GetIpNetTable2(AF_INET, &mut table).0 != 0 || table.is_null() {
            return None;
        }
        let n = (*table).NumEntries as usize;
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), n);
        let found = rows.iter().find_map(|r| {
            let ip = r.Address.Ipv4.sin_addr.S_un.S_addr;
            let len = r.PhysicalAddressLength as usize;
            // State 0/1 = unreachable/incomplete: no usable address.
            (ip == want && len == 6 && r.State.0 >= 2 && r.PhysicalAddress[..6].iter().any(|&b| b != 0))
                .then(|| r.PhysicalAddress[..6].iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join("-"))
        });
        FreeMibTable(table as *const _);
        found
    }
}

#[cfg(not(windows))]
pub fn peer_mac(_ip: IpAddr) -> Option<String> {
    None
}

/// True if the MAC is randomized/private (locally administered bit).
pub fn is_private_mac(mac: &str) -> bool {
    u8::from_str_radix(mac.get(0..2).unwrap_or("00"), 16).map(|b| b & 0x02 != 0).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_mac_bit() {
        assert!(is_private_mac("DA-A1-19-0C-55-7E"));
        assert!(!is_private_mac("00-1B-63-11-22-33"));
    }

    #[test]
    fn arpa_names() {
        assert_eq!(arpa_name("192.168.1.23".parse().unwrap()), "23.1.168.192.in-addr.arpa");
    }

    #[test]
    fn parses_compressed_ptr() {
        let name = "23.1.168.192.in-addr.arpa";
        let mut m = build_query(name, 1);
        m[2] = 0x84; // response
        m[7] = 1; // ancount
        m.extend_from_slice(&[0xC0, 12, 0, 12, 0, 1, 0, 0, 0, 120]);
        let target = b"\x0fSomeones-iPhone\x05local\x00";
        m.extend_from_slice(&(target.len() as u16).to_be_bytes());
        m.extend_from_slice(target);
        assert_eq!(parse_ptr_answer(&m).as_deref(), Some("Someones-iPhone.local"));
    }
}
