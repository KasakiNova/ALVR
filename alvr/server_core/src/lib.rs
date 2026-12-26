mod bitrate;
mod c_api;
mod connection;
mod hand_gestures;
mod haptics;
mod input_mapping;
mod logging_backend;
mod sockets;
mod statistics;
mod tracking;
mod web_server;

pub use c_api::*;
pub use connection::align_foveation_center_shift;
pub use logging_backend::init_logging;
pub use tracking::{EyeGazeUpdate, HandType};

use crate::connection::VideoPacket;
#[cfg(feature = "slice-stream-gpl")]
use alvr_common::info;
use alvr_common::{
    AlvrFoveatedEncodingParams, ConnectionState, DEVICE_ID_TO_PATH, DeviceMotion, LifecycleState,
    Pose, RelaxedAtomic, ViewParams, dbg_server_core, error,
    glam::{Quat, UVec2, Vec2},
    parking_lot::{Mutex, RwLock},
    settings_schema::Switch,
    warn,
};
use alvr_events::{EventType, HapticsEvent};
use alvr_filesystem as afs;
use alvr_packets::{
    BatteryInfo, ButtonEntry, ClientConnectionsAction, DecoderInitializationConfig, Haptics,
    VideoPacketHeader,
};
use alvr_server_io::ServerSessionManager;
use alvr_session::{CodecType, H264Profile, OpenvrProperty, Settings, SteamvrHmdInitConfig};
use alvr_sockets::{PayloadPool, StreamSender};
use bitrate::{BitrateManager, DynamicEncoderParams};
use statistics::StatisticsManager;
#[cfg(feature = "slice-stream-gpl")]
use std::sync::atomic::AtomicU32;
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs::File,
    io::{BufWriter, Write},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::{runtime::Runtime, sync::broadcast};
use tracking::TrackingManager;

static FILESYSTEM_LAYOUT: OnceLock<afs::Layout> = OnceLock::new();

// This is lazily initialized when initializing logging or ServerCoreContext. So FILESYSTEM_LAYOUT
// needs to be initialized first using initialize_environment().
// NB: this must remain a global because only one instance should exist for the whole application
// execution time.
static SESSION_MANAGER: LazyLock<RwLock<ServerSessionManager>> = LazyLock::new(|| {
    RwLock::new(ServerSessionManager::new(
        FILESYSTEM_LAYOUT.get().map(|l| l.session()),
    ))
});

pub fn initialize_environment(layout: afs::Layout) {
    FILESYSTEM_LAYOUT.set(layout).unwrap();

    // This ensures that the session is written to disk
    SESSION_MANAGER.write().session_mut();
}

pub struct ServerNegotiatedStreamingConfig {
    pub transcoding_view_resolution: UVec2,
    pub emulated_headset_view_resolution: UVec2,
    pub refresh_rate: f32,
    pub foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    pub nonlinear_foveation: bool,
    pub codec: CodecType,
    pub h264_profile: H264Profile,
    pub use_10bit_encoder: bool,
    pub sdr_10bit: bool,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_stream: Option<alvr_slice_stream::SliceStreamConfig>,
}

pub enum ServerCoreEvent {
    SetOpenvrProperty {
        device_id: u64,
        prop: OpenvrProperty,
    },
    ClientConnected(ServerNegotiatedStreamingConfig),
    ClientDisconnected,
    Battery(BatteryInfo),
    PlayspaceSync(Vec2),
    LocalViewParams([ViewParams; 2]), // In relation to head
    Tracking {
        poll_timestamp: Duration,
        eye_gaze: EyeGazeUpdate,
    },
    Buttons(Vec<ButtonEntry>), // Note: this is after mapping
    RequestIDR,
    #[cfg(feature = "slice-stream-gpl")]
    RequestSliceIDR(u32),
    #[cfg(feature = "slice-stream-gpl")]
    SliceVsyncPhaseShift(i32),
    GameRenderLatencyFeedback(Duration), // only used for SteamVR
    ShutdownPending,
    RestartPending,
    ProximityState(bool),
}

const VIDEO_RECORDING_CHANNEL_CAPACITY: usize = 64;

struct VideoRecordingWriter {
    sender: Option<SyncSender<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
}

impl VideoRecordingWriter {
    fn new(file: File, initial_config: Option<Vec<u8>>) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(VIDEO_RECORDING_CHANNEL_CAPACITY);
        let worker = thread::spawn(move || {
            let mut writer = BufWriter::new(file);
            if let Some(config) = initial_config
                && let Err(e) = writer.write_all(&config)
            {
                error!("Failed to write video recording header: {e}");
                return;
            }
            while let Ok(chunk) = receiver.recv() {
                if let Err(e) = writer.write_all(&chunk) {
                    error!("Failed to write video recording frame: {e}");
                    break;
                }
            }
            writer.flush().ok();
        });

        Self {
            sender: Some(sender),
            worker: Some(worker),
        }
    }

    fn write(&self, data: Vec<u8>) {
        if let Some(sender) = &self.sender
            && matches!(sender.try_send(data), Err(TrySendError::Full(_)))
        {
            warn!("Video recording queue full, dropping recorded frame to avoid encoder stall");
        }
    }

    fn close_and_join(mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            worker.join().ok();
        }
    }
}

type VideoSender<T> = (SyncSender<T>, PayloadPool);

pub struct ConnectionContext {
    startup_restart_settings_hash: u64,
    events_sender: mpsc::Sender<ServerCoreEvent>,
    statistics_manager: RwLock<Option<StatisticsManager>>,
    bitrate_manager: Mutex<BitrateManager>,
    tracking_manager: RwLock<TrackingManager>,
    decoder_config: Mutex<Option<DecoderInitializationConfig>>,
    video_mirror_sender: Mutex<Option<broadcast::Sender<Vec<u8>>>>,
    video_recording_file: Mutex<Option<VideoRecordingWriter>>,
    recording_active: RelaxedAtomic,
    connection_threads: Mutex<Vec<JoinHandle<()>>>,
    clients_to_be_removed: Mutex<HashSet<String>>,
    video_channel_sender: Mutex<Option<Arc<VideoSender<VideoPacket>>>>,
    haptics_sender: Mutex<Option<StreamSender<Haptics>>>,
    active_stream: Mutex<()>,
    supports_nonlinear_foveation: bool,
    supports_sdr_10bit: Option<fn(u32) -> bool>,
    encoder_failed: AtomicBool,
    failed_encoder_config: Mutex<Option<(u64, CodecType)>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_stream_config: Mutex<Option<alvr_slice_stream::SliceStreamConfig>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_encoder_failed: AtomicBool,
    #[cfg(feature = "slice-stream-gpl")]
    slice_decoder_configs:
        Mutex<[Option<DecoderInitializationConfig>; alvr_slice_stream::MAX_SLICES]>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_decoder_config_sent_mask: AtomicU32,
    #[cfg(feature = "slice-stream-gpl")]
    slice_video_senders: Mutex<Vec<VideoSender<connection::SliceVideoPacket>>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_control_sender:
        Mutex<Option<Arc<Mutex<StreamSender<alvr_packets::ServerControlPacket>>>>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_corrupted_mask: AtomicU32,
    #[cfg(feature = "slice-stream-gpl")]
    slice_telemetry_joiner: Mutex<Option<alvr_slice_stream::SliceTelemetryJoiner>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_session_epoch: Instant,
}

pub fn create_recording_file(connection_context: &ConnectionContext, settings: &Settings) {
    let codec = settings.video.preferred_codec;
    let ext = match codec {
        CodecType::H264 => "h264",
        CodecType::Hevc => "h265",
        CodecType::AV1 => "av1",
    };

    let path = FILESYSTEM_LAYOUT.get().unwrap().log_dir.join(format!(
        "recording.{}.{ext}",
        chrono::Local::now().format("%F.%H-%M-%S")
    ));

    match File::create(path) {
        Ok(file) => {
            let initial_config = connection_context
                .decoder_config
                .lock()
                .as_ref()
                .map(|config| config.config_buffer.clone());

            let writer = VideoRecordingWriter::new(file, initial_config);
            let prev = connection_context
                .video_recording_file
                .lock()
                .replace(writer);
            connection_context.recording_active.set(true);
            // Drop previous writer outside lock; its background thread flushes and exits cleanly.
            drop(prev);

            connection_context
                .events_sender
                .send(ServerCoreEvent::RequestIDR)
                .ok();
        }
        Err(e) => {
            error!("Failed to record video on disk: {e}");
        }
    }
}

pub fn stop_recording(connection_context: &ConnectionContext) {
    connection_context.recording_active.set(false);
    let prev = connection_context.video_recording_file.lock().take();
    drop(prev);
}

pub fn notify_restart_driver() {
    if sysinfo::System::new_all()
        .processes_by_name(OsStr::new(&afs::dashboard_fname()))
        .next()
        .is_some()
    {
        alvr_events::send_event(EventType::ServerRequestsSelfRestart);
    } else {
        error!("Cannot restart SteamVR. No dashboard process found on local device.");
    }
}

pub fn settings() -> Arc<Settings> {
    SESSION_MANAGER.read().settings_arc()
}

pub fn steamvr_hmd_init_config() -> SteamvrHmdInitConfig {
    SESSION_MANAGER
        .read()
        .session()
        .steamvr_hmd_init_config
        .clone()
}

pub fn registered_button_set() -> HashSet<u64> {
    let session_manager = SESSION_MANAGER.read();
    if let Switch::Enabled(input_mapping) = &session_manager.settings().headset.controllers {
        input_mapping::registered_button_set(&input_mapping.emulation_mode)
    } else {
        HashSet::new()
    }
}

pub struct ServerCoreContext {
    lifecycle_state: Arc<RwLock<LifecycleState>>,
    connection_context: Arc<ConnectionContext>,
    connection_thread: Arc<RwLock<Option<JoinHandle<()>>>>,
    webserver_runtime: Option<Runtime>,
}

impl ServerCoreContext {
    pub fn new() -> (Self, mpsc::Receiver<ServerCoreEvent>) {
        Self::new_with_driver_capabilities(false, None)
    }

    pub fn new_with_driver_capabilities(
        supports_nonlinear_foveation: bool,
        supports_sdr_10bit: Option<fn(u32) -> bool>,
    ) -> (Self, mpsc::Receiver<ServerCoreEvent>) {
        dbg_server_core!("Creating");

        if SESSION_MANAGER
            .read()
            .settings()
            .extra
            .logging
            .prefer_backtrace
        {
            unsafe { env::set_var("RUST_BACKTRACE", "1") };
        }

        SESSION_MANAGER.write().clean_client_list();

        // Capture the exact HMD init config + settings this driver process booted with so
        // connection_pipeline() only requests a SteamVR restart if live negotiated/edited
        // settings diverge from what DriverProvider::Init() actually loaded.
        let startup_restart_settings_hash = {
            let mut session_manager_lock = SESSION_MANAGER.write();
            let hmd_init_config = session_manager_lock
                .session()
                .steamvr_hmd_init_config
                .clone();
            let boot_settings = session_manager_lock.settings().clone();
            let hash = connection::compute_restart_settings_hash(&hmd_init_config, &boot_settings);
            if session_manager_lock.session().restart_settings_hash != hash {
                session_manager_lock.session_mut().restart_settings_hash = hash;
            }
            hash
        };

        let (events_sender, events_receiver) = mpsc::channel();

        // Create a temporary StatisticsManager until a headset connects
        let initial_settings = settings();
        let stats = StatisticsManager::new(
            initial_settings.connection.statistics_history_size,
            Duration::from_secs_f32(1.0 / 90.0),
            if let Switch::Enabled(config) = &initial_settings.headset.controllers {
                config.steamvr_pipeline_frames
            } else {
                0.0
            },
        );

        let connection_context = Arc::new(ConnectionContext {
            startup_restart_settings_hash,
            events_sender,
            statistics_manager: RwLock::new(Some(stats)),
            bitrate_manager: Mutex::new(BitrateManager::new(256, 60.0)),
            tracking_manager: RwLock::new(TrackingManager::new(
                initial_settings.connection.statistics_history_size,
            )),
            decoder_config: Mutex::new(None),
            video_mirror_sender: Mutex::new(None),
            video_recording_file: Mutex::new(None),
            recording_active: RelaxedAtomic::new(false),
            connection_threads: Mutex::new(Vec::new()),
            clients_to_be_removed: Mutex::new(HashSet::new()),
            video_channel_sender: Mutex::new(None),
            haptics_sender: Mutex::new(None),
            active_stream: Mutex::new(()),
            supports_nonlinear_foveation,
            supports_sdr_10bit,
            encoder_failed: AtomicBool::new(false),
            failed_encoder_config: Mutex::new(None),
            #[cfg(feature = "slice-stream-gpl")]
            slice_stream_config: Mutex::new(None),
            #[cfg(feature = "slice-stream-gpl")]
            slice_encoder_failed: AtomicBool::new(false),
            #[cfg(feature = "slice-stream-gpl")]
            slice_decoder_configs: Mutex::new(std::array::from_fn(|_| None)),
            #[cfg(feature = "slice-stream-gpl")]
            slice_decoder_config_sent_mask: AtomicU32::new(0),
            #[cfg(feature = "slice-stream-gpl")]
            slice_video_senders: Mutex::new(Vec::new()),
            #[cfg(feature = "slice-stream-gpl")]
            slice_control_sender: Mutex::new(None),
            #[cfg(feature = "slice-stream-gpl")]
            slice_corrupted_mask: AtomicU32::new(0),
            #[cfg(feature = "slice-stream-gpl")]
            slice_telemetry_joiner: Mutex::new(None),
            #[cfg(feature = "slice-stream-gpl")]
            slice_session_epoch: Instant::now(),
        });

        let webserver_runtime = Runtime::new().unwrap();
        webserver_runtime.spawn({
            let connection_context = Arc::clone(&connection_context);
            async move { alvr_common::show_err(web_server::web_server(connection_context).await) }
        });

        (
            Self {
                lifecycle_state: Arc::new(RwLock::new(LifecycleState::StartingUp)),
                connection_context,
                connection_thread: Arc::new(RwLock::new(None)),
                webserver_runtime: Some(webserver_runtime),
            },
            events_receiver,
        )
    }

    pub fn start_connection(&self) {
        dbg_server_core!("start_connection");

        // Note: Idle state is not used on the server side
        *self.lifecycle_state.write() = LifecycleState::Resumed;

        let connection_context = Arc::clone(&self.connection_context);
        let lifecycle_state = Arc::clone(&self.lifecycle_state);
        *self.connection_thread.write() = Some(thread::spawn(move || {
            connection::discovery_loop(connection_context, lifecycle_state);
        }));
    }

    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        dbg_server_core!("get_device_motion: dev={device_id} sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_device_motion(device_id, sample_timestamp)
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        timestamp: Duration,
    ) -> Option<[Pose; 26]> {
        dbg_server_core!("get_hand_skeleton: hand={hand_type:?} ts={timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_hand_skeleton(hand_type, timestamp)
            .copied()
    }

    pub fn get_combined_eye_gaze(&self, sample_timestamp: Duration) -> Option<Quat> {
        dbg_server_core!("get_combined_eye_gaze: sample_ts={sample_timestamp:?}");

        self.connection_context
            .tracking_manager
            .read()
            .get_combined_eye_gaze(sample_timestamp)
    }

    pub fn get_motion_to_photon_latency(&self) -> Duration {
        dbg_server_core!("get_motion_to_photon_latency");

        let latency = self
            .connection_context
            .statistics_manager
            .read()
            .as_ref()
            .map(|stats| stats.motion_to_photon_latency_average())
            .unwrap_or_default();

        let max_prediction = Duration::from_millis(settings().headset.max_prediction_ms);

        if latency > max_prediction {
            warn!("Latency is too high. Clamping prediction");

            max_prediction
        } else {
            latency
        }
    }

    pub fn get_tracker_pose_time_offset(&self) -> Duration {
        dbg_server_core!("get_tracker_pose_time_offset");

        self.connection_context
            .statistics_manager
            .read()
            .as_ref()
            .map(|stats| stats.tracker_pose_time_offset())
            .unwrap_or_default()
    }

    pub fn send_haptics(&self, haptics: Haptics) {
        dbg_server_core!("send_haptics");

        let settings = settings();

        if settings.extra.logging.log_haptics {
            alvr_events::send_event(EventType::Haptics(HapticsEvent {
                path: DEVICE_ID_TO_PATH.get(&haptics.device_id).map_or_else(
                    || format!("Unknown (ID: {:#16x})", haptics.device_id),
                    |p| (*p).to_owned(),
                ),
                duration: haptics.duration,
                frequency: haptics.frequency,
                amplitude: haptics.amplitude,
            }))
        }

        let haptics_config = settings
            .headset
            .controllers
            .as_option()
            .and_then(|c| c.haptics.as_option());

        if let (Some(config), Some(sender)) = (
            haptics_config,
            &mut *self.connection_context.haptics_sender.lock(),
        ) {
            sender
                .send_header(&haptics::map_haptics(config, haptics))
                .ok();
        }
    }

    pub fn set_video_config_nals(&self, config_buffer: Vec<u8>, codec: CodecType) {
        dbg_server_core!("set_video_config_nals");

        if let Some(sender) = &*self.connection_context.video_mirror_sender.lock() {
            sender.send(config_buffer.clone()).ok();
        }

        if self.connection_context.recording_active.value()
            && let Some(writer) = &*self.connection_context.video_recording_file.lock()
        {
            writer.write(config_buffer.clone());
        }

        *self.connection_context.decoder_config.lock() = Some(DecoderInitializationConfig {
            codec,
            config_buffer,
            ext_str: String::new(),
        });
    }

    pub fn report_encoder_failure(&self) {
        self.connection_context
            .encoder_failed
            .store(true, Ordering::Relaxed);
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_encoder_failure(&self) {
        self.connection_context
            .slice_encoder_failed
            .store(true, Ordering::Relaxed);
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn set_slice_video_config_nals(
        &self,
        slice_id: u8,
        config_buffer: Vec<u8>,
        codec: CodecType,
        encoded_width: u32,
        encoded_height: u32,
    ) {
        let slice_idx = usize::from(slice_id);
        if slice_idx >= alvr_slice_stream::MAX_SLICES {
            warn!("[slice-stream] Ignoring DecoderConfig for out-of-range slice_id={slice_id}");
            return;
        }

        let color_space = self
            .connection_context
            .slice_stream_config
            .lock()
            .as_ref()
            .map_or(alvr_slice_stream::SliceColorSpace::Bt709Full, |cfg| {
                cfg.color_space
            });

        let ext_str = alvr_slice_stream::SliceDecoderInitExt {
            slice_id,
            encoded_width,
            encoded_height,
            color_space,
        }
        .to_ext_str()
        .unwrap_or_default();

        let new_cfg = DecoderInitializationConfig {
            codec,
            config_buffer,
            ext_str,
        };

        let should_push = {
            let mut configs = self.connection_context.slice_decoder_configs.lock();
            update_slice_decoder_config_cache(
                &mut configs,
                &self.connection_context.slice_decoder_config_sent_mask,
                slice_idx,
                &new_cfg,
            )
        };

        if should_push
            && let Some(control_sender) =
                self.connection_context.slice_control_sender.lock().clone()
        {
            info!(
                "[slice-stream] Pushing DecoderConfig for slice {slice_id} ({encoded_width}x{encoded_height}, codec={codec:?}, bytes={})",
                new_cfg.config_buffer.len()
            );
            if control_sender
                .lock()
                .send_header(&alvr_packets::ServerControlPacket::DecoderConfig(new_cfg))
                .is_ok()
            {
                self.connection_context
                    .slice_decoder_config_sent_mask
                    .fetch_or(1u32 << slice_idx, Ordering::SeqCst);
            }
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    #[allow(clippy::too_many_arguments)]
    pub fn send_video_slice_nal(
        &self,
        timestamp: Duration,
        frame_index: u64,
        slice_id: u8,
        slice_count: u8,
        is_idr: bool,
        encode_done_offset_us: u32,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        nal_buffer: impl AsRef<[u8]>,
    ) {
        let slice_idx = usize::from(slice_id);
        let Some((sender, pool)) = self
            .connection_context
            .slice_video_senders
            .lock()
            .get(slice_idx)
            .cloned()
        else {
            return;
        };

        let bit = 1u32 << slice_idx;
        if is_idr {
            self.connection_context
                .slice_corrupted_mask
                .fetch_and(!bit, Ordering::SeqCst);
        }

        let settings = settings();
        let corrupted = (self
            .connection_context
            .slice_corrupted_mask
            .load(Ordering::SeqCst)
            & bit)
            != 0;
        let nal_buffer = nal_buffer.as_ref();
        let buffer_size = nal_buffer.len();

        let is_full_range = self
            .connection_context
            .slice_stream_config
            .lock()
            .as_ref()
            .is_none_or(|cfg| cfg.color_space.is_full_range());

        if !corrupted || !settings.connection.avoid_video_glitching {
            let flags = alvr_slice_stream::SliceVideoPacketHeader::compose_flags(
                is_idr,
                true,
                false,
                is_full_range,
            );
            let header = alvr_slice_stream::SliceVideoPacketHeader {
                timestamp_ns: timestamp.as_nanos() as u64,
                frame_index,
                slice_id,
                slice_count,
                flags,
                reserved: 0,
                tile_override: None,
                frame_meta: None,
                encode_done_offset_us,
            };

            let send_res = sender.try_send(connection::SliceVideoPacket {
                header,
                global_view_params,
                foveation_center_shifts,
                payload: pool.copy_from_slice(nal_buffer),
            });
            if matches!(send_res, Err(TrySendError::Full(_))) {
                self.connection_context
                    .slice_corrupted_mask
                    .fetch_or(bit, Ordering::SeqCst);
                self.connection_context
                    .events_sender
                    .send(ServerCoreEvent::RequestSliceIDR(bit))
                    .ok();
                warn!(
                    "[slice-stream] Dropping slice {slice_id} packet (send queue full); requesting IDR mask=0x{bit:x}"
                );
            }
        } else {
            warn!("[slice-stream] Dropping slice {slice_id} packet: waiting for slice IDR");
        }

        let target_ts_ns = timestamp.as_nanos() as u64;
        let now_ns = self
            .connection_context
            .slice_session_epoch
            .elapsed()
            .as_nanos() as u64;
        let submit_ns =
            now_ns.saturating_sub(u64::from(encode_done_offset_us).saturating_mul(1_000));
        let (game_time_us, server_compositor_us) = self
            .connection_context
            .statistics_manager
            .read()
            .as_ref()
            .map_or((0, 0), |stats| stats.frame_stage_timings_us(timestamp));

        let (evicted, completed) = {
            let mut guard = self.connection_context.slice_telemetry_joiner.lock();
            if let Some(joiner) = guard.as_mut() {
                let evicted = joiner.begin_frame(
                    frame_index,
                    target_ts_ns,
                    submit_ns,
                    game_time_us,
                    server_compositor_us,
                );
                let completed = joiner.record_slice_encoded(
                    frame_index,
                    target_ts_ns,
                    slice_id,
                    now_ns,
                    u32::try_from(buffer_size).unwrap_or(u32::MAX),
                    is_idr,
                );
                (evicted, completed)
            } else {
                (None, None)
            }
        };

        for record in [evicted, completed].into_iter().flatten() {
            if record.total_bytes == 0 {
                continue;
            }
            let ts = Duration::from_nanos(record.target_timestamp_ns);
            let first_enc_latency =
                Duration::from_micros(u64::from(record.server_first_slice_enc_us()));
            let total_enc_latency = Duration::from_micros(u64::from(record.server_total_enc_us()));
            let total_bytes = record.total_bytes as usize;

            if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
                stats.report_slice_frame_encoded(
                    ts,
                    total_bytes,
                    first_enc_latency,
                    total_enc_latency,
                );
            }
            self.connection_context
                .bitrate_manager
                .lock()
                .report_frame_encoded(ts, total_enc_latency, total_bytes);
        }
    }

    pub fn send_video_nal(
        &self,
        timestamp: Duration,
        global_view_params: [ViewParams; 2],
        foveation_center_shifts: Option<[[f32; 2]; 2]>,
        is_idr: bool,
        nal_buffer: impl AsRef<[u8]>,
    ) {
        dbg_server_core!("send_video_nal");

        // start in the corrupts state, the client didn't receive the initial IDR yet.
        static STREAM_CORRUPTED: AtomicBool = AtomicBool::new(true);
        static LAST_IDR_INSTANT: LazyLock<Mutex<Instant>> =
            LazyLock::new(|| Mutex::new(Instant::now()));

        let channel = &self.connection_context.video_channel_sender;
        let mut guard = channel.lock();
        if let Some(mut active) = guard.as_ref() {
            let settings = if let Some(session) = SESSION_MANAGER.try_read() {
                session.settings_arc()
            } else {
                // Disconnect takes session then sender. Wait unlocked, retaining only
                // the generation identity so shutdown can close the old channel.
                let original = Arc::downgrade(active);
                drop(guard);
                let settings = settings();
                guard = channel.lock();
                let Some(current) = guard.as_ref() else {
                    return;
                };
                if original.as_ptr() != Arc::as_ptr(current) {
                    return;
                }
                active = current;
                settings
            };
            let (sender, pool) = active.as_ref();
            let nal_buffer = nal_buffer.as_ref();
            let buffer_size = nal_buffer.len();

            if is_idr {
                STREAM_CORRUPTED.store(false, Ordering::SeqCst);
            }

            if let Switch::Enabled(config) = &settings.extra.capture.rolling_video_files
                && Instant::now()
                    > *LAST_IDR_INSTANT.lock() + Duration::from_secs(config.duration_s)
            {
                self.connection_context
                    .events_sender
                    .send(ServerCoreEvent::RequestIDR)
                    .ok();

                if is_idr {
                    create_recording_file(&self.connection_context, &settings);
                    *LAST_IDR_INSTANT.lock() = Instant::now();
                }
            }

            if !STREAM_CORRUPTED.load(Ordering::SeqCst)
                || !settings.connection.avoid_video_glitching
            {
                let mirror_active = self.connection_context.video_mirror_sender.lock().is_some();
                let record_active = self.connection_context.recording_active.value();

                let sender_result = sender.try_send(VideoPacket {
                    header: VideoPacketHeader {
                        timestamp,
                        global_view_params,
                        foveation_center_shifts,
                        is_idr,
                    },
                    payload: pool.copy_from_slice(nal_buffer),
                });
                if matches!(sender_result, Err(TrySendError::Full(_))) {
                    STREAM_CORRUPTED.store(true, Ordering::SeqCst);
                    self.connection_context
                        .events_sender
                        .send(ServerCoreEvent::RequestIDR)
                        .ok();
                    warn!("Dropping video packet. Reason: Can't push to network");
                }

                let mirror_buf = mirror_active.then(|| nal_buffer.to_vec());
                let record_buf = record_active.then(|| nal_buffer.to_vec());
                if let Some(buf) = mirror_buf
                    && let Some(mirror_sender) =
                        &*self.connection_context.video_mirror_sender.lock()
                {
                    mirror_sender.send(buf).ok();
                }

                if let Some(buf) = record_buf
                    && let Some(writer) = &*self.connection_context.video_recording_file.lock()
                {
                    writer.write(buf);
                }
            } else {
                warn!("Dropping video packet. Reason: Waiting for IDR frame");
            }

            if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
                let encoder_latency = stats.report_frame_encoded(timestamp, buffer_size);

                self.connection_context
                    .bitrate_manager
                    .lock()
                    .report_frame_encoded(timestamp, encoder_latency, buffer_size);
            }
        }
    }

    pub fn get_dynamic_encoder_params(&self) -> Option<DynamicEncoderParams> {
        dbg_server_core!("get_dynamic_encoder_params");

        let settings = settings();
        let pair = self
            .connection_context
            .bitrate_manager
            .lock()
            .get_encoder_params(&settings.video.bitrate);

        pair.map(|(params, stats)| {
            if let Some(stats_manager) = &mut *self.connection_context.statistics_manager.write() {
                stats_manager.report_throughput_stats(stats);
            }
            params
        })
    }

    pub fn report_composed(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_composed");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_composed(target_timestamp, offset);
        }
    }

    pub fn report_present(&self, target_timestamp: Duration, offset: Duration) {
        dbg_server_core!("report_present");

        if let Some(stats) = &mut *self.connection_context.statistics_manager.write() {
            stats.report_frame_present(target_timestamp, offset);
        }

        let settings = settings();
        self.connection_context
            .bitrate_manager
            .lock()
            .report_frame_present(&settings.video.bitrate.adapt_to_framerate);
    }

    pub fn duration_until_next_vsync(&self) -> Option<Duration> {
        dbg_server_core!("duration_until_next_vsync");

        self.connection_context
            .statistics_manager
            .write()
            .as_mut()
            .map(|stats| stats.duration_until_next_vsync())
    }
}

impl Drop for ServerCoreContext {
    fn drop(&mut self) {
        dbg_server_core!("Drop");

        // Invoke connection runtimes shutdown
        *self.lifecycle_state.write() = LifecycleState::ShuttingDown;

        dbg_server_core!("Setting clients as Disconnecting");
        {
            let mut session_manager_lock = SESSION_MANAGER.write();

            let hostnames = session_manager_lock
                .client_list()
                .iter()
                .filter(|&(_, info)| {
                    !matches!(
                        info.connection_state,
                        ConnectionState::Disconnected | ConnectionState::Disconnecting
                    )
                })
                .map(|(hostname, _)| hostname.clone())
                .collect::<Vec<_>>();

            for hostname in hostnames {
                session_manager_lock.update_client_connections(
                    hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnecting),
                );
            }
        }

        dbg_server_core!("Joining connection thread");
        if let Some(thread) = self.connection_thread.write().take() {
            thread.join().ok();
        }

        // apply openvr config for the next launch
        dbg_server_core!("Setting restart settings cache");
        {
            let mut session_manager_lock = SESSION_MANAGER.write();
            let new_steamvr_hmd_init_config = session_manager_lock
                .session()
                .steamvr_hmd_init_config
                .clone();
            let settings = session_manager_lock.session().to_settings();
            let new_hash =
                connection::compute_restart_settings_hash(&new_steamvr_hmd_init_config, &settings);
            let mut session = session_manager_lock.session_mut();
            session.steamvr_hmd_init_config = new_steamvr_hmd_init_config;
            session.restart_settings_hash = new_hash;
        }

        // todo: check if this is still needed
        while SESSION_MANAGER
            .read()
            .client_list()
            .iter()
            .any(|(_, info)| info.connection_state != ConnectionState::Disconnected)
        {
            thread::sleep(Duration::from_millis(100));
        }

        // Ensure any in-flight video recording and session.json writes are flushed before shutdown
        self.connection_context.recording_active.set(false);
        if let Some(writer) = self.connection_context.video_recording_file.lock().take() {
            writer.close_and_join();
        }
        SESSION_MANAGER.read().flush_session();

        self.webserver_runtime.take();
    }
}

#[cfg(feature = "slice-stream-gpl")]
pub(crate) fn reconcile_slice_decoder_configs(
    configs: &mut [Option<DecoderInitializationConfig>; alvr_slice_stream::MAX_SLICES],
    negotiated: Option<&alvr_slice_stream::SliceStreamConfig>,
    codec: CodecType,
) {
    let Some(slice_cfg) = negotiated else {
        *configs = std::array::from_fn(|_| None);
        return;
    };

    let slice_count = usize::from(slice_cfg.slice_count).min(alvr_slice_stream::MAX_SLICES);
    for (idx, slot) in configs.iter_mut().enumerate() {
        if idx >= slice_count {
            *slot = None;
            continue;
        }
        let Some(desc) = slice_cfg.slices.get(idx) else {
            *slot = None;
            continue;
        };
        let matches = slot.as_ref().is_some_and(|cached| {
            cached.codec == codec
                && alvr_slice_stream::SliceDecoderInitExt::from_ext_str(&cached.ext_str)
                    .ok()
                    .flatten()
                    .is_some_and(|ext| {
                        ext.slice_id == desc.slice_id
                            && ext.encoded_width == desc.encoded_width
                            && ext.encoded_height == desc.encoded_height
                            && ext.color_space == slice_cfg.color_space
                    })
        });
        if !matches {
            *slot = None;
        }
    }
}

#[cfg(feature = "slice-stream-gpl")]
pub(crate) fn update_slice_decoder_config_cache(
    configs: &mut [Option<DecoderInitializationConfig>; alvr_slice_stream::MAX_SLICES],
    sent_mask: &AtomicU32,
    slice_idx: usize,
    new_cfg: &DecoderInitializationConfig,
) -> bool {
    let bit = 1u32 << slice_idx;
    let changed = configs[slice_idx].as_ref().is_none_or(|prev| {
        prev.codec != new_cfg.codec
            || prev.config_buffer != new_cfg.config_buffer
            || prev.ext_str != new_cfg.ext_str
    });
    configs[slice_idx] = Some(new_cfg.clone());
    changed || (sent_mask.load(Ordering::SeqCst) & bit) == 0
}

#[cfg(all(test, feature = "slice-stream-gpl"))]
mod slice_decoder_config_tests {
    use super::*;
    use alvr_slice_stream::{
        SliceColorSpace, SliceDecoderInitExt, SlicePlanRequest, SlicePlanner, SliceStreamConfig,
    };

    fn make_eye_split_config(
        frame_w: u32,
        frame_h: u32,
        color_space: SliceColorSpace,
    ) -> SliceStreamConfig {
        let slices =
            SlicePlanner::plan(&SlicePlanRequest::eye_split_2(frame_w, frame_h, 32)).unwrap();
        SliceStreamConfig {
            slice_count: slices.len() as u8,
            color_space,
            slices,
            ..Default::default()
        }
    }

    fn make_cached_cfg(
        slice_id: u8,
        codec: CodecType,
        w: u32,
        h: u32,
        color_space: SliceColorSpace,
        nals: &[u8],
    ) -> DecoderInitializationConfig {
        DecoderInitializationConfig {
            codec,
            config_buffer: nals.to_vec(),
            ext_str: SliceDecoderInitExt {
                slice_id,
                encoded_width: w,
                encoded_height: h,
                color_space,
            }
            .to_ext_str()
            .unwrap(),
        }
    }

    #[test]
    fn reconcile_retains_matching_and_invalidates_mismatched_configs() {
        let cfg = make_eye_split_config(3072, 1504, SliceColorSpace::Bt709Full);
        let mut cache: [Option<DecoderInitializationConfig>; alvr_slice_stream::MAX_SLICES] =
            std::array::from_fn(|_| None);
        cache[0] = Some(make_cached_cfg(
            0,
            CodecType::Hevc,
            1536,
            1504,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x40],
        ));
        cache[1] = Some(make_cached_cfg(
            1,
            CodecType::Hevc,
            1536,
            1504,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x42],
        ));
        // Out-of-range stale slot from a prior 4-slice session must be cleared.
        cache[2] = Some(make_cached_cfg(
            2,
            CodecType::Hevc,
            1536,
            768,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x44],
        ));

        reconcile_slice_decoder_configs(&mut cache, Some(&cfg), CodecType::Hevc);
        assert!(cache[0].is_some());
        assert!(cache[1].is_some());
        assert!(cache[2].is_none());

        // Changing color space or codec must invalidate cached entries.
        let hdr_cfg = make_eye_split_config(3072, 1504, SliceColorSpace::Bt2020PqFull);
        reconcile_slice_decoder_configs(&mut cache, Some(&hdr_cfg), CodecType::Hevc);
        assert!(cache[0].is_none());
        assert!(cache[1].is_none());

        // Re-populate and verify disabling slice_stream clears cache.
        cache[0] = Some(make_cached_cfg(
            0,
            CodecType::Hevc,
            1536,
            1504,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x40],
        ));
        reconcile_slice_decoder_configs(&mut cache, None, CodecType::Hevc);
        assert!(cache.iter().all(Option::is_none));
    }

    #[test]
    fn sent_mask_forces_push_on_reconnect_even_when_nals_unchanged() {
        let mut cache: [Option<DecoderInitializationConfig>; alvr_slice_stream::MAX_SLICES] =
            std::array::from_fn(|_| None);
        let sent_mask = AtomicU32::new(0);
        let cfg0 = make_cached_cfg(
            0,
            CodecType::Hevc,
            1536,
            1504,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x40],
        );

        // Initial session: first observation must push.
        assert!(update_slice_decoder_config_cache(
            &mut cache, &sent_mask, 0, &cfg0
        ));
        // Simulate send succeeding -> bit 0 set.
        sent_mask.fetch_or(1 << 0, Ordering::SeqCst);
        // Same NALs within the same session -> no duplicate push.
        assert!(!update_slice_decoder_config_cache(
            &mut cache, &sent_mask, 0, &cfg0
        ));

        // Simulate disconnect + reconnect: sent_mask resets to 0 while cache is retained.
        sent_mask.store(0, Ordering::SeqCst);
        assert!(update_slice_decoder_config_cache(
            &mut cache, &sent_mask, 0, &cfg0
        ));

        // Simulate send succeeding again, then NAL bytes changing -> must push.
        sent_mask.fetch_or(1 << 0, Ordering::SeqCst);
        let cfg0_updated = make_cached_cfg(
            0,
            CodecType::Hevc,
            1536,
            1504,
            SliceColorSpace::Bt709Full,
            &[0, 0, 0, 1, 0x42],
        );
        assert!(update_slice_decoder_config_cache(
            &mut cache,
            &sent_mask,
            0,
            &cfg0_updated
        ));
    }
}
