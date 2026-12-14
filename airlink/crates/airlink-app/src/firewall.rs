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
//! Adding rules needs administrator rights, so AirLink only shows the exact
//! command and the click path (see [`Status::advice`]).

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
                "Windows Firewall may be blocking AirLink on private networks ({why}), so phones cannot connect. \
                 Allow it once: Windows Security > Firewall & network protection > Allow an app through firewall > AirLink > tick Private. \
                 Or run this in an administrator PowerShell: New-NetFirewallRule -DisplayName 'AirLink' -Direction Inbound -Program '{exe}' -Profile Private -Action Allow \
                 (AirPlay uses TCP port {port} and dynamic UDP ports, so allowing the program is simplest). AirLink never changes firewall rules by itself."
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct Rule {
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

/// Pure decision over the raw rule strings. `private_enabled` is the Private profile switch.
pub fn evaluate(rules: &[String], exe: &str, port: u16, private_enabled: bool) -> Status {
    if !private_enabled {
        return Status::Open("the firewall is off for private networks".into());
    }
    let exe = exe.to_ascii_lowercase();
    let mut allow: Option<String> = None;
    for raw in rules {
        let r = parse_rule(raw);
        if !r.active || !r.inbound {
            continue;
        }
        if !r.profiles.is_empty() && !r.profiles.iter().any(|p| p == "private" || p == "all") {
            continue;
        }
        if r.protocol.is_some_and(|p| p != 6 && p != 256) {
            continue; // 256 = any; only TCP (6) matters for the RTSP port
        }
        if r.app.is_none() && r.ports.is_empty() {
            continue; // not about a program or a port (service, ICMP, address-only rules ...)
        }
        let app_ok = r.app.as_ref().is_none_or(|a| *a == exe);
        let port_ok = r.ports.is_empty() || r.ports.iter().any(|p| port_matches(p, port));
        if !app_ok || !port_ok {
            continue;
        }
        if r.action_allow {
            allow.get_or_insert_with(|| "an allow rule matches".to_string());
        } else {
            return Status::Blocked("a block rule matches".into());
        }
    }
    match allow {
        Some(a) => Status::Open(a),
        None => Status::Blocked("no inbound allow rule for AirLink on the Private profile".into()),
    }
}

/// Reads the rules and decides. Windows only.
#[cfg(windows)]
pub fn check(exe: &str, port: u16) -> Status {
    match read_registry() {
        Ok((rules, enabled)) => evaluate(&rules, exe, port, enabled),
        Err(e) => Status::Unknown(e),
    }
}

#[cfg(windows)]
fn read_registry() -> Result<(Vec<String>, bool), String> {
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

    // Private profile switch ("StandardProfile"); missing value = enabled.
    let mut enabled = true;
    if let Ok(k) = open("StandardProfile") {
        let name = wide("EnableFirewall");
        let (mut v, mut len) = (1u32, 4u32);
        // SAFETY: `v` is 4 bytes, `len` says so.
        let r = unsafe { RegQueryValueExW(k, PCWSTR(name.as_ptr()), None, None, Some(&mut v as *mut u32 as *mut u8), Some(&mut len)) };
        if r.0 == 0 {
            enabled = v != 0;
        }
        // SAFETY: we opened `k`.
        let _ = unsafe { RegCloseKey(k) };
    }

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
    Ok((rules, enabled))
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
}
