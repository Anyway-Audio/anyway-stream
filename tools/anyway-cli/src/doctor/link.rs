// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! The interface: wired or Wi-Fi, its speed and duplex, its MTU, and
//! Energy-Efficient Ethernet, as far as the system shows them without
//! privileges. Linux reads sysfs and `ethtool --show-eee`; macOS reads
//! `ifconfig`; Windows asks PowerShell's `Get-NetAdapter`.

use std::net::Ipv4Addr;

use super::report::{Check, Status};

/// Energy-Efficient Ethernet as the system shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Eee {
    /// On, and in use on the link.
    Active,
    /// On here, but not in use (the other end does not take it).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Inactive,
    /// On, without saying whether it is in use.
    On,
    Off,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    NotSupported,
}

/// What was read of the interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// `Some(true)` wired, `Some(false)` Wi-Fi, `None` not known.
    pub(crate) wired: Option<bool>,
    /// Megabits a second.
    pub(crate) speed_mbps: Option<u64>,
    pub(crate) full_duplex: Option<bool>,
    pub(crate) mtu: Option<u32>,
    pub(crate) eee: Option<Eee>,
    /// Why EEE was not read, when it was not.
    pub(crate) eee_unread: Option<String>,
    /// What the link kind is, in words, when not wired or Wi-Fi.
    pub(crate) kind_words: Option<String>,
}

/// Reads `ethtool --show-eee` output.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn ethtool_eee(output: &str) -> Option<Eee> {
    let line = output
        .lines()
        .find_map(|l| l.trim().strip_prefix("EEE status:"))?
        .trim();
    Some(match line {
        "enabled - active" => Eee::Active,
        "enabled - inactive" => Eee::Inactive,
        "disabled" => Eee::Off,
        "not supported" => Eee::NotSupported,
        l if l.starts_with("enabled") => Eee::On,
        _ => return None,
    })
}

/// Reads macOS `ifconfig NAME` output: the MTU, and from the `media:`
/// line the speed, duplex and whether Energy-Efficient Ethernet is on.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn mac_ifconfig(output: &str) -> Facts {
    let mut facts = Facts::default();
    for line in output.lines() {
        let line = line.trim();
        if let Some(at) = line.find(" mtu ") {
            facts.mtu = line[at + 5..]
                .split_whitespace()
                .next()
                .and_then(|w| w.parse().ok());
        }
        if let Some(media) = line.strip_prefix("media:") {
            // `autoselect (1000baseT <full-duplex,energy-efficient-ethernet>)`
            let active = media.rfind('(').map(|at| &media[at + 1..]).unwrap_or(media);
            let word = active.split([' ', '<', ')']).next().unwrap_or("");
            facts.speed_mbps = media_speed(word);
            if active.contains("full-duplex") {
                facts.full_duplex = Some(true);
            } else if active.contains("half-duplex") {
                facts.full_duplex = Some(false);
            }
            if facts.speed_mbps.is_some() {
                facts.eee = Some(if active.contains("energy-efficient-ethernet") {
                    Eee::On
                } else {
                    Eee::Off
                });
            }
        }
    }
    facts
}

/// `1000baseT` → 1000; `10Gbase-T` → 10000; `2500Base-T` → 2500.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn media_speed(word: &str) -> Option<u64> {
    let lower = word.to_ascii_lowercase();
    let at = lower.find("base")?;
    let number = &lower[..at];
    if let Some(g) = number.strip_suffix('g') {
        return g.parse::<u64>().ok().map(|g| g * 1000);
    }
    number.parse().ok()
}

/// The PowerShell asked on Windows: one `key=value` line each.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_script(address: Ipv4Addr) -> String {
    format!(
        "$ErrorActionPreference='SilentlyContinue'; \
         $a = Get-NetIPAddress -IPAddress '{address}' | Select-Object -First 1; \
         if ($a) {{ $n = Get-NetAdapter -InterfaceIndex $a.InterfaceIndex; \
         'name=' + $n.Name; 'speed=' + $n.ReceiveLinkSpeed; 'media=' + $n.PhysicalMediaType; \
         'duplex=' + $n.FullDuplex; \
         'mtu=' + (Get-NetIPInterface -InterfaceIndex $a.InterfaceIndex -AddressFamily IPv4).NlMtu; \
         Get-NetAdapterAdvancedProperty -Name $n.Name | Where-Object {{ $_.DisplayName -match 'Energy|EEE|Green' }} | \
         ForEach-Object {{ 'eee=' + $_.DisplayName + '|' + $_.DisplayValue }}; \
         'category=' + (Get-NetConnectionProfile -InterfaceIndex $a.InterfaceIndex).NetworkCategory }}; \
         Get-NetFirewallProfile | ForEach-Object {{ 'firewall=' + $_.Name + '|' + $_.Enabled + '|' + $_.DefaultInboundAction }}"
    )
}

/// Reads what [`windows_script`] printed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_facts(output: &str) -> Facts {
    let mut facts = Facts::default();
    for line in output.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        match key {
            "speed" => facts.speed_mbps = value.parse::<u64>().ok().map(|b| b / 1_000_000),
            "media" => {
                facts.wired = if value.contains("802.11") {
                    Some(false)
                } else if value.contains("802.3") {
                    Some(true)
                } else {
                    facts.kind_words = Some(format!("media \"{value}\""));
                    None
                }
            }
            "duplex" => {
                facts.full_duplex = value.parse::<bool>().ok().or(match value {
                    "True" => Some(true),
                    "False" => Some(false),
                    _ => None,
                })
            }
            "mtu" => facts.mtu = value.parse().ok(),
            "eee" => {
                let state = value.rsplit('|').next().unwrap_or("").to_ascii_lowercase();
                let on = !(state.contains("disable") || state == "off");
                // Several settings may match; any one on counts.
                if on || facts.eee.is_none() {
                    facts.eee = Some(if on { Eee::On } else { Eee::Off });
                }
            }
            _ => {}
        }
    }
    facts
}

/// The Windows firewall's profiles, from what [`windows_script`]
/// printed: (name, enabled, default inbound action).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_firewall(output: &str) -> Vec<(String, bool, String)> {
    output
        .lines()
        .filter_map(|l| l.trim().strip_prefix("firewall="))
        .filter_map(|v| {
            let mut parts = v.split('|');
            let name = parts.next()?.to_string();
            let enabled = parts.next()?.eq_ignore_ascii_case("true");
            let inbound = parts.next().unwrap_or("").to_string();
            Some((name, enabled, inbound))
        })
        .collect()
}

/// The network category Windows gives the interface (Public, Private,
/// DomainAuthenticated), from what [`windows_script`] printed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_category(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.trim().strip_prefix("category="))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// The `interface`, `link` and `eee` checks.
pub(crate) fn checks(name: &str, facts: &Facts, eee_fix: Option<String>) -> Vec<Check> {
    let mut out = Vec::new();
    // Wired or not.
    out.push(match facts.wired {
        Some(true) => Check::new("interface", Status::Ok, format!("{name}: wired")),
        Some(false) => Check::new("interface", Status::Warn, format!("{name}: Wi-Fi"))
            .detail(
                "Wi-Fi holds packets back for tens to hundreds of milliseconds at a time: PTP \
                 does not lock dependably and audio drops out; Anyway never serves PTP on Wi-Fi",
            )
            .fix("use a cable for audio; on Wi-Fi, receive with --stream-clock"),
        None => Check::new(
            "interface",
            Status::Warn,
            format!(
                "{name}: not known to be wired or Wi-Fi ({})",
                facts
                    .kind_words
                    .as_deref()
                    .unwrap_or("a VPN, a virtual or container device, a tether, or a system that does not say")
            ),
        )
        .detail("Anyway serves PTP only on a link it knows to be wired")
        .fix("if this is not the audio network's port, pass --interface with that port's address (see `anyway interfaces`)"),
    });
    // Speed, duplex and MTU.
    let mut parts = Vec::new();
    let mut status = Status::Ok;
    let mut fix = None;
    match facts.speed_mbps {
        Some(speed) => {
            parts.push(format!("{speed} Mb/s"));
            if speed < 100 {
                status = Status::Fail;
                fix = Some(format!("{speed} Mb/s carries barely one stream: check the cable (all four pairs) and the switch port"));
            } else if speed < 1000 {
                parts.push("(100 Mb/s carries a few streams; gigabit is usual)".into());
            }
        }
        None => parts.push("speed not shown".into()),
    }
    match facts.full_duplex {
        Some(true) => parts.push("full duplex".into()),
        Some(false) => {
            parts.push("half duplex".into());
            status = Status::Fail;
            fix = Some("half duplex loses packets under load: set the port and the switch to auto-negotiate".into());
        }
        None => {}
    }
    match facts.mtu {
        Some(mtu) if mtu < 1500 => {
            parts.push(format!("MTU {mtu}"));
            if status < Status::Warn {
                status = Status::Warn;
                fix = Some(
                    "an MTU under 1500 (a VPN or tunnel?) may not fit larger audio packets: use the plain Ethernet port"
                        .into(),
                );
            }
        }
        Some(mtu) => parts.push(format!("MTU {mtu}")),
        None => parts.push("MTU not shown".into()),
    }
    let all_unknown =
        facts.speed_mbps.is_none() && facts.mtu.is_none() && facts.full_duplex.is_none();
    let mut link = if all_unknown {
        Check::new(
            "link",
            Status::Skip,
            "speed, duplex and MTU are not shown for this interface",
        )
    } else if facts.wired != Some(true) {
        // Speed and duplex grade a cable; what a Wi-Fi or virtual
        // adapter reports for them is not that (see `interface`).
        Check::new(
            "link",
            Status::Skip,
            "speed and duplex are graded on a wired link only (see `interface`)",
        )
        .detail(parts.join(", "))
    } else {
        Check::new("link", status, parts.join(", "))
    };
    if facts.wired == Some(true) && !all_unknown {
        link.fix = fix;
    }
    out.push(link);
    // Energy-Efficient Ethernet.
    out.push(match facts.eee {
        Some(Eee::Active) | Some(Eee::On) => {
            let mut check = Check::new(
                "eee",
                Status::Warn,
                if facts.eee == Some(Eee::Active) {
                    "Energy-Efficient Ethernet is on and in use on this link"
                } else {
                    "Energy-Efficient Ethernet is on"
                },
            )
            .detail("its sleep and wake add delay that varies, which PTP measures as jitter");
            check.fix = eee_fix.or(Some(
                "turn Energy-Efficient Ethernet off on this port and on the switch port".into(),
            ));
            check
        }
        Some(Eee::Inactive) => Check::new(
            "eee",
            Status::Ok,
            "Energy-Efficient Ethernet is on here but not in use: the other end does not take it",
        ),
        Some(Eee::Off) => Check::new("eee", Status::Ok, "Energy-Efficient Ethernet is off"),
        Some(Eee::NotSupported) => Check::new(
            "eee",
            Status::Ok,
            "this port does not do Energy-Efficient Ethernet",
        ),
        None => Check::new(
            "eee",
            Status::Skip,
            format!(
                "not checked: {}",
                facts
                    .eee_unread
                    .as_deref()
                    .unwrap_or("the system does not show it")
            ),
        )
        .detail("check the switch port too: EEE is negotiated by both ends"),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ethtool_eee_states_are_read() {
        let text = "EEE settings for eth0:\n\tEEE status: enabled - inactive\n\tTx LPI: disabled\n";
        assert_eq!(ethtool_eee(text), Some(Eee::Inactive));
        assert_eq!(
            ethtool_eee("\tEEE status: enabled - active\n"),
            Some(Eee::Active)
        );
        assert_eq!(ethtool_eee("\tEEE status: disabled\n"), Some(Eee::Off));
        assert_eq!(
            ethtool_eee("\tEEE status: not supported\n"),
            Some(Eee::NotSupported)
        );
        assert_eq!(
            ethtool_eee("netlink error: Operation not supported\n"),
            None
        );
    }

    #[test]
    fn mac_ifconfig_gives_speed_duplex_mtu_and_eee() {
        let text = "en7: flags=8863<UP,BROADCAST,SMART,RUNNING,SIMPLEX,MULTICAST> mtu 1500\n\
                    \toptions=6464<VLAN_MTU,TSO4,TSO6,CHANNEL_IO,PARTIAL_CSUM,ZEROINVERT_CSUM>\n\
                    \tmedia: autoselect (1000baseT <full-duplex,energy-efficient-ethernet>)\n\
                    \tstatus: active\n";
        let facts = mac_ifconfig(text);
        assert_eq!(facts.mtu, Some(1500));
        assert_eq!(facts.speed_mbps, Some(1000));
        assert_eq!(facts.full_duplex, Some(true));
        assert_eq!(facts.eee, Some(Eee::On));
        let plain =
            mac_ifconfig("en0: flags=0 mtu 9000\n\tmedia: autoselect (10Gbase-T <full-duplex>)\n");
        assert_eq!(
            (plain.mtu, plain.speed_mbps, plain.eee),
            (Some(9000), Some(10_000), Some(Eee::Off))
        );
        // Wi-Fi's media line names no Ethernet speed: EEE is not claimed.
        let wifi = mac_ifconfig("en0: flags=0 mtu 1500\n\tmedia: autoselect\n");
        assert_eq!((wifi.speed_mbps, wifi.eee), (None, None));
    }

    #[test]
    fn windows_output_is_read() {
        let text = "name=Ethernet\r\nspeed=1000000000\r\nmedia=802.3\r\nduplex=True\r\nmtu=1500\r\n\
                    eee=Energy-Efficient Ethernet|Enabled\r\neee=Green Ethernet|Disabled\r\n\
                    category=Private\r\nfirewall=Domain|True|NotConfigured\r\nfirewall=Public|False|Block\r\n";
        let facts = windows_facts(text);
        assert_eq!(facts.wired, Some(true));
        assert_eq!(facts.speed_mbps, Some(1000));
        assert_eq!(facts.full_duplex, Some(true));
        assert_eq!(facts.mtu, Some(1500));
        assert_eq!(facts.eee, Some(Eee::On));
        assert_eq!(windows_category(text).as_deref(), Some("Private"));
        assert_eq!(
            windows_firewall(text),
            vec![
                ("Domain".to_string(), true, "NotConfigured".to_string()),
                ("Public".to_string(), false, "Block".to_string())
            ]
        );
        assert_eq!(windows_facts("media=Native 802.11\n").wired, Some(false));
        assert_eq!(windows_facts("eee=EEE|Off\n").eee, Some(Eee::Off));
    }

    #[test]
    fn the_checks_grade_the_link() {
        let good = Facts {
            wired: Some(true),
            speed_mbps: Some(1000),
            full_duplex: Some(true),
            mtu: Some(1500),
            eee: Some(Eee::Off),
            ..Facts::default()
        };
        let found = checks("eth0", &good, None);
        assert!(found.iter().all(|c| c.status == Status::Ok), "{found:?}");
        assert_eq!(found[1].summary, "1000 Mb/s, full duplex, MTU 1500");

        let bad = Facts {
            wired: Some(true),
            speed_mbps: Some(10),
            full_duplex: Some(false),
            mtu: Some(1280),
            eee: Some(Eee::Active),
            ..Facts::default()
        };
        let found = checks(
            "wlan0",
            &bad,
            Some("sudo ethtool --set-eee wlan0 eee off".into()),
        );
        assert_eq!(found[0].status, Status::Ok);
        assert_eq!(found[1].status, Status::Fail);
        assert!(found[1].fix.as_deref().unwrap().contains("half duplex"));
        let wifi = Facts {
            wired: Some(false),
            ..bad.clone()
        };
        let found_wifi = checks("wlan0", &wifi, None);
        assert_eq!(found_wifi[0].status, Status::Warn);
        assert_eq!(found_wifi[1].status, Status::Skip);
        assert_eq!(found_wifi[1].details[0], "10 Mb/s, half duplex, MTU 1280");
        assert_eq!(found[2].status, Status::Warn);
        assert_eq!(
            found[2].fix.as_deref(),
            Some("sudo ethtool --set-eee wlan0 eee off")
        );

        let unknown = checks("tun0", &Facts::default(), None);
        assert_eq!(unknown[0].status, Status::Warn);
        assert_eq!(unknown[1].status, Status::Skip);
        assert_eq!(unknown[2].status, Status::Skip);
    }
}
