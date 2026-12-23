use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::ptr::{NonNull, null_mut};

use uuid::Uuid;
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::Networking::NetworkListManager::{INetworkListManager, NetworkListManager};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ConvertInterfaceGuidToLuid, FreeMibTable, GetIfEntry2, GetIpForwardTable2, GetIpInterfaceEntry,
    IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2, MIB_IPFORWARD_ROW2,
    MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
};
use windows_sys::Win32::NetworkManagement::Ndis::{IfOperStatusUp, NET_LUID_LH};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC};

use super::{Kind, MAX_LABEL, Network};

pub(super) fn detect() -> Option<Network> {
    let routes = physical_routes()?;
    let adapters = preferred_adapters(&routes);
    resolve(&adapters, &connected_profiles(&adapters)?)
}

/// The IPv4 gateways of the physical networks, the preferred one first.
pub fn routers() -> Vec<Ipv4Addr> {
    gateways(physical_routes().unwrap_or_default())
}

fn gateways(mut routes: Vec<Route>) -> Vec<Ipv4Addr> {
    routes.sort_by_key(Route::priority);
    routes.iter().filter_map(|route| route.gateway).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Family {
    V4,
    V6,
}

struct Route {
    adapter: Uuid,
    kind: Kind,
    family: Family,
    route_metric: u32,
    interface_metric: u32,
    /// The router's IPv4 address, unless the network has none (a direct link).
    gateway: Option<Ipv4Addr>,
}

impl Route {
    fn priority(&self) -> (Family, u64) {
        (
            self.family,
            u64::from(self.route_metric) + u64::from(self.interface_metric),
        )
    }
}

fn preferred_adapters(routes: &[Route]) -> BTreeMap<Uuid, Kind> {
    let Some(best) = routes.iter().map(Route::priority).min() else {
        return BTreeMap::new();
    };
    routes
        .iter()
        .filter(|route| route.priority() == best)
        .map(|route| (route.adapter, route.kind))
        .collect()
}

fn default_route(row: &MIB_IPFORWARD_ROW2) -> Option<Family> {
    let prefix = &row.DestinationPrefix;
    if prefix.PrefixLength != 0 || row.Loopback != 0 || row.ValidLifetime == 0 {
        return None;
    }
    // SAFETY: the family is the union's common initial field. Only inspect the
    // address field of the corresponding socket address.
    unsafe {
        match prefix.Prefix.si_family {
            AF_INET if prefix.Prefix.Ipv4.sin_addr.S_un.S_addr == 0 => Some(Family::V4),
            AF_INET6 if prefix.Prefix.Ipv6.sin6_addr.u.Byte == [0; 16] => Some(Family::V6),
            _ => None,
        }
    }
}

fn gateway(row: &MIB_IPFORWARD_ROW2) -> Option<Ipv4Addr> {
    // SAFETY: as in `default_route`. The address is in network byte order.
    let address = unsafe {
        if row.NextHop.si_family != AF_INET {
            return None;
        }
        Ipv4Addr::from(row.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes())
    };
    (!address.is_unspecified()).then_some(address)
}

fn physical_kind(row: &MIB_IF_ROW2) -> Option<Kind> {
    // HardwareInterface is bit 0, FilterInterface is bit 1. Software switches can
    // report an Ethernet type, so the flags matter as well.
    if row.OperStatus != IfOperStatusUp || row.InterfaceAndOperStatusFlags._bitfield & 0b11 != 0b01
    {
        return None;
    }
    match row.Type {
        IF_TYPE_ETHERNET_CSMACD => Some(Kind::Ethernet),
        IF_TYPE_IEEE80211 => Some(Kind::Wifi),
        _ => None,
    }
}

fn interface_by_luid(luid: NET_LUID_LH) -> Option<MIB_IF_ROW2> {
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: luid,
        ..Default::default()
    };
    // SAFETY: the writable row is zero-initialized except for its lookup LUID.
    (unsafe { GetIfEntry2(&mut row) } == 0).then_some(row)
}

fn physical_kind_by_guid(adapter: windows::core::GUID) -> Option<Kind> {
    let guid = windows_sys::core::GUID {
        data1: adapter.data1,
        data2: adapter.data2,
        data3: adapter.data3,
        data4: adapter.data4,
    };
    let mut luid = NET_LUID_LH::default();
    // SAFETY: guid and luid point to an initialized input and writable output.
    if unsafe { ConvertInterfaceGuidToLuid(&guid, &mut luid) } != 0 {
        return None;
    }
    physical_kind(&interface_by_luid(luid)?)
}

struct RouteTable(NonNull<MIB_IPFORWARD_TABLE2>);

impl RouteTable {
    fn get() -> Option<Self> {
        let mut table = null_mut();
        // SAFETY: Windows allocates the table and writes its pointer to this out parameter.
        if unsafe { GetIpForwardTable2(AF_UNSPEC, &mut table) } != 0 {
            return None;
        }
        NonNull::new(table).map(Self)
    }

    fn rows(&self) -> &[MIB_IPFORWARD_ROW2] {
        let table = self.0.as_ptr();
        // SAFETY: Windows returned NumEntries contiguous rows, beginning at Table.
        // The resulting slice cannot outlive this allocation.
        unsafe {
            let first = (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>();
            std::slice::from_raw_parts(first, (*table).NumEntries as usize)
        }
    }
}

impl Drop for RouteTable {
    fn drop(&mut self) {
        // SAFETY: this is the owned table allocated by GetIpForwardTable2.
        unsafe { FreeMibTable(self.0.as_ptr().cast()) };
    }
}

fn physical_routes() -> Option<Vec<Route>> {
    let table = RouteTable::get()?;
    let mut routes = Vec::new();
    for row in table.rows() {
        let Some(family) = default_route(row) else {
            continue;
        };
        let interface = interface_by_luid(row.InterfaceLuid)?;
        let Some(kind) = physical_kind(&interface) else {
            continue;
        };
        let mut ip_interface = MIB_IPINTERFACE_ROW {
            Family: match family {
                Family::V4 => AF_INET,
                Family::V6 => AF_INET6,
            },
            InterfaceLuid: row.InterfaceLuid,
            ..Default::default()
        };
        // SAFETY: the writable row is zero-initialized except for its family and LUID.
        if unsafe { GetIpInterfaceEntry(&mut ip_interface) } != 0 {
            return None;
        }
        let guid = interface.InterfaceGuid;
        routes.push(Route {
            adapter: Uuid::from_fields(guid.data1, guid.data2, guid.data3, &guid.data4),
            kind,
            family,
            route_metric: row.Metric,
            interface_metric: ip_interface.Metric,
            gateway: gateway(row),
        });
    }
    Some(routes)
}

struct Profile {
    adapter: Uuid,
    kind: Kind,
    id: Uuid,
    name: String,
}

struct ComApartment;

impl ComApartment {
    fn initialize() -> Option<Self> {
        // SAFETY: this blocking worker holds the apartment only within this call stack.
        // Both S_OK and S_FALSE need a matching CoUninitialize.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .ok()?;
        Some(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: the guard stays on the thread that initialized COM.
        unsafe { CoUninitialize() };
    }
}

fn connected_profiles(adapters: &BTreeMap<Uuid, Kind>) -> Option<Vec<Profile>> {
    let _apartment = ComApartment::initialize()?;
    // SAFETY: the apartment is initialized on this thread. All interfaces and BSTRs
    // belong to this function and are dropped before the apartment is uninitialized.
    unsafe {
        let manager: INetworkListManager =
            CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL).ok()?;
        let connections = manager.GetNetworkConnections().ok()?;
        let mut profiles = Vec::new();
        loop {
            let mut slot = [None];
            let mut fetched = 0;
            connections.Next(&mut slot, Some(&mut fetched)).ok()?;
            if fetched == 0 {
                return Some(profiles);
            }
            let [connection] = slot;
            let connection = connection?;
            let guid = connection.GetAdapterId().ok()?;
            let adapter = Uuid::from_u128(guid.to_u128());
            if (!adapters.is_empty() && !adapters.contains_key(&adapter))
                || connection.IsConnected().ok()? != VARIANT_TRUE
            {
                continue;
            }
            let kind = if adapters.is_empty() {
                physical_kind_by_guid(guid)
            } else {
                adapters.get(&adapter).copied()
            };
            let Some(kind) = kind else { continue };
            let network = connection.GetNetwork().ok()?;
            let id = Uuid::from_u128(network.GetNetworkId().ok()?.to_u128());
            let name = network
                .GetName()
                .map(|name| name.to_string())
                .unwrap_or_default();
            profiles.push(Profile {
                adapter,
                kind,
                id,
                name,
            });
        }
    }
}

fn resolve(adapters: &BTreeMap<Uuid, Kind>, profiles: &[Profile]) -> Option<Network> {
    // With no eligible default route, every connected physical adapter participates.
    // If a preferred route exists, every tied adapter must resolve in that set.
    let active;
    let adapters = if adapters.is_empty() {
        active = profiles
            .iter()
            .map(|profile| (profile.adapter, profile.kind))
            .collect();
        &active
    } else {
        adapters
    };
    let mut current: Option<Network> = None;
    for (&adapter, &kind) in adapters {
        let mut matches = profiles.iter().filter(|profile| profile.adapter == adapter);
        let profile = matches.next()?;
        if profile.id.is_nil()
            || matches.any(|other| other.id != profile.id)
            || current
                .as_ref()
                .is_some_and(|network| network.id != profile.id)
        {
            return None;
        }
        // If both adapter kinds have the same winning network, use Ethernet for display.
        if current.as_ref().is_none_or(|network| kind < network.kind) {
            let name: String = profile
                .name
                .trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_LABEL)
                .collect();
            let label = if name.trim().is_empty() {
                kind.label()
            } else {
                name.trim()
            };
            current = Some(Network {
                id: profile.id,
                label: label.to_owned(),
                kind,
            });
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::NetworkManagement::IpHelper::IF_TYPE_TUNNEL;

    #[test]
    #[ignore = "reads the current Windows network and requires an unambiguous physical network"]
    fn detects_current_physical_network() {
        let network = detect().expect("Windows did not resolve a physical network");
        assert!(!network.id.is_nil());
        assert!(!network.label.is_empty());
    }

    fn physical(interface_type: u32, flags: u8) -> Option<Kind> {
        let mut row = MIB_IF_ROW2 {
            OperStatus: IfOperStatusUp,
            Type: interface_type,
            ..Default::default()
        };
        row.InterfaceAndOperStatusFlags._bitfield = flags;
        physical_kind(&row)
    }

    fn route(
        adapter: u128,
        kind: Kind,
        family: Family,
        route_metric: u32,
        interface_metric: u32,
    ) -> Route {
        Route {
            adapter: Uuid::from_u128(adapter),
            kind,
            family,
            route_metric,
            interface_metric,
            gateway: None,
        }
    }

    fn profile(adapter: u128, id: u128) -> Profile {
        Profile {
            adapter: Uuid::from_u128(adapter),
            kind: Kind::Wifi,
            id: Uuid::from_u128(id),
            name: "Test LAN".into(),
        }
    }

    #[test]
    fn ranks_physical_routes_by_family_and_total_metric() {
        let ethernet = physical(IF_TYPE_ETHERNET_CSMACD, 1).unwrap();
        let wifi = physical(IF_TYPE_IEEE80211, 1).unwrap();
        let tunnel = physical(IF_TYPE_TUNNEL, 1);
        let mut routes = vec![
            route(1, wifi, Family::V4, 1, 50),
            route(2, ethernet, Family::V4, 20, 10),
            route(3, wifi, Family::V6, 1, 1),
        ];
        if let Some(tunnel) = tunnel {
            routes.push(route(4, tunnel, Family::V4, 1, 1));
        }
        assert!(physical(IF_TYPE_ETHERNET_CSMACD, 0).is_none());
        assert!(physical(IF_TYPE_ETHERNET_CSMACD, 3).is_none());
        let adapters = preferred_adapters(&routes);
        let resolved = resolve(
            &adapters,
            &[
                profile(1, 10),
                profile(2, 20),
                profile(3, 30),
                profile(4, 40),
            ],
        )
        .unwrap();
        assert_eq!(resolved.id, Uuid::from_u128(20));
        let adapters = preferred_adapters(&routes[2..3]);
        assert_eq!(
            resolve(&adapters, &[profile(3, 30)]).unwrap().id,
            Uuid::from_u128(30)
        );
    }

    #[test]
    fn gateways_are_listed_by_priority_without_direct_links() {
        let via = |route: Route, last| Route { gateway: Some(Ipv4Addr::new(192, 168, 1, last)), ..route };
        let routes = vec![
            via(route(1, Kind::Wifi, Family::V4, 0, 50), 2),
            route(3, Kind::Ethernet, Family::V4, 0, 5),
            via(route(2, Kind::Ethernet, Family::V4, 0, 25), 1),
        ];
        assert_eq!(gateways(routes), [Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(192, 168, 1, 2)]);

        let mut row = MIB_IPFORWARD_ROW2::default();
        assert_eq!(gateway(&row), None);
        row.NextHop.Ipv4.sin_family = AF_INET;
        assert_eq!(gateway(&row), None);
        row.NextHop.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([192, 168, 1, 1]);
        assert_eq!(gateway(&row), Some(Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn tied_adapters_must_agree_on_the_network_profile() {
        let routes = [
            route(1, Kind::Ethernet, Family::V4, 20, 10),
            route(2, Kind::Wifi, Family::V4, 10, 20),
            route(2, Kind::Wifi, Family::V4, 15, 20),
        ];
        let adapters = preferred_adapters(&routes);
        assert!(resolve(&adapters, &[profile(1, 10)]).is_none());
        assert!(resolve(&adapters, &[profile(1, 10), profile(2, 20)]).is_none());
        assert!(resolve(&adapters, &[profile(1, 10), profile(1, 20), profile(2, 10)]).is_none());
        assert!(resolve(&adapters, &[profile(1, 10), profile(2, 0)]).is_none());
        let resolved = resolve(&adapters, &[profile(1, 10), profile(2, 10)]).unwrap();
        assert_eq!(resolved.id, Uuid::from_u128(10));
        assert!(resolved.kind == Kind::Ethernet);
    }

    #[test]
    fn uses_unambiguous_connected_physical_profiles_only_without_a_default() {
        let no_default = preferred_adapters(&[]);
        let wifi = profile(1, 10);
        assert!(resolve(&no_default, &[]).is_none());
        assert_eq!(
            resolve(&no_default, std::slice::from_ref(&wifi))
                .unwrap()
                .id,
            Uuid::from_u128(10)
        );
        let ethernet = Profile {
            kind: Kind::Ethernet,
            ..profile(2, 10)
        };
        let resolved = resolve(&no_default, &[wifi, ethernet]).unwrap();
        assert_eq!(resolved.id, Uuid::from_u128(10));
        assert!(resolved.kind == Kind::Ethernet);
        assert!(resolve(&no_default, &[profile(1, 10), profile(2, 20)]).is_none());

        let default = preferred_adapters(&[route(3, Kind::Ethernet, Family::V4, 1, 1)]);
        assert!(resolve(&default, &[profile(1, 10)]).is_none());
    }
}
