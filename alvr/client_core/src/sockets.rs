use alvr_common::{anyhow::Result, parking_lot::Mutex};
use alvr_system_info::UsbNcmState;
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use std::net::{IpAddr, Ipv6Addr};

#[cfg(target_os = "android")]
use alvr_common::debug;
#[cfg(target_os = "android")]
use alvr_system_info::UsbNcmNetworkInfo;

#[cfg(any(target_os = "android", test))]
const DNS_FLAG_RESPONSE_AUTHORITATIVE: u16 = 0x8400;
#[cfg(any(target_os = "android", test))]
const DNS_CLASS_IN: u16 = 0x0001;
#[cfg(any(target_os = "android", test))]
const DNS_CLASS_IN_CACHE_FLUSH: u16 = 0x8001;
#[cfg(any(target_os = "android", test))]
const DNS_TYPE_A: u16 = 1;
#[cfg(any(target_os = "android", test))]
const DNS_TYPE_PTR: u16 = 12;
#[cfg(any(target_os = "android", test))]
const DNS_TYPE_TXT: u16 = 16;
#[cfg(any(target_os = "android", test))]
const DNS_TYPE_AAAA: u16 = 28;
#[cfg(any(target_os = "android", test))]
const DNS_TYPE_SRV: u16 = 33;
#[cfg(any(target_os = "android", test))]
const MDNS_TTL_SECS: u32 = 15;

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredMdnsState {
    ncm_addrs: Vec<IpAddr>,
    ncm_pending: bool,
    advertised_addrs: Vec<IpAddr>,
}

fn is_ipv6_link_local(ip: &Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ignored_mdns_interface(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "lo"
        || lower == "lo0"
        || lower.starts_with("dummy")
        || lower.starts_with("rmnet")
        || lower.starts_with("ccmni")
        || lower.starts_with("pdp")
        || lower.starts_with("p2p")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
        || lower.starts_with("sit")
        || lower.starts_with("ip6tnl")
        || lower.starts_with("ip_vti")
        || lower.starts_with("ip6_vti")
        || lower.starts_with("gre")
}

fn is_advertisable_lan_addr(ip: IpAddr, ncm_addrs: &[IpAddr]) -> bool {
    if ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || ncm_addrs.contains(&ip) {
        return false;
    }

    match ip {
        IpAddr::V4(v4) => !v4.is_link_local(),
        // Exclude fe80::/10 link-local IPv6 from mdns-sd ServiceInfo: mdns-sd matches addresses
        // to interfaces by /64 prefix, which leaks dummy0/wlan0 link-local addresses onto usb0
        // (and vice versa). USB NCM link-local addresses are advertised exclusively via
        // send_usb_ncm_mdns_packet() on Android.
        IpAddr::V6(v6) => !is_ipv6_link_local(&v6),
    }
}

fn select_mdns_service_addrs(
    interface_addrs: &[(String, IpAddr)],
    ncm_interface_name: Option<&str>,
    ncm_addrs: &[IpAddr],
    fallback_local_ip: Option<IpAddr>,
) -> Vec<IpAddr> {
    let mut addrs = Vec::new();
    for (iface, ip) in interface_addrs {
        if is_ignored_mdns_interface(iface) {
            continue;
        }
        if ncm_interface_name
            .is_some_and(|ncm_if| !ncm_if.is_empty() && iface.eq_ignore_ascii_case(ncm_if))
        {
            continue;
        }
        if is_advertisable_lan_addr(*ip, ncm_addrs) && !addrs.contains(ip) {
            addrs.push(*ip);
        }
    }

    if addrs.is_empty()
        && let Some(fallback) = fallback_local_ip
        && is_advertisable_lan_addr(fallback, ncm_addrs)
    {
        addrs.push(fallback);
    }

    addrs.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) => {
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&v4.octets());
            (0u8, bytes)
        }
        IpAddr::V6(v6) => (1u8, v6.octets()),
    });
    addrs
}

fn mdns_state_from_usb_ncm(state: &UsbNcmState) -> RegisteredMdnsState {
    match state {
        UsbNcmState::Inactive => RegisteredMdnsState {
            ncm_addrs: Vec::new(),
            ncm_pending: false,
            advertised_addrs: Vec::new(),
        },
        UsbNcmState::Pending { .. } => RegisteredMdnsState {
            ncm_addrs: Vec::new(),
            ncm_pending: true,
            advertised_addrs: Vec::new(),
        },
        UsbNcmState::Ready(info) => RegisteredMdnsState {
            ncm_addrs: info.addrs.clone(),
            ncm_pending: false,
            advertised_addrs: Vec::new(),
        },
    }
}

fn build_mdns_txt_properties(
    hostname: &str,
    protocol_id: &str,
    state: &RegisteredMdnsState,
) -> Vec<(&'static str, String)> {
    let mut properties = vec![
        (alvr_sockets::MDNS_DEVICE_ID_KEY, hostname.to_owned()),
        (alvr_sockets::MDNS_PROTOCOL_KEY, protocol_id.to_owned()),
    ];
    let ncm_csv = format_ncm_addrs(&state.ncm_addrs);
    if !ncm_csv.is_empty() {
        properties.push((alvr_sockets::MDNS_USB_NCM_ADDRS_KEY, ncm_csv));
    }
    if state.ncm_pending {
        properties.push((alvr_sockets::MDNS_USB_NCM_PENDING_KEY, "1".to_owned()));
    }
    properties
}

pub struct AnnouncerSocket {
    hostname: String,
    instance_name: String,
    daemon: ServiceDaemon,
    registered_state: Mutex<Option<RegisteredMdnsState>>,
    #[cfg(target_os = "android")]
    disabled_ncm_iface: Mutex<Option<String>>,
}

impl AnnouncerSocket {
    pub fn new(hostname: &str) -> Result<Self> {
        let daemon = ServiceDaemon::new()?;
        daemon.set_ip_check_interval(1).ok();
        daemon.disable_interface(IfKind::LoopbackV4).ok();
        daemon.disable_interface(IfKind::LoopbackV6).ok();
        daemon
            .disable_interface(IfKind::Name("dummy0".to_owned()))
            .ok();

        Ok(Self {
            daemon,
            instance_name: stable_instance_name(hostname),
            hostname: hostname.to_owned(),
            registered_state: Mutex::new(None),
            #[cfg(target_os = "android")]
            disabled_ncm_iface: Mutex::new(None),
        })
    }

    pub fn announce(&self) -> Result<UsbNcmState> {
        let ncm_state = alvr_system_info::usb_ncm_state();
        let ncm_interface_name = match &ncm_state {
            UsbNcmState::Ready(info) if !info.interface_name.is_empty() => {
                Some(info.interface_name.as_str())
            }
            _ => None,
        };

        #[cfg(target_os = "android")]
        if let Some(iface) = ncm_interface_name {
            let mut disabled = self.disabled_ncm_iface.lock();
            if disabled.as_deref() != Some(iface) {
                self.daemon
                    .disable_interface(IfKind::Name(iface.to_owned()))
                    .ok();
                *disabled = Some(iface.to_owned());
            }
        }

        let mut desired_state = mdns_state_from_usb_ncm(&ncm_state);
        desired_state.advertised_addrs = select_mdns_service_addrs(
            &alvr_system_info::list_interface_addrs(),
            ncm_interface_name,
            &desired_state.ncm_addrs,
            Some(alvr_system_info::local_ip()),
        );
        let protocol_id = alvr_common::protocol_id();

        #[cfg(target_os = "android")]
        if desired_state.advertised_addrs.is_empty() {
            for (interface, address) in alvr_system_info::list_interface_addrs() {
                if let IpAddr::V6(ip) = address
                    && is_ipv6_link_local(&ip)
                    && interface.starts_with("wlan")
                {
                    let lan_instance = format!(
                        "{}-lan",
                        &self.instance_name[..self.instance_name.len().min(59)]
                    );
                    let packet = build_mdns_response(
                        &lan_instance,
                        &self.hostname,
                        alvr_sockets::CLIENT_PORT,
                        &protocol_id,
                        &[address],
                        None,
                        MDNS_TTL_SECS,
                    );
                    send_wifi_link_local_mdns(&packet, ip, &interface);
                }
            }
        }

        {
            let mut registered = self.registered_state.lock();
            if registered.as_ref() != Some(&desired_state) {
                if desired_state.advertised_addrs.is_empty() {
                    if registered
                        .as_ref()
                        .is_some_and(|prev| !prev.advertised_addrs.is_empty())
                    {
                        let fullname =
                            format!("{}.{}", self.instance_name, alvr_sockets::MDNS_SERVICE_TYPE);
                        self.daemon.unregister(&fullname).ok();
                    }
                } else {
                    let properties =
                        build_mdns_txt_properties(&self.hostname, &protocol_id, &desired_state);
                    let property_refs: Vec<(&str, &str)> =
                        properties.iter().map(|(k, v)| (*k, v.as_str())).collect();

                    let mut service_info = ServiceInfo::new(
                        alvr_sockets::MDNS_SERVICE_TYPE,
                        &self.instance_name,
                        &self.hostname,
                        desired_state.advertised_addrs.as_slice(),
                        alvr_sockets::CLIENT_PORT,
                        property_refs.as_slice(),
                    )?;
                    service_info.set_requires_probe(false);

                    self.daemon.register(service_info)?;
                }
                *registered = Some(desired_state);
            }
        }

        #[cfg(target_os = "android")]
        if let UsbNcmState::Ready(ref ncm) = ncm_state
            && !ncm.addrs.is_empty()
        {
            let packet = build_usb_ncm_mdns_response(
                &self.instance_name,
                &self.hostname,
                alvr_sockets::CLIENT_PORT,
                &protocol_id,
                &ncm.addrs,
                MDNS_TTL_SECS,
            );
            send_usb_ncm_mdns_packet(&packet, ncm);
        }

        Ok(ncm_state)
    }
}

impl Drop for AnnouncerSocket {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        if let Some(ncm) = alvr_system_info::usb_ncm_network_info()
            && ncm.is_ready()
        {
            let protocol_id = alvr_common::protocol_id();
            let goodbye = build_usb_ncm_mdns_response(
                &self.instance_name,
                &self.hostname,
                alvr_sockets::CLIENT_PORT,
                &protocol_id,
                &ncm.addrs,
                0,
            );
            send_usb_ncm_mdns_packet(&goodbye, &ncm);
        }

        // Dropping the handle alone leaves the mDNS thread and all its sockets alive.
        match self.daemon.shutdown() {
            Ok(status) => {
                if let Err(err) = status.recv_timeout(std::time::Duration::from_secs(1)) {
                    alvr_common::warn!("mDNS daemon did not confirm shutdown: {err}");
                }
            }
            Err(err) => alvr_common::warn!("Could not shut down the mDNS daemon: {err}"),
        }
    }
}

fn stable_instance_name(hostname: &str) -> String {
    let stripped = hostname.trim_end_matches('.');
    let stripped = stripped.strip_suffix(".local").unwrap_or(stripped);
    let sanitized: String = stripped
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    let trimmed = sanitized.trim_matches('-');
    if trimmed.is_empty() {
        "alvr-client".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn format_ncm_addrs(addrs: &[IpAddr]) -> String {
    addrs
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(any(target_os = "android", test))]
fn encode_dns_name(buf: &mut Vec<u8>, name: &str) {
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        buf.push(len as u8);
        buf.extend_from_slice(&bytes[..len]);
    }
    buf.push(0);
}

#[cfg(any(target_os = "android", test))]
fn write_rr(buf: &mut Vec<u8>, name: &str, rr_type: u16, rr_class: u16, ttl: u32, rdata: &[u8]) {
    encode_dns_name(buf, name);
    buf.extend_from_slice(&rr_type.to_be_bytes());
    buf.extend_from_slice(&rr_class.to_be_bytes());
    buf.extend_from_slice(&ttl.to_be_bytes());
    buf.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
    buf.extend_from_slice(rdata);
}

#[cfg(any(target_os = "android", test))]
fn push_txt_entry(buf: &mut Vec<u8>, key: &str, val: &str) {
    let entry = format!("{key}={val}");
    let bytes = entry.as_bytes();
    let len = bytes.len().min(255);
    buf.push(len as u8);
    buf.extend_from_slice(&bytes[..len]);
}

/// Builds an unsolicited RFC 6762 mDNS response packet advertising this ALVR client over USB NCM.
/// Pass `ttl = 0` to emit an RFC 6762 goodbye packet.
#[cfg(any(target_os = "android", test))]
fn build_usb_ncm_mdns_response(
    instance_name: &str,
    hostname: &str,
    port: u16,
    protocol_id: &str,
    addrs: &[IpAddr],
    ttl: u32,
) -> Vec<u8> {
    build_mdns_response(
        instance_name,
        hostname,
        port,
        protocol_id,
        addrs,
        Some(addrs),
        ttl,
    )
}

#[cfg(any(target_os = "android", test))]
fn build_mdns_response(
    instance_name: &str,
    hostname: &str,
    port: u16,
    protocol_id: &str,
    addrs: &[IpAddr],
    ncm_addrs: Option<&[IpAddr]>,
    ttl: u32,
) -> Vec<u8> {
    let service_type = alvr_sockets::MDNS_SERVICE_TYPE;
    let fullname = format!("{instance_name}.{service_type}");
    let target_host = if hostname.ends_with('.') {
        hostname.to_owned()
    } else {
        format!("{hostname}.")
    };

    let ancount = (3 + addrs.len()) as u16;
    let mut packet = Vec::with_capacity(256);

    // DNS header (12 bytes): ID=0, QR|AA=0x8400, QD=0, AN=ancount, NS=0, AR=0
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&DNS_FLAG_RESPONSE_AUTHORITATIVE.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&ancount.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());

    // PTR: _alvr._tcp.local. -> <instance>._alvr._tcp.local.
    let mut ptr_rdata = Vec::with_capacity(fullname.len() + 2);
    encode_dns_name(&mut ptr_rdata, &fullname);
    write_rr(
        &mut packet,
        service_type,
        DNS_TYPE_PTR,
        DNS_CLASS_IN,
        ttl,
        &ptr_rdata,
    );

    // SRV: <instance>._alvr._tcp.local. -> priority=0, weight=0, port, target=<hostname>
    let mut srv_rdata = Vec::with_capacity(6 + target_host.len() + 2);
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&0u16.to_be_bytes());
    srv_rdata.extend_from_slice(&port.to_be_bytes());
    encode_dns_name(&mut srv_rdata, &target_host);
    write_rr(
        &mut packet,
        &fullname,
        DNS_TYPE_SRV,
        DNS_CLASS_IN_CACHE_FLUSH,
        ttl,
        &srv_rdata,
    );

    // TXT: device_id, protocol, ncm_addrs
    let mut txt_rdata = Vec::with_capacity(128);
    push_txt_entry(&mut txt_rdata, alvr_sockets::MDNS_DEVICE_ID_KEY, hostname);
    push_txt_entry(&mut txt_rdata, alvr_sockets::MDNS_PROTOCOL_KEY, protocol_id);
    if let Some(ncm_addrs) = ncm_addrs.filter(|addrs| !addrs.is_empty()) {
        let ncm_csv = format_ncm_addrs(ncm_addrs);
        push_txt_entry(
            &mut txt_rdata,
            alvr_sockets::MDNS_USB_NCM_ADDRS_KEY,
            &ncm_csv,
        );
    }
    write_rr(
        &mut packet,
        &fullname,
        DNS_TYPE_TXT,
        DNS_CLASS_IN_CACHE_FLUSH,
        ttl,
        &txt_rdata,
    );

    // AAAA / A records for each USB NCM interface address
    for addr in addrs {
        match addr {
            IpAddr::V6(v6) => {
                write_rr(
                    &mut packet,
                    &target_host,
                    DNS_TYPE_AAAA,
                    DNS_CLASS_IN_CACHE_FLUSH,
                    ttl,
                    &v6.octets(),
                );
            }
            IpAddr::V4(v4) => {
                write_rr(
                    &mut packet,
                    &target_host,
                    DNS_TYPE_A,
                    DNS_CLASS_IN_CACHE_FLUSH,
                    ttl,
                    &v4.octets(),
                );
            }
        }
    }

    packet
}

#[cfg(target_os = "android")]
fn send_wifi_link_local_mdns(packet: &[u8], source: Ipv6Addr, interface: &str) {
    use std::{
        ffi::{CString, c_char},
        net::{SocketAddrV6, UdpSocket},
    };

    unsafe extern "C" {
        fn if_nametoindex(name: *const c_char) -> u32;
    }

    let Ok(interface) = CString::new(interface) else {
        return;
    };
    let scope = unsafe { if_nametoindex(interface.as_ptr()) };
    if scope == 0 {
        return;
    }
    let source = SocketAddrV6::new(source, 0, 0, scope);
    let destination = SocketAddrV6::new(
        Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb),
        5353,
        0,
        scope,
    );
    let result = UdpSocket::bind(source).and_then(|socket| socket.send_to(packet, destination));
    if let Err(err) = result {
        debug!("Wi-Fi IPv6 link-local mDNS announcement failed: {err}");
    }
}

#[cfg(target_os = "android")]
fn send_usb_ncm_mdns_packet(packet: &[u8], ncm: &UsbNcmNetworkInfo) {
    use std::{
        ffi::{c_int, c_void},
        mem,
        net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6, UdpSocket},
        os::fd::AsRawFd,
    };

    const IPPROTO_IP: c_int = 0;
    const IP_MULTICAST_IF: c_int = 32;
    const IPPROTO_IPV6: c_int = 41;
    const IPV6_MULTICAST_IF: c_int = 17;
    const IPV6_MULTICAST_HOPS: c_int = 18;
    const MDNS_PORT: u16 = 5353;

    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: c_int) -> c_int;
    }

    unsafe extern "C" {
        fn setsockopt(
            sockfd: c_int,
            level: c_int,
            optname: c_int,
            optval: *const c_void,
            optlen: u32,
        ) -> c_int;
    }

    if ncm.scope_id != 0 && ncm.addrs.iter().any(|ip| ip.is_ipv6()) {
        if let Ok(socket) = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)) {
            let fd = socket.as_raw_fd();
            // Bind directly to the untrusted TRANSPORT_USB network so Android netd fwmark
            // allows multicast egress on usb0/ncm0 (works on API 23+, including Quest 2 API 32).
            let bind_res = unsafe { android_setsocknetwork(ncm.net_handle, fd) };
            if bind_res != 0 {
                debug!("android_setsocknetwork failed for USB NCM IPv6 mDNS: {bind_res}");
            }
            let scope_id = ncm.scope_id;
            let hops: c_int = 255;
            unsafe {
                setsockopt(
                    fd,
                    IPPROTO_IPV6,
                    IPV6_MULTICAST_IF,
                    (&raw const scope_id).cast(),
                    mem::size_of::<u32>() as u32,
                );
                setsockopt(
                    fd,
                    IPPROTO_IPV6,
                    IPV6_MULTICAST_HOPS,
                    (&raw const hops).cast(),
                    mem::size_of::<c_int>() as u32,
                );
            }
            let dst = SocketAddrV6::new(
                Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb),
                MDNS_PORT,
                0,
                ncm.scope_id,
            );
            if let Err(e) = socket.send_to(packet, dst) {
                debug!("USB NCM IPv6 mDNS announce failed: {e}");
            }
        }
    }

    if let Some(IpAddr::V4(local_v4)) = ncm.addrs.iter().find(|ip| ip.is_ipv4()) {
        if let Ok(socket) = UdpSocket::bind((*local_v4, 0)) {
            let fd = socket.as_raw_fd();
            let bind_res = unsafe { android_setsocknetwork(ncm.net_handle, fd) };
            if bind_res != 0 {
                debug!("android_setsocknetwork failed for USB NCM IPv4 mDNS: {bind_res}");
            }
            let octets = local_v4.octets();
            unsafe {
                setsockopt(
                    fd,
                    IPPROTO_IP,
                    IP_MULTICAST_IF,
                    (&raw const octets).cast(),
                    mem::size_of::<[u8; 4]>() as u32,
                );
            }
            socket.set_multicast_ttl_v4(255).ok();
            let dst = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), MDNS_PORT);
            if let Err(e) = socket.send_to(packet, dst) {
                debug!("USB NCM IPv4 mDNS announce failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn decode_dns_name(packet: &[u8], offset: &mut usize) -> String {
        let mut labels = Vec::new();
        loop {
            let len = packet[*offset] as usize;
            *offset += 1;
            if len == 0 {
                break;
            }
            let label = std::str::from_utf8(&packet[*offset..*offset + len]).unwrap();
            labels.push(label.to_owned());
            *offset += len;
        }
        format!("{}.", labels.join("."))
    }

    #[test]
    fn test_stable_instance_name() {
        assert_eq!(stable_instance_name("1234.client.local."), "1234-client");
        assert_eq!(stable_instance_name("alvr-quest.local."), "alvr-quest");
        assert_eq!(stable_instance_name("..."), "alvr-client");
    }

    #[test]
    fn test_build_usb_ncm_mdns_response_wire_format() {
        let v6 = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x1234, 0x56ff, 0xfe78, 0x9abc);
        let v4 = Ipv4Addr::new(169, 254, 10, 20);
        let addrs = [IpAddr::V6(v6), IpAddr::V4(v4)];
        let packet = build_usb_ncm_mdns_response(
            "1234-client",
            "1234.client.local.",
            alvr_sockets::CLIENT_PORT,
            "21.0.0-dev17",
            &addrs,
            MDNS_TTL_SECS,
        );

        assert_eq!(u16::from_be_bytes([packet[0], packet[1]]), 0);
        assert_eq!(
            u16::from_be_bytes([packet[2], packet[3]]),
            DNS_FLAG_RESPONSE_AUTHORITATIVE
        );
        assert_eq!(u16::from_be_bytes([packet[4], packet[5]]), 0);
        assert_eq!(u16::from_be_bytes([packet[6], packet[7]]), 5);
        assert_eq!(u16::from_be_bytes([packet[8], packet[9]]), 0);
        assert_eq!(u16::from_be_bytes([packet[10], packet[11]]), 0);

        let mut offset = 12;
        let mut types = Vec::new();
        let mut txt_entries = Vec::new();
        let mut srv_port = 0u16;
        let mut parsed_v6 = None;
        let mut parsed_v4 = None;

        for _ in 0..5 {
            let name = decode_dns_name(&packet, &mut offset);
            let rr_type = u16::from_be_bytes([packet[offset], packet[offset + 1]]);
            let rr_class = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]);
            let ttl = u32::from_be_bytes([
                packet[offset + 4],
                packet[offset + 5],
                packet[offset + 6],
                packet[offset + 7],
            ]);
            let rdlen = u16::from_be_bytes([packet[offset + 8], packet[offset + 9]]) as usize;
            offset += 10;
            let rdata = &packet[offset..offset + rdlen];
            offset += rdlen;

            assert_eq!(ttl, MDNS_TTL_SECS);
            types.push(rr_type);

            match rr_type {
                DNS_TYPE_PTR => {
                    assert_eq!(name, alvr_sockets::MDNS_SERVICE_TYPE);
                    assert_eq!(rr_class, DNS_CLASS_IN);
                    let mut p = 0;
                    assert_eq!(
                        decode_dns_name(rdata, &mut p),
                        format!("1234-client.{}", alvr_sockets::MDNS_SERVICE_TYPE)
                    );
                }
                DNS_TYPE_SRV => {
                    assert_eq!(rr_class, DNS_CLASS_IN_CACHE_FLUSH);
                    srv_port = u16::from_be_bytes([rdata[4], rdata[5]]);
                    let mut p = 6;
                    assert_eq!(decode_dns_name(rdata, &mut p), "1234.client.local.");
                }
                DNS_TYPE_TXT => {
                    assert_eq!(rr_class, DNS_CLASS_IN_CACHE_FLUSH);
                    let mut p = 0;
                    while p < rdata.len() {
                        let len = rdata[p] as usize;
                        p += 1;
                        txt_entries
                            .push(std::str::from_utf8(&rdata[p..p + len]).unwrap().to_owned());
                        p += len;
                    }
                }
                DNS_TYPE_AAAA => {
                    assert_eq!(name, "1234.client.local.");
                    assert_eq!(rdata.len(), 16);
                    let octets: [u8; 16] = rdata.try_into().unwrap();
                    parsed_v6 = Some(Ipv6Addr::from(octets));
                }
                DNS_TYPE_A => {
                    assert_eq!(name, "1234.client.local.");
                    assert_eq!(rdata.len(), 4);
                    let octets: [u8; 4] = rdata.try_into().unwrap();
                    parsed_v4 = Some(Ipv4Addr::from(octets));
                }
                other => panic!("unexpected RR type: {other}"),
            }
        }

        assert_eq!(offset, packet.len());
        assert_eq!(
            types,
            vec![
                DNS_TYPE_PTR,
                DNS_TYPE_SRV,
                DNS_TYPE_TXT,
                DNS_TYPE_AAAA,
                DNS_TYPE_A
            ]
        );
        assert_eq!(srv_port, alvr_sockets::CLIENT_PORT);
        assert_eq!(
            txt_entries,
            vec![
                "device_id=1234.client.local.",
                "protocol=21.0.0-dev17",
                "ncm_addrs=fe80::1234:56ff:fe78:9abc,169.254.10.20",
            ]
        );
        assert_eq!(parsed_v6, Some(v6));
        assert_eq!(parsed_v4, Some(v4));

        // Verify TTL=0 goodbye packet sets TTL to 0 on every record
        let goodbye = build_usb_ncm_mdns_response(
            "1234-client",
            "1234.client.local.",
            alvr_sockets::CLIENT_PORT,
            "21.0.0-dev17",
            &addrs,
            0,
        );
        let mut g_offset = 12;
        for _ in 0..5 {
            let _ = decode_dns_name(&goodbye, &mut g_offset);
            let ttl = u32::from_be_bytes([
                goodbye[g_offset + 4],
                goodbye[g_offset + 5],
                goodbye[g_offset + 6],
                goodbye[g_offset + 7],
            ]);
            assert_eq!(ttl, 0);
            let rdlen = u16::from_be_bytes([goodbye[g_offset + 8], goodbye[g_offset + 9]]) as usize;
            g_offset += 10 + rdlen;
        }
        assert_eq!(g_offset, goodbye.len());
    }

    #[test]
    fn test_mdns_txt_transitions_for_usb_ncm_states() {
        use alvr_system_info::UsbNcmNetworkInfo;
        use std::time::Duration;

        let inactive_state = mdns_state_from_usb_ncm(&UsbNcmState::Inactive);
        assert!(!inactive_state.ncm_pending);
        assert!(inactive_state.ncm_addrs.is_empty());
        let inactive_txt =
            build_mdns_txt_properties("0630.client.local.", "21.0.0-dev17", &inactive_state);
        assert_eq!(
            inactive_txt,
            vec![
                (
                    alvr_sockets::MDNS_DEVICE_ID_KEY,
                    "0630.client.local.".to_owned()
                ),
                (alvr_sockets::MDNS_PROTOCOL_KEY, "21.0.0-dev17".to_owned()),
            ]
        );

        let pending_state = mdns_state_from_usb_ncm(&UsbNcmState::Pending {
            elapsed: Duration::from_millis(300),
            ncm_link_present: false,
        });
        assert!(pending_state.ncm_pending);
        assert!(pending_state.ncm_addrs.is_empty());
        assert_ne!(pending_state, inactive_state);
        let pending_txt =
            build_mdns_txt_properties("0630.client.local.", "21.0.0-dev17", &pending_state);
        assert_eq!(
            pending_txt,
            vec![
                (
                    alvr_sockets::MDNS_DEVICE_ID_KEY,
                    "0630.client.local.".to_owned()
                ),
                (alvr_sockets::MDNS_PROTOCOL_KEY, "21.0.0-dev17".to_owned()),
                (alvr_sockets::MDNS_USB_NCM_PENDING_KEY, "1".to_owned()),
            ]
        );

        let v6 = Ipv6Addr::new(0xfe80, 0, 0, 0, 0x1234, 0x56ff, 0xfe78, 0x9abc);
        let ready_state = mdns_state_from_usb_ncm(&UsbNcmState::Ready(UsbNcmNetworkInfo {
            net_handle: 99,
            interface_name: "usb0".to_owned(),
            scope_id: 7,
            addrs: vec![IpAddr::V6(v6)],
            bandwidth_kbps: Some(5_000_000),
        }));
        assert!(!ready_state.ncm_pending);
        assert_eq!(ready_state.ncm_addrs, vec![IpAddr::V6(v6)]);
        assert_ne!(ready_state, pending_state);
        let ready_txt =
            build_mdns_txt_properties("0630.client.local.", "21.0.0-dev17", &ready_state);
        assert_eq!(
            ready_txt,
            vec![
                (
                    alvr_sockets::MDNS_DEVICE_ID_KEY,
                    "0630.client.local.".to_owned()
                ),
                (alvr_sockets::MDNS_PROTOCOL_KEY, "21.0.0-dev17".to_owned()),
                (
                    alvr_sockets::MDNS_USB_NCM_ADDRS_KEY,
                    "fe80::1234:56ff:fe78:9abc".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn test_select_mdns_service_addrs_excludes_dummy0_link_local_and_usb0() {
        let dummy_ll = IpAddr::V6("fe80::6006:7fff:fefa:de43".parse().unwrap());
        let wlan_ll = IpAddr::V6("fe80::321:36d4:6411:c146".parse().unwrap());
        let usb_ll = IpAddr::V6("fe80::78ca:284d:434f:2b4".parse().unwrap());
        let wlan_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 31, 106));
        let wlan_ula_v6 = IpAddr::V6("fd12:3456:789a::42".parse().unwrap());
        let apipa_v4 = IpAddr::V4(Ipv4Addr::new(169, 254, 10, 20));
        let lo_v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let lo_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);

        let interfaces = vec![
            ("lo".to_owned(), lo_v4),
            ("lo".to_owned(), lo_v6),
            ("dummy0".to_owned(), dummy_ll),
            ("dummy0".to_owned(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))),
            (
                "rmnet_data0".to_owned(),
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)),
            ),
            ("wlan0".to_owned(), wlan_ll),
            ("wlan0".to_owned(), wlan_v4),
            ("wlan0".to_owned(), wlan_ula_v6),
            ("usb0".to_owned(), usb_ll),
            ("usb0".to_owned(), apipa_v4),
        ];

        let selected =
            select_mdns_service_addrs(&interfaces, Some("usb0"), &[usb_ll], Some(wlan_v4));
        assert_eq!(selected, vec![wlan_v4, wlan_ula_v6]);

        // When Wi-Fi is off and only dummy0/usb0 remain, mdns-sd gets no LAN addresses
        // (USB NCM continues announcing exclusively via send_usb_ncm_mdns_packet).
        let wifi_off = vec![("dummy0".to_owned(), dummy_ll), ("usb0".to_owned(), usb_ll)];
        assert!(
            select_mdns_service_addrs(&wifi_off, Some("usb0"), &[usb_ll], Some(usb_ll)).is_empty()
        );

        // Fallback to JNI WifiManager IPv4 works when getifaddrs returns nothing.
        assert_eq!(
            select_mdns_service_addrs(&[], Some("usb0"), &[usb_ll], Some(wlan_v4)),
            vec![wlan_v4]
        );
    }
}
