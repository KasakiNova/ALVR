use alvr_common::{
    anyhow::{Result, bail},
    parking_lot::Mutex,
    warn,
};
use flume::TryRecvError;
use mdns_sd::{Receiver, ScopedIp, ServiceDaemon, ServiceEvent};
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

const MDNS_IP_CHECK_INTERVAL_SECS: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredEndpoint {
    pub addr: SocketAddr,
    pub is_usb_ncm: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredClient {
    pub endpoints: Vec<DiscoveredEndpoint>,
    pub usb_ncm_pending: bool,
    pub advertises_usb_ncm: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostUsbNcmSnapshot {
    pub if_indices: HashSet<u32>,
    pub friendly_names_lower: HashSet<String>,
    pub has_present_adapter: bool,
    pub has_up_adapter: bool,
}

impl HostUsbNcmSnapshot {
    pub fn matches_interface(&self, scope_id: u32, name: &str) -> bool {
        (scope_id != 0 && self.if_indices.contains(&scope_id))
            || (!name.is_empty() && self.friendly_names_lower.contains(&name.to_lowercase()))
    }
}

fn is_ipv6_unicast_link_local(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_usb_ncm_adapter_descriptor(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("usbncm")
        || lower.contains("usb ncm")
        || lower.contains("usb ethernet")
        || lower.contains("remote ndis")
        || lower.contains("rndis")
        || lower.contains("cdc ncm")
        || lower.contains("ncm host")
        || lower.contains("ncm gadget")
}

fn is_usb_ncm_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("usb") || lower.starts_with("ncm") || lower.starts_with("rndis") {
        return true;
    }

    if is_usb_ncm_adapter_descriptor(&lower) {
        return true;
    }

    #[cfg(target_os = "linux")]
    if let Ok(subsystem) = std::fs::read_link(format!("/sys/class/net/{name}/device/subsystem"))
        && subsystem.file_name().is_some_and(|s| s == "usb")
    {
        return true;
    }

    false
}

#[cfg(windows)]
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg(windows)]
pub fn query_host_usb_ncm_adapters() -> HostUsbNcmSnapshot {
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR},
        NetworkManagement::{
            IpHelper::{
                GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
                GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::{IfOperStatusNotPresent, IfOperStatusUp},
        },
        Networking::WinSock::AF_UNSPEC,
    };

    let mut snapshot = HostUsbNcmSnapshot::default();
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buf_len: u32 = 16 * 1024;
    let mut buf = vec![0u8; buf_len as usize];

    for _ in 0..3 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut buf_len,
            )
        };
        if ret == ERROR_BUFFER_OVERFLOW {
            buf.resize(buf_len as usize, 0);
            continue;
        }
        if ret != NO_ERROR {
            return snapshot;
        }

        let mut current = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !current.is_null() {
            let adapter = unsafe { &*current };
            let description = unsafe { wide_ptr_to_string(adapter.Description) };
            let friendly_name = unsafe { wide_ptr_to_string(adapter.FriendlyName) };

            if is_usb_ncm_adapter_descriptor(&description)
                || is_usb_ncm_interface_name(&friendly_name)
            {
                let v4_idx = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
                if v4_idx != 0 {
                    snapshot.if_indices.insert(v4_idx);
                }
                if adapter.Ipv6IfIndex != 0 {
                    snapshot.if_indices.insert(adapter.Ipv6IfIndex);
                }
                if !friendly_name.is_empty() {
                    snapshot
                        .friendly_names_lower
                        .insert(friendly_name.to_lowercase());
                }
                // Exclude disconnected/phantom historical adapters (`NotPresent`) so wireless
                // sessions never wait on an unplugged USB NCM device.
                if adapter.OperStatus != IfOperStatusNotPresent {
                    snapshot.has_present_adapter = true;
                    if adapter.OperStatus == IfOperStatusUp {
                        snapshot.has_up_adapter = true;
                    }
                }
            }

            current = adapter.Next;
        }
        break;
    }

    snapshot
}

#[cfg(target_os = "linux")]
pub fn query_host_usb_ncm_adapters() -> HostUsbNcmSnapshot {
    let mut snapshot = HostUsbNcmSnapshot::default();
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return snapshot;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_usb = std::fs::read_link(entry.path().join("device/subsystem"))
            .ok()
            .is_some_and(|p| p.file_name().is_some_and(|s| s == "usb"));

        if is_usb || is_usb_ncm_interface_name(&name) {
            if let Ok(idx_str) = std::fs::read_to_string(entry.path().join("ifindex"))
                && let Ok(idx) = idx_str.trim().parse::<u32>()
                && idx != 0
            {
                snapshot.if_indices.insert(idx);
            }
            snapshot.friendly_names_lower.insert(name.to_lowercase());
            snapshot.has_present_adapter = true;
            if let Ok(state) = std::fs::read_to_string(entry.path().join("operstate")) {
                let state = state.trim();
                if state == "up" || state == "unknown" {
                    snapshot.has_up_adapter = true;
                }
            }
        }
    }

    snapshot
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn query_host_usb_ncm_adapters() -> HostUsbNcmSnapshot {
    HostUsbNcmSnapshot::default()
}

fn parse_bool_txt(txt_val: Option<&str>) -> bool {
    let Some(val) = txt_val else {
        return false;
    };
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

fn parse_ncm_addrs(txt_val: Option<&str>) -> HashSet<IpAddr> {
    let Some(val) = txt_val else {
        return HashSet::new();
    };

    val.split(',')
        .filter_map(|entry| {
            let trimmed = entry.trim();
            let ip_str = trimmed.split('%').next().unwrap_or(trimmed);
            ip_str.parse::<IpAddr>().ok()
        })
        .collect()
}

fn classify_v4_endpoint(
    addr: Ipv4Addr,
    interfaces: &[(u32, &str)],
    ncm_addrs: &HashSet<IpAddr>,
    host_usb_ncm: &HostUsbNcmSnapshot,
    port: u16,
) -> DiscoveredEndpoint {
    let is_usb_ncm = ncm_addrs.contains(&IpAddr::V4(addr))
        || addr.is_link_local()
        || interfaces
            .iter()
            .any(|(idx, name)| is_usb_ncm_interface_name(name) || host_usb_ncm.matches_interface(*idx, name));

    DiscoveredEndpoint {
        addr: SocketAddr::V4(SocketAddrV4::new(addr, port)),
        is_usb_ncm,
    }
}

fn classify_v6_endpoint(
    addr: Ipv6Addr,
    scope_id: u32,
    interface_name: &str,
    ncm_addrs: &HashSet<IpAddr>,
    host_usb_ncm: &HostUsbNcmSnapshot,
    port: u16,
) -> Option<DiscoveredEndpoint> {
    if is_ipv6_unicast_link_local(&addr) && scope_id == 0 {
        return None;
    }

    let socket_addr = alvr_sockets::canonicalize_socket_addr(SocketAddr::V6(SocketAddrV6::new(
        addr, port, 0, scope_id,
    )));
    let is_usb_ncm = ncm_addrs.contains(&IpAddr::V6(addr))
        || ncm_addrs.contains(&socket_addr.ip())
        || matches!(socket_addr, SocketAddr::V4(v4) if v4.ip().is_link_local())
        || is_usb_ncm_interface_name(interface_name)
        || host_usb_ncm.matches_interface(scope_id, interface_name);

    Some(DiscoveredEndpoint {
        addr: socket_addr,
        is_usb_ncm,
    })
}

fn endpoint_priority(ep: &DiscoveredEndpoint) -> u8 {
    match (ep.is_usb_ncm, ep.addr) {
        (true, SocketAddr::V4(_)) => 0,
        (true, SocketAddr::V6(_)) => 1,
        (false, SocketAddr::V4(_)) => 2,
        (false, SocketAddr::V6(_)) => 3,
    }
}

fn endpoint_sort_key(ep: &DiscoveredEndpoint) -> (u8, bool, [u8; 16], u32, u16) {
    match ep.addr {
        SocketAddr::V4(v4) => {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&v4.ip().octets());
            (endpoint_priority(ep), false, bytes, 0, v4.port())
        }
        SocketAddr::V6(v6) => (
            endpoint_priority(ep),
            true,
            v6.ip().octets(),
            v6.scope_id(),
            v6.port(),
        ),
    }
}

fn merge_and_sort_endpoints(
    target: &mut Vec<DiscoveredEndpoint>,
    incoming: impl IntoIterator<Item = DiscoveredEndpoint>,
) {
    for ep in incoming {
        if let Some(existing) = target.iter_mut().find(|existing| existing.addr == ep.addr) {
            existing.is_usb_ncm |= ep.is_usb_ncm;
        } else {
            target.push(ep);
        }
    }

    target.sort_by_key(endpoint_sort_key);
}

#[derive(Clone, Debug)]
struct CachedService {
    hostname: String,
    endpoints: Vec<DiscoveredEndpoint>,
    usb_ncm_pending: bool,
    advertises_usb_ncm: bool,
}

#[derive(Default)]
struct ResolvedServiceCache {
    services: HashMap<String, CachedService>,
}

impl ResolvedServiceCache {
    fn upsert(
        &mut self,
        fullname: &str,
        hostname: String,
        endpoints: Vec<DiscoveredEndpoint>,
        usb_ncm_pending: bool,
        advertises_usb_ncm: bool,
    ) {
        let key = fullname.to_ascii_lowercase();
        if endpoints.is_empty() && !usb_ncm_pending && !advertises_usb_ncm {
            self.services.remove(&key);
        } else {
            self.services.insert(
                key,
                CachedService {
                    hostname,
                    endpoints,
                    usb_ncm_pending,
                    advertises_usb_ncm,
                },
            );
        }
    }

    fn remove(&mut self, fullname: &str) {
        self.services.remove(&fullname.to_ascii_lowercase());
    }

    fn snapshot_by_hostname(
        &self,
        host_usb_ncm: &HostUsbNcmSnapshot,
    ) -> HashMap<String, DiscoveredClient> {
        let mut clients: HashMap<String, DiscoveredClient> = HashMap::new();
        for cached in self.services.values() {
            let entry = clients.entry(cached.hostname.clone()).or_default();
            entry.usb_ncm_pending |= cached.usb_ncm_pending;
            entry.advertises_usb_ncm |= cached.advertises_usb_ncm;
            let upgraded = cached.endpoints.iter().cloned().map(|mut ep| {
                if let SocketAddr::V6(v6) = ep.addr
                    && host_usb_ncm.matches_interface(v6.scope_id(), "")
                {
                    ep.is_usb_ncm = true;
                }
                ep
            });
            merge_and_sort_endpoints(&mut entry.endpoints, upgraded);
        }
        clients
    }
}

pub struct WelcomeSocket {
    _mdns_daemon: ServiceDaemon,
    mdns_receiver: Receiver<ServiceEvent>,
    resolved_cache: Mutex<ResolvedServiceCache>,
}

impl WelcomeSocket {
    pub fn new() -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        daemon.set_ip_check_interval(MDNS_IP_CHECK_INTERVAL_SECS)?;
        let mdns_receiver = daemon.browse(alvr_sockets::MDNS_SERVICE_TYPE)?;

        Ok(Self {
            _mdns_daemon: daemon,
            mdns_receiver,
            resolved_cache: Mutex::new(ResolvedServiceCache::default()),
        })
    }

    // Returns: client hostname -> prioritized, deduplicated client endpoints + USB NCM metadata
    pub fn recv_all(
        &self,
        host_usb_ncm: &HostUsbNcmSnapshot,
    ) -> Result<HashMap<String, DiscoveredClient>> {
        let mut cache = self.resolved_cache.lock();

        loop {
            match self.mdns_receiver.try_recv() {
                Ok(event) => match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let hostname = info
                            .get_property_val_str(alvr_sockets::MDNS_DEVICE_ID_KEY)
                            .unwrap_or_else(|| info.get_hostname());

                        let Some(client_protocol) =
                            info.get_property_val_str(alvr_sockets::MDNS_PROTOCOL_KEY)
                        else {
                            continue;
                        };

                        let server_protocol = alvr_common::protocol_id();
                        let client_is_dev = client_protocol.contains("-dev");
                        let server_is_dev = server_protocol.contains("-dev");

                        if client_protocol != server_protocol {
                            let reason = if client_is_dev && server_is_dev {
                                "Please use matching nightly versions."
                            } else if client_is_dev {
                                "Please use nightly server or stable client."
                            } else if server_is_dev {
                                "Please use stable server or nightly client."
                            } else {
                                "Please use matching stable versions."
                            };
                            let protocols = format!(
                                "Protocols: server={server_protocol}, client={client_protocol}"
                            );
                            warn!("Found incompatible client {hostname}! {reason}\n{protocols}");
                        }

                        let ncm_addrs = parse_ncm_addrs(
                            info.get_property_val_str(alvr_sockets::MDNS_USB_NCM_ADDRS_KEY),
                        );
                        let usb_ncm_pending = parse_bool_txt(
                            info.get_property_val_str(alvr_sockets::MDNS_USB_NCM_PENDING_KEY),
                        );
                        let advertises_usb_ncm = !ncm_addrs.is_empty();

                        let mut resolved_endpoints = Vec::new();
                        for scoped_ip in info.get_addresses() {
                            match scoped_ip {
                                ScopedIp::V4(v4) => {
                                    let interfaces: Vec<(u32, &str)> = v4
                                        .interface_ids()
                                        .iter()
                                        .map(|id| (id.index, id.name.as_str()))
                                        .collect();
                                    resolved_endpoints.push(classify_v4_endpoint(
                                        *v4.addr(),
                                        &interfaces,
                                        &ncm_addrs,
                                        host_usb_ncm,
                                        alvr_sockets::CLIENT_PORT,
                                    ));
                                }
                                ScopedIp::V6(v6) => {
                                    if let Some(ep) = classify_v6_endpoint(
                                        *v6.addr(),
                                        v6.scope_id().index,
                                        &v6.scope_id().name,
                                        &ncm_addrs,
                                        host_usb_ncm,
                                        alvr_sockets::CLIENT_PORT,
                                    ) {
                                        resolved_endpoints.push(ep);
                                    }
                                }
                                _ => continue,
                            }
                        }

                        cache.upsert(
                            info.get_fullname(),
                            hostname.into(),
                            resolved_endpoints,
                            usb_ncm_pending,
                            advertises_usb_ncm,
                        );
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        cache.remove(&fullname);
                    }
                    _ => (),
                },
                Err(TryRecvError::Empty) => break,
                Err(e) => bail!(e),
            }
        }

        Ok(cache.snapshot_by_hostname(host_usb_ncm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ncm_addrs_txt_property() {
        let parsed = parse_ncm_addrs(Some("fe80::1234%usb0, 169.254.10.20, invalid, "));
        assert_eq!(parsed.len(), 2);
        assert!(parsed.contains(&"fe80::1234".parse::<IpAddr>().unwrap()));
        assert!(parsed.contains(&"169.254.10.20".parse::<IpAddr>().unwrap()));
        assert!(parse_ncm_addrs(None).is_empty());
    }

    #[test]
    fn parses_bool_txt_property() {
        assert!(parse_bool_txt(Some("1")));
        assert!(parse_bool_txt(Some(" true ")));
        assert!(parse_bool_txt(Some("YES")));
        assert!(!parse_bool_txt(Some("0")));
        assert!(!parse_bool_txt(Some("false")));
        assert!(!parse_bool_txt(None));
    }

    #[test]
    fn host_adapter_query_smoke_succeeds_without_false_positive_on_wifi() {
        let snapshot = query_host_usb_ncm_adapters();
        assert!(!snapshot.friendly_names_lower.contains("wi-fi"));
    }

    #[test]
    fn matches_localized_windows_usb_ncm_adapter_via_snapshot() {
        assert!(is_usb_ncm_adapter_descriptor("UsbNcm Host Device"));
        assert!(is_usb_ncm_adapter_descriptor("Remote NDIS Compatible Device"));
        assert!(!is_usb_ncm_adapter_descriptor(
            "Intel(R) Wi-Fi 6E AX211 160MHz"
        ));
        assert!(!is_usb_ncm_adapter_descriptor(
            "Realtek PCIe GbE Family Controller"
        ));

        let mut host_ncm = HostUsbNcmSnapshot::default();
        host_ncm.if_indices.insert(27);
        host_ncm.friendly_names_lower.insert("以太网 2".to_owned());
        host_ncm.has_present_adapter = true;
        host_ncm.has_up_adapter = true;

        let empty_ncm_addrs = HashSet::new();
        let ll = "fe80::2024".parse::<Ipv6Addr>().unwrap();
        let ep = classify_v6_endpoint(ll, 27, "以太网 2", &empty_ncm_addrs, &host_ncm, 9944)
            .unwrap();
        assert!(ep.is_usb_ncm);

        let wifi = classify_v4_endpoint(
            Ipv4Addr::new(192, 168, 31, 42),
            &[(26, "Wi-Fi")],
            &empty_ncm_addrs,
            &host_ncm,
            9944,
        );
        assert!(!wifi.is_usb_ncm);
    }

    #[test]
    fn filters_unscoped_link_local_ipv6() {
        let ncm_addrs = parse_ncm_addrs(Some("fe80::42"));
        let host_ncm = HostUsbNcmSnapshot::default();
        let ll = "fe80::42".parse::<Ipv6Addr>().unwrap();

        assert!(classify_v6_endpoint(ll, 0, "eth0", &ncm_addrs, &host_ncm, 9944).is_none());

        let scoped =
            classify_v6_endpoint(ll, 17, "Ethernet 2", &ncm_addrs, &host_ncm, 9944).unwrap();
        assert!(scoped.is_usb_ncm);
        assert_eq!(
            scoped.addr,
            SocketAddr::V6(SocketAddrV6::new(ll, 9944, 0, 17))
        );
    }

    #[test]
    fn classifies_apipa_and_ncm_txt_and_orders_by_priority() {
        let ncm_ll = "fe80::abcd".parse::<Ipv6Addr>().unwrap();
        let wifi_ll = "fe80::9999".parse::<Ipv6Addr>().unwrap();
        let apipa = Ipv4Addr::new(169, 254, 12, 34);
        let wifi_v4 = Ipv4Addr::new(192, 168, 1, 50);
        let ncm_addrs = parse_ncm_addrs(Some("fe80::abcd"));
        let host_ncm = HostUsbNcmSnapshot::default();

        let mut endpoints = Vec::new();
        merge_and_sort_endpoints(
            &mut endpoints,
            [
                classify_v6_endpoint(wifi_ll, 5, "Wi-Fi", &ncm_addrs, &host_ncm, 9944).unwrap(),
                classify_v4_endpoint(wifi_v4, &[(5, "Wi-Fi")], &ncm_addrs, &host_ncm, 9944),
                classify_v6_endpoint(ncm_ll, 17, "Ethernet 2", &ncm_addrs, &host_ncm, 9944)
                    .unwrap(),
                classify_v4_endpoint(apipa, &[(17, "Ethernet 2")], &ncm_addrs, &host_ncm, 9944),
                // Duplicate address with different scope_id must be preserved separately.
                classify_v6_endpoint(ncm_ll, 19, "Ethernet 3", &ncm_addrs, &host_ncm, 9944)
                    .unwrap(),
            ],
        );

        assert_eq!(endpoints.len(), 5);
        assert_eq!(
            endpoints[0].addr,
            SocketAddr::V4(SocketAddrV4::new(apipa, 9944))
        );
        assert!(endpoints[0].is_usb_ncm);

        assert_eq!(
            endpoints[1].addr,
            SocketAddr::V6(SocketAddrV6::new(ncm_ll, 9944, 0, 17))
        );
        assert!(endpoints[1].is_usb_ncm);

        assert_eq!(
            endpoints[2].addr,
            SocketAddr::V6(SocketAddrV6::new(ncm_ll, 9944, 0, 19))
        );
        assert!(endpoints[2].is_usb_ncm);

        assert_eq!(
            endpoints[3].addr,
            SocketAddr::V4(SocketAddrV4::new(wifi_v4, 9944))
        );
        assert!(!endpoints[3].is_usb_ncm);

        assert_eq!(
            endpoints[4].addr,
            SocketAddr::V6(SocketAddrV6::new(wifi_ll, 9944, 0, 5))
        );
        assert!(!endpoints[4].is_usb_ncm);
    }

    #[test]
    fn deduplicates_same_socket_addr_and_merges_usb_ncm_flag() {
        let ll = "fe80::1".parse::<Ipv6Addr>().unwrap();
        let addr = SocketAddr::V6(SocketAddrV6::new(ll, 9944, 0, 12));

        let mut endpoints = vec![DiscoveredEndpoint {
            addr,
            is_usb_ncm: false,
        }];
        merge_and_sort_endpoints(
            &mut endpoints,
            [DiscoveredEndpoint {
                addr,
                is_usb_ncm: true,
            }],
        );

        assert_eq!(endpoints.len(), 1);
        assert!(endpoints[0].is_usb_ncm);
    }

    #[test]
    fn resolved_cache_persists_flags_upgrades_scope_id_and_clears_on_removal() {
        let mut cache = ResolvedServiceCache::default();
        let empty_host = HostUsbNcmSnapshot::default();
        let ncm_ll = "fe80::55".parse::<Ipv6Addr>().unwrap();
        let wifi_v4 = Ipv4Addr::new(192, 168, 1, 77);
        let ncm_addr = SocketAddr::V6(SocketAddrV6::new(ncm_ll, 9944, 0, 14));
        let wifi_addr = SocketAddr::V4(SocketAddrV4::new(wifi_v4, 9944));

        cache.upsert(
            "alvr-1234._alvr._tcp.local.",
            "1234.client.local.".to_owned(),
            vec![
                DiscoveredEndpoint {
                    addr: wifi_addr,
                    is_usb_ncm: false,
                },
                DiscoveredEndpoint {
                    addr: ncm_addr,
                    is_usb_ncm: false,
                },
            ],
            true,
            false,
        );

        // Snapshot persists flags and dynamically upgrades endpoint classification once host NIC appears.
        let tick1 = cache.snapshot_by_hostname(&empty_host);
        assert!(tick1["1234.client.local."].usb_ncm_pending);
        assert!(!tick1["1234.client.local."].advertises_usb_ncm);
        assert!(!tick1["1234.client.local."].endpoints[1].is_usb_ncm);

        let mut host_with_ncm = HostUsbNcmSnapshot::default();
        host_with_ncm.if_indices.insert(14);
        host_with_ncm.has_present_adapter = true;
        let tick2 = cache.snapshot_by_hostname(&host_with_ncm);
        let eps = &tick2["1234.client.local."].endpoints;
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].addr, ncm_addr);
        assert!(eps[0].is_usb_ncm);
        assert_eq!(eps[1].addr, wifi_addr);
        assert!(!eps[1].is_usb_ncm);

        // Re-resolving replaces stale addresses and flags cleanly (e.g., USB unplugged while Wi-Fi remains).
        cache.upsert(
            "ALVR-1234._alvr._tcp.local.",
            "1234.client.local.".to_owned(),
            vec![DiscoveredEndpoint {
                addr: wifi_addr,
                is_usb_ncm: false,
            }],
            false,
            true,
        );
        let tick3 = cache.snapshot_by_hostname(&empty_host);
        let client3 = &tick3["1234.client.local."];
        assert!(!client3.usb_ncm_pending);
        assert!(client3.advertises_usb_ncm);
        assert_eq!(client3.endpoints.len(), 1);
        assert_eq!(client3.endpoints[0].addr, wifi_addr);

        // ServiceRemoved evicts the entry case-insensitively.
        cache.remove("alvr-1234._alvr._tcp.local.");
        assert!(cache.snapshot_by_hostname(&empty_host).is_empty());
    }
}
