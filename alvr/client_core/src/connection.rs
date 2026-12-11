#![allow(clippy::if_same_then_else)]

use crate::{
    ClientCapabilities, ClientCoreEvent, VideoFrameMetadata,
    logging_backend::{LOG_CHANNEL_SENDER, LogMirrorData},
    sockets::AnnouncerSocket,
    statistics::StatisticsManager,
    storage::Config,
};
use alvr_common::{
    ALVR_VERSION, AnyhowToCon, ConResult, ConnectionError, ConnectionState, LifecycleState,
    dbg_connection, debug, error,
    i18n::{tr, tr_with},
    info,
    parking_lot::{Condvar, Mutex, RwLock},
    wait_rwlock, warn,
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_common::{
    Fov, Pose, ToCon, ViewParams,
    glam::{Quat, Vec3},
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_packets::VIDEO_SLICE_TELEMETRY_STREAM_ID;
use alvr_packets::{
    AUDIO, CONTROL, ClientConnectionResult, ClientControlPacket, ClientStatistics,
    ConnectionAcceptedInfo, HAPTICS, Haptics, STATISTICS, ServerControlPacket, StreamConfigPacket,
    TRACKING, TrackingData, VIDEO, VideoPacketHeader, VideoStreamingCapabilities,
    VideoStreamingCapabilitiesExt,
};
use alvr_session::{SocketTransport, settings_schema::Switch};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{
    MAX_SLICES, SliceClientFrameMetrics, SliceControlMessage, SliceDecoderInitExt,
    SliceIdrRequestReason, SliceVideoPacketHeader, protocol::SliceViewParams,
};
use alvr_sockets::{
    HandshakeConnection, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT, PeerType, ServerConnectionResult,
    SocketConnection, SocketConnectionConfig, StreamSender,
};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(target_os = "android")]
use crate::audio;
#[cfg(not(target_os = "android"))]
use alvr_audio as audio;

fn initial_message() -> &'static str {
    tr(
        concat!(
            "Searching for streamer...\n",
            "Open ALVR on your PC then click \"Trust\"\n",
            "next to the device entry",
        ),
        concat!(
            "正在搜索串流端...\n",
            "请在电脑端打开 ALVR，\n",
            "然后点击设备条目旁的“信任”",
        ),
    )
}
fn success_connect_message() -> &'static str {
    tr(
        "Successful connection!\nPlease wait...",
        "连接成功！\n请稍候...",
    )
}
fn stream_starting_message() -> &'static str {
    tr(
        "The stream will begin soon\nPlease wait...",
        "串流即将开始\n请稍候...",
    )
}
fn server_restart_message() -> &'static str {
    tr(
        "The streamer is restarting\nPlease wait...",
        "串流端正在重启\n请稍候...",
    )
}
fn server_disconnected_message() -> &'static str {
    tr("The streamer has disconnected.", "串流端已断开连接。")
}
fn connection_timeout_message() -> &'static str {
    tr("Connection timeout.", "连接超时。")
}

const SOCKET_INIT_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const CONNECTION_RETRY_INTERVAL: Duration = Duration::from_secs(1);
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(50);
const HANDSHAKE_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const STREAMING_RECV_TIMEOUT: Duration = Duration::from_millis(500);
const USB_NCM_PENDING_POLL_INTERVAL: Duration = Duration::from_millis(100);

fn should_hold_listener_for_usb_ncm(state: &alvr_system_info::UsbNcmState) -> bool {
    matches!(state, alvr_system_info::UsbNcmState::Pending { .. })
}

fn should_trigger_usb_ncm_recovery(
    used_usb_ncm: bool,
    abnormal_disconnect: bool,
    lifecycle_state: &LifecycleState,
) -> bool {
    used_usb_ncm && abnormal_disconnect && *lifecycle_state == LifecycleState::Resumed
}

fn sleep_while_not_shutting_down(lifecycle_state: &RwLock<LifecycleState>, duration: Duration) {
    let deadline = Instant::now() + duration;
    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(SHUTDOWN_POLL_SLICE.min(remaining));
    }
}

const MAX_UNREAD_PACKETS: usize = 10; // Applies per stream
#[cfg(feature = "slice-stream-gpl")]
const SLICE_MAX_UNREAD_PACKETS: usize = 6; // Per-slice UDP/TCP receive buffer pool
#[cfg(feature = "slice-stream-gpl")]
const SLICE_INITIAL_SYNC_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const VIDEO_FRAME_METADATA_HISTORY_SIZE: usize = 128;

#[cfg(feature = "slice-stream-gpl")]
fn should_request_slice_initial_sync(last_req: Option<Instant>, now: Instant) -> bool {
    last_req
        .is_none_or(|prev| now.saturating_duration_since(prev) >= SLICE_INITIAL_SYNC_RETRY_INTERVAL)
}

pub type DecoderCallback = dyn FnMut(Duration, &[u8]) -> bool + Send;
#[cfg(feature = "slice-stream-gpl")]
pub type SliceDecoderCallback = dyn FnMut(u64, Duration, &[u8]) -> bool + Send;

#[cfg(feature = "slice-stream-gpl")]
fn slice_view_params_to_alvr(v: SliceViewParams) -> ViewParams {
    ViewParams {
        pose: Pose {
            orientation: Quat::from_array(v.orientation),
            position: Vec3::from_array(v.position),
        },
        fov: Fov {
            left: v.fov[0],
            right: v.fov[1],
            up: v.fov[2],
            down: v.fov[3],
        },
    }
}

#[cfg(feature = "slice-stream-gpl")]
pub(crate) fn send_slice_idr_request(
    ctx: &ConnectionContext,
    slice_mask: u32,
    reason: SliceIdrRequestReason,
    last_good_timestamp_ns: u64,
    last_good_frame_index: Option<u64>,
) {
    let payload = SliceControlMessage::RequestSliceIdr {
        slice_mask,
        reason,
        last_good_timestamp_ns,
    }
    .encode()
    .to_vec();

    if let Some(sender) = &mut *ctx.control_sender.lock() {
        sender
            .send_header(&ClientControlPacket::ReservedBuffer(payload))
            .ok();
    }
    if let Some(frame_index) = last_good_frame_index
        && let Some(stats) = &mut *ctx.statistics_manager.lock()
    {
        stats.report_slice_idr_requested(frame_index, slice_mask);
    }
    warn!(
        "[slice-stream] requesting partial IDR: slice_mask=0x{slice_mask:x} reason={reason:?} ts={last_good_timestamp_ns}"
    );
}

const STATISTICS_QUEUE_CAPACITY: usize = 16;

pub(crate) struct FrameStatistics {
    pub standard: Option<ClientStatistics>,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice: Option<SliceClientFrameMetrics>,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_frame_index: Option<u64>,
}

#[derive(Default)]
pub struct ConnectionContext {
    pub state: RwLock<ConnectionState>,
    pub disconnected_notif: Condvar,
    pub control_sender: Mutex<Option<StreamSender<ClientControlPacket>>>,
    pub tracking_sender: Mutex<Option<StreamSender<TrackingData>>>,
    statistics_queue: Mutex<Option<VecDeque<FrameStatistics>>>,
    statistics_ready: Condvar,
    statistics_dropped: AtomicU64,
    pub statistics_manager: Mutex<Option<StatisticsManager>>,
    pub decoder_callback: Mutex<Option<Box<DecoderCallback>>>,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_decoder_callbacks: [Mutex<Option<Box<SliceDecoderCallback>>>; MAX_SLICES],
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_decoder_failed: AtomicBool,
    pub video_frame_metadata_queue: Mutex<VecDeque<(Duration, VideoFrameMetadata)>>,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_frame_metadata_queue: Mutex<VecDeque<(u64, VideoFrameMetadata)>>,
    pub max_prediction: RwLock<Duration>,
}

impl ConnectionContext {
    pub(crate) fn enqueue_statistics(&self, snapshot: FrameStatistics) {
        let Some(mut guard) = self.statistics_queue.try_lock() else {
            self.statistics_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(queue) = guard.as_mut() else {
            return;
        };
        if queue.len() == STATISTICS_QUEUE_CAPACITY {
            queue.pop_front();
            self.statistics_dropped.fetch_add(1, Ordering::Relaxed);
        }
        queue.push_back(snapshot);
        debug_assert!(queue.len() <= STATISTICS_QUEUE_CAPACITY);
        drop(guard);
        self.statistics_ready.notify_one();
    }
}

fn set_hud_message(event_queue: &Mutex<VecDeque<ClientCoreEvent>>, message: &str) {
    let hostname_label = tr("hostname", "主机名");
    let message = format!(
        "ALVR v{}\n{hostname_label}: {}\nIP: {}\n\n{message}",
        *ALVR_VERSION,
        Config::load().hostname,
        alvr_system_info::local_ip(),
    );

    event_queue
        .lock()
        .push_back(ClientCoreEvent::UpdateHudMessage(message));
}

fn is_streaming(ctx: &ConnectionContext) -> bool {
    *ctx.state.read() == ConnectionState::Streaming
}

pub fn connection_lifecycle_loop(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) {
    dbg_connection!("connection_lifecycle_loop: Begin");

    set_hud_message(&event_queue, initial_message());

    while *lifecycle_state.read() != LifecycleState::ShuttingDown {
        if *lifecycle_state.read() == LifecycleState::Resumed {
            if let Err(e) = connection_pipeline(
                capabilities.clone(),
                Arc::clone(&ctx),
                Arc::clone(&lifecycle_state),
                Arc::clone(&event_queue),
            ) {
                let message = tr_with(
                    || format!("Connection error:\n{e}\nCheck the PC for more details"),
                    || format!("连接错误:\n{e}\n请在电脑端查看详情"),
                );
                set_hud_message(&event_queue, &message);
                error!("Connection error: {e}");
            }
            #[cfg(target_os = "android")]
            if *ctx.state.read() == ConnectionState::Disconnecting {
                crate::log_stream_fds("network_stopped");
            }
        } else {
            debug!("Skip try connection because the device is sleeping");
        }

        *ctx.state.write() = ConnectionState::Disconnected;
        ctx.disconnected_notif.notify_all();

        sleep_while_not_shutting_down(&lifecycle_state, CONNECTION_RETRY_INTERVAL);
    }

    dbg_connection!("connection_lifecycle_loop: End");
}

fn connection_pipeline(
    capabilities: ClientCapabilities,
    ctx: Arc<ConnectionContext>,
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    event_queue: Arc<Mutex<VecDeque<ClientCoreEvent>>>,
) -> ConResult {
    dbg_connection!("connection_pipeline: Begin");

    let (mut handshake_connection, server_addr) = {
        let config = Config::load();
        let announcer_socket = AnnouncerSocket::new(&config.hostname).to_con()?;
        let mut listener_socket = None;
        let mut last_hud_ip = alvr_system_info::local_ip();

        loop {
            if *lifecycle_state.read() != LifecycleState::Resumed {
                return Ok(());
            }

            let ncm_state = announcer_socket
                .announce()
                .unwrap_or_else(|_| alvr_system_info::usb_ncm_state());

            let current_ip = alvr_system_info::local_ip();
            if current_ip != last_hud_ip && !current_ip.is_unspecified() {
                last_hud_ip = current_ip;
                set_hud_message(&event_queue, initial_message());
            }

            // While USB NCM is initializing (bounded by Meta's 30s `USB_NCM_REQUEST_TIMEOUT`,
            // or immediately cleared on unplug / `Ready`), keep port 9944 unbound so the OS TCP
            // accept backlog cannot accept a racing Wi-Fi probe, while broadcasting `ncm_pending=1`
            // via mDNS. Zero delay when truly wireless (`Inactive`) or once `Ready`.
            if should_hold_listener_for_usb_ncm(&ncm_state) {
                listener_socket = None;
                thread::sleep(USB_NCM_PENDING_POLL_INTERVAL);
                continue;
            }

            let listener_socket = match &listener_socket {
                Some(listener) => listener,
                None => listener_socket.insert(
                    alvr_sockets::get_server_listener(SOCKET_INIT_RETRY_INTERVAL).to_con()?,
                ),
            };

            if let Ok(pair) = HandshakeConnection::connect_to(
                SOCKET_INIT_RETRY_INTERVAL,
                PeerType::Server(listener_socket),
            ) {
                set_hud_message(&event_queue, success_connect_message());
                break pair;
            }
        }
    };

    let mut connection_state_lock = ctx.state.write();
    let disconnect_notif = Arc::new(Condvar::new());

    *connection_state_lock = ConnectionState::Connecting;

    // TODO: Don't fetch cpal sample rate, get directly from AAudio
    let microphone_sample_rate =
        alvr_audio::input_sample_rate(&alvr_audio::new_input(None).to_con()?).to_con()?;

    dbg_connection!("connection_pipeline: Send stream capabilities");
    handshake_connection
        .send(&ClientConnectionResult::ConnectionAccepted(Box::new(
            ConnectionAcceptedInfo {
                client_protocol_id: alvr_common::protocol_id_u64(),
                platform_string: capabilities.platform.to_string(),
                server_ip: server_addr.ip(),
                streaming_capabilities: Some(
                    VideoStreamingCapabilities {
                        default_view_resolution: capabilities.default_view_resolution,
                        max_view_resolution: capabilities.max_view_resolution,
                        refresh_rates: capabilities.refresh_rates,
                        microphone_sample_rate,
                        foveated_encoding: capabilities.foveated_encoding,
                        encoder_high_profile: capabilities.encoder_high_profile,
                        encoder_10_bits: capabilities.encoder_10_bits,
                        encoder_av1: capabilities.encoder_av1,
                        prefer_10bit: capabilities.prefer_10bit,
                        preferred_encoding_gamma: capabilities.preferred_encoding_gamma,
                        prefer_hdr: capabilities.prefer_hdr,
                        ext_str: String::new(),
                    }
                    .with_ext(VideoStreamingCapabilitiesExt {
                        nonlinear_foveation: capabilities.nonlinear_foveation,
                        #[cfg(feature = "slice-stream-gpl")]
                        slice_stream: capabilities
                            .slice_capabilities
                            .filter(|_| !ctx.slice_decoder_failed.load(Ordering::Relaxed)),
                        ..Default::default()
                    }),
                ),
            },
        )))
        .to_con()?;
    let config_packet =
        handshake_connection.recv::<StreamConfigPacket>(HANDSHAKE_ACTION_TIMEOUT)?;
    dbg_connection!("connection_pipeline: stream config received");

    let stream_config = config_packet.to_stream_config().to_con()?;

    let settings = stream_config.settings.clone();
    let negotiated_config = stream_config.negotiated_config.clone();

    *ctx.max_prediction.write() = Duration::from_millis(settings.headset.max_prediction_ms);

    *ctx.statistics_manager.lock() = Some(StatisticsManager::new(
        settings.connection.statistics_history_size,
    ));

    let local_addr = handshake_connection.local_addr().ok();
    let android_net_handle = alvr_system_info::usb_ncm_network_info().and_then(|ncm| {
        let is_usb_peer = if let Some(local_addr) = local_addr {
            let local_ip = match local_addr.ip() {
                IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
                IpAddr::V4(v4) => IpAddr::V4(v4),
            };
            ncm.addrs.contains(&local_ip)
                || matches!(local_addr, SocketAddr::V6(v6) if v6.scope_id() != 0 && v6.scope_id() == ncm.scope_id)
                || matches!(server_addr, SocketAddr::V6(v6) if v6.scope_id() != 0 && v6.scope_id() == ncm.scope_id)
        } else {
            match server_addr {
                SocketAddr::V6(v6) => v6.scope_id() != 0 && v6.scope_id() == ncm.scope_id,
                SocketAddr::V4(v4) => {
                    v4.ip().is_link_local() && ncm.addrs.iter().any(|addr| addr.is_ipv4())
                }
            }
        };
        is_usb_peer.then_some(ncm.net_handle)
    });

    let used_usb_ncm = android_net_handle.is_some();
    let abnormal_disconnect = Arc::new(AtomicBool::new(false));
    let clean_disconnect = Arc::new(AtomicBool::new(false));

    dbg_connection!("connection_pipeline: Finishing handshake");
    let mut socket = match SocketConnection::from_server_connection(
        handshake_connection,
        SocketConnectionConfig {
            timeout: HANDSHAKE_ACTION_TIMEOUT,
            buffer_config: settings.connection.client_buffer_config,
            max_packet_size: settings.connection.packet_size as _,
            dscp: settings.connection.dscp,
        },
        android_net_handle,
    ) {
        Ok(ServerConnectionResult::Connected(socket)) => socket,
        Ok(ServerConnectionResult::Restarting) => {
            info!("Server restarting");
            set_hud_message(&event_queue, server_restart_message());
            return Ok(());
        }
        Err(e) => {
            info!("Disconnected from server. Cause: {e}");
            set_hud_message(&event_queue, server_disconnected_message());
            return Ok(());
        }
    };

    info!("Stream starting");
    set_hud_message(&event_queue, stream_starting_message());
    info!("Connected to server");

    let preferred_transports = settings.connection.preferred_stream_transports;

    let (log_channel_sender, log_channel_receiver) = mpsc::channel();

    // ---------- VIDEO STREAM ----------

    ctx.video_frame_metadata_queue.lock().clear();
    #[cfg(feature = "slice-stream-gpl")]
    ctx.slice_frame_metadata_queue.lock().clear();

    #[cfg(feature = "slice-stream-gpl")]
    let negotiated_slice_config = if negotiated_config.ext_str.trim().is_empty() {
        None
    } else {
        negotiated_config.ext().to_con()?.slice_stream
    };
    #[cfg(feature = "slice-stream-gpl")]
    if let Some(cfg) = &negotiated_slice_config {
        cfg.validate().to_con()?;
    }

    #[cfg(feature = "slice-stream-gpl")]
    let mut slice_receive_threads: Vec<thread::JoinHandle<()>> = Vec::new();

    #[cfg(feature = "slice-stream-gpl")]
    let mut slice_telemetry_sender = negotiated_slice_config.as_ref().map(|_| {
        socket.request_stream::<SliceClientFrameMetrics>(
            VIDEO_SLICE_TELEMETRY_STREAM_ID,
            preferred_transports.statistics,
        )
    });

    #[cfg(feature = "slice-stream-gpl")]
    let video_receive_thread = if let Some(slice_cfg) = negotiated_slice_config {
        let transport_label = match preferred_transports.video {
            SocketTransport::Udp => "UDP",
            SocketTransport::Tcp => "TCP",
        };
        info!(
            "[slice-stream] negotiated layout: slices={} stream_id_base={} feather_px={} color={:?} policy={:?} transport={transport_label}",
            slice_cfg.slice_count,
            slice_cfg.stream_id_base,
            slice_cfg.feather_px,
            slice_cfg.color_space,
            slice_cfg.assembly_policy,
        );

        for slot in &ctx.slice_decoder_callbacks {
            *slot.lock() = None;
        }

        let idr_cooldown =
            Duration::from_millis(settings.connection.minimum_idr_interval_ms.max(50));
        let avoid_video_glitching = settings.connection.avoid_video_glitching;

        for slice_id in 0..slice_cfg.slice_count {
            let stream_id = slice_cfg
                .stream_id_for_slice(slice_id)
                .expect("validated slice_id in range");
            let mut slice_receiver = socket.subscribe_to_stream::<SliceVideoPacketHeader>(
                stream_id,
                preferred_transports.video,
                SLICE_MAX_UNREAD_PACKETS,
            );
            let ctx = Arc::clone(&ctx);
            slice_receive_threads.push(thread::spawn(move || {
                let mut slice_corrupted = true;
                let mut decoder_initialized = false;
                let mut last_good_frame = None;
                let mut last_idr_req: Option<Instant> = None;
                let mut last_initial_sync_req: Option<Instant> = None;
                let mut logged_pre_config_frame = false;
                let slice_mask = 1u32 << slice_id;

                let mut maybe_request_idr =
                    |ctx: &ConnectionContext, reason: SliceIdrRequestReason, last_good: Option<(u64, u64)>| {
                        let now = Instant::now();
                        if last_idr_req
                            .is_none_or(|prev| now.saturating_duration_since(prev) >= idr_cooldown)
                        {
                            last_idr_req = Some(now);
                            let (frame_index, timestamp_ns) = last_good.unzip();
                            send_slice_idr_request(
                                ctx, slice_mask, reason, timestamp_ns.unwrap_or_default(), frame_index,
                            );
                        }
                    };

                let mut maybe_request_initial_sync = |ctx: &ConnectionContext| {
                    let now = Instant::now();
                    if should_request_slice_initial_sync(last_initial_sync_req, now) {
                        if !logged_pre_config_frame {
                            logged_pre_config_frame = true;
                            warn!(
                                "[slice-stream] slice {slice_id} received frame before DecoderConfig; requesting InitialSync"
                            );
                        }
                        last_initial_sync_req = Some(now);
                        send_slice_idr_request(
                            ctx,
                            slice_mask,
                            SliceIdrRequestReason::InitialSync,
                            0,
                            None,
                        );
                    }
                };

                while is_streaming(&ctx) {
                    let data = match slice_receiver.recv(STREAMING_RECV_TIMEOUT) {
                        Ok(data) => data,
                        Err(ConnectionError::TryAgain(_)) => continue,
                        Err(e) => {
                            warn!("[slice-stream] slice {slice_id} receiver closed: {e}");
                            *ctx.state.write() = ConnectionState::Disconnecting;
                            return;
                        }
                    };
                    let Ok((header, nal)) = data.get() else {
                        slice_corrupted = true;
                        maybe_request_idr(&ctx, SliceIdrRequestReason::PacketLoss, last_good_frame);
                        continue;
                    };
                    if header.slice_id != slice_id {
                        warn!(
                            "[slice-stream] slice_id mismatch on stream {stream_id}: expected {slice_id}, got {}",
                            header.slice_id
                        );
                        continue;
                    }

                    let timestamp = Duration::from_nanos(header.timestamp_ns);
                    if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                        stats.report_slice_packet_received(
                            header.frame_index,
                            timestamp,
                            slice_id,
                            header.slice_count,
                        );
                    }

                    // Guard against reconnect/startup black-screen deadlock: if frames arrive
                    // before DecoderConfig has registered this slice's decoder callback, request a
                    // rate-limited InitialSync (replays cached DecoderConfig + fresh IDR on server).
                    if !decoder_initialized {
                        if ctx.slice_decoder_callbacks[usize::from(slice_id)]
                            .lock()
                            .is_some()
                        {
                            decoder_initialized = true;
                        } else {
                            slice_corrupted = true;
                            maybe_request_initial_sync(&ctx);
                            continue;
                        }
                    }

                    if header.is_idr() {
                        slice_corrupted = false;
                    } else if data.had_packet_loss() {
                        // On TCP (adb reverse), had_packet_loss() is false unless local buffers
                        // overflowed; on UDP this isolates loss strictly to this slice stream.
                        slice_corrupted = true;
                        maybe_request_idr(&ctx, SliceIdrRequestReason::PacketLoss, last_good_frame);
                    }

                    if !slice_corrupted || !avoid_video_glitching {
                        if let Some(meta) = header.frame_meta {
                            let queue_mut = &mut *ctx.slice_frame_metadata_queue.lock();
                            let already_present = queue_mut
                                .iter()
                                .rev()
                                .take(8)
                                .any(|(index, _)| *index == header.frame_index);
                            if !already_present {
                                queue_mut.push_back((
                                    header.frame_index,
                                    VideoFrameMetadata {
                                        view_params: [
                                            slice_view_params_to_alvr(meta.global_view_params[0]),
                                            slice_view_params_to_alvr(meta.global_view_params[1]),
                                        ],
                                        foveation_center_shifts: meta.foveation_center_shifts,
                                    },
                                ));
                                while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                                    queue_mut.pop_front();
                                }
                            }
                        }

                        let submit_state = {
                            let mut cb_guard =
                                ctx.slice_decoder_callbacks[usize::from(slice_id)].lock();
                            cb_guard
                                .as_mut()
                                .map(|callback| callback(header.frame_index, timestamp, nal))
                        };

                        match submit_state {
                            Some(true) => {
                                last_good_frame = Some((header.frame_index, header.timestamp_ns));
                            }
                            Some(false) => {
                                slice_corrupted = true;
                                maybe_request_idr(
                                    &ctx,
                                    SliceIdrRequestReason::DecoderSaturation,
                                    last_good_frame,
                                );
                                warn!(
                                    "[slice-stream] dropped slice {slice_id} packet: decoder saturation"
                                );
                            }
                            None => {
                                decoder_initialized = false;
                                slice_corrupted = true;
                                maybe_request_initial_sync(&ctx);
                            }
                        }
                    } else {
                        maybe_request_idr(&ctx, SliceIdrRequestReason::PacketLoss, last_good_frame);
                    }
                }
            }));
        }

        None
    } else {
        let ctx = Arc::clone(&ctx);
        let mut video_receiver = socket.subscribe_to_stream::<VideoPacketHeader>(
            VIDEO,
            preferred_transports.video,
            MAX_UNREAD_PACKETS,
        );
        Some(thread::spawn(move || {
            let mut stream_corrupted = true;
            while is_streaming(&ctx) {
                let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(data) => data,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok((header, nal)) = data.get() else {
                    return;
                };

                if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                    stats.report_video_packet_received(header.timestamp);
                }

                if header.is_idr {
                    stream_corrupted = false;
                } else if data.had_packet_loss() {
                    stream_corrupted = true;
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Network dropped video packet");
                }

                if !stream_corrupted || !settings.connection.avoid_video_glitching {
                    // Metadata must be available before the decoder can return this frame.
                    {
                        let queue_mut = &mut *ctx.video_frame_metadata_queue.lock();
                        queue_mut.push_back((
                            header.timestamp,
                            VideoFrameMetadata {
                                view_params: header.global_view_params,
                                foveation_center_shifts: header.foveation_center_shifts,
                            },
                        ));

                        while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                            queue_mut.pop_front();
                        }
                    }

                    let submitted = ctx
                        .decoder_callback
                        .lock()
                        .as_mut()
                        .is_some_and(|callback| callback(header.timestamp, nal));

                    if !submitted {
                        stream_corrupted = true;
                        if let Some(sender) = &mut *ctx.control_sender.lock() {
                            sender.send_header(&ClientControlPacket::RequestIdr).ok();
                        }
                        warn!("Dropped video packet. Reason: Decoder saturation")
                    }
                } else {
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped video packet. Reason: Waiting for IDR frame")
                }
            }
        }))
    };

    #[cfg(not(feature = "slice-stream-gpl"))]
    let video_receive_thread = Some(thread::spawn({
        let ctx = Arc::clone(&ctx);

        let mut video_receiver = socket.subscribe_to_stream::<VideoPacketHeader>(
            VIDEO,
            preferred_transports.video,
            MAX_UNREAD_PACKETS,
        );
        move || {
            let mut stream_corrupted = true;
            while is_streaming(&ctx) {
                let data = match video_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(data) => data,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok((header, nal)) = data.get() else {
                    return;
                };

                if let Some(stats) = &mut *ctx.statistics_manager.lock() {
                    stats.report_video_packet_received(header.timestamp);
                }

                if header.is_idr {
                    stream_corrupted = false;
                } else if data.had_packet_loss() {
                    stream_corrupted = true;
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Network dropped video packet");
                }

                if !stream_corrupted || !settings.connection.avoid_video_glitching {
                    // Metadata must be available before the decoder can return this frame.
                    {
                        let queue_mut = &mut *ctx.video_frame_metadata_queue.lock();
                        queue_mut.push_back((
                            header.timestamp,
                            VideoFrameMetadata {
                                view_params: header.global_view_params,
                                foveation_center_shifts: header.foveation_center_shifts,
                            },
                        ));

                        while queue_mut.len() > VIDEO_FRAME_METADATA_HISTORY_SIZE {
                            queue_mut.pop_front();
                        }
                    }

                    let submitted = ctx
                        .decoder_callback
                        .lock()
                        .as_mut()
                        .is_some_and(|callback| callback(header.timestamp, nal));

                    if !submitted {
                        stream_corrupted = true;
                        if let Some(sender) = &mut *ctx.control_sender.lock() {
                            sender.send_header(&ClientControlPacket::RequestIdr).ok();
                        }
                        warn!("Dropped video packet. Reason: Decoder saturation")
                    }
                } else {
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender.send_header(&ClientControlPacket::RequestIdr).ok();
                    }
                    warn!("Dropped video packet. Reason: Waiting for IDR frame")
                }
            }
        }
    }));

    // ---------- GAME AUDIO STREAM ----------

    let game_audio_thread = if let Switch::Enabled(config) = settings.audio.game_audio {
        let device = alvr_audio::new_output(None).to_con()?;

        let mut game_audio_receiver =
            socket.subscribe_to_stream(AUDIO, preferred_transports.game_audio, MAX_UNREAD_PACKETS);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    alvr_common::show_err(audio::play_audio_loop(
                        || is_streaming(&ctx),
                        &device,
                        2,
                        negotiated_config.game_audio_sample_rate,
                        config.buffering.clone(),
                        &mut game_audio_receiver,
                    ));
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- MICROPHONE STREAM ----------

    let microphone_thread = if matches!(settings.audio.microphone, Switch::Enabled(_)) {
        let device = alvr_audio::new_input(None).to_con()?;

        let microphone_sender = socket.request_stream(AUDIO, preferred_transports.microphone);
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    let ctx = Arc::clone(&ctx);
                    match audio::record_audio_blocking(
                        Arc::new(move || is_streaming(&ctx)),
                        microphone_sender.clone(),
                        &device,
                        1,
                        false,
                    ) {
                        Ok(()) => break,
                        Err(e) => {
                            error!("Audio record error: {e}");

                            continue;
                        }
                    }
                }
            }
        })
    } else {
        thread::spawn(|| ())
    };

    // ---------- TRACKING STREAM ----------

    let tracking_sender = socket.request_stream(TRACKING, preferred_transports.tracking);
    *ctx.tracking_sender.lock() = Some(tracking_sender);

    // ---------- HAPTICS STREAM ----------

    let haptics_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);

        let mut haptics_receiver = socket.subscribe_to_stream::<Haptics>(
            HAPTICS,
            preferred_transports.haptics,
            MAX_UNREAD_PACKETS,
        );
        move || {
            while is_streaming(&ctx) {
                let data = match haptics_receiver.recv(STREAMING_RECV_TIMEOUT) {
                    Ok(packet) => packet,
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(ConnectionError::Other(_)) => return,
                };
                let Ok(haptics) = data.get_header() else {
                    return;
                };

                event_queue.lock().push_back(ClientCoreEvent::Haptics {
                    device_id: haptics.device_id,
                    duration: haptics.duration,
                    frequency: haptics.frequency,
                    amplitude: haptics.amplitude,
                });
            }
        }
    });

    // ---------- STATISTICS STREAM ----------

    let mut statistics_sender = socket.request_stream(STATISTICS, preferred_transports.statistics);
    ctx.statistics_dropped.store(0, Ordering::Relaxed);
    *ctx.statistics_queue.lock() = Some(VecDeque::with_capacity(STATISTICS_QUEUE_CAPACITY));
    let statistics_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        move || {
            loop {
                let snapshot = {
                    let mut guard = ctx.statistics_queue.lock();
                    loop {
                        let Some(queue) = guard.as_mut() else {
                            return;
                        };
                        if let Some(snapshot) = queue.pop_front() {
                            break snapshot;
                        }
                        ctx.statistics_ready.wait(&mut guard);
                    }
                };
                if let Some(stats) = snapshot.standard {
                    statistics_sender.send_header(&stats).ok();
                }
                #[cfg(feature = "slice-stream-gpl")]
                if let (Some(sender), Some(stats)) = (&mut slice_telemetry_sender, snapshot.slice) {
                    // Header semantics stay unchanged; newer servers read the frame index from
                    // the trailing raw payload. Terminal deadline misses keep the payload empty.
                    if stats.is_deadline_miss() {
                        sender.send_header(&stats).ok();
                    } else if let Some(frame_index) = snapshot.slice_frame_index {
                        sender
                            .send_header_with_payload(&stats, &frame_index.to_le_bytes())
                            .ok();
                    } else {
                        sender.send_header(&stats).ok();
                    }
                }
            }
        }
    });

    // ---------- CONTROL SEND STREAM ----------

    let control_send_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let lifecycle_state = Arc::clone(&lifecycle_state);

        let control_sender = socket.request_stream(CONTROL, SocketTransport::Tcp);
        *ctx.control_sender.lock() = Some(control_sender);
        move || {
            let mut keepalive_deadline = Instant::now();

            #[cfg(target_os = "android")]
            let mut battery_deadline = Instant::now();

            while is_streaming(&ctx) && *lifecycle_state.read() == LifecycleState::Resumed {
                if let Ok(packet) = log_channel_receiver.recv_timeout(STREAMING_RECV_TIMEOUT)
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                    && let Err(e) = sender.send_header(&packet)
                {
                    info!("Disconnected from server. Cause: {e:?}");
                    set_hud_message(&event_queue, server_disconnected_message());

                    break;
                }

                if Instant::now() > keepalive_deadline
                    && let Some(sender) = &mut *ctx.control_sender.lock()
                {
                    sender.send_header(&ClientControlPacket::KeepAlive).ok();

                    keepalive_deadline = Instant::now() + KEEPALIVE_INTERVAL;
                }

                #[cfg(target_os = "android")]
                if Instant::now() > battery_deadline {
                    let (gauge_value, is_plugged) = alvr_system_info::get_battery_status();
                    if let Some(sender) = &mut *ctx.control_sender.lock() {
                        sender
                            .send_header(&ClientControlPacket::Battery(crate::BatteryInfo {
                                device_id: *alvr_common::HEAD_ID,
                                gauge_value,
                                is_plugged,
                            }))
                            .ok();
                    }

                    battery_deadline = Instant::now() + Duration::from_secs(5);
                }
            }

            disconnect_notif.notify_one();
        }
    });

    // ---------- CONTROL RECEIVE STREAM ----------

    let mut control_receiver =
        socket.subscribe_to_stream(CONTROL, SocketTransport::Tcp, MAX_UNREAD_PACKETS);
    let control_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let lifecycle_state = Arc::clone(&lifecycle_state);
        let abnormal_disconnect = Arc::clone(&abnormal_disconnect);
        let clean_disconnect = Arc::clone(&clean_disconnect);
        move || {
            let mut disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            while is_streaming(&ctx) {
                let maybe_packet = control_receiver.recv_header(STREAMING_RECV_TIMEOUT);

                match maybe_packet {
                    Ok(ServerControlPacket::DecoderConfig(config)) => {
                        #[cfg(feature = "slice-stream-gpl")]
                        if let Ok(Some(ext)) = SliceDecoderInitExt::from_ext_str(&config.ext_str) {
                            event_queue
                                .lock()
                                .push_back(ClientCoreEvent::SliceDecoderConfig {
                                    slice_id: ext.slice_id,
                                    codec: config.codec,
                                    config_nal: config.config_buffer,
                                    encoded_width: ext.encoded_width,
                                    encoded_height: ext.encoded_height,
                                    color_space: ext.color_space,
                                });
                            disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
                            continue;
                        }

                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::DecoderConfig {
                                codec: config.codec,
                                config_nal: config.config_buffer,
                            });
                    }
                    Ok(ServerControlPacket::Restarting) => {
                        clean_disconnect.store(true, Ordering::Relaxed);
                        let msg = server_restart_message();
                        info!("{msg}");
                        set_hud_message(&event_queue, msg);
                        disconnect_notif.notify_one();
                        break;
                    }
                    Ok(ServerControlPacket::RealTimeConfig(config)) => {
                        event_queue
                            .lock()
                            .push_back(ClientCoreEvent::RealTimeConfig(config));
                    }
                    Ok(ServerControlPacket::StartStream) => {
                        error!("Unexpected StartStream paceket");
                    }
                    Ok(ServerControlPacket::KeepAlive) => (),
                    Ok(
                        ServerControlPacket::Reserved(_) | ServerControlPacket::ReservedBuffer(_),
                    ) => {}
                    Err(ConnectionError::TryAgain(_)) => {
                        if Instant::now() > disconnection_deadline {
                            if *lifecycle_state.read() == LifecycleState::Resumed {
                                abnormal_disconnect.store(true, Ordering::Relaxed);
                            }
                            let msg = connection_timeout_message();
                            info!("{msg}");
                            set_hud_message(&event_queue, msg);
                            disconnect_notif.notify_one();
                            break;
                        } else {
                            continue;
                        }
                    }
                    Err(e) => {
                        let msg = server_disconnected_message();
                        info!("{msg} Cause: {e}");
                        set_hud_message(&event_queue, msg);
                        disconnect_notif.notify_one();
                        break;
                    }
                }

                disconnection_deadline = Instant::now() + KEEPALIVE_TIMEOUT;
            }
        }
    });

    // ---------- SOCKET POLLERS ----------

    let (mut tcp_poller, maybe_udp_poller) = socket.into_pollers();
    let tcp_receive_thread = thread::spawn({
        let ctx = Arc::clone(&ctx);
        let event_queue = Arc::clone(&event_queue);
        let disconnect_notif = Arc::clone(&disconnect_notif);
        let lifecycle_state = Arc::clone(&lifecycle_state);
        let abnormal_disconnect = Arc::clone(&abnormal_disconnect);
        let clean_disconnect = Arc::clone(&clean_disconnect);
        move || {
            while is_streaming(&ctx) {
                match tcp_poller.poll() {
                    Ok(()) => (),
                    Err(ConnectionError::TryAgain(_)) => continue,
                    Err(e) => {
                        if alvr_sockets::is_tcp_peer_closed(&e) {
                            clean_disconnect.store(true, Ordering::Relaxed);
                        } else if *lifecycle_state.read() == LifecycleState::Resumed {
                            abnormal_disconnect.store(true, Ordering::Relaxed);
                        }
                        info!("Disconnected from server. Cause: {e}");
                        set_hud_message(&event_queue, server_disconnected_message());
                        disconnect_notif.notify_one();

                        return;
                    }
                }
            }
        }
    });
    let maybe_udp_receive_thread = maybe_udp_poller.map(|mut udp_poller| {
        thread::spawn({
            let ctx = Arc::clone(&ctx);
            move || {
                while is_streaming(&ctx) {
                    match udp_poller.poll() {
                        Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                        Err(e) => warn!("UDP receive error: {e}"),
                    }
                }
            }
        })
    });

    if let Switch::Enabled(filter_level) = settings.extra.logging.client_log_report_level {
        *LOG_CHANNEL_SENDER.lock() = Some(LogMirrorData {
            sender: log_channel_sender,
            filter_level,
            debug_groups_config: settings.extra.logging.debug_groups,
        });
    }

    event_queue
        .lock()
        .push_back(ClientCoreEvent::StreamingStarted(Box::new(stream_config)));

    *connection_state_lock = ConnectionState::Streaming;

    dbg_connection!("connection_pipeline: Unlock streams");

    // Unlock CONNECTION_STATE and block thread
    wait_rwlock(&disconnect_notif, &mut connection_state_lock);

    *connection_state_lock = ConnectionState::Disconnecting;

    *ctx.control_sender.lock() = None;
    *ctx.tracking_sender.lock() = None;
    *ctx.statistics_queue.lock() = None;
    ctx.statistics_ready.notify_one();
    #[cfg(feature = "slice-stream-gpl")]
    {
        for slot in &ctx.slice_decoder_callbacks {
            *slot.lock() = None;
        }
    }
    *LOG_CHANNEL_SENDER.lock() = None;

    event_queue
        .lock()
        .push_back(ClientCoreEvent::StreamingStopped);

    // Remove lock to allow threads to properly exit:
    drop(connection_state_lock);

    dbg_connection!("connection_pipeline: Destroying streams");

    if let Some(thread) = video_receive_thread {
        thread.join().ok();
    }
    #[cfg(feature = "slice-stream-gpl")]
    for thread in slice_receive_threads {
        thread.join().ok();
    }
    game_audio_thread.join().ok();
    microphone_thread.join().ok();
    haptics_receive_thread.join().ok();
    control_send_thread.join().ok();
    statistics_thread.join().ok();
    let dropped = ctx.statistics_dropped.load(Ordering::Relaxed);
    if dropped != 0 {
        info!("[stream-stats] dropped_snapshots={dropped}");
    }
    control_receive_thread.join().ok();
    tcp_receive_thread.join().ok();
    if let Some(thread) = maybe_udp_receive_thread {
        thread.join().ok();
    }

    if should_trigger_usb_ncm_recovery(
        used_usb_ncm,
        abnormal_disconnect.load(Ordering::Relaxed) && !clean_disconnect.load(Ordering::Relaxed),
        &lifecycle_state.read(),
    ) {
        alvr_system_info::notify_usb_ncm_transport_failure();
    }

    dbg_connection!("connection_pipeline: End");

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_system_info::{UsbNcmNetworkInfo, UsbNcmState};
    use std::net::Ipv6Addr;

    #[test]
    fn statistics_queue_keeps_newest_snapshots_without_waiting() {
        let ctx = ConnectionContext::default();
        *ctx.statistics_queue.lock() = Some(VecDeque::with_capacity(STATISTICS_QUEUE_CAPACITY));
        let snapshot = |frame| FrameStatistics {
            standard: Some(ClientStatistics {
                target_timestamp: Duration::from_nanos(frame),
                ..Default::default()
            }),
            #[cfg(feature = "slice-stream-gpl")]
            slice: None,
            #[cfg(feature = "slice-stream-gpl")]
            slice_frame_index: None,
        };
        for frame in 0..=STATISTICS_QUEUE_CAPACITY as u64 {
            ctx.enqueue_statistics(snapshot(frame));
        }
        let guard = ctx.statistics_queue.lock();
        ctx.enqueue_statistics(snapshot(99));
        let timestamps = guard.as_ref().unwrap().iter().map(|item| {
            item.standard.as_ref().unwrap().target_timestamp.as_nanos()
        });
        assert!(timestamps.eq(1..=STATISTICS_QUEUE_CAPACITY as u128));
        assert_eq!(ctx.statistics_dropped.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_should_hold_listener_for_usb_ncm() {
        assert!(!should_hold_listener_for_usb_ncm(&UsbNcmState::Inactive));
        assert!(should_hold_listener_for_usb_ncm(&UsbNcmState::Pending {
            elapsed: Duration::ZERO,
            ncm_link_present: false,
        }));
        assert!(should_hold_listener_for_usb_ncm(&UsbNcmState::Pending {
            elapsed: Duration::from_secs(15),
            ncm_link_present: true,
        }));
        assert!(should_hold_listener_for_usb_ncm(&UsbNcmState::Pending {
            elapsed: Duration::from_millis(29_999),
            ncm_link_present: false,
        }));
        assert!(!should_hold_listener_for_usb_ncm(&UsbNcmState::Ready(
            UsbNcmNetworkInfo {
                net_handle: 1,
                interface_name: "usb0".to_owned(),
                scope_id: 4,
                addrs: vec![IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 1, 2, 3, 4))],
                bandwidth_kbps: Some(5_000_000),
            }
        )));
    }

    #[test]
    fn test_should_trigger_usb_ncm_recovery_conditions() {
        assert!(should_trigger_usb_ncm_recovery(
            true,
            true,
            &LifecycleState::Resumed
        ));
        assert!(!should_trigger_usb_ncm_recovery(
            false,
            true,
            &LifecycleState::Resumed
        ));
        assert!(!should_trigger_usb_ncm_recovery(
            true,
            false,
            &LifecycleState::Resumed
        ));
        assert!(!should_trigger_usb_ncm_recovery(
            true,
            true,
            &LifecycleState::Idle
        ));
        assert!(!should_trigger_usb_ncm_recovery(
            true,
            true,
            &LifecycleState::ShuttingDown
        ));
    }

    #[test]
    fn test_sleep_while_not_shutting_down_exits_promptly() {
        let state = RwLock::new(LifecycleState::ShuttingDown);
        let start = Instant::now();
        sleep_while_not_shutting_down(&state, Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[cfg(feature = "slice-stream-gpl")]
    #[test]
    fn test_should_request_slice_initial_sync_rate_limit() {
        let t0 = Instant::now();
        assert!(should_request_slice_initial_sync(None, t0));
        assert!(!should_request_slice_initial_sync(
            Some(t0),
            t0 + Duration::from_millis(499)
        ));
        assert!(should_request_slice_initial_sync(
            Some(t0),
            t0 + Duration::from_millis(500)
        ));
    }
}
