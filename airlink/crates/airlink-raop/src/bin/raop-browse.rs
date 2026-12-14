//! Lists AirPlay 1 speakers (`_raop._tcp.local`) as Windows' own mDNS service
//! sees them: shows whether airlink-rx is advertised, with its port and TXT
//! record. Uses DnsServiceBrowse, so it needs no firewall rule.
//!
//! raop-browse [--seconds 4]

#[cfg(not(windows))]
fn main() {
    eprintln!("raop-browse uses the Windows DNS service API; on other systems use `avahi-browse -r _raop._tcp`.");
}

#[cfg(windows)]
fn main() {
    use std::time::Duration;
    use windows::Win32::NetworkManagement::Dns::*;
    use windows::core::PCWSTR;

    const DNS_REQUEST_PENDING: i32 = 9506;

    unsafe fn wstr(p: windows::core::PWSTR) -> String {
        if p.is_null() { String::new() } else { unsafe { p.to_string().unwrap_or_default() } }
    }

    unsafe extern "system" fn on_records(status: u32, _ctx: *const core::ffi::c_void, rec: *const DNS_RECORDW) {
        if status != 0 {
            println!("browse callback status {status}");
        }
        let mut r = rec;
        while !r.is_null() {
            let x = unsafe { &*r };
            let name = unsafe { wstr(x.pName) };
            match x.wType {
                12 => println!("PTR  {name} -> {}", unsafe { wstr(x.Data.PTR.pNameHost) }),
                33 => {
                    let s = unsafe { x.Data.SRV };
                    println!("SRV  {name} -> {}:{}", unsafe { wstr(s.pNameTarget) }, s.wPort);
                }
                16 => {
                    let t = unsafe { &x.Data.TXT };
                    let arr = t.pStringArray.as_ptr();
                    let items: Vec<String> =
                        (0..t.dwStringCount as usize).map(|i| unsafe { wstr(*arr.add(i)) }).collect();
                    println!("TXT  {name}: {}", items.join(" "));
                }
                1 => {
                    let ip = unsafe { x.Data.A.IpAddress };
                    println!("A    {name} -> {}", std::net::Ipv4Addr::from(u32::from_be(ip)));
                }
                28 => println!("AAAA {name}"),
                t => println!("type {t} {name}"),
            }
            r = x.pNext;
        }
        if !rec.is_null() {
            unsafe { DnsFree(Some(rec as *const _), DnsFreeRecordList) };
        }
    }

    let mut seconds = 4u64;
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        if k == "--seconds" {
            seconds = it.next().and_then(|v| v.parse().ok()).unwrap_or(4);
        }
    }
    let q: Vec<u16> = "_raop._tcp.local".encode_utf16().chain([0]).collect();
    let mut req = DNS_SERVICE_BROWSE_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0 as u32,
        InterfaceIndex: 0,
        QueryName: PCWSTR(q.as_ptr()),
        ..Default::default()
    };
    req.Anonymous.pBrowseCallback = Some(on_records);
    let mut cancel = DNS_SERVICE_CANCEL::default();
    let rc = unsafe { DnsServiceBrowse(&req, &mut cancel) };
    if rc != DNS_REQUEST_PENDING {
        eprintln!("DnsServiceBrowse failed: {rc}");
        std::process::exit(1);
    }
    println!("browsing _raop._tcp.local for {seconds} s ...");
    std::thread::sleep(Duration::from_secs(seconds));
    unsafe { DnsServiceBrowseCancel(&cancel) };
    std::thread::sleep(Duration::from_millis(200));
}
