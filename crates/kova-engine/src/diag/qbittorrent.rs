//! Recognize a saved qBittorrent binding only when live sockets agree with it.

use std::net::IpAddr;
use std::num::NonZeroU32;

use super::{Check, State, check};

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(super) use windows::warning;

struct Binding<'a> {
    interface: Option<&'a str>,
    address: Option<IpAddr>,
    zone: Option<NonZeroU32>,
    port: u16,
}

impl<'a> Binding<'a> {
    fn read(ini: &'a str) -> Option<Self> {
        // On Windows qBittorrent uses QSettings::IniFormat. The first path component
        // is the section and Qt serializes nested key separators as backslashes.
        let mut in_bittorrent = false;
        let (mut interface, mut address, mut port) = (None, None, None);
        for line in ini.trim_start_matches('\u{feff}').lines().map(str::trim) {
            if line.starts_with('[') {
                in_bittorrent = line == "[BitTorrent]";
            }
            if !in_bittorrent {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let slot = match key.trim() {
                r"Session\Interface" => &mut interface,
                r"Session\InterfaceAddress" => &mut address,
                r"Session\Port" => &mut port,
                _ => continue,
            };
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            if slot.replace(value).is_some() {
                return None;
            }
        }

        let interface = interface.filter(|v| !v.is_empty());
        let value = address.unwrap_or_default();
        let (addr, zone) = match value.split_once('%') {
            Some((addr, zone)) if zone.bytes().all(|b| b.is_ascii_digit()) => {
                (addr, Some(zone.parse().ok()?))
            }
            Some(_) => return None,
            None => (value, None),
        };
        let address: Option<IpAddr> = match addr {
            "" => None,
            addr => Some(addr.parse().ok()?),
        };
        if zone.is_some() && !matches!(address, Some(IpAddr::V6(ip)) if ip.is_unicast_link_local())
        {
            return None;
        }
        let port = port?.parse().ok().filter(|&p| p != 0)?;
        // A family-only choice does not bind to a physical adapter.
        (interface.is_some() || address.is_some_and(|a| !a.is_unspecified())).then_some(Self {
            interface,
            address,
            zone,
            port,
        })
    }
}

struct Listener {
    pid: u32,
    port: u16,
    address: IpAddr,
    zones: [Option<NonZeroU32>; 2],
}

struct Adapter {
    index: u32,
    name: String,
    interface_id: String,
    guid: String,
    physical: bool,
    addresses: Vec<IpAddr>,
}

fn classify(
    binding: &Binding<'_>,
    pid: u32,
    listeners: &[Listener],
    adapters: &[Adapter],
) -> Option<Check> {
    let mut matched: Option<&Adapter> = None;
    for listener in listeners
        .iter()
        .filter(|l| l.pid == pid && l.port == binding.port)
    {
        let address = listener.address;
        if address.is_unspecified()
            || address.is_loopback()
            || binding.address.is_some_and(|saved| {
                if saved.is_unspecified() {
                    saved.is_ipv4() != address.is_ipv4()
                } else {
                    saved != address
                }
            })
        {
            return None;
        }
        // Resolve socket ownership before comparing the saved zone or interface.
        let scoped = listener.zones.iter().any(Option::is_some);
        let mut owners = adapters.iter().filter(|a| {
            a.addresses.contains(&address)
                && (!scoped || listener.zones.iter().flatten().any(|z| z.get() == a.index))
        });
        let adapter = owners.next()?;
        if owners.next().is_some() || !adapter.physical || adapter.name.is_empty() {
            return None;
        }
        if binding
            .zone
            .is_some_and(|zone| !scoped || zone.get() != adapter.index)
        {
            return None;
        }
        if let Some(id) = binding.interface
            && !id.eq_ignore_ascii_case(&adapter.interface_id)
            && !id.eq_ignore_ascii_case(&adapter.guid)
        {
            return None;
        }
        // Every endpoint at this port must agree. A wildcard or a second adapter is
        // ambiguous, even when one endpoint happens to match the saved settings.
        if matched.is_some_and(|other| !std::ptr::eq(adapter, other)) {
            return None;
        }
        matched = Some(adapter);
    }
    matched.map(|adapter| {
        check(
            "qbittorrent-adapter",
            State::Warn,
            Some(adapter.name.clone()),
            None,
        )
    })
}

/// Qt's legacy Windows QSharedMemory name for qBittorrent's default-profile PID.
fn profile_mapping_name(config_dir: &str) -> String {
    let key = format!("{}/shared-memory", config_dir.replace('\\', "/"));
    let letters: String = key.chars().filter(char::is_ascii_alphabetic).collect();
    // SHA-1 reproduces Qt's object name and is only used as an identifier.
    let hash = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, key.as_bytes());
    format!("qipc_sharedmemory_{letters}{}", hex::encode(hash.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUID: &str = "{D324C3B1-9123-4E1B-BA8D-1A2F219A1082}";
    const PID: u32 = 1234;
    const PORT: u16 = 42315;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn ethernet() -> Adapter {
        Adapter {
            index: 13,
            name: "Ethernet".into(),
            interface_id: "ethernet_32769".into(),
            guid: GUID.into(),
            physical: true,
            addresses: vec![ip("192.168.1.5"), ip("fe80::5")],
        }
    }

    fn udp(address: &str) -> Listener {
        Listener {
            pid: PID,
            port: PORT,
            address: ip(address),
            zones: [None; 2],
        }
    }

    fn scoped_udp(zone: u32) -> Listener {
        Listener {
            zones: [NonZeroU32::new(zone), None],
            ..udp("fe80::5")
        }
    }

    fn diagnose(ini: &str, listeners: &[Listener], adapters: &[Adapter]) -> Option<Check> {
        let ini = format!("\u{feff}[BitTorrent]\r\nSession\\Port={PORT}\r\n{ini}");
        classify(&Binding::read(&ini)?, PID, listeners, adapters)
    }

    #[test]
    fn recognizes_explicit_windows_interface_or_address() {
        let adapters = [ethernet()];
        let iface = [udp("192.168.1.5"), scoped_udp(13)];
        let warning = diagnose(r"Session\Interface=ethernet_32769", &iface, &adapters).unwrap();
        assert_eq!(
            serde_json::to_value(warning).unwrap(),
            serde_json::json!({"id": "qbittorrent-adapter", "state": "warn", "detail": "Ethernet", "fix": null})
        );
        assert!(diagnose(&format!(r"Session\Interface={GUID}"), &iface, &adapters).is_some());
        assert!(
            diagnose(
                r#"Session\InterfaceAddress="192.168.1.5""#,
                &iface[..1],
                &adapters
            )
            .is_some()
        );
        assert!(diagnose(r"Session\InterfaceAddress=fe80::5", &iface[1..], &adapters).is_some());
        let ipv4 = "Session\\Interface=ethernet_32769\nSession\\InterfaceAddress=0.0.0.0";
        assert!(diagnose(ipv4, &iface[..1], &adapters).is_some());
        assert!(diagnose(ipv4, &iface, &adapters).is_none());
    }

    #[test]
    fn a_link_local_zone_must_agree_with_the_socket_and_adapter() {
        let config = r#"Session\InterfaceAddress="fe80::5%13""#;
        let adapters = [
            ethernet(),
            Adapter {
                index: 14,
                name: "Wi-Fi".into(),
                addresses: vec![ip("fe80::5")],
                ..ethernet()
            },
        ];
        let warning = diagnose(config, &[scoped_udp(13)], &adapters).unwrap();
        assert_eq!(warning.detail.as_deref(), Some("Ethernet"));
        assert!(diagnose(config, &[scoped_udp(14)], &adapters).is_none());
        assert!(diagnose(config, &[udp("fe80::5")], &adapters).is_none());
        assert!(diagnose(config, &[scoped_udp(13)], &adapters[1..]).is_none());
        assert!(diagnose(config, &[scoped_udp(13), scoped_udp(14)], &adapters).is_none());

        for invalid in [
            "fe80::5%",
            "fe80::5%0",
            "fe80::5%Wi-Fi",
            "fe80::5%13%14",
            "2001:db8::5%13",
            "192.168.1.5%13",
        ] {
            let ini =
                format!("Session\\Interface=ethernet_32769\nSession\\InterfaceAddress={invalid}");
            assert!(diagnose(&ini, &[scoped_udp(13)], &adapters).is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_udp6_scope_encodings_require_unique_address_ownership() {
        let index = 15u32;
        let link_local = "fe80::5".parse().unwrap();
        let guid = format!(r"Session\Interface={GUID}");
        let zone = format!("{guid}\nSession\\InterfaceAddress=fe80::5%{index}");
        for (raw_scope, alternate) in [
            (index, 0x0f00_0000),
            (index.to_be(), 0x0f00_0000),
            ((0x2000_0000 | index).to_be(), 0x0f00_0020),
        ] {
            let conflicting_zone = format!("{guid}\nSession\\InterfaceAddress=fe80::5%{alternate}");
            let mut adapters = [
                Adapter {
                    index,
                    ..ethernet()
                },
                Adapter {
                    index: alternate,
                    name: "Wi-Fi".into(),
                    interface_id: "wireless_32770".into(),
                    guid: "{00000000-0000-0000-0000-000000000001}".into(),
                    addresses: vec![ip("fe80::6")],
                    ..ethernet()
                },
            ];
            let listeners = [
                udp("192.168.1.5"),
                Listener {
                    zones: windows::link_local_zones(link_local, raw_scope).unwrap(),
                    ..udp("fe80::5")
                },
            ];
            let warning = diagnose(&guid, &listeners, &adapters).unwrap();
            assert_eq!(warning.detail.as_deref(), Some("Ethernet"));
            assert!(diagnose("", &listeners, &adapters).is_none());
            assert!(diagnose(&zone, &listeners[1..], &adapters).is_some());
            assert!(diagnose(&conflicting_zone, &listeners[1..], &adapters).is_none());

            // Both byte orders now identify an owner, so even a saved GUID and zone
            // that agree with each other are insufficient.
            adapters[1].addresses.push(link_local.into());
            assert!(diagnose(&guid, &listeners, &adapters).is_none());
            assert!(diagnose(&zone, &listeners[1..], &adapters).is_none());
        }
    }

    #[test]
    fn default_settings_do_not_warn_even_with_concrete_udp_endpoints() {
        let adapters = [ethernet()];
        let listeners = [udp("192.168.1.5"), udp("fe80::5")];
        for ini in [
            "",
            r"Session\Interface=",
            r"Session\InterfaceAddress=0.0.0.0",
            r"Session\InterfaceAddress=::",
            r"Session\InterfaceName=Ethernet",
        ] {
            assert!(diagnose(ini, &listeners, &adapters).is_none(), "{ini}");
        }
    }

    #[test]
    fn omits_unconfirmed_and_conflicting_bindings() {
        let adapters = [ethernet()];
        let config = r"Session\Interface=ethernet_32769";
        for listeners in [
            vec![],
            vec![Listener {
                pid: PID + 1,
                ..udp("192.168.1.5")
            }],
            vec![Listener {
                port: PORT + 1,
                ..udp("192.168.1.5")
            }],
            vec![udp("192.168.1.6")],
            vec![udp("192.168.1.5"), udp("0.0.0.0")],
            vec![udp("192.168.1.5"), udp("::")],
            vec![udp("192.168.1.5"), udp("127.0.0.1")],
        ] {
            assert!(diagnose(config, &listeners, &adapters).is_none());
        }
        let listeners = [udp("192.168.1.5")];
        assert!(diagnose(r"Session\Interface=unknown", &listeners, &adapters).is_none());
        assert!(
            diagnose(
                "Session\\Interface=ethernet_32769\nSession\\InterfaceAddress=192.168.1.6",
                &listeners,
                &adapters
            )
            .is_none()
        );
        assert!(
            diagnose(
                config,
                &listeners,
                &[Adapter {
                    physical: false,
                    ..ethernet()
                }]
            )
            .is_none()
        );
        assert!(
            diagnose(
                config,
                &listeners,
                &[
                    ethernet(),
                    Adapter {
                        physical: false,
                        ..ethernet()
                    }
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn requires_unambiguous_qt_keys_and_a_saved_port() {
        let ini =
            "[Preferences]\nSession\\Interface=ethernet_32769\n[BitTorrent]\nSession\\Port=42315";
        assert!(Binding::read(ini).is_none());
        let ini = "[BitTorrent]\nSession\\Interface=ethernet_32769";
        assert!(Binding::read(ini).is_none());
        for port in ["0", "bogus", "65536", "42315\nSession\\Port=42315"] {
            assert!(Binding::read(&format!("{ini}\nSession\\Port={port}")).is_none());
        }
    }

    #[test]
    fn matches_qt_legacy_mapping_name_for_the_default_directory() {
        assert_eq!(
            profile_mapping_name(r"C:\Users\Example\AppData\Roaming\qBittorrent"),
            "qipc_sharedmemory_CUsersExampleAppDataRoamingqBittorrentsharedmemory0810d45131048837340bd1c2327122c8a8faeb84"
        );
    }
}
