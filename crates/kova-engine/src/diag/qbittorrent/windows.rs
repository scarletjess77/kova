use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::ptr::{null_mut, slice_from_raw_parts};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceLuidToNameW, FreeMibTable, GetExtendedUdpTable, GetIfEntry2,
    GetUnicastIpAddressTable, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2,
    MIB_UNICASTIPADDRESS_ROW, UDP_TABLE_OWNER_PID,
};
use windows_sys::Win32::NetworkManagement::Ndis::{IF_MAX_STRING_SIZE, IfOperStatusUp};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_RoamingAppData, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
};

use super::{Adapter, Binding, Listener, classify, profile_mapping_name};
use crate::diag::Check;

pub(in crate::diag) fn warning() -> Option<Check> {
    let dir = config_dir()?;
    let mapping = profile_mapping_name(dir.to_str()?);
    let pid = profile_pid(&mapping)?;
    qbittorrent_process(pid)?;

    const MAX_INI_BYTES: u64 = 1024 * 1024;
    let mut ini = String::new();
    let mut file = std::fs::File::open(dir.join("qBittorrent.ini"))
        .ok()?
        .take(MAX_INI_BYTES + 1);
    if file.read_to_string(&mut ini).ok()? as u64 > MAX_INI_BYTES {
        return None;
    }
    let binding = Binding::read(&ini)?;
    let listeners = udp_listeners(pid, binding.port)?;
    if listeners.is_empty() {
        return None;
    }
    let adapters = adapters(&listeners)?;
    let warning = classify(&binding, pid, &listeners, &adapters)?;
    // The process may have exited or restarted while the snapshots were collected.
    (profile_pid(&mapping) == Some(pid) && qbittorrent_process(pid).is_some()).then_some(warning)
}

fn config_dir() -> Option<PathBuf> {
    let mut path = null_mut();
    // SAFETY: the shell returns a NUL-terminated string which this call owns.
    unsafe {
        if SHGetKnownFolderPath(
            &FOLDERID_RoamingAppData,
            KF_FLAG_DONT_VERIFY as u32,
            null_mut(),
            &mut path,
        ) < 0
            || path.is_null()
        {
            return None;
        }
        let len = (0..).find(|&i| *path.add(i) == 0).unwrap();
        let roaming = String::from_utf16(&*slice_from_raw_parts(path, len));
        CoTaskMemFree(path.cast());
        Some(PathBuf::from(roaming.ok()?).join("qBittorrent"))
    }
}

fn profile_pid(name: &str) -> Option<u32> {
    // qBittorrent's ApplicationInstanceManager publishes its PID in a QSharedMemory
    // object keyed to the active profile directory. This also excludes portable and
    // custom profiles, including those selected by environment variables.
    let name: Vec<_> = name.encode_utf16().chain([0]).collect();
    // SAFETY: open a read-only mapping and read exactly the DWORD qBittorrent publishes.
    unsafe {
        let handle = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
        if handle.is_null() {
            return None;
        }
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, size_of::<u32>());
        let pid = if view.Value.is_null() {
            0
        } else {
            let pid = view.Value.cast::<u32>().read_volatile();
            UnmapViewOfFile(view);
            pid
        };
        CloseHandle(handle);
        (pid != 0).then_some(pid)
    }
}

fn qbittorrent_process(pid: u32) -> Option<()> {
    let image = crate::programs::path_of(pid)?;
    let exe = Path::new(&image).file_name()?.to_str()?;
    exe.eq_ignore_ascii_case("qbittorrent.exe").then_some(())
}

fn udp_listeners(pid: u32, port: u16) -> Option<Vec<Listener>> {
    let mut listeners = Vec::new();
    for (family, row_words, port_at) in [(AF_INET, 3, 1), (AF_INET6, 7, 5)] {
        let mut buf = Vec::<u32>::new();
        let mut size = 0;
        let mut rc = ERROR_INSUFFICIENT_BUFFER;
        // An aligned buffer for the DWORD count followed by MIB_UDP[6]ROW_OWNER_PID rows.
        for _ in 0..4 {
            let ptr = if buf.is_empty() {
                null_mut()
            } else {
                buf.as_mut_ptr().cast()
            };
            // SAFETY: ptr is null for a size query or points to size writable bytes.
            rc = unsafe {
                GetExtendedUdpTable(ptr, &mut size, 0, u32::from(family), UDP_TABLE_OWNER_PID, 0)
            };
            if rc != ERROR_INSUFFICIENT_BUFFER {
                break;
            }
            buf.resize((size as usize).div_ceil(size_of::<u32>()), 0);
        }
        if rc != 0 {
            return None;
        }
        let (count, rows) = buf.split_first()?;
        let rows = rows.get(..(*count as usize).checked_mul(row_words)?)?;
        for row in rows.chunks_exact(row_words) {
            if row[port_at + 1] != pid || u16::from_be(row[port_at] as u16) != port {
                continue;
            }
            let (address, zones) = if family == AF_INET {
                (IpAddr::from(row[0].to_ne_bytes()), [None; 2])
            } else {
                let mut octets = [0; 16];
                for (bytes, word) in octets.as_chunks_mut::<4>().0.iter_mut().zip(&row[..4]) {
                    *bytes = word.to_ne_bytes();
                }
                let address = Ipv6Addr::from(octets);
                (IpAddr::from(address), link_local_zones(address, row[4])?)
            };
            listeners.push(Listener {
                pid,
                port,
                address,
                zones,
            });
        }
    }
    Some(listeners)
}

pub(super) fn link_local_zones(address: Ipv6Addr, scope: u32) -> Option<[Option<NonZeroU32>; 2]> {
    if scope == 0 {
        return Some([None; 2]);
    }
    // Windows 11 can return a host-order scope in the UDP6 row. Keep that and
    // the documented network-order interpretation until ownership is checked.
    // SCOPE_ID stores the zone in the low 28 bits and the level in the high 4.
    let zones = [scope, u32::from_be(scope)].map(|scope| match scope >> 28 {
        0 | 2 => NonZeroU32::new(scope & 0x0fff_ffff),
        _ => None,
    });
    (address.is_unicast_link_local() && zones.iter().any(Option::is_some)).then_some(zones)
}

fn adapters(listeners: &[Listener]) -> Option<Vec<Adapter>> {
    let mut table = null_mut();
    // SAFETY: the API allocates the table including all rows and FreeMibTable frees it.
    // Read the union member corresponding to the address family.
    let addresses = unsafe {
        if GetUnicastIpAddressTable(AF_UNSPEC, &mut table) != 0 || table.is_null() {
            return None;
        }
        let ptr = (&raw const (*table).Table).cast::<MIB_UNICASTIPADDRESS_ROW>();
        let rows = &*slice_from_raw_parts(ptr, (*table).NumEntries as usize);
        let mut addresses = HashMap::<u32, Vec<IpAddr>>::new();
        for row in rows {
            let address = match row.Address.si_family {
                AF_INET => IpAddr::from(row.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()),
                AF_INET6 => IpAddr::from(row.Address.Ipv6.sin6_addr.u.Byte),
                _ => continue,
            };
            if listeners.iter().any(|listener| listener.address == address) {
                addresses
                    .entry(row.InterfaceIndex)
                    .or_default()
                    .push(address);
            }
        }
        FreeMibTable(table.cast());
        addresses
    };
    addresses
        .into_iter()
        .map(|(index, addresses)| adapter(index, addresses))
        .collect()
}

fn adapter(index: u32, addresses: Vec<IpAddr>) -> Option<Adapter> {
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: the structure is initialized and writable. Windows fills it by index.
    if unsafe { GetIfEntry2(&mut row) } != 0 {
        return None;
    }
    let flags = row.InterfaceAndOperStatusFlags._bitfield;
    // HardwareInterface is bit 0, FilterInterface is bit 1. Type alone also matches
    // software switches and some tunnel drivers.
    let physical = row.OperStatus == IfOperStatusUp
        && flags & 0b11 == 0b01
        && matches!(row.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211);
    let name = wide_string(&row.Alias).trim().to_owned();
    let name = if name.chars().any(char::is_control) {
        String::new()
    } else {
        name
    };
    let mut id = [0u16; IF_MAX_STRING_SIZE as usize + 1];
    // SAFETY: id is a writable UTF-16 buffer of the supplied length.
    let interface_id =
        if unsafe { ConvertInterfaceLuidToNameW(&row.InterfaceLuid, id.as_mut_ptr(), id.len()) }
            == 0
        {
            wide_string(&id)
        } else {
            String::new()
        };
    let guid = row.InterfaceGuid;
    let guid = uuid::Uuid::from_fields(guid.data1, guid.data2, guid.data3, &guid.data4)
        .braced()
        .to_string();
    Some(Adapter {
        index,
        name,
        interface_id,
        guid,
        physical,
        addresses,
    })
}

fn wide_string(buf: &[u16]) -> String {
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv6_scope_requires_a_valid_link_local_zone() {
        let link_local = "fe80::5".parse().unwrap();
        let global = "2001:db8::5".parse().unwrap();
        assert_eq!(link_local_zones(link_local, 0x5000_00d0), None);
        assert_eq!(link_local_zones(global, 15), None);
        assert_eq!(link_local_zones(global, 15u32.to_be()), None);
        assert_eq!(link_local_zones(global, 0), Some([None; 2]));
    }
}
