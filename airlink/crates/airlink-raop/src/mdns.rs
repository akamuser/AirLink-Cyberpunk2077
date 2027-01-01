//! Advertising `<MAC>@<Name>._raop._tcp.local`.
//!
//! Two backends:
//! - `windows`: the OS's own mDNS responder through `DnsServiceRegister`
//!   (Windows 10 1809+). No second responder fighting over UDP 5353.
//! - `mdns-sd`: our own responder (pure Rust crate), works everywhere.

use crate::log;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Windows API first, fall back to mdns-sd.
    Auto,
    Windows,
    MdnsSd,
    Off,
}

impl std::str::FromStr for Backend {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "windows" => Ok(Self::Windows),
            "mdns-sd" | "builtin" => Ok(Self::MdnsSd),
            "off" => Ok(Self::Off),
            _ => Err(format!("unknown mDNS backend {s:?} (auto|windows|mdns-sd|off)")),
        }
    }
}

pub struct ServiceSpec {
    pub instance: String,
    pub port: u16,
    pub txt: Vec<(String, String)>,
    /// Advertise only this IPv4 address, under its own host name
    /// `<pc>-airlink.local`. Default (None): every address of the PC, which
    /// includes VPN adapters a phone cannot reach.
    pub ip: Option<std::net::Ipv4Addr>,
}

impl ServiceSpec {
    pub fn host(&self) -> String {
        match self.ip {
            Some(_) => format!("{}-airlink.local", host_label()),
            None => format!("{}.local", host_label()),
        }
    }
}

impl ServiceSpec {
    pub fn raop(name: &str, mac: [u8; 6], port: u16, model: &str, password: bool) -> Self {
        let mac_hex: String = mac.iter().map(|b| format!("{b:02X}")).collect();
        let txt = [
            ("txtvers", "1"),
            ("ch", "2"),
            ("cn", "0,1"),
            ("et", "0,1"),
            ("sv", "false"),
            ("da", "true"),
            ("sr", "44100"),
            ("ss", "16"),
            ("pw", if password { "true" } else { "false" }),
            ("vn", "65537"),
            ("tp", "UDP"),
            ("md", "0,1,2"),
            ("vs", "130.14"),
            ("am", model),
            ("sf", "0x4"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        Self { instance: format!("{mac_hex}@{name}"), port, txt, ip: None }
    }
}

pub struct Advert(Inner);

enum Inner {
    MdnsSd { daemon: mdns_sd::ServiceDaemon, fullname: String },
    #[cfg(windows)]
    Windows(win::Registration),
    Off,
}

impl Advert {
    pub fn backend_name(&self) -> &'static str {
        match &self.0 {
            Inner::MdnsSd { .. } => "mdns-sd (own responder on UDP 5353)",
            #[cfg(windows)]
            Inner::Windows(_) => "Windows DnsServiceRegister",
            Inner::Off => "off",
        }
    }

    /// Sends the goodbye / deregisters. Also done on drop.
    pub fn withdraw(&mut self) {
        match std::mem::replace(&mut self.0, Inner::Off) {
            Inner::MdnsSd { daemon, fullname } => {
                if let Ok(rx) = daemon.unregister(&fullname) {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(1));
                }
                let _ = daemon.shutdown();
                log!("mdns: withdrew {fullname}");
            }
            #[cfg(windows)]
            Inner::Windows(mut r) => r.deregister(),
            Inner::Off => {}
        }
    }
}

impl Drop for Advert {
    fn drop(&mut self) {
        self.withdraw();
    }
}

pub fn host_label() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "airlink".into());
    let clean: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' })
        .collect();
    clean.trim_matches('-').to_string()
}

pub fn advertise(spec: &ServiceSpec, backend: Backend) -> Result<Advert, String> {
    match backend {
        Backend::Off => Ok(Advert(Inner::Off)),
        Backend::MdnsSd => advertise_mdns_sd(spec),
        Backend::Windows => advertise_windows(spec),
        // Windows' DnsServiceRegister ignores a custom host/IPv4 (tested
        // 2026-12-13: no A record is published), so --ip needs our responder.
        Backend::Auto if spec.ip.is_some() => advertise_mdns_sd(spec),
        Backend::Auto => match advertise_windows(spec) {
            Ok(a) => Ok(a),
            Err(e) => {
                log!("mdns: Windows registration failed ({e}), falling back to mdns-sd");
                advertise_mdns_sd(spec)
            }
        },
    }
}

fn advertise_mdns_sd(spec: &ServiceSpec) -> Result<Advert, String> {
    let daemon = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mdns-sd: {e}"))?;
    let host = format!("{}.", spec.host());
    let props: Vec<(&str, &str)> = spec.txt.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let ip = spec.ip.map(|i| i.to_string()).unwrap_or_default();
    let mut info = mdns_sd::ServiceInfo::new("_raop._tcp.local.", &spec.instance, &host, ip.as_str(), spec.port, &props[..])
        .map_err(|e| format!("mdns-sd service: {e}"))?;
    if spec.ip.is_none() {
        info = info.enable_addr_auto();
    }
    // The crate's default is 75 minutes: how long phones would list us after a hard kill (no goodbye).
    info.set_other_ttl(120).map_err(|e| format!("mdns-sd ttl: {e}"))?;
    let fullname = info.get_fullname().to_string();
    daemon.register(info).map_err(|e| format!("mdns-sd register: {e}"))?;
    log!("mdns: advertising {fullname} on port {} via mdns-sd (host {host})", spec.port);
    Ok(Advert(Inner::MdnsSd { daemon, fullname }))
}

#[cfg(not(windows))]
fn advertise_windows(_: &ServiceSpec) -> Result<Advert, String> {
    Err("not on Windows".into())
}

#[cfg(windows)]
fn advertise_windows(spec: &ServiceSpec) -> Result<Advert, String> {
    win::register(spec).map(|r| Advert(Inner::Windows(r)))
}

#[cfg(windows)]
pub mod win {
    use super::ServiceSpec;
    use crate::log;
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};
    use windows::Win32::NetworkManagement::Dns::*;
    use windows::core::PCWSTR;

    const DNS_REQUEST_PENDING: u32 = 9506;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct Registration {
        req: Box<DNS_SERVICE_REGISTER_REQUEST>,
        instance: *mut DNS_SERVICE_INSTANCE,
        ctx: *mut Sender<u32>,
        done: Receiver<u32>,
        name: String,
        active: bool,
    }

    // The raw pointers are only touched from the owning thread and the OS callback.
    unsafe impl Send for Registration {}

    unsafe extern "system" fn on_complete(status: u32, ctx: *const core::ffi::c_void, inst: *const DNS_SERVICE_INSTANCE) {
        if !ctx.is_null() {
            let tx = unsafe { &*(ctx as *const Sender<u32>) };
            let _ = tx.send(status);
        }
        if !inst.is_null() {
            unsafe { DnsServiceFreeInstance(inst) };
        }
    }

    pub fn register(spec: &ServiceSpec) -> Result<Registration, String> {
        let name = format!("{}._raop._tcp.local", spec.instance);
        // A custom host + IPv4 gets no A record from Windows, so always
        // register under the PC's own name (all of its addresses).
        if spec.ip.is_some() {
            log!("mdns: --ip is ignored by the Windows backend; use --mdns mdns-sd (or auto) to pin the address");
        }
        let host = format!("{}.local", super::host_label());
        let wname = wide(&name);
        let whost = wide(&host);
        let wkeys: Vec<Vec<u16>> = spec.txt.iter().map(|(k, _)| wide(k)).collect();
        let wvals: Vec<Vec<u16>> = spec.txt.iter().map(|(_, v)| wide(v)).collect();
        let keys: Vec<PCWSTR> = wkeys.iter().map(|w| PCWSTR(w.as_ptr())).collect();
        let vals: Vec<PCWSTR> = wvals.iter().map(|w| PCWSTR(w.as_ptr())).collect();

        let instance = unsafe {
            DnsServiceConstructInstance(
                PCWSTR(wname.as_ptr()),
                PCWSTR(whost.as_ptr()),
                None,
                None,
                spec.port,
                0,
                0,
                keys.len() as u32,
                keys.as_ptr(),
                vals.as_ptr(),
            )
        };
        if instance.is_null() {
            return Err("DnsServiceConstructInstance returned null".into());
        }
        let (tx, rx) = channel::<u32>();
        let ctx = Box::into_raw(Box::new(tx));
        let req = Box::new(DNS_SERVICE_REGISTER_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1.0 as u32,
            InterfaceIndex: 0,
            pServiceInstance: instance,
            pRegisterCompletionCallback: Some(on_complete),
            pQueryContext: ctx as *mut _,
            hCredentials: Default::default(),
            unicastEnabled: false.into(),
        });
        let rc = unsafe { DnsServiceRegister(&*req, None) };
        if rc != DNS_REQUEST_PENDING {
            unsafe {
                DnsServiceFreeInstance(instance);
                drop(Box::from_raw(ctx));
            }
            return Err(format!("DnsServiceRegister returned {rc}"));
        }
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(0) => {}
            Ok(status) => {
                return Err(format!("DnsServiceRegister completed with status {status}"));
            }
            Err(_) => log!("mdns: Windows registration still pending after 5 s, continuing"),
        }
        log!("mdns: advertising {name} on port {} via Windows DnsServiceRegister (host {host})", spec.port);
        Ok(Registration { req, instance, ctx, done: rx, name, active: true })
    }

    impl Registration {
        pub fn deregister(&mut self) {
            if !self.active {
                return;
            }
            self.active = false;
            while self.done.try_recv().is_ok() {} // a registration that completed late
            let t0 = Instant::now();
            let rc = unsafe { DnsServiceDeRegister(&*self.req, None) };
            // The OS's DNS service sends the goodbye and calls back when it is done. The callback
            // frees the instance copy it hands us, our own instance is freed here.
            let status = self.done.recv_timeout(Duration::from_millis(500));
            unsafe { DnsServiceFreeInstance(self.instance) };
            log!("mdns: withdrew {} (DnsServiceDeRegister rc {rc}, completed: {status:?} after {} ms)", self.name, t0.elapsed().as_millis());
            // ctx is leaked on purpose: a late callback may still read it.
            let _ = self.ctx;
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            self.deregister();
        }
    }
}
