#[cfg(target_os = "android")]
pub mod android;

#[cfg(target_os = "android")]
pub use android::*;

use alvr_common::settings_schema::SettingsSchema;
use serde::{Deserialize, Serialize};
use std::{
    fmt::{Display, Formatter},
    net::IpAddr,
    time::Duration,
};

pub const USB_NCM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const USB_NCM_RECOVERY_COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbNcmNetworkInfo {
    pub net_handle: u64,
    pub interface_name: String,
    pub scope_id: u32,
    pub addrs: Vec<IpAddr>,
    pub bandwidth_kbps: Option<u32>,
}

impl UsbNcmNetworkInfo {
    /// Returns true only when the `TRANSPORT_USB` network has at least one usable address and,
    /// if any IPv6 link-local (`fe80::/10`) address is present, a non-zero `scope_id`.
    pub fn is_ready(&self) -> bool {
        if self.addrs.is_empty() {
            return false;
        }
        let has_ipv6_link_local = self.addrs.iter().any(|ip| match ip {
            IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
            IpAddr::V4(_) => false,
        });
        !has_ipv6_link_local || self.scope_id != 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UsbNcmState {
    Inactive,
    Pending {
        elapsed: Duration,
        ncm_link_present: bool,
    },
    Ready(UsbNcmNetworkInfo),
}

pub fn usb_speed_tier(bandwidth_kbps: Option<u32>) -> &'static str {
    match bandwidth_kbps {
        Some(bw) if bw > 480_000 => "USB3",
        Some(bw) if bw > 0 => "USB2",
        _ => "unknown",
    }
}

/// Evaluates the client USB NCM lifecycle state according to Meta Horizon OS Direct USB Networking:
/// - `TRANSPORT_USB` is `Ready` only when `addrs` is non-empty and IPv6 link-local has `scope_id != 0`.
/// - A partial `TRANSPORT_USB` link (empty `addrs` or missing `scope_id`) reports `Pending { ncm_link_present: true }`.
///   Such a wedged link is not allowed to hold the TCP listener closed forever: once `elapsed` reaches
///   `USB_NCM_REQUEST_TIMEOUT` (30s) it is treated like a missing network and given up to Wi-Fi.
/// - When no `TRANSPORT_USB` network exists yet, an active request stays `Pending` while a USB data
///   host is attached and `elapsed < USB_NCM_REQUEST_TIMEOUT` (30s).
/// - Once `elapsed >= USB_NCM_REQUEST_TIMEOUT`, returns `(Inactive, true)` so the caller drops the
///   auto-unregistered callback ref (and, for a wedged partial link, actively releases the request so
///   ConnectivityManager tears the degenerate network down).
pub fn evaluate_usb_ncm_state(
    network_info: Option<UsbNcmNetworkInfo>,
    request_elapsed: Option<Duration>,
    usb_attached: bool,
    usb_ncm_function_active: bool,
) -> (UsbNcmState, bool) {
    if let Some(info) = network_info {
        if info.is_ready() {
            return (UsbNcmState::Ready(info), false);
        }
        let Some(elapsed) = request_elapsed else {
            return (UsbNcmState::Inactive, false);
        };
        if elapsed >= USB_NCM_REQUEST_TIMEOUT {
            return (UsbNcmState::Inactive, true);
        }
        return (
            UsbNcmState::Pending {
                elapsed,
                ncm_link_present: true,
            },
            false,
        );
    }

    if let Some(elapsed) = request_elapsed {
        if elapsed >= USB_NCM_REQUEST_TIMEOUT {
            return (UsbNcmState::Inactive, true);
        }
        if usb_attached || usb_ncm_function_active {
            return (
                UsbNcmState::Pending {
                    elapsed,
                    ncm_link_present: usb_ncm_function_active,
                },
                false,
            );
        }
    }

    (UsbNcmState::Inactive, false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbNcmResumeAction {
    /// Callback is already registered and `TRANSPORT_USB` is still ready (brief sleep survival).
    KeepAlive,
    /// Callback exists but `TRANSPORT_USB` disappeared or degraded during deep sleep; unregister
    /// the stale callback and register a fresh 30s `TRANSPORT_USB` request.
    RefreshStaleCallback,
    /// No callback currently held; register a fresh 30s `TRANSPORT_USB` request.
    RegisterFresh,
}

/// Decides how `request_usb_ncm()` handles a `resume()` transition.
pub fn decide_usb_ncm_resume_action(
    has_callback: bool,
    network_info: Option<&UsbNcmNetworkInfo>,
) -> UsbNcmResumeAction {
    if !has_callback {
        UsbNcmResumeAction::RegisterFresh
    } else if network_info.is_some_and(UsbNcmNetworkInfo::is_ready) {
        UsbNcmResumeAction::KeepAlive
    } else {
        UsbNcmResumeAction::RefreshStaleCallback
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbNcmRecoveryAction {
    Skip,
    RefreshNetworkRequest,
}

/// Decides whether an abnormal USB NCM streaming disconnect should trigger a one-shot
/// `TRANSPORT_USB` network refresh. Rate-limited by `USB_NCM_RECOVERY_COOLDOWN` so a
/// persistently broken USB link still falls back to Wi-Fi without toggling endlessly.
pub fn decide_usb_ncm_recovery_action(
    resumed: bool,
    usb_attached: bool,
    network_ready: bool,
    last_recovery_elapsed: Option<Duration>,
) -> UsbNcmRecoveryAction {
    if !resumed || !usb_attached {
        return UsbNcmRecoveryAction::Skip;
    }

    if last_recovery_elapsed.is_some_and(|elapsed| elapsed < USB_NCM_RECOVERY_COOLDOWN) {
        return UsbNcmRecoveryAction::Skip;
    }

    let _ = network_ready;
    UsbNcmRecoveryAction::RefreshNetworkRequest
}

#[cfg(not(target_os = "android"))]
pub fn request_usb_ncm() {}

#[cfg(not(target_os = "android"))]
pub fn pause_usb_ncm() {}

#[cfg(not(target_os = "android"))]
pub fn release_usb_ncm() {}

#[cfg(not(target_os = "android"))]
pub fn notify_usb_ncm_transport_failure() {}

pub fn list_interface_addrs() -> Vec<(String, IpAddr)> {
    local_ip_address::list_afinet_netifas().unwrap_or_default()
}

#[cfg(not(target_os = "android"))]
pub fn usb_ncm_network_info() -> Option<UsbNcmNetworkInfo> {
    None
}

#[cfg(not(target_os = "android"))]
pub fn usb_ncm_state() -> UsbNcmState {
    UsbNcmState::Inactive
}

#[cfg(not(target_os = "android"))]
pub fn register_usb_ncm_nsd_service(
    _hostname: &str,
    _protocol_id: &str,
    _port: u16,
    _ncm_addrs: &[IpAddr],
) {
}

#[cfg(not(target_os = "android"))]
pub fn unregister_usb_ncm_nsd_service() {}

pub const PACKAGE_NAME_STORE: &str = "alvr.client";
pub const PACKAGE_NAME_GITHUB_DEV: &str = "alvr.client.novadev";
pub const PACKAGE_NAME_GITHUB_STABLE: &str = "alvr.client.stable";

// Platform of the device. It is used to match the VR runtime and enable features conditionally.
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Platform {
    Quest1,
    Quest2,
    Quest3,
    Quest3S,
    QuestPro,
    QuestUnknown,
    PicoNeo3,
    Pico4,
    Pico4Pro,
    Pico4Enterprise,
    Pico4Ultra,
    PicoG3,
    PicoUnknown,
    Focus3,
    FocusVision,
    XRElite,
    ViveUnknown,
    Yvr,
    PlayForDreamMR,
    SamsungGalaxyXR,
    AndroidUnknown,
    VisionOSHeadset,
    WindowsPc,
    LinuxPc,
    Macos,
    Unknown,
}

impl Platform {
    pub const fn is_quest(&self) -> bool {
        matches!(
            self,
            Self::Quest1
                | Self::Quest2
                | Self::Quest3
                | Self::Quest3S
                | Self::QuestPro
                | Self::QuestUnknown
        )
    }

    pub const fn is_pico(&self) -> bool {
        matches!(
            self,
            Self::PicoG3
                | Self::PicoNeo3
                | Self::Pico4
                | Self::Pico4Pro
                | Self::Pico4Enterprise
                | Self::Pico4Ultra
                | Self::PicoUnknown
        )
    }

    pub const fn is_vive(&self) -> bool {
        matches!(
            self,
            Self::Focus3 | Self::FocusVision | Self::XRElite | Self::ViveUnknown
        )
    }

    pub const fn is_yvr(&self) -> bool {
        matches!(self, Self::Yvr | Self::PlayForDreamMR)
    }
}

impl Display for Platform {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Quest1 => "Quest 1",
            Self::Quest2 => "Quest 2",
            Self::Quest3 => "Quest 3",
            Self::Quest3S => "Quest 3S",
            Self::QuestPro => "Quest Pro",
            Self::QuestUnknown => "Quest (unknown)",
            Self::PicoNeo3 => "Pico Neo 3",
            Self::Pico4 => "Pico 4",
            Self::Pico4Pro => "Pico 4 Pro",
            Self::Pico4Enterprise => "Pico 4 Enterprise",
            Self::Pico4Ultra => "Pico 4 Ultra",
            Self::PicoG3 => "Pico G3",
            Self::PicoUnknown => "Pico (unknown)",
            Self::Focus3 => "VIVE Focus 3",
            Self::FocusVision => "VIVE Focus Vision",
            Self::XRElite => "VIVE XR Elite",
            Self::ViveUnknown => "HTC VIVE (unknown)",
            Self::Yvr => "YVR",
            Self::PlayForDreamMR => "Play For Dream MR",
            Self::SamsungGalaxyXR => "Samsung Galaxy XR",
            Self::AndroidUnknown => "Android (unknown)",
            Self::VisionOSHeadset => "visionOS Headset",
            Self::WindowsPc => "Windows PC",
            Self::LinuxPc => "Linux PC",
            Self::Macos => "macOS",
            Self::Unknown => "Unknown",
        };
        write!(f, "{name}")
    }
}

#[cfg_attr(not(target_os = "android"), expect(unused_variables))]
pub fn platform(runtime_name: Option<String>, runtime_version: Option<u64>) -> Platform {
    #[cfg(target_os = "android")]
    {
        let manufacturer = android::manufacturer_name();
        let model = android::model_name();
        let device = android::device_name();
        let product = android::product_name();

        // TODO: Better Android XR heuristic
        // (Maybe check runtime json for /system/lib64/libopenxr.google.so?)

        alvr_common::info!(
            "manufacturer: {manufacturer}, model: {model}, device: {device}, product: {product}, \
            runtime_name: {runtime_name:?}, runtime_version: {runtime_version:?}",
        );

        match (
            manufacturer.as_str(),
            model.as_str(),
            device.as_str(),
            product.as_str(),
        ) {
            ("Oculus", _, "monterey", _) => Platform::Quest1,
            ("Oculus", _, "hollywood", _) => Platform::Quest2,
            ("Oculus", _, "eureka", _) => Platform::Quest3,
            ("Oculus", _, "panther", _) => Platform::Quest3S,
            ("Oculus", _, "seacliff", _) => Platform::QuestPro,
            ("Oculus", _, _, _) => Platform::QuestUnknown,
            ("Pico", "Pico Neo 3" | "Pico Neo3 Link", _, _) => Platform::PicoNeo3,
            ("Pico", _, _, "PICO 4 Pro") => Platform::Pico4Pro,
            ("Pico", _, _, "PICO 4 Enterprise") => Platform::Pico4Enterprise,
            ("Pico", _, _, "PICO 4") => Platform::Pico4,
            ("Pico", _, _, "PICO 4 Ultra") => Platform::Pico4Ultra,
            ("Pico", _, _, "PICO G3") => Platform::PicoG3,
            ("Pico", _, _, _) => Platform::PicoUnknown,
            ("HTC", "VIVE Focus 3", _, _) => Platform::Focus3,
            ("HTC", "VIVE Focus Vision", _, _) => Platform::FocusVision,
            ("HTC", "VIVE XR Series", _, _) => Platform::XRElite,
            ("HTC", _, _, _) => Platform::ViveUnknown,
            ("YVR", _, _, _) => Platform::Yvr,
            ("Play For Dream", _, _, _) => Platform::PlayForDreamMR,
            ("samsung", _, "xrvst2", _) => Platform::SamsungGalaxyXR,
            _ => Platform::AndroidUnknown,
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        match std::env::consts::OS {
            "visionos" => Platform::VisionOSHeadset,
            "windows" => Platform::WindowsPc,
            "linux" => Platform::LinuxPc,
            "macos" => Platform::Macos,
            _ => Platform::Unknown,
        }
    }
}

#[cfg(not(target_os = "android"))]
pub fn local_ip() -> std::net::IpAddr {
    use std::net::{IpAddr, Ipv4Addr};

    local_ip_address::local_ip().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

#[cfg(not(target_os = "android"))]
pub fn init_system_language() -> alvr_common::Language {
    alvr_common::i18n::language()
}

#[derive(SettingsSchema, Serialize, Deserialize, Clone)]
pub enum ClientFlavor {
    Store,
    Github,
    Custom(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn sample_info(
        addrs: Vec<IpAddr>,
        scope_id: u32,
        bandwidth_kbps: Option<u32>,
    ) -> UsbNcmNetworkInfo {
        UsbNcmNetworkInfo {
            net_handle: 42,
            interface_name: "usb0".to_owned(),
            scope_id,
            addrs,
            bandwidth_kbps,
        }
    }

    #[test]
    fn test_usb_ncm_ready_requires_addrs_and_ipv6_scope_id() {
        let link_local = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 1, 2, 3, 4));
        let ipv4 = IpAddr::V4(Ipv4Addr::new(169, 254, 1, 2));

        assert!(!sample_info(vec![], 5, None).is_ready());
        assert!(!sample_info(vec![link_local], 0, None).is_ready());
        assert!(!sample_info(vec![ipv4, link_local], 0, None).is_ready());
        assert!(sample_info(vec![link_local], 7, Some(5_000_000)).is_ready());
        assert!(sample_info(vec![ipv4], 0, Some(480_000)).is_ready());
    }

    #[test]
    fn test_evaluate_usb_ncm_state_transitions_and_timeout() {
        let link_local = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd));

        // Wireless / wall charger: active request but no USB data host -> Inactive immediately.
        assert_eq!(
            evaluate_usb_ncm_state(None, Some(Duration::from_secs(1)), false, false),
            (UsbNcmState::Inactive, false)
        );

        // USB data host attached, no TRANSPORT_USB yet -> Pending.
        assert_eq!(
            evaluate_usb_ncm_state(None, Some(Duration::from_millis(500)), true, false),
            (
                UsbNcmState::Pending {
                    elapsed: Duration::from_millis(500),
                    ncm_link_present: false,
                },
                false
            )
        );

        // USB NCM gadget active before ConnectivityManager exposes addrs -> Pending with link present.
        assert_eq!(
            evaluate_usb_ncm_state(None, Some(Duration::from_secs(2)), true, true),
            (
                UsbNcmState::Pending {
                    elapsed: Duration::from_secs(2),
                    ncm_link_present: true,
                },
                false
            )
        );

        // Partial TRANSPORT_USB (link-local IPv6 without scope_id yet) -> Pending with link present.
        let partial = sample_info(vec![link_local], 0, None);
        assert_eq!(
            evaluate_usb_ncm_state(
                Some(partial.clone()),
                Some(Duration::from_secs(3)),
                true,
                true
            ),
            (
                UsbNcmState::Pending {
                    elapsed: Duration::from_secs(3),
                    ncm_link_present: true,
                },
                false
            )
        );

        // Full TRANSPORT_USB with valid scope_id -> Ready.
        let ready = sample_info(vec![link_local], 9, Some(5_000_000));
        assert_eq!(
            evaluate_usb_ncm_state(
                Some(ready.clone()),
                Some(Duration::from_secs(4)),
                true,
                true
            ),
            (UsbNcmState::Ready(ready), false)
        );

        // Partial TRANSPORT_USB older than the 30s window -> give up to Wi-Fi (clear callback ref),
        // instead of staying Pending forever and holding the client TCP listener closed.
        assert_eq!(
            evaluate_usb_ncm_state(Some(partial), Some(USB_NCM_REQUEST_TIMEOUT), true, true),
            (UsbNcmState::Inactive, true)
        );

        // Partial link inside the window still reports Pending.
        assert_eq!(
            evaluate_usb_ncm_state(
                Some(sample_info(vec![link_local], 0, None)),
                Some(USB_NCM_REQUEST_TIMEOUT - Duration::from_secs(1)),
                true,
                true
            ),
            (
                UsbNcmState::Pending {
                    elapsed: USB_NCM_REQUEST_TIMEOUT - Duration::from_secs(1),
                    ncm_link_present: true,
                },
                false
            )
        );

        // 30s Meta onUnavailable timeout -> Inactive + clear stale callback without unregistering.
        assert_eq!(
            evaluate_usb_ncm_state(None, Some(USB_NCM_REQUEST_TIMEOUT), true, false),
            (UsbNcmState::Inactive, true)
        );

        // After callback cleared (request_elapsed = None) and still no TRANSPORT_USB -> Inactive.
        assert_eq!(
            evaluate_usb_ncm_state(None, None, true, false),
            (UsbNcmState::Inactive, false)
        );
        assert_eq!(
            evaluate_usb_ncm_state(
                Some(sample_info(vec![link_local], 0, None)),
                None,
                true,
                true
            ),
            (UsbNcmState::Inactive, false)
        );
    }

    #[test]
    fn test_usb_speed_tier() {
        assert_eq!(usb_speed_tier(Some(5_000_000)), "USB3");
        assert_eq!(usb_speed_tier(Some(480_000)), "USB2");
        assert_eq!(usb_speed_tier(Some(0)), "unknown");
        assert_eq!(usb_speed_tier(None), "unknown");
    }

    #[test]
    fn test_decide_usb_ncm_resume_action_sleep_keep_alive_vs_deep_sleep_refresh() {
        let link_local = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0xaa, 0xbb, 0xcc, 0xdd));
        let ready = sample_info(vec![link_local], 9, Some(5_000_000));
        let partial = sample_info(vec![link_local], 0, None);

        // First resume or after app exit / 30s expiry: no callback -> register fresh.
        assert_eq!(
            decide_usb_ncm_resume_action(false, None),
            UsbNcmResumeAction::RegisterFresh
        );
        assert_eq!(
            decide_usb_ncm_resume_action(false, Some(&ready)),
            UsbNcmResumeAction::RegisterFresh
        );

        // Brief sleep survival: callback still held and TRANSPORT_USB still ready -> keep alive.
        assert_eq!(
            decide_usb_ncm_resume_action(true, Some(&ready)),
            UsbNcmResumeAction::KeepAlive
        );

        // Deep sleep / revoked TRANSPORT_USB: callback held but network gone or not ready -> refresh.
        assert_eq!(
            decide_usb_ncm_resume_action(true, None),
            UsbNcmResumeAction::RefreshStaleCallback
        );
        assert_eq!(
            decide_usb_ncm_resume_action(true, Some(&partial)),
            UsbNcmResumeAction::RefreshStaleCallback
        );
    }

    #[test]
    fn test_decide_usb_ncm_recovery_action_rate_limiting_and_guards() {
        // Paused or unplugged -> never toggle USB NCM.
        assert_eq!(
            decide_usb_ncm_recovery_action(false, true, true, None),
            UsbNcmRecoveryAction::Skip
        );
        assert_eq!(
            decide_usb_ncm_recovery_action(true, false, true, None),
            UsbNcmRecoveryAction::Skip
        );

        // First abnormal wired disconnect while resumed + USB attached -> refresh even if OS still reports Ready.
        assert_eq!(
            decide_usb_ncm_recovery_action(true, true, true, None),
            UsbNcmRecoveryAction::RefreshNetworkRequest
        );
        assert_eq!(
            decide_usb_ncm_recovery_action(true, true, false, None),
            UsbNcmRecoveryAction::RefreshNetworkRequest
        );

        // Inside cooldown window -> skip so client converges to Wi-Fi without toggling endlessly.
        assert_eq!(
            decide_usb_ncm_recovery_action(
                true,
                true,
                true,
                Some(USB_NCM_RECOVERY_COOLDOWN - Duration::from_secs(1))
            ),
            UsbNcmRecoveryAction::Skip
        );

        // After cooldown expires -> allow another recovery attempt.
        assert_eq!(
            decide_usb_ncm_recovery_action(true, true, true, Some(USB_NCM_RECOVERY_COOLDOWN)),
            UsbNcmRecoveryAction::RefreshNetworkRequest
        );
    }
}
