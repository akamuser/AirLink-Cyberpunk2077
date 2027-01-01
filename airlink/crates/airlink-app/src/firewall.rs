//! Is Windows Firewall letting AirPlay in on private networks? (HANDOFF 3.1)
//!
//! **Read only, no admin needed, nothing is changed.** The inbound rules and
//! the Private profile switch are read from the registry
//! (`HKLM\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy`),
//! which every user may read and whose text format does not depend on the
//! Windows display language (unlike `netsh` output). Group-policy rules and
//! third-party firewalls are not seen: the result is then "no rule found",
//! phrased as advice, never as a verdict.
//!
//! AirPlay needs both protocols: the phone connects over TCP (the RTSP port) and
//! sends the sound over UDP, to ports Windows picks anew for every session. A
//! phone can therefore connect while its sound is blocked, so [`check`] looks at
//! the two separately and logs every rule about our program.
//!
//! Adding rules needs administrator rights, so AirLink only shows the exact
//! command and the click path (see [`Status::advice`]).

#[cfg(windows)]
use airlink_raop::log;

/// Result of the check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Traffic is allowed (or the Private profile has the firewall switched off).
    Open(String),
    /// No allow rule matches, or a block rule does.
    Blocked(String),
    /// The rules could not be read.
    Unknown(String),
}

impl Status {
    /// False only when we are sure enough to warn.
    pub fn ok(&self) -> bool {
        !matches!(self, Status::Blocked(_))
    }

    /// Text for the window and the tray; `None` when there is nothing to say.
    pub fn advice(&self, exe: &str, port: u16) -> Option<String> {
        match self {
            Status::Blocked(why) => Some(format!(
                "Windows Firewall may be blocking AirLink on private networks ({why}), so phones cannot connect or have no sound. \
                 Allow it once: Windows Security > Firewall & network protection > Allow an app through firewall > AirLink > tick Private. \
                 Or run this in an administrator PowerShell: New-NetFirewallRule -DisplayName 'AirLink' -Direction Inbound -Program '{exe}' -Profile Private -Action Allow \
                 (AirPlay uses TCP port {port} and dynamic UDP ports, so allowing the program is simplest). AirLink never changes firewall rules by itself."
            )),
            _ => None,
        }
    }
}

const TCP: u32 = 6;
const UDP: u32 = 17;
/// The UDP ports Windows hands out for the sound.
const DYNAMIC: (u16, u16) = (49152, 65535);

#[derive(Debug, Default)]
struct Rule {
    name: String,
    action_allow: bool,
    active: bool,
    inbound: bool,
    profiles: Vec<String>,
    protocol: Option<u32>,
    app: Option<String>,
    ports: Vec<String>,
}

fn parse_rule(s: &str) -> Rule {
    let mut r = Rule { active: false, ..Default::default() };
    for part in s.split('|') {
        let Some((k, v)) = part.split_once('=') else { continue };
        match k {
            "Action" => r.action_allow = v.eq_ignore_ascii_case("Allow"),
            "Active" => r.active = v.eq_ignore_ascii_case("TRUE"),
            "Dir" => r.inbound = v.eq_ignore_ascii_case("In"),
            "Profile" => r.profiles.push(v.to_ascii_lowercase()),
            "Protocol" => r.protocol = v.trim().parse().ok(),
            "Name" => r.name = v.to_string(),
            "App" => r.app = Some(v.to_ascii_lowercase()),
            "LPort" | "LPort2_10" => r.ports.extend(v.split(',').map(|p| p.trim().to_string())),
            _ => {}
        }
    }
    r
}

fn port_matches(spec: &str, port: u16) -> bool {
    match spec.split_once('-') {
        Some((a, b)) => matches!((a.trim().parse::<u16>(), b.trim().parse::<u16>()), (Ok(a), Ok(b)) if a <= port && port <= b),
        None => spec.trim().parse::<u16>().is_ok_and(|p| p == port),
    }
}

/// Whether a port list covers all of [`DYNAMIC`]: a rule for a few ports says nothing about the sound.
fn covers_dynamic(spec: &str) -> bool {
    match spec.split_once('-') {
        Some((a, b)) => matches!((a.trim().parse::<u16>(), b.trim().parse::<u16>()), (Ok(a), Ok(b)) if a <= DYNAMIC.0 && b >= DYNAMIC.1),
        None => false,
    }
}

/// TCP decision for the Private profile. `private_enabled` is that profile's switch.
pub fn evaluate(rules: &[String], exe: &str, port: u16, private_enabled: bool) -> Status {
    evaluate_for(rules, exe, "private", TCP, port, private_enabled)
}

/// UDP decision (the sound: any dynamic port) for the Private profile.
pub fn evaluate_udp(rules: &[String], exe: &str, private_enabled: bool) -> Status {
    evaluate_for(rules, exe, "private", UDP, 0, private_enabled)
}

/// Pure decision over the raw rule strings. `port` only matters for TCP.
fn evaluate_for(rules: &[String], exe: &str, profile: &str, protocol: u32, port: u16, enabled: bool) -> Status {
    if !enabled {
        return Status::Open(format!("the firewall is off for {profile} networks"));
    }
    let exe = exe.to_ascii_lowercase();
    let mut allow: Option<String> = None;
    for raw in rules {
        let r = parse_rule(raw);
        if !r.active || !r.inbound {
            continue;
        }
        if !r.profiles.is_empty() && !r.profiles.iter().any(|p| p == profile || p == "all") {
            continue;
        }
        if r.protocol.is_some_and(|p| p != protocol && p != 256) {
            continue; // 256 = any
        }
        if r.app.is_none() && r.ports.is_empty() {
            continue; // not about a program or a port (service, ICMP, address-only rules ...)
        }
        let app_ok = r.app.as_ref().is_none_or(|a| *a == exe);
        let port_ok = r.ports.is_empty() || r.ports.iter().any(|p| if protocol == UDP { covers_dynamic(p) } else { port_matches(p, port) });
        if !app_ok || !port_ok {
            continue;
        }
        if r.action_allow {
            allow.get_or_insert_with(|| "an allow rule matches".to_string());
        } else {
            return Status::Blocked(format!("a block rule matches for {}", protocol_name(Some(protocol))));
        }
    }
    match allow {
        Some(a) => Status::Open(a),
        None => Status::Blocked(format!("no inbound {} allow rule for AirLink on {profile} networks", protocol_name(Some(protocol)))),
    }
}

fn protocol_name(p: Option<u32>) -> String {
    match p {
        Some(TCP) => "TCP".into(),
        Some(UDP) => "UDP".into(),
        None | Some(256) => "TCP+UDP".into(),
        Some(p) => format!("protocol {p}"),
    }
}

/// One line per active inbound rule about our program, for the log. Rules for a program of the same
/// name in another folder are listed too: they do not apply, but explain a lot.
fn describe_rules(rules: &[String], exe: &str) -> Vec<String> {
    let exe = exe.to_ascii_lowercase();
    let file = |p: &str| p.rsplit(['\\', '/']).next().unwrap_or("").to_string();
    rules
        .iter()
        .map(|raw| parse_rule(raw))
        .filter(|r| r.active && r.inbound)
        .filter_map(|r| {
            let app = r.app.as_ref()?;
            if file(app) != file(&exe) {
                return None;
            }
            Some(format!(
                "{} {}, ports {}, networks {}, \"{}\"{}",
                if r.action_allow { "ALLOW" } else { "BLOCK" },
                protocol_name(r.protocol),
                if r.ports.is_empty() { "any".into() } else { r.ports.join(",") },
                if r.profiles.is_empty() { "all".into() } else { r.profiles.join("+") },
                r.name,
                if *app == exe { "" } else { " (another folder: does not apply)" }
            ))
        })
        .collect()
}

/// The Private-network verdict for TCP and UDP together: a problem with either one counts.
fn combine(tcp: Status, udp: Status) -> Status {
    match (&tcp, &udp) {
        (Status::Open(_), Status::Blocked(_)) => udp,
        (Status::Blocked(a), Status::Blocked(b)) if a != b => Status::Blocked(format!("{a}; {b}")),
        _ => tcp,
    }
}

/// Reads the rules and decides. Windows only.
#[cfg(windows)]
pub fn check(exe: &str, port: u16) -> Status {
    match read_registry() {
        Ok((rules, private_on, public_on)) => {
            let (tcp, udp) = (evaluate(&rules, exe, port, private_on), evaluate_udp(&rules, exe, private_on));
            log!("firewall: private networks: TCP (connecting) {tcp:?} | UDP (sound) {udp:?}");
            let public = |proto| evaluate_for(&rules, exe, "public", proto, port, public_on);
            log!("firewall: public networks: TCP (connecting) {:?} | UDP (sound) {:?}", public(TCP), public(UDP));
            let about_us = describe_rules(&rules, exe);
            if about_us.is_empty() {
                log!("firewall: no Windows rule names this program");
            }
            for l in about_us.iter().take(20) {
                log!("firewall: rule: {l}");
            }
            combine(tcp, udp)
        }
        Err(e) => Status::Unknown(e),
    }
}

#[cfg(windows)]
fn read_registry() -> Result<(Vec<String>, bool, bool), String> {
    use windows::Win32::System::Registry::*;
    use windows::core::{PCWSTR, PWSTR};
    const BASE: &str = r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let open = |sub: &str| -> Result<HKEY, String> {
        let w = wide(&format!(r"{BASE}\{sub}"));
        let mut k = HKEY::default();
        // SAFETY: NUL-terminated path, valid out pointer.
        let r = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, PCWSTR(w.as_ptr()), None, KEY_READ, &mut k) };
        if r.0 == 0 { Ok(k) } else { Err(format!("registry {sub}: error {}", r.0)) }
    };

    // Profile switches ("StandardProfile" is Private); missing value = enabled.
    let switch = |profile: &str| {
        let mut enabled = true;
        let Ok(k) = open(profile) else { return enabled };
        let name = wide("EnableFirewall");
        let (mut v, mut len) = (1u32, 4u32);
        // SAFETY: `v` is 4 bytes, `len` says so.
        let r = unsafe { RegQueryValueExW(k, PCWSTR(name.as_ptr()), None, None, Some(&mut v as *mut u32 as *mut u8), Some(&mut len)) };
        if r.0 == 0 {
            enabled = v != 0;
        }
        // SAFETY: we opened `k`.
        let _ = unsafe { RegCloseKey(k) };
        enabled
    };
    let (private_on, public_on) = (switch("StandardProfile"), switch("PublicProfile"));

    let k = open("FirewallRules")?;
    let mut rules = Vec::new();
    let mut idx = 0u32;
    while idx < 20_000 {
        let mut name = vec![0u16; 16_384];
        let mut name_len = name.len() as u32;
        let mut data = vec![0u8; 8192];
        let mut data_len = data.len() as u32;
        let mut ty = 0u32;
        // SAFETY: buffers are as large as the lengths we pass.
        let r = unsafe { RegEnumValueW(k, idx, Some(PWSTR(name.as_mut_ptr())), &mut name_len, None, Some(&mut ty), Some(data.as_mut_ptr()), Some(&mut data_len)) };
        match r.0 {
            0 => {
                if ty == 1 {
                    let u16s: Vec<u16> = data[..(data_len as usize).min(data.len()) / 2 * 2].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                    let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
                    rules.push(String::from_utf16_lossy(&u16s[..end]));
                }
                idx += 1;
            }
            234 => idx += 1, // ERROR_MORE_DATA: a rule longer than 8 KB is not ours
            259 => break,    // ERROR_NO_MORE_ITEMS
            e => {
                // SAFETY: we opened `k`.
                let _ = unsafe { RegCloseKey(k) };
                return Err(format!("registry enumeration: error {e}"));
            }
        }
    }
    // SAFETY: we opened `k`.
    let _ = unsafe { RegCloseKey(k) };
    Ok((rules, private_on, public_on))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\Mods\AirLink\AirLink.exe";

    fn r(s: &str) -> String {
        s.to_string()
    }

    #[test]
    fn no_rules_means_blocked_with_advice() {
        let s = evaluate(&[], EXE, 5000, true);
        assert!(matches!(s, Status::Blocked(_)) && !s.ok());
        let a = s.advice(EXE, 5000).unwrap();
        assert!(a.contains("New-NetFirewallRule") && a.contains(EXE) && a.contains("5000"));
    }

    #[test]
    fn firewall_off_for_private_is_fine() {
        assert!(evaluate(&[], EXE, 5000, false).ok());
    }

    #[test]
    fn the_windows_prompt_rule_for_the_exe_allows() {
        let rules = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Private|App=C:\Mods\AirLink\airlink.exe|Name=AirLink|")];
        assert!(matches!(evaluate(&rules, EXE, 5000, true), Status::Open(_)));
    }

    #[test]
    fn rules_for_the_public_profile_only_do_not_count() {
        let rules = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Public|App=C:\Mods\AirLink\AirLink.exe|Name=AirLink|")];
        assert!(matches!(evaluate(&rules, EXE, 5000, true), Status::Blocked(_)));
        let both = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|Profile=Public|Profile=Private|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(evaluate(&both, EXE, 5000, true).ok());
    }

    #[test]
    fn a_block_rule_beats_an_allow_rule() {
        let rules = [
            r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|App=C:\Mods\AirLink\AirLink.exe|"),
            r(r"v2.31|Action=Block|Active=TRUE|Dir=In|Protocol=6|App=C:\Mods\AirLink\AirLink.exe|"),
        ];
        assert!(matches!(evaluate(&rules, EXE, 5000, true), Status::Blocked(_)));
    }

    #[test]
    fn port_rules_lists_ranges_and_other_programs() {
        let tcp_port = [r("v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|LPort=5000|")];
        assert!(evaluate(&tcp_port, EXE, 5000, true).ok());
        assert!(!evaluate(&tcp_port, EXE, 5001, true).ok());
        let range = [r("v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|LPort=4990-5010|")];
        assert!(evaluate(&range, EXE, 5001, true).ok());
        let udp = [r("v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=5000|")];
        assert!(!evaluate(&udp, EXE, 5000, true).ok(), "a UDP rule does not open the TCP port");
        let other = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|App=C:\Other\x.exe|")];
        assert!(!evaluate(&other, EXE, 5000, true).ok());
        let off = [r(r"v2.31|Action=Allow|Active=FALSE|Dir=In|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(!evaluate(&off, EXE, 5000, true).ok(), "disabled rules do not count");
        let out = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=Out|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(!evaluate(&out, EXE, 5000, true).ok(), "outbound rules do not count");
    }

    #[test]
    fn udp_is_judged_on_its_own() {
        let tcp_only = [r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=6|Profile=Private|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(evaluate(&tcp_only, EXE, 5000, true).ok());
        let udp = evaluate_udp(&tcp_only, EXE, true);
        assert!(!udp.ok(), "phones connect, but the sound is blocked");
        let both = combine(evaluate(&tcp_only, EXE, 5000, true), udp);
        assert!(both.advice(EXE, 5000).unwrap().contains("UDP"), "{both:?}");
        let any = [r(r"v2.33|Action=Allow|Active=TRUE|Dir=In|Profile=Private|RA4=LocalSubnet|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(evaluate_udp(&any, EXE, true).ok(), "no protocol = every protocol");
        let block = [any[0].clone(), r(r"v2.31|Action=Block|Active=TRUE|Dir=In|Protocol=17|App=C:\Mods\AirLink\AirLink.exe|")];
        assert!(evaluate(&block, EXE, 5000, true).ok() && !evaluate_udp(&block, EXE, true).ok());
        assert!(evaluate_udp(&[], EXE, false).ok(), "firewall off");
    }

    #[test]
    fn udp_rules_for_a_few_ports_do_not_cover_the_sound() {
        let one = [r("v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=5353|")];
        assert!(!evaluate_udp(&one, EXE, true).ok());
        let all = [r("v2.31|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=1024-65535|")];
        assert!(evaluate_udp(&all, EXE, true).ok());
    }

    #[test]
    fn the_rule_list_names_what_applies() {
        let rules = [
            r(r"v2.31|Action=Block|Active=TRUE|Dir=In|Protocol=17|Profile=Public|App=C:\Mods\AirLink\AirLink.exe|Name=Mine|"),
            r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|App=D:\Old\AirLink.exe|Name=Old|"),
            r(r"v2.31|Action=Allow|Active=TRUE|Dir=In|App=C:\Other\x.exe|Name=X|"),
            r(r"v2.31|Action=Allow|Active=FALSE|Dir=In|App=C:\Mods\AirLink\AirLink.exe|Name=Off|"),
        ];
        let l = describe_rules(&rules, EXE);
        assert_eq!(l, ["BLOCK UDP, ports any, networks public, \"Mine\"", "ALLOW TCP+UDP, ports any, networks all, \"Old\" (another folder: does not apply)"]);
    }

    #[test]
    fn unknown_is_not_a_warning() {
        let s = Status::Unknown("x".into());
        assert!(s.ok() && s.advice(EXE, 5000).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn the_real_registry_can_be_read_without_admin() {
        // Not asserting the verdict (it depends on the machine), only that reading works and never panics.
        let s = check(EXE, 5000);
        println!("firewall: {s:?}");
        assert!(!matches!(s, Status::Unknown(_)), "{s:?}");
    }

    /// Prints the verdict for a real program: AIRLINK_TEST_EXE=C:\...\x.exe cargo test -- --ignored --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore = "needs AIRLINK_TEST_EXE"]
    fn verdict_for_a_real_program() {
        println!("verdict: {:?}", check(&std::env::var("AIRLINK_TEST_EXE").unwrap(), 5000));
    }
}
