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

const MDNS_IP_CHECK_INTERVAL_SECS: u32 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredEndpoint {
    pub addr: SocketAddr,
    pub is_usb_ncm: bool,
}

fn is_ipv6_unicast_link_local(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_usb_ncm_interface_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("usb") || lower.starts_with("ncm") || lower.starts_with("rndis") {
        return true;
    }

    #[cfg(windows)]
    if lower.contains("usbncm")
        || lower.contains("usb ethernet")
        || lower.contains("rndis")
        || lower.contains("ncm")
    {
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
    interface_names: &[&str],
    ncm_addrs: &HashSet<IpAddr>,
    port: u16,
) -> DiscoveredEndpoint {
    let is_usb_ncm = ncm_addrs.contains(&IpAddr::V4(addr))
        || addr.is_link_local()
        || interface_names
            .iter()
            .any(|name| is_usb_ncm_interface_name(name));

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
        || is_usb_ncm_interface_name(interface_name);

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
}

#[derive(Default)]
struct ResolvedServiceCache {
    services: HashMap<String, CachedService>,
}

impl ResolvedServiceCache {
    fn upsert(&mut self, fullname: &str, hostname: String, endpoints: Vec<DiscoveredEndpoint>) {
        let key = fullname.to_ascii_lowercase();
        if endpoints.is_empty() {
            self.services.remove(&key);
        } else {
            self.services
                .insert(key, CachedService { hostname, endpoints });
        }
    }

    fn remove(&mut self, fullname: &str) {
        self.services.remove(&fullname.to_ascii_lowercase());
    }

    fn snapshot_by_hostname(&self) -> HashMap<String, Vec<DiscoveredEndpoint>> {
        let mut clients: HashMap<String, Vec<DiscoveredEndpoint>> = HashMap::new();
        for cached in self.services.values() {
            let entry = clients.entry(cached.hostname.clone()).or_default();
            merge_and_sort_endpoints(entry, cached.endpoints.iter().cloned());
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

    // Returns: client hostname -> prioritized, deduplicated client endpoints
    pub fn recv_all(&self) -> Result<HashMap<String, Vec<DiscoveredEndpoint>>> {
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

                        let mut resolved_endpoints = Vec::new();
                        for scoped_ip in info.get_addresses() {
                            match scoped_ip {
                                ScopedIp::V4(v4) => {
                                    let if_names: Vec<&str> = v4
                                        .interface_ids()
                                        .iter()
                                        .map(|id| id.name.as_str())
                                        .collect();
                                    resolved_endpoints.push(classify_v4_endpoint(
                                        *v4.addr(),
                                        &if_names,
                                        &ncm_addrs,
                                        alvr_sockets::CLIENT_PORT,
                                    ));
                                }
                                ScopedIp::V6(v6) => {
                                    if let Some(ep) = classify_v6_endpoint(
                                        *v6.addr(),
                                        v6.scope_id().index,
                                        &v6.scope_id().name,
                                        &ncm_addrs,
                                        alvr_sockets::CLIENT_PORT,
                                    ) {
                                        resolved_endpoints.push(ep);
                                    }
                                }
                                _ => continue,
                            }
                        }

                        cache.upsert(info.get_fullname(), hostname.into(), resolved_endpoints);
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

        Ok(cache.snapshot_by_hostname())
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
    fn filters_unscoped_link_local_ipv6() {
        let ncm_addrs = parse_ncm_addrs(Some("fe80::42"));
        let ll = "fe80::42".parse::<Ipv6Addr>().unwrap();

        assert!(classify_v6_endpoint(ll, 0, "eth0", &ncm_addrs, 9944).is_none());

        let scoped = classify_v6_endpoint(ll, 17, "Ethernet 2", &ncm_addrs, 9944).unwrap();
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

        let mut endpoints = Vec::new();
        merge_and_sort_endpoints(
            &mut endpoints,
            [
                classify_v6_endpoint(wifi_ll, 5, "Wi-Fi", &ncm_addrs, 9944).unwrap(),
                classify_v4_endpoint(wifi_v4, &["Wi-Fi"], &ncm_addrs, 9944),
                classify_v6_endpoint(ncm_ll, 17, "Ethernet 2", &ncm_addrs, 9944).unwrap(),
                classify_v4_endpoint(apipa, &["Ethernet 2"], &ncm_addrs, 9944),
                // Duplicate address with different scope_id must be preserved separately.
                classify_v6_endpoint(ncm_ll, 19, "Ethernet 3", &ncm_addrs, 9944).unwrap(),
            ],
        );

        assert_eq!(endpoints.len(), 5);
        assert_eq!(endpoints[0].addr, SocketAddr::V4(SocketAddrV4::new(apipa, 9944)));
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
    fn resolved_cache_persists_across_ticks_and_clears_on_removal() {
        let mut cache = ResolvedServiceCache::default();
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
                    is_usb_ncm: true,
                },
            ],
        );

        // Snapshot remains available on subsequent ticks even without new ServiceResolved events.
        let tick1 = cache.snapshot_by_hostname();
        let tick2 = cache.snapshot_by_hostname();
        assert_eq!(tick1, tick2);
        let eps = &tick2["1234.client.local."];
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].addr, ncm_addr);
        assert!(eps[0].is_usb_ncm);
        assert_eq!(eps[1].addr, wifi_addr);
        assert!(!eps[1].is_usb_ncm);

        // Re-resolving replaces stale addresses cleanly (e.g., USB unplugged while Wi-Fi remains).
        cache.upsert(
            "ALVR-1234._alvr._tcp.local.",
            "1234.client.local.".to_owned(),
            vec![DiscoveredEndpoint {
                addr: wifi_addr,
                is_usb_ncm: false,
            }],
        );
        let tick3 = cache.snapshot_by_hostname();
        assert_eq!(tick3["1234.client.local."].len(), 1);
        assert_eq!(tick3["1234.client.local."][0].addr, wifi_addr);

        // ServiceRemoved evicts the entry case-insensitively.
        cache.remove("alvr-1234._alvr._tcp.local.");
        assert!(cache.snapshot_by_hostname().is_empty());
    }
}
