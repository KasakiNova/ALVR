use crate::{
    ConnectionContext, FILESYSTEM_LAYOUT, SESSION_MANAGER, ServerCoreEvent,
    ServerNegotiatedStreamingConfig,
    bitrate::BitrateManager,
    input_mapping::ButtonMappingManager,
    sockets::{
        DiscoveredClient, DiscoveredEndpoint, HostUsbNcmSnapshot, WelcomeSocket,
        query_host_usb_ncm_adapters,
    },
    statistics::StatisticsManager,
    tracking::{self, TrackingManager},
};
use alvr_adb::{ConnectionState as AdbConnectionState, WiredConnection, WiredConnectionStatus};
#[cfg(feature = "slice-stream-gpl")]
use alvr_common::ViewParams;
use alvr_common::{
    AlvrFoveatedEncodingParams, AnyhowToCon, BUTTON_INFO, CONTROLLER_PROFILE_INFO, ConResult,
    ConnectionError, ConnectionState, HAND_LEFT_ID, HAND_RIGHT_ID, LifecycleState,
    QUEST_CONTROLLER_PROFILE_PATH, RelaxedAtomic, con_bail, dbg_connection, debug, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::{Condvar, Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use alvr_events::{AdbEvent, ButtonEvent, EventType};
use alvr_packets::{
    AUDIO, BatteryInfo, CONTROL, ClientConnectionResult, ClientConnectionsAction,
    ClientControlPacket, ClientNegotiatedStreamingConfig, ClientStatistics, HAPTICS,
    NegotiatedStreamingConfigExt, RealTimeConfig, STATISTICS, ServerControlPacket,
    StreamConfigPacket, TRACKING, VIDEO, VideoPacketHeader,
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_packets::{VIDEO_SLICE_STREAM_ID_BASE, VIDEO_SLICE_TELEMETRY_STREAM_ID};
use alvr_session::{
    AlvrFfrConfig, BodyTrackingSinkConfig, CodecType, ControllersEmulationMode,
    FoveatedEncodingAlgorithm, FrameSize, H264Profile, Settings, SocketTransport,
    SteamvrHmdInitConfig,
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_session::{SliceStreamAssemblyPolicy, SliceStreamLayoutMode};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{
    DEFAULT_URGENT_BITRATE_COOLDOWN_US, MAX_SLICES, SLICE_CONTROL_MAGIC, SLICE_PROTOCOL_VERSION,
    SliceAssemblyPolicy, SliceClientFrameMetrics, SliceColorSpace, SliceControlMessage,
    SliceFrameMeta, SliceFrameTelemetry, SliceLayoutMode, SlicePlanRequest, SlicePlanner,
    SliceStreamConfig, SliceTelemetryJoiner, SliceVideoPacketHeader, TelemetryConfig,
    active_mask_for_count,
    layout::{DEFAULT_MAX_ENCODED_DIM, DEFAULT_MIN_ENCODED_DIM},
    protocol::{
        LAYOUT_FLAG_HORIZONTAL_STRIPS, LAYOUT_FLAG_SPLIT_EYE, LAYOUT_FLAG_TILE_GRID_2D,
        SliceViewParams,
    },
};
use alvr_sockets::{
    CLIENT_PORT, HandshakeConnection, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType,
    SocketConnection, SocketConnectionConfig, WIRED_CLIENT_HOSTNAME,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    process::Command,
    sync::{Arc, mpsc::RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const RETRY_CONNECT_MIN_INTERVAL: Duration = Duration::from_secs(1);
// Per Meta Horizon OS Direct USB Networking docs, ConnectivityManager.requestNetwork(TRANSPORT_USB)
// drops pending requests after 30s (`onUnavailable`). Hold Wi-Fi fallback for that full window
// whenever a Quest explicitly advertises `ncm_pending=1`.
const USB_NCM_CLIENT_PENDING_GRACE: Duration = Duration::from_secs(30);
// When the host OS reports a present USB NCM adapter, or a client advertises `ncm_addrs` / an NCM
// endpoint failed transiently during IPv6 DAD, defer Wi-Fi fallback while link-local addressing
// and mDNS resolution settle.
const USB_NCM_HOST_ADAPTER_GRACE: Duration = Duration::from_secs(12);
const USB_NCM_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);
const USB_NCM_ERR_LOG_INTERVAL: Duration = Duration::from_secs(5);
const USB_NCM_REFRESH_FAILURE_THRESHOLD: u32 = 3;
const USB_NCM_REFRESH_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsbNcmWaitReason {
    ClientPending,
    HostBringingUp,
}

impl UsbNcmWaitReason {
    fn grace_duration(self) -> Duration {
        match self {
            Self::ClientPending => USB_NCM_CLIENT_PENDING_GRACE,
            Self::HostBringingUp => USB_NCM_HOST_ADAPTER_GRACE,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::ClientPending => "client USB NCM initialization / Horizon OS consent",
            Self::HostBringingUp => "host USB NCM adapter bring-up / link-local resolution",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UsbNcmSignals {
    client_usb_ncm_pending: bool,
    client_advertises_usb_ncm: bool,
    host_usb_ncm_present: bool,
    host_usb_ncm_up: bool,
    has_usb_ncm_endpoints: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WirelessDeferDecision {
    AllowWireless,
    DeferWireless {
        reason: UsbNcmWaitReason,
        started_wait: bool,
    },
    TimedOutFallback {
        reason: UsbNcmWaitReason,
        waited: Duration,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsbNcmArbiterState {
    Idle,
    Waiting {
        started_at: Instant,
        deadline: Instant,
        reason: UsbNcmWaitReason,
    },
    TimedOut {
        reason: UsbNcmWaitReason,
    },
}

struct UsbNcmArbiter {
    state: UsbNcmArbiterState,
    prev_signals: UsbNcmSignals,
}

impl Default for UsbNcmArbiter {
    fn default() -> Self {
        Self {
            state: UsbNcmArbiterState::Idle,
            prev_signals: UsbNcmSignals::default(),
        }
    }
}

impl UsbNcmArbiter {
    fn reset(&mut self) {
        self.state = UsbNcmArbiterState::Idle;
        self.prev_signals = UsbNcmSignals::default();
    }

    fn evaluate(&mut self, now: Instant, signals: UsbNcmSignals) -> WirelessDeferDecision {
        let prev = self.prev_signals;
        self.prev_signals = signals;

        let host_rising = !prev.host_usb_ncm_present && signals.host_usb_ncm_present;
        let host_up_rising = !prev.host_usb_ncm_up && signals.host_usb_ncm_up;
        let client_pending_rising = !prev.client_usb_ncm_pending && signals.client_usb_ncm_pending;
        let advertises_rising =
            !prev.client_advertises_usb_ncm && signals.client_advertises_usb_ncm;
        let endpoints_rising = !prev.has_usb_ncm_endpoints && signals.has_usb_ncm_endpoints;
        let any_wake_rising = host_rising
            || host_up_rising
            || client_pending_rising
            || advertises_rising
            || endpoints_rising;

        let desired_reason = if signals.client_usb_ncm_pending {
            Some(UsbNcmWaitReason::ClientPending)
        } else if signals.client_advertises_usb_ncm
            || signals.host_usb_ncm_present
            || signals.host_usb_ncm_up
            || signals.has_usb_ncm_endpoints
        {
            Some(UsbNcmWaitReason::HostBringingUp)
        } else {
            None
        };

        let Some(reason) = desired_reason else {
            self.state = UsbNcmArbiterState::Idle;
            return WirelessDeferDecision::AllowWireless;
        };

        match self.state {
            UsbNcmArbiterState::Idle => {
                self.state = UsbNcmArbiterState::Waiting {
                    started_at: now,
                    deadline: now + reason.grace_duration(),
                    reason,
                };
                WirelessDeferDecision::DeferWireless {
                    reason,
                    started_wait: true,
                }
            }
            UsbNcmArbiterState::Waiting {
                started_at,
                mut deadline,
                reason: prev_reason,
            } => {
                if client_pending_rising
                    || (prev_reason == UsbNcmWaitReason::HostBringingUp
                        && reason == UsbNcmWaitReason::ClientPending)
                {
                    deadline = deadline.max(now + reason.grace_duration());
                } else if prev_reason == UsbNcmWaitReason::ClientPending
                    && reason == UsbNcmWaitReason::HostBringingUp
                {
                    // Client finished Horizon OS consent and brought up USB NCM; give the host
                    // OS a full adapter bring-up window to enumerate UsbNcm and resolve mDNS.
                    deadline = deadline.max(now + USB_NCM_HOST_ADAPTER_GRACE);
                }

                if now >= deadline {
                    self.state = UsbNcmArbiterState::TimedOut { reason };
                    WirelessDeferDecision::TimedOutFallback {
                        reason,
                        waited: now.saturating_duration_since(started_at),
                    }
                } else {
                    self.state = UsbNcmArbiterState::Waiting {
                        started_at,
                        deadline,
                        reason,
                    };
                    WirelessDeferDecision::DeferWireless {
                        reason,
                        started_wait: false,
                    }
                }
            }
            UsbNcmArbiterState::TimedOut {
                reason: timed_out_reason,
            } => {
                if any_wake_rising
                    || (timed_out_reason == UsbNcmWaitReason::HostBringingUp
                        && reason == UsbNcmWaitReason::ClientPending)
                {
                    self.state = UsbNcmArbiterState::Waiting {
                        started_at: now,
                        deadline: now + reason.grace_duration(),
                        reason,
                    };
                    WirelessDeferDecision::DeferWireless {
                        reason,
                        started_wait: true,
                    }
                } else {
                    WirelessDeferDecision::AllowWireless
                }
            }
        }
    }
}

fn filter_wireless_candidate_endpoints(
    endpoints: Vec<DiscoveredEndpoint>,
    enable_usb_ncm: bool,
    wired_enabled: bool,
) -> Vec<DiscoveredEndpoint> {
    endpoints
        .into_iter()
        .filter(|ep| {
            if wired_enabled {
                !ep.is_usb_ncm
            } else {
                enable_usb_ncm || !ep.is_usb_ncm
            }
        })
        .collect()
}
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
pub const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const REAL_TIME_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream

pub struct VideoPacket {
    pub header: VideoPacketHeader,
    pub payload: Vec<u8>,
}

#[cfg(feature = "slice-stream-gpl")]
pub struct SliceVideoPacket {
    pub header: SliceVideoPacketHeader,
    pub global_view_params: [ViewParams; 2],
    pub foveation_center_shifts: Option<[[f32; 2]; 2]>,
    pub payload: Vec<u8>,
}

#[cfg(feature = "slice-stream-gpl")]
fn to_slice_view_params(vp: &ViewParams) -> SliceViewParams {
    SliceViewParams {
        orientation: vp.pose.orientation.to_array(),
        position: vp.pose.position.to_array(),
        fov: [vp.fov.left, vp.fov.right, vp.fov.up, vp.fov.down],
    }
}

#[cfg(feature = "slice-stream-gpl")]
fn negotiate_slice_stream_config(
    settings: &Settings,
    streaming_caps: &alvr_packets::VideoStreamingCapabilities,
    transcoding_view_resolution: UVec2,
    foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    nonlinear_foveation: bool,
    codec: CodecType,
    enable_hdr: bool,
) -> Option<SliceStreamConfig> {
    let Switch::Enabled(slice_settings) = &settings.video.slice_stream else {
        info!("[slice-stream] Disabled by server settings; using stock single-stream video");
        return None;
    };

    let client_caps = match streaming_caps.ext() {
        Ok(ext) => match ext.slice_stream {
            Some(caps) => caps,
            None => {
                info!(
                    "[slice-stream] Disabled: client did not advertise slice_stream capabilities; falling back to single-stream"
                );
                return None;
            }
        },
        Err(e) => {
            warn!(
                "[slice-stream] Disabled: failed to parse client capabilities ext_str ({e}); falling back to single-stream"
            );
            return None;
        }
    };

    if client_caps.protocol_version != SLICE_PROTOCOL_VERSION {
        warn!(
            "[slice-stream] Disabled: protocol version mismatch (client={}, server={})",
            client_caps.protocol_version, SLICE_PROTOCOL_VERSION
        );
        return None;
    }

    let max_codec_decoders = match codec {
        CodecType::AV1 => client_caps.max_concurrent_av1_decoders,
        CodecType::H264 | CodecType::Hevc => client_caps.max_concurrent_decoders,
    };
    let max_slices = max_codec_decoders
        .min(client_caps.max_slices)
        .min(MAX_SLICES as u8);
    if max_slices < 2 {
        warn!(
            "[slice-stream] Disabled: client supports only {max_codec_decoders} concurrent decoder(s) for {codec:?} (max_slices={}); falling back to single-stream",
            client_caps.max_slices
        );
        return None;
    }

    let eye_res = foveated_encoding.map_or(transcoding_view_resolution, |f| {
        UVec2::from_array(f.encoded_view_resolution)
    });
    let frame_width = eye_res.x * 2;
    let frame_height = eye_res.y;

    let align_px = match codec {
        CodecType::H264 => 16,
        CodecType::Hevc => 32,
        CodecType::AV1 => 64,
    };

    let desired_slices = slice_settings.slice_count.clamp(2, max_slices);
    let flags = client_caps.supported_layouts;
    let supports_split_eye = (flags & LAYOUT_FLAG_SPLIT_EYE) != 0;
    let supports_h_strips = (flags & LAYOUT_FLAG_HORIZONTAL_STRIPS) != 0;
    let supports_grid = (flags & LAYOUT_FLAG_TILE_GRID_2D) != 0;

    let (mode, cols, rows) = match slice_settings.layout_mode {
        SliceStreamLayoutMode::EyeSplit2 if supports_split_eye => {
            (SliceLayoutMode::EyeSplit2, 1, 1)
        }
        SliceStreamLayoutMode::FullFrameHorizontalStrips if supports_h_strips => (
            SliceLayoutMode::FullFrameHorizontalStrips,
            1,
            desired_slices,
        ),
        SliceStreamLayoutMode::PerEyeHorizontalStrips if supports_h_strips => {
            let rows_per_eye = (desired_slices / 2).max(1);
            if rows_per_eye <= 1 && supports_split_eye {
                (SliceLayoutMode::EyeSplit2, 1, 1)
            } else {
                (SliceLayoutMode::PerEyeHorizontalStrips, 1, rows_per_eye)
            }
        }
        SliceStreamLayoutMode::PerEyeTileGrid if supports_grid => {
            let per_eye = (desired_slices / 2).max(1);
            if per_eye >= 4 {
                (SliceLayoutMode::PerEyeTileGrid, 2, 2)
            } else if per_eye >= 2 {
                (SliceLayoutMode::PerEyeTileGrid, 1, 2)
            } else {
                (SliceLayoutMode::EyeSplit2, 1, 1)
            }
        }
        requested => {
            if supports_split_eye {
                warn!(
                    "[slice-stream] Client does not support layout {:?} (flags=0x{flags:x}); falling back to EyeSplit2",
                    requested
                );
                (SliceLayoutMode::EyeSplit2, 1, 1)
            } else if supports_h_strips {
                warn!(
                    "[slice-stream] Client does not support layout {:?} (flags=0x{flags:x}); falling back to FullFrameHorizontalStrips",
                    requested
                );
                (
                    SliceLayoutMode::FullFrameHorizontalStrips,
                    1,
                    desired_slices,
                )
            } else {
                warn!(
                    "[slice-stream] Disabled: client advertised no compatible slice layouts (flags=0x{flags:x})"
                );
                return None;
            }
        }
    };

    let overlap_px =
        if client_caps.supports_overlap_feathering && !matches!(mode, SliceLayoutMode::EyeSplit2) {
            slice_settings.overlap_px
        } else {
            0
        };
    let feather_px = if client_caps.supports_overlap_feathering {
        slice_settings.feather_px.min(overlap_px)
    } else {
        0
    };

    let plan_req = SlicePlanRequest {
        frame_width,
        frame_height,
        mode,
        cols,
        rows,
        align_px,
        overlap_px,
        min_encoded_width: DEFAULT_MIN_ENCODED_DIM,
        min_encoded_height: DEFAULT_MIN_ENCODED_DIM,
        max_encoded_width: DEFAULT_MAX_ENCODED_DIM,
        max_encoded_height: DEFAULT_MAX_ENCODED_DIM,
    };

    let slices = match SlicePlanner::plan(&plan_req) {
        Ok(slices) => slices,
        Err(e) => {
            warn!(
                "[slice-stream] Disabled: layout planning failed ({e}); falling back to single-stream"
            );
            return None;
        }
    };

    let color_space = if enable_hdr {
        SliceColorSpace::Bt2020PqFull
    } else {
        SliceColorSpace::Bt709Full
    };
    // Carried-over slices can have been encoded with a different gaze mapping.
    let assembly_policy = match slice_settings.assembly_policy {
        SliceStreamAssemblyPolicy::PartialCarryover if !nonlinear_foveation => {
            SliceAssemblyPolicy::PartialCarryover
        }
        _ => SliceAssemblyPolicy::StrictAtomic,
    };

    let cfg = SliceStreamConfig {
        protocol_version: SLICE_PROTOCOL_VERSION,
        stream_id_base: VIDEO_SLICE_STREAM_ID_BASE,
        slice_count: slices.len() as u8,
        color_space,
        feather_px,
        assembly_policy,
        slices,
    };

    if let Err(e) = cfg.validate() {
        warn!("[slice-stream] Disabled: invalid negotiated config ({e})");
        return None;
    }

    info!(
        "[slice-stream] Negotiated {} slices (mode={:?}, frame={}x{}, align={}px, overlap={}px, feather={}px, codec={:?}, stream_ids={}..{})",
        cfg.slice_count,
        mode,
        frame_width,
        frame_height,
        align_px,
        overlap_px,
        feather_px,
        codec,
        cfg.stream_id_base,
        cfg.stream_id_base + u16::from(cfg.slice_count)
    );

    Some(cfg)
}

fn align32(value: f32) -> u32 {
    ((value / 32.).floor() * 32.) as u32
}

struct StreamingGuard(Arc<RelaxedAtomic>);

impl Drop for StreamingGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn negotiate_foveated_encoding(
    settings: &Settings,
    capabilities: &alvr_packets::VideoStreamingCapabilities,
    view_resolution: UVec2,
    supports_nonlinear_foveation: bool,
) -> (Option<AlvrFoveatedEncodingParams>, bool) {
    let Some(config) = settings.video.foveated_encoding.as_option() else {
        return (None, false);
    };
    if !capabilities.foveated_encoding && !config.force_enable {
        warn!("Foveated encoding is not supported by the client.");
        return (None, false);
    }

    let fallback;
    let ffr = match &config.algorithm {
        FoveatedEncodingAlgorithm::AlvrFfr(config) => config,
        FoveatedEncodingAlgorithm::Nonlinear(config) => {
            if supports_nonlinear_foveation
                && capabilities.ext().is_ok_and(|ext| ext.nonlinear_foveation)
            {
                let source = view_resolution.to_array();
                let encoded_view_resolution = std::array::from_fn(|axis| {
                    alvr_slice_stream::foveation::encoded_extent(
                        source[axis],
                        config.encoded_scale[axis],
                    )
                });
                let center = config.center_shift.map(|value| value.clamp(-1.0, 1.0));
                return (
                    Some(AlvrFoveatedEncodingParams {
                        encoded_view_resolution,
                        view_ratio: std::array::from_fn(|axis| {
                            encoded_view_resolution[axis] as f32 / source[axis] as f32
                        }),
                        center_size: [0.0; 2],
                        center_shifts: [center, [-center[0], center[1]]],
                        edge_ratio: [1.0; 2],
                    }),
                    true,
                );
            }
            warn!(
                "Experimental nonlinear foveation is unavailable for this connection. Using ALVR FFR."
            );
            fallback = AlvrFfrConfig::default();
            &fallback
        }
    };

    let mut params = AlvrFoveatedEncodingParams {
        edge_ratio: ffr.edge_ratio,
        ..Default::default()
    };
    for (axis, resolution) in view_resolution.to_array().into_iter().enumerate() {
        let resolution = resolution as f32;
        let edge_ratio = ffr.edge_ratio[axis];
        let edge_size = resolution - ffr.center_size[axis] * resolution;

        // Preserve the existing C++ encoder's operation order and double intermediates.
        let center_size = (1.0
            - (edge_size as f64 / (edge_ratio as f64 * 2.0)).ceil()
                * (edge_ratio as f64 * 2.0)
                / resolution as f64) as f32;
        let edge_size = resolution - center_size * resolution;
        let center_shift = align_foveation_center_shift(ffr.center_shift[axis], edge_size, edge_ratio);
        let scale = (center_size as f64 + (1.0 - center_size as f64) / edge_ratio as f64) as f32;
        let optimized_resolution = scale * resolution;
        let encoded_resolution = (optimized_resolution / 32.0).ceil() as u32 * 32;

        params.encoded_view_resolution[axis] = encoded_resolution;
        params.view_ratio[axis] = optimized_resolution / encoded_resolution as f32;
        params.center_size[axis] = center_size;
        params.center_shifts[0][axis] = center_shift;
        params.center_shifts[1][axis] = center_shift;
    }

    (Some(params), false)
}

pub fn align_foveation_center_shift(center_shift: f32, edge_size: f32, edge_ratio: f32) -> f32 {
    if !center_shift.is_finite()
        || !edge_size.is_finite()
        || !edge_ratio.is_finite()
        || edge_size <= 0.0
        || edge_ratio <= 0.0
    {
        return 0.0;
    }

    let step = edge_ratio * 2.0 / edge_size;
    if !step.is_finite() || step >= 1.0 {
        return 0.0;
    }

    // Reserve one alignment step on each edge to avoid singular inverse coefficients.
    // Do not replace this with division by `step`: f32 rounding can change the ceiling.
    let aligned =
        (center_shift * edge_size / (edge_ratio * 2.0)).ceil() * (edge_ratio * 2.0) / edge_size;

    aligned.clamp(-1.0 + step, 1.0 - step)
}

pub fn compute_restart_settings_hash(
    steamvr_hmd_init_config: &SteamvrHmdInitConfig,
    settings: &Settings,
) -> u64 {
    let mut controller_is_tracker = false;
    let mut controller_profile = 0;
    let mut use_separate_hand_trackers = false;
    let controllers_enabled = if let Switch::Enabled(config) = &settings.headset.controllers {
        controller_is_tracker =
            matches!(config.emulation_mode, ControllersEmulationMode::ViveTracker);
        controller_profile = match config.emulation_mode {
            ControllersEmulationMode::RiftSTouch => 0,
            ControllersEmulationMode::Quest1Touch => 1,
            ControllersEmulationMode::Quest2Touch => 2,
            ControllersEmulationMode::Quest3Plus => 3,
            ControllersEmulationMode::QuestPro => 4,
            ControllersEmulationMode::Pico4 => 10,
            ControllersEmulationMode::ValveIndex => 20,
            ControllersEmulationMode::ViveWand => 40,
            ControllersEmulationMode::ViveTracker => 41,
            ControllersEmulationMode::PSVR2Sense => 60,
            ControllersEmulationMode::Custom { .. } => 500,
        };
        use_separate_hand_trackers = config
            .hand_skeleton
            .as_option()
            .is_some_and(|c| c.steamvr_input_2_0);
        true
    } else {
        false
    };

    let body_tracking_vive_enabled =
        if let Switch::Enabled(config) = &settings.headset.body_tracking {
            matches!(config.sink, BodyTrackingSinkConfig::FakeViveTracker)
        } else if let Switch::Enabled(config) = &settings.headset.multimodal_tracking {
            config.detached_controllers_steamvr_sink
        } else {
            false
        };

    let body_tracking_has_legs = settings
        .headset
        .body_tracking
        .as_option()
        .map(|c| c.sources.meta.prefer_full_body)
        .unwrap_or(false);

    let foveation = settings.video.foveated_encoding.as_option();
    let foveation_eye_tracking = foveation.is_some()
        && settings
            .headset
            .face_tracking
            .as_option()
            .is_some_and(|config| config.sink.eye_tracked_foveated_encoding);

    let mut brightness = 0.0_f32;
    let mut contrast = 0.0_f32;
    let mut saturation = 0.0_f32;
    let mut gamma = 0.0_f32;
    let mut sharpening = 0.0_f32;
    let enable_color_correction = if let Switch::Enabled(config) = &settings.video.color_correction
    {
        brightness = config.brightness;
        contrast = config.contrast;
        saturation = config.saturation;
        gamma = config.gamma;
        sharpening = config.sharpening;
        true
    } else {
        false
    };

    let nvenc = &settings.video.encoder_config.nvenc;
    let amf = &settings.video.encoder_config.amf;
    let hdr = &settings.video.encoder_config.hdr;
    let enc = &settings.video.encoder_config;
    let dbg = &settings.extra.logging.debug_groups;

    let mut h = DefaultHasher::new();

    // Negotiated fields (persisted in SteamvrHmdInitConfig)
    steamvr_hmd_init_config.eye_resolution_width.hash(&mut h);
    steamvr_hmd_init_config.eye_resolution_height.hash(&mut h);
    steamvr_hmd_init_config.refresh_rate.hash(&mut h);
    // Pre-init settings fields (read directly from settings)
    settings.video.adapter_index.hash(&mut h);
    settings.headset.tracking_ref_only.hash(&mut h);
    settings.headset.enable_vive_tracker_proxy.hash(&mut h);
    settings.headset.steamvr_eye_tracking_enabled().hash(&mut h);
    // Encoder / codec
    (settings.video.preferred_codec as u8).hash(&mut h);
    (enc.h264_profile as u32).hash(&mut h);
    (enc.rate_control_mode as u32).hash(&mut h);
    enc.filler_data.hash(&mut h);
    (enc.entropy_coding as u32).hash(&mut h);
    (enc.quality_preset as u32).hash(&mut h);
    enc.enable_vbaq.hash(&mut h);
    enc.use_10bit.hash(&mut h);
    enc.encoding_gamma.map(f32::to_bits).hash(&mut h);
    enc.software.force_software_encoding.hash(&mut h);
    enc.software.thread_count.hash(&mut h);
    // HDR
    hdr.enable.hash(&mut h);
    hdr.force_hdr_srgb_correction.hash(&mut h);
    hdr.clamp_hdr_extended_range.hash(&mut h);
    // AMF
    amf.enable_pre_analysis.hash(&mut h);
    amf.enable_hmqb.hash(&mut h);
    amf.use_preproc.hash(&mut h);
    amf.preproc_sigma.hash(&mut h);
    amf.preproc_tor.hash(&mut h);
    // NVENC
    (nvenc.quality_preset as u32).hash(&mut h);
    (nvenc.tuning_preset as u32).hash(&mut h);
    (nvenc.multi_pass as u32).hash(&mut h);
    (nvenc.adaptive_quantization_mode as u32).hash(&mut h);
    nvenc.low_delay_key_frame_scale.hash(&mut h);
    nvenc.refresh_rate.hash(&mut h);
    nvenc.enable_intra_refresh.hash(&mut h);
    nvenc.intra_refresh_period.hash(&mut h);
    nvenc.intra_refresh_count.hash(&mut h);
    nvenc.max_num_ref_frames.hash(&mut h);
    nvenc.gop_length.hash(&mut h);
    nvenc.p_frame_strategy.hash(&mut h);
    nvenc.rate_control_mode.hash(&mut h);
    nvenc.rc_buffer_size.hash(&mut h);
    nvenc.rc_initial_delay.hash(&mut h);
    nvenc.rc_max_bitrate.hash(&mut h);
    nvenc.rc_average_bitrate.hash(&mut h);
    nvenc.enable_weighted_prediction.hash(&mut h);
    nvenc.enable_split_frame_encoding.hash(&mut h);
    nvenc.enable_unidirectional_b.hash(&mut h);
    // Foveated encoding
    foveation.is_some().hash(&mut h);
    foveation_eye_tracking.hash(&mut h);
    match foveation.map(|config| &config.algorithm) {
        Some(FoveatedEncodingAlgorithm::AlvrFfr(config)) => {
            for value in [config.center_size, config.center_shift, config.edge_ratio]
                .into_iter()
                .flatten()
            {
                value.to_bits().hash(&mut h);
            }
        }
        Some(FoveatedEncodingAlgorithm::Nonlinear(config)) => {
            "nonlinear".hash(&mut h);
            for value in [config.encoded_scale, config.center_shift].into_iter().flatten() {
                value.to_bits().hash(&mut h);
            }
        }
        None => {
            for _ in 0..6 {
                0_u32.hash(&mut h);
            }
        }
    }
    // Color correction
    enable_color_correction.hash(&mut h);
    brightness.to_bits().hash(&mut h);
    contrast.to_bits().hash(&mut h);
    saturation.to_bits().hash(&mut h);
    gamma.to_bits().hash(&mut h);
    sharpening.to_bits().hash(&mut h);
    // Controllers
    controllers_enabled.hash(&mut h);
    controller_is_tracker.hash(&mut h);
    controller_profile.hash(&mut h);
    use_separate_hand_trackers.hash(&mut h);
    settings
        .headset
        .controller_skeleton_is_estimated()
        .hash(&mut h);
    // Body tracking
    body_tracking_vive_enabled.hash(&mut h);
    body_tracking_has_legs.hash(&mut h);
    // Misc
    settings.connection.minimum_idr_interval_ms.hash(&mut h);
    settings.video.bitrate.image_corruption_fix.hash(&mut h);
    #[cfg(feature = "slice-stream-gpl")]
    {
        if let Switch::Enabled(slice_cfg) = &settings.video.slice_stream {
            true.hash(&mut h);
            (slice_cfg.layout_mode as u8).hash(&mut h);
            slice_cfg.slice_count.hash(&mut h);
            slice_cfg.overlap_px.hash(&mut h);
            slice_cfg.feather_px.hash(&mut h);
            (slice_cfg.assembly_policy as u8).hash(&mut h);
            slice_cfg.adaptive_bitrate_alpha.to_bits().hash(&mut h);
            slice_cfg.urgent_bitrate_cooldown_ms.hash(&mut h);
        } else {
            false.hash(&mut h);
        }
    }
    // Debug groups
    dbg.server_impl.hash(&mut h);
    dbg.client_impl.hash(&mut h);
    dbg.server_core.hash(&mut h);
    dbg.client_core.hash(&mut h);
    dbg.connection.hash(&mut h);
    dbg.sockets.hash(&mut h);
    dbg.server_gfx.hash(&mut h);
    dbg.client_gfx.hash(&mut h);
    dbg.encoder.hash(&mut h);
    dbg.decoder.hash(&mut h);

    h.finish()
}

// Alternate connection trials with manual IPs and clients discovered on the local network
pub fn discovery_loop(ctx: Arc<ConnectionContext>, lifecycle_state: Arc<RwLock<LifecycleState>>) {
    dbg_connection!("discovery_loop: Begin");

    let mut welcome_socket = match WelcomeSocket::new() {
        Ok(socket) => socket,
        Err(e) => {
            error!("Failed to create discovery socket: {e:?}");
            return;
        }
    };

    let mut wired_connection = None;
    let mut active_usb_ncm_source_hostname: Option<String> = None;
    let mut usb_ncm_arbiter = UsbNcmArbiter::default();
    let mut prev_host_usb_ncm_up = false;
    let mut consecutive_usb_ncm_failures: u32 = 0;
    let mut last_usb_ncm_err_log: Option<(Instant, String)> = None;
    let mut last_usb_ncm_refresh: Option<Instant> = None;

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        let (enable_usb_ncm, discovery_config) = {
            let session_manager_lock = SESSION_MANAGER.read();
            let connection = &session_manager_lock.settings().connection;
            (
                connection.enable_usb_ncm,
                connection.client_discovery.clone(),
            )
        };

        let (wired_enabled, wired_disconnected, any_wireless_active) = {
            let session_manager_lock = SESSION_MANAGER.read();
            let client_list = session_manager_lock.client_list();
            let (wired_enabled, wired_disconnected) = match client_list.get(WIRED_CLIENT_HOSTNAME) {
                Some(info) => (true, info.connection_state == ConnectionState::Disconnected),
                None => (false, false),
            };
            let any_wireless_active = client_list.iter().any(|(hostname, info)| {
                hostname.as_str() != WIRED_CLIENT_HOSTNAME
                    && info.connection_state != ConnectionState::Disconnected
            });
            (wired_enabled, wired_disconnected, any_wireless_active)
        };

        if !wired_enabled || wired_disconnected {
            active_usb_ncm_source_hostname = None;
        }

        let host_usb_ncm = if enable_usb_ncm && wired_enabled {
            query_host_usb_ncm_adapters()
        } else {
            HostUsbNcmSnapshot::default()
        };

        if enable_usb_ncm && wired_enabled {
            if !prev_host_usb_ncm_up && host_usb_ncm.has_up_adapter {
                welcome_socket.refresh_usb_ncm_discovery(&[]);
            }
            prev_host_usb_ncm_up = host_usb_ncm.has_up_adapter;
        } else {
            prev_host_usb_ncm_up = false;
        }

        let discovered_clients: HashMap<String, DiscoveredClient> = if (enable_usb_ncm
            && wired_enabled)
            || matches!(discovery_config, Switch::Enabled(_))
        {
            match welcome_socket.recv_all(&host_usb_ncm) {
                Ok(clients) => clients,
                Err(e) => {
                    warn!("mDNS listening error: {e:?}");
                    HashMap::new()
                }
            }
        } else {
            HashMap::new()
        };

        dbg_connection!("discovery_loop: Try connect to wired device");

        if enable_usb_ncm {
            if wired_connection.is_some() {
                wired_connection = None;
            }

            if wired_disconnected && !any_wireless_active {
                let mut usb_ncm_targets = Vec::new();
                let mut usb_ncm_addr_to_source = HashMap::new();
                let mut client_usb_ncm_pending = false;
                let mut client_advertises_usb_ncm = false;
                {
                    let session_manager_lock = SESSION_MANAGER.read();
                    let client_list = session_manager_lock.client_list();
                    for (source_hostname, client) in &discovered_clients {
                        let source_active = client_list
                            .get(source_hostname)
                            .is_some_and(|c| c.connection_state != ConnectionState::Disconnected);
                        if source_active {
                            continue;
                        }

                        client_usb_ncm_pending |= client.usb_ncm_pending;
                        client_advertises_usb_ncm |= client.advertises_usb_ncm;

                        for ep in client.endpoints.iter().filter(|ep| ep.is_usb_ncm) {
                            usb_ncm_targets.push((ep.addr, WIRED_CLIENT_HOSTNAME.to_owned()));
                            usb_ncm_addr_to_source
                                .entry(alvr_sockets::canonicalize_socket_addr(ep.addr))
                                .or_insert_with(|| source_hostname.clone());
                        }
                    }
                }

                if !usb_ncm_targets.is_empty() {
                    match try_connect(
                        Arc::clone(&ctx),
                        Arc::clone(&lifecycle_state),
                        usb_ncm_targets.clone(),
                        Some(&host_usb_ncm),
                    ) {
                        Ok(connected_addr) => {
                            active_usb_ncm_source_hostname =
                                usb_ncm_addr_to_source.get(&connected_addr).cloned();
                            usb_ncm_arbiter.reset();
                            consecutive_usb_ncm_failures = 0;
                            last_usb_ncm_err_log = None;
                            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                            continue;
                        }
                        Err(e) => {
                            consecutive_usb_ncm_failures =
                                consecutive_usb_ncm_failures.saturating_add(1);
                            let now = Instant::now();
                            let attempted_addrs: Vec<SocketAddr> =
                                usb_ncm_targets.iter().map(|(addr, _)| *addr).collect();
                            let err_summary = format!("{attempted_addrs:?}: {e}");
                            let should_log = match &last_usb_ncm_err_log {
                                None => true,
                                Some((prev_at, prev_msg)) => {
                                    *prev_msg != err_summary
                                        || now.saturating_duration_since(*prev_at)
                                            >= USB_NCM_ERR_LOG_INTERVAL
                                }
                            };
                            if should_log {
                                warn!(
                                    "Could not initiate USB NCM connection for {WIRED_CLIENT_HOSTNAME} ({err_summary})"
                                );
                                last_usb_ncm_err_log = Some((now, err_summary));
                            }

                            if consecutive_usb_ncm_failures >= USB_NCM_REFRESH_FAILURE_THRESHOLD
                                && last_usb_ncm_refresh.is_none_or(|prev| {
                                    now.saturating_duration_since(prev) >= USB_NCM_REFRESH_COOLDOWN
                                })
                            {
                                welcome_socket.refresh_usb_ncm_discovery(&attempted_addrs);
                                last_usb_ncm_refresh = Some(now);
                                consecutive_usb_ncm_failures = 0;
                            }
                        }
                    }
                } else {
                    consecutive_usb_ncm_failures = 0;
                }

                match usb_ncm_arbiter.evaluate(
                    Instant::now(),
                    UsbNcmSignals {
                        client_usb_ncm_pending,
                        client_advertises_usb_ncm,
                        host_usb_ncm_present: host_usb_ncm.has_present_adapter,
                        host_usb_ncm_up: host_usb_ncm.has_up_adapter,
                        has_usb_ncm_endpoints: !usb_ncm_targets.is_empty(),
                    },
                ) {
                    WirelessDeferDecision::DeferWireless {
                        reason,
                        started_wait,
                    } => {
                        if started_wait {
                            info!(
                                "Holding Wi-Fi fallback for up to {}s while waiting on {}",
                                reason.grace_duration().as_secs(),
                                reason.description()
                            );
                        }
                        thread::sleep(USB_NCM_WAIT_POLL_INTERVAL);
                        continue;
                    }
                    WirelessDeferDecision::TimedOutFallback { reason, waited } => {
                        warn!(
                            "USB NCM did not become ready after {:.1}s ({}); allowing Wi-Fi fallback",
                            waited.as_secs_f32(),
                            reason.description()
                        );
                    }
                    WirelessDeferDecision::AllowWireless => (),
                }
            } else {
                // Reset the arbiter whenever any client (wired OR wireless) is active so that
                // disconnecting from a Wi-Fi session cleanly re-evaluates USB NCM bring-up.
                usb_ncm_arbiter.reset();
                consecutive_usb_ncm_failures = 0;
                last_usb_ncm_err_log = None;
            }
        } else {
            usb_ncm_arbiter.reset();
            let mut wired_client_targets = Vec::new();
            if wired_disconnected {
                // Make sure the wired connection is created once and kept alive
                if wired_connection.is_none() {
                    match WiredConnection::new(
                        FILESYSTEM_LAYOUT.get().unwrap(),
                        |downloaded, maybe_total| {
                            if let Some(total) = maybe_total {
                                alvr_events::send_event(EventType::Adb(AdbEvent {
                                    download_progress: downloaded as f32 / total as f32,
                                }));
                            };
                        },
                    ) {
                        Ok(connection) => wired_connection = Some(connection),
                        Err(e) => error!("{e:?}"),
                    }
                }

                if let Some(wired_connection) = &wired_connection {
                    let (client_type, client_autolaunch) = {
                        let session_manager_lock = SESSION_MANAGER.read();
                        let connection = &session_manager_lock.settings().connection;
                        (
                            connection.wired_client_type.clone(),
                            connection.wired_client_autolaunch.as_option().cloned(),
                        )
                    };

                    match wired_connection.setup(CLIENT_PORT, &client_type, client_autolaunch) {
                        Ok(WiredConnectionStatus::Ready) => {
                            let client_addr =
                                SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, CLIENT_PORT));
                            wired_client_targets
                                .push((client_addr, WIRED_CLIENT_HOSTNAME.to_owned()));
                        }
                        #[cfg_attr(not(debug_assertions), expect(unused_variables))]
                        Ok(WiredConnectionStatus::NotReady(s)) => {
                            dbg_connection!("discovery_loop: Wired connection not ready: {s}");
                        }
                        Err(e) => error!("{e:?}"),
                    }
                }
            }

            if !wired_client_targets.is_empty()
                && try_connect(
                    Arc::clone(&ctx),
                    Arc::clone(&lifecycle_state),
                    wired_client_targets,
                    None,
                )
                .is_ok()
            {
                thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                continue;
            }
        }

        dbg_connection!("discovery_loop: Try connect to manual IPs");

        let available_manual_client_targets = {
            let mut manual_client_targets = Vec::new();
            for (hostname, connection_info) in
                SESSION_MANAGER
                    .read()
                    .client_list()
                    .iter()
                    .filter(|(hostname, info)| {
                        info.connection_state == ConnectionState::Disconnected
                            && hostname.as_str() != WIRED_CLIENT_HOSTNAME
                            && active_usb_ncm_source_hostname.as_deref() != Some(hostname.as_str())
                    })
            {
                for ip in &connection_info.manual_ips {
                    manual_client_targets
                        .push((SocketAddr::new(*ip, CLIENT_PORT), hostname.clone()));
                }
            }
            manual_client_targets
        };

        if !available_manual_client_targets.is_empty()
            && try_connect(
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                available_manual_client_targets,
                None,
            )
            .is_ok()
        {
            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
            continue;
        }

        if let Switch::Enabled(config) = discovery_config {
            dbg_connection!("discovery_loop: Discovering clients");

            for (client_hostname, client) in discovered_clients {
                if active_usb_ncm_source_hostname.as_deref() == Some(client_hostname.as_str()) {
                    continue;
                }

                let candidate_targets: Vec<(SocketAddr, String)> =
                    filter_wireless_candidate_endpoints(
                        client.endpoints,
                        enable_usb_ncm,
                        wired_enabled,
                    )
                    .into_iter()
                    .map(|ep| (ep.addr, client_hostname.clone()))
                    .collect();

                if candidate_targets.is_empty() {
                    continue;
                }

                let trusted = {
                    let mut session_manager = SESSION_MANAGER.write();

                    session_manager.update_client_connections(
                        client_hostname.clone(),
                        ClientConnectionsAction::AddIfMissing {
                            trusted: false,
                            manual_ips: vec![],
                        },
                    );

                    if config.auto_trust_clients {
                        session_manager.update_client_connections(
                            client_hostname.clone(),
                            ClientConnectionsAction::Trust,
                        );
                    }

                    session_manager
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.trusted)
                };

                // do not attempt connection if the client is already connected
                if trusted
                    && SESSION_MANAGER
                        .read()
                        .client_list()
                        .get(&client_hostname)
                        .is_some_and(|c| c.connection_state == ConnectionState::Disconnected)
                    && let Err(e) = try_connect(
                        Arc::clone(&ctx),
                        Arc::clone(&lifecycle_state),
                        candidate_targets,
                        None,
                    )
                {
                    error!("Could not initiate connection for {client_hostname}: {e}");
                }
            }
        }

        thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
    }

    alvr_common::dbg_connection!("discovery_loop: Joining connection threads");

    // At this point, LIFECYCLE_STATE == ShuttingDown, so all threads are already terminating
    for thread in ctx.connection_threads.lock().drain(..) {
        thread.join().ok();
    }

    alvr_common::dbg_connection!("discovery_loop: End");
}

fn try_connect(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    client_targets: Vec<(SocketAddr, String)>,
    // Only the NCM candidate path requires proof of the local adapter.
    require_usb_ncm: Option<&HostUsbNcmSnapshot>,
) -> ConResult<SocketAddr> {
    if client_targets.is_empty() {
        return alvr_common::try_again();
    }

    dbg_connection!("try_connect: Finding client and creating handshake connection");

    let timeout = Duration::from_secs(1);
    let addrs = client_targets.iter().map(|(addr, _)| *addr).collect();
    let (mut handshake_connection, canonical_addr) =
        HandshakeConnection::connect_to(timeout, PeerType::AnyClient(addrs))?;
    if let Some(host_usb_ncm) = require_usb_ncm {
        let local = handshake_connection.local_addr().to_con()?;
        if !host_usb_ncm.confirms_usb_ncm_outbound(local) {
            con_bail!("USB NCM dial to {canonical_addr} used unverified local endpoint {local}");
        }
    }
    let connection_result = handshake_connection.recv(timeout)?;

    let Some(client_hostname) = client_targets
        .iter()
        .find(|(addr, _)| alvr_sockets::canonicalize_socket_addr(*addr) == canonical_addr)
        .or_else(|| {
            client_targets.iter().find(|(addr, _)| {
                let addr = alvr_sockets::canonicalize_socket_addr(*addr);
                addr.ip() == canonical_addr.ip() && addr.port() == canonical_addr.port()
            })
        })
        .map(|(_, hostname)| hostname.clone())
    else {
        con_bail!("unreachable");
    };

    dbg_connection!("try_connect: Pushing new client connection thread");

    ctx.connection_threads.lock().push(thread::spawn({
        let ctx = Arc::clone(&ctx);
        move || {
            if let Err(e) = connection_pipeline(
                Arc::clone(&ctx),
                lifecycle_state,
                handshake_connection,
                connection_result,
                client_hostname.clone(),
                canonical_addr.ip(),
            ) {
                error!("Handshake error for {client_hostname}: {e}");
            }

            let mut clients_to_be_removed = ctx.clients_to_be_removed.lock();

            let action = if clients_to_be_removed.contains(&client_hostname) {
                clients_to_be_removed.remove(&client_hostname);

                ClientConnectionsAction::RemoveEntry
            } else {
                ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected)
            };
            SESSION_MANAGER
                .write()
                .update_client_connections(client_hostname, action);
        }
    }));

    Ok(canonical_addr)
}

fn connection_pipeline(
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    handshake_connection: HandshakeConnection,
    connection_result: ClientConnectionResult,
    client_hostname: String,
    client_ip: IpAddr,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    // This session lock will make sure settings and client list cannot be changed while connecting
    // to thos client, no other client can connect until handshake is finished. It will then be
    // temporarily relocked while shutting down the threads.
    let mut session_manager_lock = SESSION_MANAGER.write();
    let Some(_active_stream) = ctx.active_stream.try_lock() else {
        con_bail!("Another headset already owns the stream");
    };
    ctx.encoder_failed
        .store(false, std::sync::atomic::Ordering::Relaxed);

    dbg_connection!("connection_pipeline: Setting client state in session");
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Connecting),
    );
    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::UpdateCurrentIp(Some(client_ip)),
    );

    let (client_platform_string, maybe_streaming_caps) =
        if let ClientConnectionResult::ConnectionAccepted(info) = connection_result {
            let platform_string = info.platform_string.clone();
            session_manager_lock.update_client_connections(
                client_hostname.clone(),
                ClientConnectionsAction::SetDisplayName(info.platform_string),
            );

            if info.client_protocol_id != alvr_common::protocol_id_u64() {
                warn!(
                    "Trusted client is incompatible! Expected protocol ID: {}, found: {}",
                    alvr_common::protocol_id_u64(),
                    info.client_protocol_id,
                );

                return Ok(());
            }

            (platform_string, info.streaming_capabilities)
        } else {
            debug!("Found client in standby. Retrying");
            return Ok(());
        };

    let Some(streaming_caps) = maybe_streaming_caps else {
        con_bail!("Only streaming clients are supported for now");
    };

    let initial_settings = session_manager_lock.settings().clone();
    if cfg!(target_os = "linux")
        && initial_settings
            .video
            .encoder_config
            .software
            .force_software_encoding
    {
        con_bail!("Software encoding is unsupported on Linux; turn off Force software encoding");
    }

    fn get_view_res(config: FrameSize, default_res: UVec2) -> UVec2 {
        let res = match config {
            FrameSize::Scale(scale) => default_res.as_vec2() * scale,
            FrameSize::Absolute { width, height } => {
                let width = width as f32;
                Vec2::new(
                    width,
                    height.map_or_else(
                        || {
                            let default_res = default_res.as_vec2();
                            width * default_res.y / default_res.x
                        },
                        |h| h as f32,
                    ),
                )
            }
        };

        UVec2::new(align32(res.x), align32(res.y))
    }

    let mut transcoding_view_resolution = get_view_res(
        initial_settings.video.transcoding_view_resolution.clone(),
        streaming_caps.default_view_resolution,
    );
    if transcoding_view_resolution.x > streaming_caps.max_view_resolution.x
        || transcoding_view_resolution.y > streaming_caps.max_view_resolution.y
    {
        warn!(
            "Chosen resolution {}x{} exceeds client maximum supported resolution of {}x{}. \
            Using maximum supported resolution at same aspect ratio.",
            transcoding_view_resolution.x,
            transcoding_view_resolution.y,
            streaming_caps.max_view_resolution.x,
            streaming_caps.max_view_resolution.y,
        );

        let transcoding_ratio =
            transcoding_view_resolution.x as f32 / transcoding_view_resolution.y as f32;

        if transcoding_ratio
            > streaming_caps.max_view_resolution.x as f32
                / streaming_caps.max_view_resolution.y as f32
        {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.x as f32),
                align32(streaming_caps.max_view_resolution.x as f32 / transcoding_ratio),
            );
        } else {
            transcoding_view_resolution = UVec2::new(
                align32(streaming_caps.max_view_resolution.y as f32 * transcoding_ratio),
                align32(streaming_caps.max_view_resolution.y as f32),
            );
        }
    }

    let emulated_headset_view_resolution = get_view_res(
        initial_settings
            .video
            .emulated_headset_view_resolution
            .clone(),
        streaming_caps.default_view_resolution,
    );

    let fps = {
        let mut best_match = 0_f32;
        let mut min_diff = f32::MAX;
        for rate in &streaming_caps.refresh_rates {
            let diff = (*rate - initial_settings.video.preferred_fps).abs();
            if diff < min_diff {
                best_match = *rate;
                min_diff = diff;
            }
        }
        best_match
    };

    if !streaming_caps
        .refresh_rates
        .contains(&initial_settings.video.preferred_fps)
    {
        warn!("Chosen refresh rate not supported. Using {fps}Hz");
    }

    let (foveated_encoding, nonlinear_foveation) = negotiate_foveated_encoding(
        &initial_settings,
        &streaming_caps,
        transcoding_view_resolution,
        ctx.supports_nonlinear_foveation,
    );

    let encoder_profile = if initial_settings.video.encoder_config.h264_profile == H264Profile::High
    {
        let profile = if streaming_caps.encoder_high_profile {
            H264Profile::High
        } else {
            H264Profile::Main
        };

        if profile != H264Profile::High {
            warn!("High profile encoding is not supported by the client.");
        }

        profile
    } else {
        initial_settings.video.encoder_config.h264_profile
    };

    let mut enable_10_bits_encoding = initial_settings
        .video
        .encoder_config
        .use_10bit
        .unwrap_or(streaming_caps.prefer_10bit);

    if enable_10_bits_encoding && !streaming_caps.encoder_10_bits {
        warn!("10 bits encoding is not supported by the client.");
        enable_10_bits_encoding = false
    }

    let enable_hdr = initial_settings
        .video
        .encoder_config
        .hdr
        .enable
        .unwrap_or(streaming_caps.prefer_hdr);

    let encoding_gamma = initial_settings
        .video
        .encoder_config
        .encoding_gamma
        .unwrap_or(streaming_caps.preferred_encoding_gamma);

    let codec = if initial_settings.video.preferred_codec == CodecType::AV1 {
        let codec = if streaming_caps.encoder_av1 {
            CodecType::AV1
        } else {
            CodecType::Hevc
        };

        if codec != CodecType::AV1 {
            warn!("AV1 encoding is not supported by the client.");
        }

        codec
    } else {
        initial_settings.video.preferred_codec
    };

    if codec == CodecType::H264 && enable_10_bits_encoding {
        warn!("10 bits encoding is not supported with H.264; falling back to 8-bit.");
        enable_10_bits_encoding = false;
    }

    #[cfg(not(target_os = "windows"))]
    let game_audio_sample_rate = 44100;

    #[cfg(target_os = "windows")]
    let game_audio_sample_rate =
        if let Switch::Enabled(game_audio_config) = &initial_settings.audio.game_audio {
            let game_audio_device =
                alvr_audio::new_output(game_audio_config.device.as_ref()).to_con()?;

            if let Switch::Enabled(microphone_config) = &initial_settings.audio.microphone
                && matches!(
                    microphone_config.devices,
                    alvr_session::MicrophoneDevicesConfig::VAC
                        | alvr_session::MicrophoneDevicesConfig::VBCable
                )
            {
                let (sink, _) =
                    alvr_audio::new_virtual_microphone_pair(microphone_config.devices.clone())
                        .to_con()?;

                // VoiceMeeter and Custom devices may have arbitrary internal routing.
                // Therefore, we cannot detect the loopback issue without knowing the routing.
                if alvr_audio::is_same_device(&game_audio_device, &sink) {
                    con_bail!("Game audio and microphone cannot point to the same device!");
                }
            }

            alvr_audio::input_sample_rate(&game_audio_device).to_con()?
        } else {
            0
        };

    #[cfg(feature = "slice-stream-gpl")]
    let negotiated_slice_stream = if ctx
        .slice_encoder_failed
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        None
    } else {
        negotiate_slice_stream_config(
            &initial_settings,
            &streaming_caps,
            transcoding_view_resolution,
            foveated_encoding,
            nonlinear_foveation,
            codec,
            enable_hdr,
        )
    };

    let sdr_10bit = codec == CodecType::Hevc && enable_10_bits_encoding && !enable_hdr
        && !initial_settings.video.encoder_config.software.force_software_encoding
        && ctx.supports_sdr_10bit.is_some_and(|probe| probe(initial_settings.video.adapter_index));

    dbg_connection!("connection_pipeline: send streaming config");
    let stream_config_packet = StreamConfigPacket::new(
        session_manager_lock.session(),
        ClientNegotiatedStreamingConfig {
            view_resolution: transcoding_view_resolution,
            refresh_rate_hint: fps,
            game_audio_sample_rate,
            foveated_encoding,
            encoding_gamma,
            enable_hdr,
            ext_str: String::new(),
        }
        .with_ext(NegotiatedStreamingConfigExt {
            nonlinear_foveation,
            // Match the Windows encoder's P010 → Main 10 PQ path.
            hdr_pq: cfg!(windows) && enable_hdr && enable_10_bits_encoding && codec == CodecType::Hevc,
            sdr_10bit,
            #[cfg(feature = "slice-stream-gpl")]
            slice_stream: negotiated_slice_stream.clone(),
            ..Default::default()
        }),
    )
    .to_con()?;

    let new_steamvr_hmd_init_config = SteamvrHmdInitConfig {
        eye_resolution_width: transcoding_view_resolution.x,
        eye_resolution_height: transcoding_view_resolution.y,
        target_eye_resolution_width: emulated_headset_view_resolution.x,
        target_eye_resolution_height: emulated_headset_view_resolution.y,
        refresh_rate: fps as _,
    };
    let new_hash = compute_restart_settings_hash(&new_steamvr_hmd_init_config, &initial_settings);
    if *ctx.failed_encoder_config.lock() == Some((new_hash, codec)) {
        con_bail!(
            "Encoder initialization failed for this configuration; change encoder settings or restart SteamVR"
        );
    }
    if ctx.startup_restart_settings_hash != new_hash {
        let mut session = session_manager_lock.session_mut();
        session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
        session.restart_settings_hash = new_hash;

        alvr_sockets::send_restart_signal(handshake_connection, stream_config_packet)?;

        crate::notify_restart_driver();

        *lifecycle_state.write() = LifecycleState::ShuttingDown;

        return Ok(());
    }

    dbg_connection!("connection_pipeline: Finishing handshake");
    let mut socket = SocketConnection::from_client_connection(
        handshake_connection,
        stream_config_packet,
        SocketConnectionConfig {
            timeout: HANDSHAKE_ACTION_TIMEOUT,
            buffer_config: initial_settings.connection.server_buffer_config,
            max_packet_size: initial_settings.connection.packet_size as _,
            dscp: initial_settings.connection.dscp,
        },
    )?;

    dbg_connection!("connection_pipeline: Handshake successful, spawning threads");

    let disconnect_notif = Arc::new(Condvar::new());
    let streaming = Arc::new(RelaxedAtomic::new(true));
    let _streaming_guard = StreamingGuard(Arc::clone(&streaming));

    *ctx.statistics_manager.write() = Some(StatisticsManager::new(
        initial_settings.connection.statistics_history_size,
        Duration::from_secs_f32(1.0 / fps),
        if let Switch::Enabled(config) = &initial_settings.headset.controllers {
            config.steamvr_pipeline_frames
        } else {
            0.0
        },
    ));
    *ctx.bitrate_manager.lock() =
        BitrateManager::new(initial_settings.video.bitrate.history_size, fps);
    *ctx.tracking_manager.write() =
        TrackingManager::new(initial_settings.connection.statistics_history_size);

    let preferred_transports = initial_settings.connection.preferred_stream_transports;

    // ---------- VIDEO STREAM ----------

    let (video_channel_sender, video_channel_receiver) =
        std::sync::mpsc::sync_channel(initial_settings.connection.max_queued_server_video_frames);
    *ctx.video_channel_sender.lock() = Some(video_channel_sender);
    let video_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);

        let mut video_sender = socket.request_stream(VIDEO, preferred_transports.video);
        move || {
            while streaming.value() {
                let VideoPacket {
                    mut header,
                    payload,
                } = match video_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                };

                ctx.tracking_manager
                    .read()
                    .unrecenter_view_params(&mut header.global_view_params);

                // todo: use get_buffer and make encoder write to socket buffers directly to avoid copy
                video_sender
                    .send_header_with_payload(&header, &payload)
                    .ok();
            }
        }
    });

    // ---------- SLICE VIDEO & TELEMETRY STREAMS ----------

    #[cfg(feature = "slice-stream-gpl")]
    let (slice_send_threads, slice_telemetry_thread) = {
        *ctx.slice_stream_config.lock() = negotiated_slice_stream.clone();
        ctx.slice_decoder_config_sent_mask
            .store(0, std::sync::atomic::Ordering::SeqCst);
        crate::reconcile_slice_decoder_configs(
            &mut ctx.slice_decoder_configs.lock(),
            negotiated_slice_stream.as_ref(),
            codec,
        );
        ctx.slice_video_senders.lock().clear();

        if let Some(ref slice_cfg) = negotiated_slice_stream {
            let slice_count = slice_cfg.slice_count;
            ctx.slice_corrupted_mask.store(
                active_mask_for_count(slice_count),
                std::sync::atomic::Ordering::SeqCst,
            );

            let urgent_cooldown_us = initial_settings
                .video
                .slice_stream
                .as_option()
                .map_or(DEFAULT_URGENT_BITRATE_COOLDOWN_US, |s| {
                    s.urgent_bitrate_cooldown_ms.saturating_mul(1_000)
                });
            *ctx.slice_telemetry_joiner.lock() = Some(SliceTelemetryJoiner::new(
                slice_count,
                TelemetryConfig {
                    urgent_bitrate_cooldown_us: urgent_cooldown_us,
                    ..Default::default()
                },
            ));

            let mut send_threads = Vec::with_capacity(usize::from(slice_count));
            let mut senders = Vec::with_capacity(usize::from(slice_count));
            for s in 0..slice_count {
                let stream_id = slice_cfg.stream_id_base + u16::from(s);
                let (tx, rx) = std::sync::mpsc::sync_channel::<SliceVideoPacket>(
                    initial_settings.connection.max_queued_server_video_frames,
                );
                senders.push(tx);

                let ctx_clone = Arc::clone(&ctx);
                let streaming_clone = Arc::clone(&streaming);
                let mut slice_sender = socket.request_stream(stream_id, preferred_transports.video);
                send_threads.push(thread::spawn(move || {
                    while streaming_clone.value() {
                        let SliceVideoPacket {
                            mut header,
                            mut global_view_params,
                            foveation_center_shifts,
                            payload,
                        } = match rx.recv_timeout(STREAMING_RECV_TIMEOUT) {
                            Ok(packet) => packet,
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => return,
                        };

                        ctx_clone
                            .tracking_manager
                            .read()
                            .unrecenter_view_params(&mut global_view_params);
                        header.frame_meta = Some(SliceFrameMeta {
                            global_view_params: [
                                to_slice_view_params(&global_view_params[0]),
                                to_slice_view_params(&global_view_params[1]),
                            ],
                            foveation_center_shifts,
                        });

                        slice_sender
                            .send_header_with_payload(&header, &payload)
                            .ok();
                    }
                }));
            }
            *ctx.slice_video_senders.lock() = senders;

            let ctx_clone = Arc::clone(&ctx);
            let streaming_clone = Arc::clone(&streaming);
            let mut telemetry_receiver = socket.subscribe_to_stream::<SliceClientFrameMetrics>(
                VIDEO_SLICE_TELEMETRY_STREAM_ID,
                preferred_transports.statistics,
                MAX_UNREAD_PACKETS,
            );
            let telemetry_thread = thread::spawn(move || {
                let emit_telemetry_events = matches!(
                    std::env::var("ALVR_SLICE_TELEMETRY_EVENTS").as_deref(),
                    Ok("1" | "true" | "TRUE")
                );
                let mut vsync_pacer = alvr_slice_stream::SliceVsyncPacer::new(
                    alvr_slice_stream::VsyncPacerConfig::for_refresh_rate(fps),
                );
                let mut csv_writer = std::env::var("ALVR_SLICE_TELEMETRY_CSV")
                    .ok()
                    .filter(|p| !p.trim().is_empty())
                    .and_then(|path| {
                        match std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(true)
                            .open(&path)
                        {
                            Ok(file) => {
                                let mut w = std::io::BufWriter::new(file);
                                let _ = std::io::Write::write_all(
                                    &mut w,
                                    SliceFrameTelemetry::csv_header().as_bytes(),
                                );
                                let _ = std::io::Write::write_all(&mut w, b"\n");
                                info!("[slice-stream] Writing telemetry CSV to {path}");
                                Some(w)
                            }
                            Err(e) => {
                                warn!(
                                    "[slice-stream] Failed to open ALVR_SLICE_TELEMETRY_CSV={path}: {e}"
                                );
                                None
                            }
                        }
                    });

                while streaming_clone.value() {
                    let data = match telemetry_receiver.recv(STREAMING_RECV_TIMEOUT) {
                        Ok(pkt) => pkt,
                        Err(ConnectionError::TryAgain(_)) => continue,
                        Err(ConnectionError::Other(_)) => break,
                    };
                    let Ok((client_metrics, payload)) = data.get() else {
                        continue;
                    };
                    if client_metrics.is_deadline_miss() {
                        let shift = vsync_pacer.observe_deadline_miss();
                        if shift != 0 {
                            ctx_clone
                                .events_sender
                                .send(ServerCoreEvent::SliceVsyncPhaseShift(shift))
                                .ok();
                        }
                        continue;
                    }
                    let Ok(frame_index) = alvr_slice_stream::decode_client_frame_index(payload)
                    else {
                        continue;
                    };

                    let now_us = u64::try_from(ctx_clone.slice_session_epoch.elapsed().as_micros())
                        .unwrap_or(u64::MAX);
                    let joined = {
                        let mut joiner_guard = ctx_clone.slice_telemetry_joiner.lock();
                        joiner_guard.as_mut().and_then(|joiner| {
                            joiner.join_client_metrics(&client_metrics, frame_index, now_us)
                        })
                    };

                    if let Some(telem) = joined {
                        let settings = crate::settings();
                        {
                            let mut bm = ctx_clone.bitrate_manager.lock();
                            bm.report_frame_latencies(
                                &settings.video.bitrate.mode,
                                Duration::from_nanos(telem.target_timestamp_ns),
                                Duration::from_micros(u64::from(
                                    telem.congestion_adjusted_network_us,
                                )),
                                Duration::from_micros(u64::from(
                                    telem.effective_decoder_latency_us,
                                )),
                            );
                            if telem.urgent_bitrate_update {
                                bm.request_urgent_update();
                            }
                        }

                        let expected_mask = active_mask_for_count(telem.slice_count);
                        let pacer_decision =
                            vsync_pacer.observe(alvr_slice_stream::VsyncPacerSample {
                                assembler_queue_us: telem.assembler_queue_us,
                                vsync_queue_us: telem.vsync_queue_us,
                                dec_skew_us: telem.dec_skew_us,
                                excess_rx_spread_us: telem.excess_rx_spread_us,
                                frame_dropped_or_late: telem.carried_over_mask != 0
                                    || (telem.decoded_mask & expected_mask) != expected_mask,
                            });
                        if pacer_decision.phase_shift_us != 0 {
                            ctx_clone
                                .events_sender
                                .send(ServerCoreEvent::SliceVsyncPhaseShift(
                                    pacer_decision.phase_shift_us,
                                ))
                                .ok();
                        }

                        if let Some(writer) = csv_writer.as_mut() {
                            let row = telem.to_csv_row();
                            let _ = std::io::Write::write_all(writer, row.as_bytes());
                            let _ = std::io::Write::write_all(writer, b"\n");
                        }

                        if emit_telemetry_events && alvr_events::has_subscribers() {
                            alvr_events::send_event(EventType::SliceFrameTelemetry(telem));
                        }
                    }
                }

                if let Some(writer) = csv_writer.as_mut() {
                    let _ = std::io::Write::flush(writer);
                }
            });

            (send_threads, Some(telemetry_thread))
        } else {
            ctx.slice_corrupted_mask
                .store(0, std::sync::atomic::Ordering::SeqCst);
            *ctx.slice_telemetry_joiner.lock() = None;
            (Vec::new(), None)
        }
    };

    // Audio streams (common for all platforms)
    let mut microphone_receiver =
        socket.subscribe_to_stream(AUDIO, preferred_transports.microphone, MAX_UNREAD_PACKETS);
    let game_audio_sender = socket.request_stream(AUDIO, preferred_transports.game_audio);

    // ---------- GAME AUDIO THREAD (NON-LINUX) ----------

    #[cfg(not(target_os = "linux"))]
    let game_audio_thread = if let Switch::Enabled(config) =
        initial_settings.audio.game_audio.clone()
    {
        #[cfg(windows)]
        let ctx = Arc::clone(&ctx);

        let streaming = Arc::clone(&streaming);
        thread::spawn(move || {
            while streaming.value() {
                {
                    let device = match alvr_audio::new_output(config.device.as_ref()) {
                        Ok(data) => data,
                        Err(e) => {
                            warn!("New audio device failed: {e:?}");
                            thread::sleep(RETRY_CONNECT_MIN_INTERVAL);
                            continue;
                        }
                    };

                    #[cfg(windows)]
                    if let Ok(id) = alvr_audio::get_windows_device_id(&device) {
                        let prop = alvr_session::OpenvrProperty {
                            key: alvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id,
                        };
                        ctx.events_sender
                            .send(ServerCoreEvent::SetOpenvrProperty {
                                device_id: *alvr_common::HEAD_ID,
                                prop,
                            })
                            .ok();
                    } else {
                        continue;
                    };

                    if let Err(e) = alvr_audio::record_audio_blocking(
                        Arc::new({
                            let streaming = Arc::clone(&streaming);
                            move || streaming.value()
                        }),
                        game_audio_sender.clone(),
                        &device,
                        2,
                        config.mute_when_streaming,
                    ) {
                        error!("Audio record error: {e:?}");
                    }

                    #[cfg(windows)]
                    if let Ok(id) = alvr_audio::new_output(None)
                        .and_then(|d| alvr_audio::get_windows_device_id(&d))
                    {
                        let prop = alvr_session::OpenvrProperty {
                            key: alvr_session::OpenvrPropKey::AudioDefaultPlaybackDeviceIdString,
                            value: id,
                        };
                        ctx.events_sender
                            .send(ServerCoreEvent::SetOpenvrProperty {
                                device_id: *alvr_common::HEAD_ID,
                                prop,
                            })
                            .ok();
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- MICROPHONE THREAD (NON-LINUX) ----------

    #[cfg(not(target_os = "linux"))]
    let microphone_thread = if let Switch::Enabled(config) =
        initial_settings.audio.microphone.clone()
    {
        #[allow(unused_variables)]
        let (sink, source) = alvr_audio::new_virtual_microphone_pair(config.devices).to_con()?;

        #[cfg(windows)]
        if let Ok(id) = alvr_audio::get_windows_device_id(&source) {
            ctx.events_sender
                .send(ServerCoreEvent::SetOpenvrProperty {
                    device_id: *alvr_common::HEAD_ID,
                    prop: alvr_session::OpenvrProperty {
                        key: alvr_session::OpenvrPropKey::AudioDefaultRecordingDeviceIdString,
                        value: id,
                    },
                })
                .ok();
        }

        let streaming = Arc::clone(&streaming);

        thread::spawn(move || {
            alvr_common::show_err(alvr_audio::play_audio_loop(
                move || streaming.value(),
                &sink,
                1,
                streaming_caps.microphone_sample_rate,
                config.buffering,
                &mut microphone_receiver,
            ));
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- LINUX AUDIO THREAD (GAME AUDIO AND MICROPHONE) ----------

    #[cfg(target_os = "linux")]
    let audio_thread = {
        use alvr_audio::linux::{self, AudioInfo};
        let mic = if let Switch::Enabled(config) = initial_settings.audio.microphone.clone() {
            Some((
                AudioInfo {
                    sample_rate: streaming_caps.microphone_sample_rate,
                    channel_count: 1,
                },
                config.buffering,
            ))
        } else {
            None
        };

        let audio_info = initial_settings
            .audio
            .game_audio
            .enabled()
            .then_some(AudioInfo {
                sample_rate: game_audio_sample_rate,
                channel_count: 2,
            });

        if mic.is_some() || audio_info.is_some() {
            let streaming = Arc::clone(&streaming);
            thread::spawn(move || {
                linux::audio_loop(
                    move || streaming.value(),
                    game_audio_sender,
                    audio_info,
                    &mut microphone_receiver,
                    mic,
                );
            })
        } else {
            thread::spawn(|| ())
        }
    };

    //---------- TRACKING STREAM ----------

    let tracking_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let initial_settings = initial_settings.clone();
        let streaming = Arc::clone(&streaming);

        let tracking_receiver =
            socket.subscribe_to_stream(TRACKING, preferred_transports.tracking, MAX_UNREAD_PACKETS);
        move || {
            tracking::tracking_loop(&ctx, initial_settings, tracking_receiver, || {
                streaming.value()
            });
        }
    });

    // ---------- HAPTICS STREAM ----------

    let haptics_sender = socket.request_stream(HAPTICS, preferred_transports.haptics);
    *ctx.haptics_sender.lock() = Some(haptics_sender);

    // ---------- STATISTICS STREAM ----------

    let statistics_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);

        let mut statics_receiver = socket.subscribe_to_stream::<ClientStatistics>(
            STATISTICS,
            preferred_transports.statistics,
            MAX_UNREAD_PACKETS,
        );
        move || {
            while streaming.value() {
                let data = match statics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(stats) => stats,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(client_stats) = data.get_header() else {
                    return;
                };

                let timestamp = client_stats.target_timestamp;
                let decoder_latency = client_stats.video_decode;
                let reported = ctx
                    .statistics_manager
                    .write()
                    .as_mut()
                    .map(|stats| stats.report_statistics(client_stats));

                if let Some(reported) = reported {
                    if let Some(summary) = reported.summary {
                        alvr_events::send_event(EventType::StatisticsSummary(summary));
                    }
                    if let Some(graph) = reported.graph {
                        alvr_events::send_event(EventType::GraphStatistics(graph));
                    }

                    ctx.events_sender
                        .send(ServerCoreEvent::GameRenderLatencyFeedback(
                            reported.game_time_latency,
                        ))
                        .ok();

                    let settings = crate::settings();
                    #[cfg(feature = "slice-stream-gpl")]
                    let feed_stock_bitrate = ctx.slice_stream_config.lock().is_none();
                    #[cfg(not(feature = "slice-stream-gpl"))]
                    let feed_stock_bitrate = true;
                    if feed_stock_bitrate {
                        ctx.bitrate_manager.lock().report_frame_latencies(
                            &settings.video.bitrate.mode,
                            timestamp,
                            reported.network_latency,
                            decoder_latency,
                        );
                    }
                }
            }
        }
    });

    // ---------- CONTROL SEND STREAM ----------

    let control_sender = Arc::new(Mutex::new(
        socket.request_stream(CONTROL, SocketTransport::Tcp),
    ));
    #[cfg(feature = "slice-stream-gpl")]
    {
        *ctx.slice_control_sender.lock() = Some(Arc::clone(&control_sender));
    }

    let real_time_update_thread = thread::spawn({
        let control_sender = Arc::clone(&control_sender);
        let streaming = Arc::clone(&streaming);
        move || {
            let mut previous_config = None;
            while streaming.value() {
                let config = RealTimeConfig::from_settings(&crate::settings());

                let same_config = previous_config.as_ref().is_some_and(|prev| config == *prev);
                if !same_config {
                    previous_config = Some(config.clone());

                    control_sender
                        .lock()
                        .send_header(&ServerControlPacket::RealTimeConfig(config))
                        .ok();
                }

                thread::sleep(REAL_TIME_UPDATE_INTERVAL);
            }
        }
    });

    let keepalive_thread = thread::spawn({
        let control_sender = Arc::clone(&control_sender);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let streaming = Arc::clone(&streaming);
        move || {
            while streaming.value() {
                if let Err(e) = control_sender
                    .lock()
                    .send_header(&ServerControlPacket::KeepAlive)
                {
                    info!("Client disconnected. Cause: {e:?}");

                    disconnect_notif.notify_one();

                    return;
                }

                thread::sleep(KEEPALIVE_INTERVAL);
            }
        }
    });

    // ---------- CONTROL RECEIVE STREAM ----------

    let client_controller_battery_seen: Arc<Mutex<[Option<Instant>; 2]>> =
        Arc::new(Mutex::new([None, None]));

    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let client_controller_battery_seen = Arc::clone(&client_controller_battery_seen);

        let controllers_config = session_manager_lock
            .settings()
            .headset
            .controllers
            .as_option();
        let mut controller_button_mapping_manager = controllers_config.map(|config| {
            if let Some(mappings) = &config.button_mappings {
                ButtonMappingManager::new_manual(mappings)
            } else {
                ButtonMappingManager::new_automatic(
                    &CONTROLLER_PROFILE_INFO
                        .get(&alvr_common::hash_string(QUEST_CONTROLLER_PROFILE_PATH))
                        .unwrap()
                        .button_set,
                    &config.emulation_mode,
                    &config.button_mapping_config,
                )
            }
        });
        let controllers_emulation_mode =
            controllers_config.map(|config| config.emulation_mode.clone());

        let disconnect_notif = Arc::clone(&disconnect_notif);
        let control_sender = Arc::clone(&control_sender);
        let streaming = Arc::clone(&streaming);
        let client_hostname = client_hostname.clone();

        let mut control_receiver =
            socket.subscribe_to_stream(CONTROL, SocketTransport::Tcp, MAX_UNREAD_PACKETS);
        move || {
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while streaming.value() {
                let packet = match control_receiver.recv_header(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            info!("Client disconnected. Timeout");
                            break;
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");
                        break;
                    }
                };

                match packet {
                    ClientControlPacket::PlayspaceSync(packet) => {
                        if !initial_settings.headset.tracking_ref_only {
                            let session_manager_lock = SESSION_MANAGER.read();
                            let config = &session_manager_lock.settings().headset;
                            ctx.tracking_manager
                                .write()
                                .recenter(&config.recentering_mode);

                            let area = packet.unwrap_or(Vec2::new(2.0, 2.0));
                            let wh = area.x * area.y;
                            if wh.is_finite() && wh > 0.0 {
                                info!("Received new playspace with size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(area))
                                    .ok();
                            } else {
                                warn!("Received invalid playspace size: {}", area);
                                ctx.events_sender
                                    .send(ServerCoreEvent::PlayspaceSync(Vec2::new(2.0, 2.0)))
                                    .ok();
                            }
                        }
                    }
                    ClientControlPacket::RequestIdr => {
                        #[cfg(feature = "slice-stream-gpl")]
                        if let Some(slice_cfg) = ctx.slice_stream_config.lock().clone() {
                            let slice_count = usize::from(slice_cfg.slice_count).min(MAX_SLICES);
                            let configs_to_send: Vec<(
                                usize,
                                alvr_packets::DecoderInitializationConfig,
                            )> = {
                                let guard = ctx.slice_decoder_configs.lock();
                                guard[..slice_count]
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, c)| c.clone().map(|cfg| (i, cfg)))
                                    .collect()
                            };
                            for (i, cfg) in configs_to_send {
                                if control_sender
                                    .lock()
                                    .send_header(&ServerControlPacket::DecoderConfig(cfg))
                                    .is_ok()
                                {
                                    ctx.slice_decoder_config_sent_mask
                                        .fetch_or(1u32 << i, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            let mask = active_mask_for_count(slice_cfg.slice_count);
                            ctx.slice_corrupted_mask
                                .fetch_or(mask, std::sync::atomic::Ordering::SeqCst);
                            ctx.events_sender
                                .send(ServerCoreEvent::RequestSliceIDR(mask))
                                .ok();
                            disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
                            continue;
                        }
                        if let Some(config) = ctx.decoder_config.lock().clone() {
                            control_sender
                                .lock()
                                .send_header(&ServerControlPacket::DecoderConfig(config))
                                .ok();
                        }
                        ctx.events_sender.send(ServerCoreEvent::RequestIDR).ok();
                    }
                    ClientControlPacket::LocalViewParams(params) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::LocalViewParams(params))
                            .ok();
                    }
                    ClientControlPacket::Battery(mut packet) => {
                        if !packet.gauge_value.is_finite() {
                            warn!(
                                "Ignoring non-finite battery gauge value ({}) for device {:#x}",
                                packet.gauge_value, packet.device_id
                            );
                        } else {
                            packet.gauge_value = packet.gauge_value.clamp(0.0, 1.0);
                            if packet.device_id == *HAND_LEFT_ID {
                                client_controller_battery_seen.lock()[0] = Some(Instant::now());
                            } else if packet.device_id == *HAND_RIGHT_ID {
                                client_controller_battery_seen.lock()[1] = Some(Instant::now());
                            }
                            ctx.events_sender
                                .send(ServerCoreEvent::Battery(packet.clone()))
                                .ok();

                            if let Some(stats) = &mut *ctx.statistics_manager.write() {
                                stats.report_battery(
                                    packet.device_id,
                                    packet.gauge_value,
                                    packet.is_plugged,
                                );
                            }
                        }
                    }
                    ClientControlPacket::Buttons(entries) => {
                        {
                            let session_manager_lock = SESSION_MANAGER.read();
                            if session_manager_lock
                                .settings()
                                .extra
                                .logging
                                .log_button_presses
                            {
                                alvr_events::send_event(EventType::Buttons(
                                    entries
                                        .iter()
                                        .map(|e| ButtonEvent {
                                            path: BUTTON_INFO.get(&e.path_id).map_or_else(
                                                || format!("Unknown (ID: {:#16x})", e.path_id),
                                                |info| info.path.to_owned(),
                                            ),
                                            value: e.value,
                                        })
                                        .collect(),
                                ));
                            }
                        }

                        if let Some(manager) = &mut controller_button_mapping_manager {
                            let button_entries = entries
                                .iter()
                                .flat_map(|entry| manager.map_button(entry))
                                .collect::<Vec<_>>();

                            if !button_entries.is_empty() {
                                ctx.events_sender
                                    .send(ServerCoreEvent::Buttons(button_entries))
                                    .ok();
                            }
                        };
                    }
                    ClientControlPacket::ActiveInteractionProfile { input_ids, .. } => {
                        controller_button_mapping_manager = if let Switch::Enabled(config) =
                            &SESSION_MANAGER.read().settings().headset.controllers
                        {
                            if let Some(mappings) = &config.button_mappings {
                                Some(ButtonMappingManager::new_manual(mappings))
                            } else {
                                controllers_emulation_mode.as_ref().map(|emulation_mode| {
                                    ButtonMappingManager::new_automatic(
                                        &input_ids,
                                        emulation_mode,
                                        &config.button_mapping_config,
                                    )
                                })
                            }
                        } else {
                            None
                        };
                    }
                    ClientControlPacket::Log { level, message } => {
                        info!("Client {client_hostname}: [{level:?}] {message}")
                    }
                    ClientControlPacket::KeepAlive | ClientControlPacket::StreamReady => (),
                    ClientControlPacket::ProximityState(headset_is_worn) => {
                        ctx.events_sender
                            .send(ServerCoreEvent::ProximityState(headset_is_worn))
                            .ok();
                    }
                    ClientControlPacket::Reserved(_) => (),
                    ClientControlPacket::ReservedBuffer(buf) => {
                        #[cfg(feature = "slice-stream-gpl")]
                        if buf.len() >= 4 && buf[..4] == SLICE_CONTROL_MAGIC {
                            match SliceControlMessage::decode(&buf) {
                                Ok(SliceControlMessage::RequestSliceIdr {
                                    slice_mask,
                                    reason,
                                    last_good_timestamp_ns,
                                }) => {
                                    if let Some(slice_cfg) = ctx.slice_stream_config.lock().clone()
                                    {
                                        let effective_mask = slice_mask
                                            & active_mask_for_count(slice_cfg.slice_count);
                                        if effective_mask != 0 {
                                            info!(
                                                "[slice-stream] Received RequestSliceIdr mask=0x{effective_mask:x} reason={reason:?} last_good_ts={last_good_timestamp_ns}"
                                            );
                                            let slice_count =
                                                usize::from(slice_cfg.slice_count).min(MAX_SLICES);
                                            let configs_to_send: Vec<(
                                                usize,
                                                alvr_packets::DecoderInitializationConfig,
                                            )> = {
                                                let guard = ctx.slice_decoder_configs.lock();
                                                (0..slice_count)
                                                    .filter(|&i| {
                                                        (effective_mask & (1u32 << i)) != 0
                                                    })
                                                    .filter_map(|i| {
                                                        guard[i].clone().map(|cfg| (i, cfg))
                                                    })
                                                    .collect()
                                            };
                                            for (i, cfg) in configs_to_send {
                                                if control_sender
                                                    .lock()
                                                    .send_header(
                                                        &ServerControlPacket::DecoderConfig(cfg),
                                                    )
                                                    .is_ok()
                                                {
                                                    ctx.slice_decoder_config_sent_mask.fetch_or(
                                                        1u32 << i,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                }
                                            }
                                            ctx.slice_corrupted_mask.fetch_or(
                                                effective_mask,
                                                std::sync::atomic::Ordering::SeqCst,
                                            );
                                            ctx.events_sender
                                                .send(ServerCoreEvent::RequestSliceIDR(
                                                    effective_mask,
                                                ))
                                                .ok();
                                        }
                                    }
                                }
                                Ok(SliceControlMessage::SliceTelemetryAck {
                                    received_slice_mask,
                                    last_frame_timestamp_ns,
                                }) => {
                                    debug!(
                                        "[slice-stream] SliceTelemetryAck mask=0x{received_slice_mask:x} ts={last_frame_timestamp_ns}"
                                    );
                                }
                                Err(e) => {
                                    warn!(
                                        "[slice-stream] Failed to decode SLCE control message: {e}"
                                    );
                                }
                            }
                        }
                        #[cfg(not(feature = "slice-stream-gpl"))]
                        let _ = buf;
                    }
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }

            disconnect_notif.notify_one()
        }
    });

    // ---------- SOCKET POLLERS ----------

    let (mut tcp_poller, maybe_udp_poller) = socket.into_pollers();
    let tcp_receive_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let streaming = Arc::clone(&streaming);
        move || {
            while streaming.value() {
                match tcp_poller.poll() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        info!("Client disconnected. Cause: {e}");

                        disconnect_notif.notify_one();

                        return;
                    }
                }
            }
        }
    });
    let maybe_udp_receive_thread = maybe_udp_poller.map(|mut udp_poller| {
        thread::spawn({
            let streaming = Arc::clone(&streaming);
            move || {
                while streaming.value() {
                    match udp_poller.poll() {
                        Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                        Err(e) => warn!("UDP receive error: {e}"),
                    }
                }
            }
        })
    });

    let adb_controller_battery_thread = if client_platform_string
        .to_ascii_lowercase()
        .contains("quest")
        && let Some(adb_path) = FILESYSTEM_LAYOUT
            .get()
            .and_then(alvr_adb::commands::get_adb_path)
    {
        let ctx = Arc::clone(&ctx);
        let streaming = Arc::clone(&streaming);
        let client_controller_battery_seen = Arc::clone(&client_controller_battery_seen);
        Some(thread::spawn(move || {
            const INITIAL_OPENXR_GRACE: Duration = Duration::from_secs(2);
            const OPENXR_FRESH_WINDOW: Duration = Duration::from_secs(15);
            const POLL_INTERVAL: Duration = Duration::from_secs(5);
            const NO_DEVICE_BACKOFF: Duration = Duration::from_secs(15);
            const SLEEP_SLICE: Duration = Duration::from_millis(250);

            fn sleep_while_streaming(streaming: &RelaxedAtomic, duration: Duration) {
                let deadline = Instant::now() + duration;
                while streaming.value() && Instant::now() < deadline {
                    thread::sleep(
                        SLEEP_SLICE.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
            }

            sleep_while_streaming(&streaming, INITIAL_OPENXR_GRACE);

            let mut logged_active = false;
            while streaming.value() {
                let (need_left, need_right) = {
                    let seen = client_controller_battery_seen.lock();
                    let is_stale = |t: Option<Instant>| {
                        t.is_none_or(|instant| instant.elapsed() > OPENXR_FRESH_WINDOW)
                    };
                    (is_stale(seen[0]), is_stale(seen[1]))
                };

                if !need_left && !need_right {
                    sleep_while_streaming(&streaming, NO_DEVICE_BACKOFF);
                    continue;
                }

                let device_serial =
                    alvr_adb::commands::list_devices(&adb_path)
                        .ok()
                        .and_then(|devices| {
                            devices.into_iter().find_map(|d| {
                                let is_online =
                                    matches!(d.connection_state, Some(AdbConnectionState::Device));
                                let serial = d.serial?;
                                (is_online && !serial.starts_with("127.0.0.1")).then_some(serial)
                            })
                        });

                let Some(serial) = device_serial else {
                    sleep_while_streaming(&streaming, NO_DEVICE_BACKOFF);
                    continue;
                };

                match alvr_adb::commands::get_quest_controller_batteries(&adb_path, &serial) {
                    Ok(batteries) => {
                        let mut reported_any = false;
                        for (needed, maybe_bat, device_id) in [
                            (need_left, batteries.left, *HAND_LEFT_ID),
                            (need_right, batteries.right, *HAND_RIGHT_ID),
                        ] {
                            if needed && let Some(bat) = maybe_bat {
                                reported_any = true;
                                ctx.events_sender
                                    .send(ServerCoreEvent::Battery(BatteryInfo {
                                        device_id,
                                        gauge_value: bat.gauge_value,
                                        is_plugged: bat.is_plugged,
                                    }))
                                    .ok();

                                if let Some(stats) = &mut *ctx.statistics_manager.write() {
                                    stats.report_battery(
                                        device_id,
                                        bat.gauge_value,
                                        bat.is_plugged,
                                    );
                                }
                            }
                        }

                        if reported_any && !logged_active {
                            let fmt_pct = |b: Option<alvr_adb::ControllerBattery>| {
                                b.map_or_else(
                                    || "N/A".to_owned(),
                                    |v| format!("{}%", (v.gauge_value * 100.0).round() as u32),
                                )
                            };
                            info!(
                                "Controller battery fallback active via ADB OVRRemoteService \
                                (device {serial}): left={}, right={}",
                                fmt_pct(batteries.left),
                                fmt_pct(batteries.right),
                            );
                            logged_active = true;
                        }
                        sleep_while_streaming(&streaming, POLL_INTERVAL);
                    }
                    Err(e) => {
                        debug!("ADB Quest controller battery query failed for {serial}: {e}");
                        sleep_while_streaming(&streaming, NO_DEVICE_BACKOFF);
                    }
                }
            }
        }))
    } else {
        None
    };

    let lifecycle_check_thread = thread::spawn({
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let streaming = Arc::clone(&streaming);
        let client_hostname = client_hostname.clone();
        let ctx = Arc::clone(&ctx);
        #[cfg(feature = "slice-stream-gpl")]
        let slice_failure = negotiated_slice_stream.as_ref().map(|_| Arc::clone(&ctx));
        move || {
            while streaming.value()
                && SESSION_MANAGER
                    .read()
                    .client_list()
                    .get(&client_hostname)
                    .is_some_and(|c| c.connection_state == ConnectionState::Streaming)
                && *lifecycle_state.read() == LifecycleState::Resumed
            {
                if ctx
                    .encoder_failed
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    *ctx.failed_encoder_config.lock() = Some((new_hash, codec));
                    break;
                }
                thread::sleep(STREAMING_RECV_TIMEOUT);
                #[cfg(feature = "slice-stream-gpl")]
                if slice_failure.as_ref().is_some_and(|ctx| {
                    ctx.slice_encoder_failed
                        .load(std::sync::atomic::Ordering::Relaxed)
                }) {
                    break;
                }
            }

            streaming.set(false);
            disconnect_notif.notify_one()
        }
    });

    if initial_settings.connection.enable_on_connect_script {
        let on_connect_script = FILESYSTEM_LAYOUT.get().map(|l| l.connect_script()).unwrap();
        info!(
            "Running on connect script (connect): {}",
            on_connect_script.display()
        );
        if let Err(e) = Command::new(&on_connect_script)
            .env("ACTION", "connect")
            .spawn()
        {
            warn!("Failed to run connect script: {e}");
        }
    }
    if initial_settings.extra.capture.startup_video_recording {
        info!("Creating recording file");
        crate::create_recording_file(&ctx, session_manager_lock.settings());
    }

    let cached_hmd_config = &session_manager_lock.session().steamvr_hmd_init_config;
    if cached_hmd_config.target_eye_resolution_width != emulated_headset_view_resolution.x
        || cached_hmd_config.target_eye_resolution_height != emulated_headset_view_resolution.y
    {
        session_manager_lock.session_mut().steamvr_hmd_init_config = new_steamvr_hmd_init_config;
    }

    session_manager_lock.update_client_connections(
        client_hostname.clone(),
        ClientConnectionsAction::SetConnectionState(ConnectionState::Streaming),
    );

    ctx.events_sender
        .send(ServerCoreEvent::ClientConnected(
            ServerNegotiatedStreamingConfig {
                transcoding_view_resolution,
                emulated_headset_view_resolution,
                refresh_rate: fps as _,
                foveated_encoding,
                nonlinear_foveation,
                codec,
                h264_profile: encoder_profile,
                use_10bit_encoder: enable_10_bits_encoding,
                sdr_10bit,
                encoding_gamma,
                enable_hdr,
                #[cfg(feature = "slice-stream-gpl")]
                slice_stream: negotiated_slice_stream.clone(),
            },
        ))
        .ok();

    #[cfg(feature = "slice-stream-gpl")]
    if let Some(ref slice_cfg) = negotiated_slice_stream {
        let slice_count = usize::from(slice_cfg.slice_count).min(MAX_SLICES);
        let cached_to_replay: Vec<(usize, alvr_packets::DecoderInitializationConfig)> = {
            let guard = ctx.slice_decoder_configs.lock();
            guard[..slice_count]
                .iter()
                .enumerate()
                .filter_map(|(i, c)| c.clone().map(|cfg| (i, cfg)))
                .collect()
        };
        for (i, cfg) in cached_to_replay {
            info!(
                "[slice-stream] Replaying cached DecoderConfig for slice {i} (codec={:?}, bytes={})",
                cfg.codec,
                cfg.config_buffer.len()
            );
            if control_sender
                .lock()
                .send_header(&ServerControlPacket::DecoderConfig(cfg))
                .is_ok()
            {
                ctx.slice_decoder_config_sent_mask
                    .fetch_or(1u32 << i, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let active_mask = active_mask_for_count(slice_cfg.slice_count);
        ctx.events_sender
            .send(ServerCoreEvent::RequestSliceIDR(active_mask))
            .ok();
    }

    dbg_connection!("connection_pipeline: Threads initialized; unlocking streams");
    alvr_common::wait_rwlock(&disconnect_notif, &mut session_manager_lock);
    dbg_connection!("connection_pipeline: Begin connection shutdown");

    // This requests shutdown from threads
    streaming.set(false);
    *ctx.video_channel_sender.lock() = None;
    *ctx.haptics_sender.lock() = None;
    #[cfg(feature = "slice-stream-gpl")]
    {
        ctx.slice_video_senders.lock().clear();
        *ctx.slice_control_sender.lock() = None;
        *ctx.slice_stream_config.lock() = None;
        *ctx.slice_telemetry_joiner.lock() = None;
        ctx.slice_decoder_config_sent_mask
            .store(0, std::sync::atomic::Ordering::SeqCst);
        ctx.slice_corrupted_mask
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    crate::stop_recording(&ctx);

    session_manager_lock.update_client_connections(
        client_hostname,
        ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
    );

    let enable_on_disconnect_script = session_manager_lock
        .settings()
        .connection
        .enable_on_disconnect_script;
    if enable_on_disconnect_script {
        let on_disconnect_script = FILESYSTEM_LAYOUT
            .get()
            .map(|l| l.disconnect_script())
            .unwrap();
        info!(
            "Running on disconnect script (disconnect): {}",
            on_disconnect_script.display()
        );
        if let Err(e) = Command::new(&on_disconnect_script)
            .env("ACTION", "disconnect")
            .spawn()
        {
            warn!("Failed to run disconnect script: {e}");
        }
    }

    // Allow threads to shutdown correctly
    drop(session_manager_lock);

    // Ensure shutdown of threads
    dbg_connection!("connection_pipeline: Shutdown threads");
    video_send_thread.join().ok();
    #[cfg(feature = "slice-stream-gpl")]
    {
        for t in slice_send_threads {
            t.join().ok();
        }
        if let Some(t) = slice_telemetry_thread {
            t.join().ok();
        }
    }
    #[cfg(not(target_os = "linux"))]
    game_audio_thread.join().ok();
    #[cfg(not(target_os = "linux"))]
    microphone_thread.join().ok();
    #[cfg(target_os = "linux")]
    audio_thread.join().ok();
    tracking_receive_thread.join().ok();
    statistics_thread.join().ok();
    real_time_update_thread.join().ok();
    control_receive_thread.join().ok();
    tcp_receive_thread.join().ok();
    if let Some(thread) = maybe_udp_receive_thread {
        thread.join().ok();
    }
    keepalive_thread.join().ok();
    if let Some(thread) = adb_controller_battery_thread {
        thread.join().ok();
    }
    lifecycle_check_thread.join().ok();

    ctx.events_sender
        .send(ServerCoreEvent::ClientDisconnected)
        .ok();

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

#[cfg(all(
    test,
    feature = "slice-stream-gpl",
    any(target_os = "windows", target_os = "linux")
))]
mod foveation_tests {
    use super::*;
    use alvr_packets::{VideoStreamingCapabilities, VideoStreamingCapabilitiesExt};
    use alvr_session::NonlinearFoveationConfig;

    #[test]
    fn nonlinear_foveation_requires_capability_and_preserves_legacy_fallback() {
        let resolution = UVec2::new(1920, 1600);
        let capabilities = VideoStreamingCapabilities {
            default_view_resolution: resolution,
            max_view_resolution: resolution,
            refresh_rates: vec![90.0],
            microphone_sample_rate: 48000,
            foveated_encoding: true,
            encoder_high_profile: false,
            encoder_10_bits: false,
            encoder_av1: false,
            prefer_10bit: false,
            preferred_encoding_gamma: 1.0,
            prefer_hdr: false,
            ext_str: "{}".into(),
        };
        let mut settings = alvr_session::SessionConfig::default().to_settings();
        let legacy = negotiate_foveated_encoding(&settings, &capabilities, resolution, true);
        let Switch::Enabled(config) = &mut settings.video.foveated_encoding else {
            panic!("Expected default foveated encoding to be enabled");
        };
        config.algorithm = FoveatedEncodingAlgorithm::Nonlinear(NonlinearFoveationConfig {
            encoded_scale: [0.6, 1.0],
            center_shift: [0.25, -0.5],
        });
        assert_eq!(
            negotiate_foveated_encoding(&settings, &capabilities, resolution, true),
            legacy
        );

        let capabilities = capabilities.with_ext(VideoStreamingCapabilitiesExt {
            nonlinear_foveation: true,
            ..Default::default()
        });
        assert_eq!(
            negotiate_foveated_encoding(&settings, &capabilities, resolution, false),
            legacy
        );
        let (params, nonlinear) =
            negotiate_foveated_encoding(&settings, &capabilities, resolution, true);
        let params = params.unwrap();
        assert!(nonlinear);
        assert_eq!(params.encoded_view_resolution, [1152, 1600]);
        assert_eq!(params.view_ratio, [0.6, 1.0]);
        assert_eq!(params.center_shifts, [[0.25, -0.5], [-0.25, -0.5]]);
    }
}

#[cfg(test)]
mod usb_ncm_arbiter_tests {
    use super::*;
    use std::net::{Ipv6Addr, SocketAddrV6};

    #[test]
    fn wireless_connects_with_zero_delay_when_no_usb_ncm_signals() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();

        assert_eq!(
            arbiter.evaluate(t0, UsbNcmSignals::default()),
            WirelessDeferDecision::AllowWireless
        );
    }

    #[test]
    fn client_pending_holds_wifi_for_horizon_os_30s_window_then_falls_back() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let pending = UsbNcmSignals {
            client_usb_ncm_pending: true,
            ..Default::default()
        };

        assert_eq!(
            arbiter.evaluate(t0, pending),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::ClientPending,
                started_wait: true,
            }
        );
        assert_eq!(
            arbiter.evaluate(t0 + Duration::from_secs(29), pending),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::ClientPending,
                started_wait: false,
            }
        );

        assert_eq!(
            arbiter.evaluate(t0 + USB_NCM_CLIENT_PENDING_GRACE, pending),
            WirelessDeferDecision::TimedOutFallback {
                reason: UsbNcmWaitReason::ClientPending,
                waited: USB_NCM_CLIENT_PENDING_GRACE,
            }
        );
        // Subsequent ticks stay in fallback without re-triggering timeout logs.
        assert_eq!(
            arbiter.evaluate(t0 + Duration::from_secs(35), pending),
            WirelessDeferDecision::AllowWireless
        );
    }

    #[test]
    fn unplugging_during_wait_immediately_releases_wifi() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();

        assert_eq!(
            arbiter.evaluate(
                t0,
                UsbNcmSignals {
                    client_usb_ncm_pending: true,
                    ..Default::default()
                }
            ),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::ClientPending,
                started_wait: true,
            }
        );

        assert_eq!(
            arbiter.evaluate(t0 + Duration::from_secs(2), UsbNcmSignals::default()),
            WirelessDeferDecision::AllowWireless
        );
    }

    #[test]
    fn client_pending_to_ready_handoff_grants_host_adapter_bringup_window() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();

        // User takes 25s to approve Horizon OS USB NCM consent dialog.
        arbiter.evaluate(
            t0,
            UsbNcmSignals {
                client_usb_ncm_pending: true,
                ..Default::default()
            },
        );
        // At t=25s, Quest clears ncm_pending and advertises ncm_addrs while Windows enumerates UsbNcm.
        let t_consent = t0 + Duration::from_secs(25);
        let ready_handoff = UsbNcmSignals {
            client_advertises_usb_ncm: true,
            host_usb_ncm_present: true,
            ..Default::default()
        };
        assert_eq!(
            arbiter.evaluate(t_consent, ready_handoff),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: false,
            }
        );
        // Still held at t=33s (past original 30s deadline) while host UsbNcm finishes DAD/mDNS.
        assert_eq!(
            arbiter.evaluate(t_consent + Duration::from_secs(8), ready_handoff),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: false,
            }
        );
        // Falls back cleanly if host adapter never becomes reachable after 12s handoff window.
        assert_eq!(
            arbiter.evaluate(t_consent + USB_NCM_HOST_ADAPTER_GRACE, ready_handoff),
            WirelessDeferDecision::TimedOutFallback {
                reason: UsbNcmWaitReason::HostBringingUp,
                waited: Duration::from_secs(37),
            }
        );
    }

    #[test]
    fn transient_ncm_endpoint_failure_holds_wifi_instead_of_immediate_fallback() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let transient_fail = UsbNcmSignals {
            has_usb_ncm_endpoints: true,
            ..Default::default()
        };

        assert_eq!(
            arbiter.evaluate(t0, transient_fail),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
        assert_eq!(
            arbiter.evaluate(t0 + Duration::from_secs(5), transient_fail),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: false,
            }
        );
        assert_eq!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, transient_fail),
            WirelessDeferDecision::TimedOutFallback {
                reason: UsbNcmWaitReason::HostBringingUp,
                waited: USB_NCM_HOST_ADAPTER_GRACE,
            }
        );
    }

    #[test]
    fn host_timeout_rearms_when_client_starts_new_ncm_request() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let host_only = UsbNcmSignals {
            host_usb_ncm_present: true,
            ..Default::default()
        };

        arbiter.evaluate(t0, host_only);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, host_only),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        let t_rearm = t0 + Duration::from_secs(15);
        assert_eq!(
            arbiter.evaluate(
                t_rearm,
                UsbNcmSignals {
                    client_usb_ncm_pending: true,
                    host_usb_ncm_present: true,
                    ..Default::default()
                }
            ),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::ClientPending,
                started_wait: true,
            }
        );
    }

    #[test]
    fn sleep_drop_then_host_adapter_wake_rearms_and_still_times_out_bounded() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let host_present = UsbNcmSignals {
            host_usb_ncm_present: true,
            ..Default::default()
        };

        // Headset sleeps >12s with host UsbNcm still visible -> times out into fallback.
        arbiter.evaluate(t0, host_present);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, host_present),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        // Deep sleep suspends USB gadget (host adapter disappears) -> Idle / AllowWireless.
        let t_deep_sleep = t0 + Duration::from_secs(20);
        assert_eq!(
            arbiter.evaluate(t_deep_sleep, UsbNcmSignals::default()),
            WirelessDeferDecision::AllowWireless
        );

        // Headset wakes -> Windows re-enumerates UsbNcm (false -> true) -> re-arms 12s hold!
        let t_wake = t0 + Duration::from_secs(30);
        assert_eq!(
            arbiter.evaluate(t_wake, host_present),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
        // Bounded: if it fails to connect again after 12s, falls back cleanly (no infinite hold).
        assert_eq!(
            arbiter.evaluate(t_wake + USB_NCM_HOST_ADAPTER_GRACE, host_present),
            WirelessDeferDecision::TimedOutFallback {
                reason: UsbNcmWaitReason::HostBringingUp,
                waited: USB_NCM_HOST_ADAPTER_GRACE,
            }
        );
        assert_eq!(
            arbiter.evaluate(t_wake + Duration::from_secs(15), host_present),
            WirelessDeferDecision::AllowWireless
        );
    }

    #[test]
    fn timed_out_client_pending_rearms_on_fresh_wake_rising_edge() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let both = UsbNcmSignals {
            client_usb_ncm_pending: true,
            host_usb_ncm_present: true,
            ..Default::default()
        };
        let host_only = UsbNcmSignals {
            host_usb_ncm_present: true,
            ..Default::default()
        };

        // First pending request times out after 30s.
        arbiter.evaluate(t0, both);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_CLIENT_PENDING_GRACE, both),
            WirelessDeferDecision::TimedOutFallback {
                reason: UsbNcmWaitReason::ClientPending,
                ..
            }
        ));

        // Client clears pending while host adapter stays present (still timed out / AllowWireless).
        let t_clear = t0 + Duration::from_secs(32);
        assert_eq!(
            arbiter.evaluate(t_clear, host_only),
            WirelessDeferDecision::AllowWireless
        );

        // Headset wakes and starts a fresh Horizon OS NCM request (false -> true) -> re-arms 30s!
        let t_wake = t0 + Duration::from_secs(40);
        assert_eq!(
            arbiter.evaluate(t_wake, both),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::ClientPending,
                started_wait: true,
            }
        );
    }

    #[test]
    fn timed_out_rearms_on_fresh_ncm_endpoints_and_advertised_ncm_rising_edges() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let host_only = UsbNcmSignals {
            host_usb_ncm_present: true,
            ..Default::default()
        };

        arbiter.evaluate(t0, host_only);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, host_only),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        // Fresh NCM IPv6 link-local endpoint appears (false -> true) with transient DAD failure.
        let t_ep_wake = t0 + Duration::from_secs(20);
        let with_ep = UsbNcmSignals {
            host_usb_ncm_present: true,
            has_usb_ncm_endpoints: true,
            ..Default::default()
        };
        assert_eq!(
            arbiter.evaluate(t_ep_wake, with_ep),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );

        // Even if that times out, a fresh `client_advertises_usb_ncm` rising edge re-arms once.
        assert!(matches!(
            arbiter.evaluate(t_ep_wake + USB_NCM_HOST_ADAPTER_GRACE, with_ep),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));
        let t_adv_wake = t_ep_wake + Duration::from_secs(15);
        assert_eq!(
            arbiter.evaluate(
                t_adv_wake,
                UsbNcmSignals {
                    host_usb_ncm_present: true,
                    has_usb_ncm_endpoints: true,
                    client_advertises_usb_ncm: true,
                    ..Default::default()
                }
            ),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
    }

    #[test]
    fn host_adapter_rising_edge_while_still_timed_out_on_other_signal_rearms() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let adv_only = UsbNcmSignals {
            client_advertises_usb_ncm: true,
            ..Default::default()
        };

        // Timed out while client advertised ncm_addrs but host UsbNcm had not enumerated yet.
        arbiter.evaluate(t0, adv_only);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, adv_only),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        // Windows finally enumerates UsbNcm (host_usb_ncm_present: false -> true) -> re-arms!
        let t_host_up = t0 + Duration::from_secs(15);
        assert_eq!(
            arbiter.evaluate(
                t_host_up,
                UsbNcmSignals {
                    client_advertises_usb_ncm: true,
                    host_usb_ncm_present: true,
                    ..Default::default()
                }
            ),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
    }

    #[test]
    fn wireless_discovery_excludes_usb_ncm_endpoints_when_wired_client_is_enabled() {
        let ncm_ep = DiscoveredEndpoint {
            addr: SocketAddr::V6(SocketAddrV6::new(
                "fe80::1".parse::<Ipv6Addr>().unwrap(),
                9944,
                0,
                17,
            )),
            is_usb_ncm: true,
        };
        let wifi_ep = DiscoveredEndpoint {
            addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 31, 10), 9944)),
            is_usb_ncm: false,
        };

        let when_wired_enabled =
            filter_wireless_candidate_endpoints(vec![ncm_ep.clone(), wifi_ep.clone()], true, true);
        assert_eq!(when_wired_enabled, vec![wifi_ep.clone()]);

        let when_wired_disabled =
            filter_wireless_candidate_endpoints(vec![ncm_ep.clone(), wifi_ep.clone()], true, false);
        assert_eq!(when_wired_disabled, vec![ncm_ep, wifi_ep.clone()]);

        let when_ncm_disabled = filter_wireless_candidate_endpoints(
            vec![
                DiscoveredEndpoint {
                    addr: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(169, 254, 1, 2), 9944)),
                    is_usb_ncm: true,
                },
                wifi_ep.clone(),
            ],
            false,
            false,
        );
        assert_eq!(when_ncm_disabled, vec![wifi_ep]);
    }

    #[test]
    fn host_up_rising_edge_rearms_arbiter_while_present_stays_true() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let present_down = UsbNcmSignals {
            host_usb_ncm_present: true,
            host_usb_ncm_up: false,
            ..Default::default()
        };

        arbiter.evaluate(t0, present_down);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, present_down),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        // Adapter stays present (never dropped to false) but transitions Down -> Up.
        let t_up = t0 + Duration::from_secs(15);
        assert_eq!(
            arbiter.evaluate(
                t_up,
                UsbNcmSignals {
                    host_usb_ncm_present: true,
                    host_usb_ncm_up: true,
                    ..Default::default()
                }
            ),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
    }

    #[test]
    fn arbiter_reset_after_wifi_disconnect_rearms_fresh_usb_ncm_hold() {
        let mut arbiter = UsbNcmArbiter::default();
        let t0 = Instant::now();
        let host_up = UsbNcmSignals {
            host_usb_ncm_present: true,
            host_usb_ncm_up: true,
            ..Default::default()
        };

        // Initial NCM hold times out -> fallback to Wi-Fi.
        arbiter.evaluate(t0, host_up);
        assert!(matches!(
            arbiter.evaluate(t0 + USB_NCM_HOST_ADAPTER_GRACE, host_up),
            WirelessDeferDecision::TimedOutFallback { .. }
        ));

        // While Wi-Fi session is active, discovery_loop resets the arbiter.
        arbiter.reset();

        // After Wi-Fi disconnects, the next evaluation starts a fresh bounded NCM hold.
        let t_disconnect = t0 + Duration::from_secs(40);
        assert_eq!(
            arbiter.evaluate(t_disconnect, host_up),
            WirelessDeferDecision::DeferWireless {
                reason: UsbNcmWaitReason::HostBringingUp,
                started_wait: true,
            }
        );
    }
}

#[cfg(test)]
mod restart_settings_tests {
    use super::*;

    #[test]
    fn hybrid_hand_skeleton_requires_restart_without_separate_trackers() {
        let mode = |enabled, separate, force_estimated| {
            let mut session = alvr_session::SessionConfig::default();
            let controllers = &mut session.session_settings.headset.controllers.content;
            controllers.hand_tracking_interaction.enabled = true;
            controllers.hand_skeleton.enabled = enabled;
            controllers.hand_skeleton.content.steamvr_input_2_0 = separate;
            controllers.hand_skeleton.content.force_estimated = force_estimated;
            let settings = session.to_settings();
            (
                settings.headset.controller_skeleton_is_estimated(),
                compute_restart_settings_hash(&session.steamvr_hmd_init_config, &settings),
            )
        };

        let (bindings_estimated, bindings_hash) = mode(true, false, false);
        let (estimated, hybrid_hash) = mode(true, false, true);
        let (separate_estimated, separate_hash) = mode(true, true, false);
        assert!(!bindings_estimated && estimated && separate_estimated);
        assert_ne!(bindings_hash, hybrid_hash);
        assert_ne!(hybrid_hash, separate_hash);
        assert_eq!(mode(true, true, true), (true, separate_hash));
        assert_eq!(mode(false, true, true), (false, bindings_hash));
    }

    #[test]
    fn startup_restart_hash_avoids_spurious_restart_but_catches_negotiated_and_live_setting_diffs()
    {
        let mut session = alvr_session::SessionConfig::default();
        // Case (a): fresh session.json boots with placeholder 800x900@60Hz.
        let fresh_startup_hash =
            compute_restart_settings_hash(&session.steamvr_hmd_init_config, &session.to_settings());
        let quest_hmd = SteamvrHmdInitConfig {
            eye_resolution_width: 2144,
            eye_resolution_height: 2336,
            target_eye_resolution_width: 2144,
            target_eye_resolution_height: 2336,
            refresh_rate: 90,
        };
        let negotiated_hash = compute_restart_settings_hash(&quest_hmd, &session.to_settings());
        assert_ne!(fresh_startup_hash, negotiated_hash);

        // Case (b): next boot loads quest_hmd + current settings even if persisted hash was stale/0.
        session.steamvr_hmd_init_config = quest_hmd.clone();
        session.restart_settings_hash = 0; // stale hash from older build or killed SteamVR
        let boot_settings = session.to_settings();
        let startup_hash =
            compute_restart_settings_hash(&session.steamvr_hmd_init_config, &boot_settings);
        let connect_hash = compute_restart_settings_hash(&quest_hmd, &boot_settings);
        assert_eq!(startup_hash, connect_hash);

        let mut changed_hmd = quest_hmd.clone();
        changed_hmd.target_eye_resolution_width += 32;
        changed_hmd.target_eye_resolution_height += 64;
        assert_eq!(
            startup_hash,
            compute_restart_settings_hash(&changed_hmd, &boot_settings)
        );
        changed_hmd.eye_resolution_width += 32;
        assert_ne!(
            startup_hash,
            compute_restart_settings_hash(&changed_hmd, &boot_settings)
        );
        changed_hmd.eye_resolution_width = quest_hmd.eye_resolution_width;
        changed_hmd.refresh_rate += 30;
        assert_ne!(
            startup_hash,
            compute_restart_settings_hash(&changed_hmd, &boot_settings)
        );

        let mut gaze_session = session.clone();
        gaze_session.session_settings.headset.face_tracking.enabled = true;
        gaze_session
            .session_settings
            .headset
            .face_tracking
            .content
            .sink
            .steamvr_eye_tracking = true;
        assert_ne!(
            startup_hash,
            compute_restart_settings_hash(&quest_hmd, &gaze_session.to_settings())
        );

        // Case (c): user changes a restart-requiring setting while SteamVR is already running.
        session.session_settings.video.encoder_config.use_10bit.set = true;
        session
            .session_settings
            .video
            .encoder_config
            .use_10bit
            .content = true;
        let edited_hash = compute_restart_settings_hash(&quest_hmd, &session.to_settings());
        assert_ne!(startup_hash, edited_hash);
    }
}
