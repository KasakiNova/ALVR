mod c_api;
mod extra_extensions;
mod graphics;
mod interaction;
mod lobby;
mod passthrough;
mod stream;

use crate::stream::ParsedStreamConfig;
#[cfg(feature = "slice-stream-gpl")]
use alvr_client_core::alvr_slice_stream::{
    MAX_SLICES, SLICE_PROTOCOL_VERSION, SliceClientCapabilities,
    protocol::{
        LAYOUT_FLAG_HORIZONTAL_STRIPS, LAYOUT_FLAG_SPLIT_EYE, LAYOUT_FLAG_TILE_GRID_2D,
        LAYOUT_FLAG_VERTICAL_STRIPS,
    },
};
use alvr_client_core::{ClientCapabilities, ClientCoreContext, ClientCoreEvent};
use alvr_common::{
    Fov, HAND_LEFT_ID, Pose, debug, error,
    glam::{Quat, UVec2, Vec3},
    info,
    parking_lot::RwLock,
};
use alvr_graphics::GraphicsContext;
use alvr_session::{BodyTrackingBDConfig, BodyTrackingSourcesConfig, PerformanceLevel};
use alvr_system_info::Platform;
use extra_extensions::{BD_MOTION_TRACKING_EXTENSION_NAME, PICO_CONFIGURATION_EXTENSION_NAME};
use interaction::{InteractionContext, InteractionSourcesConfig};
use lobby::Lobby;
use openxr as xr;
use passthrough::PassthroughLayer;
use std::{
    ffi::{CStr, CString},
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use stream::{RenderPerfSampler, StreamContext};

fn from_xr_vec3(v: xr::Vector3f) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

fn to_xr_vec3(v: Vec3) -> xr::Vector3f {
    xr::Vector3f {
        x: v.x,
        y: v.y,
        z: v.z,
    }
}

fn from_xr_quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

fn to_xr_quat(q: Quat) -> xr::Quaternionf {
    xr::Quaternionf {
        x: q.x,
        y: q.y,
        z: q.z,
        w: q.w,
    }
}

fn from_xr_pose(p: xr::Posef) -> Pose {
    Pose {
        orientation: from_xr_quat(p.orientation),
        position: from_xr_vec3(p.position),
    }
}

fn to_xr_pose(p: Pose) -> xr::Posef {
    xr::Posef {
        orientation: to_xr_quat(p.orientation),
        position: to_xr_vec3(p.position),
    }
}

fn from_xr_fov(f: xr::Fovf) -> Fov {
    Fov {
        left: f.angle_left,
        right: f.angle_right,
        up: f.angle_up,
        down: f.angle_down,
    }
}

fn to_xr_fov(f: Fov) -> xr::Fovf {
    xr::Fovf {
        angle_left: f.left,
        angle_right: f.right,
        angle_up: f.up,
        angle_down: f.down,
    }
}

fn from_xr_time(timestamp: xr::Time) -> Duration {
    Duration::from_nanos(timestamp.as_nanos() as _)
}

fn to_xr_time(timestamp: Duration) -> xr::Time {
    xr::Time::from_nanos(timestamp.as_nanos() as _)
}

fn to_perf_settings_level(level: PerformanceLevel) -> xr::PerfSettingsLevelEXT {
    match level {
        PerformanceLevel::PowerSavings => xr::PerfSettingsLevelEXT::POWER_SAVINGS,
        PerformanceLevel::SustainedLow => xr::PerfSettingsLevelEXT::SUSTAINED_LOW,
        PerformanceLevel::SustainedHigh => xr::PerfSettingsLevelEXT::SUSTAINED_HIGH,
        PerformanceLevel::Boost => xr::PerfSettingsLevelEXT::BOOST,
    }
}

fn set_performance_level(
    xr_instance: &xr::Instance,
    xr_session: &xr::Session<xr::OpenGlEs>,
    domain: xr::PerfSettingsDomainEXT,
    level: PerformanceLevel,
) {
    if let Some(performance_settings) = xr_instance.exts().ext_performance_settings {
        unsafe {
            (performance_settings.perf_settings_set_performance_level)(
                xr_session.as_raw(),
                domain,
                to_perf_settings_level(level),
            );
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) fn set_android_thread_type(
    xr_session: &xr::Session<xr::OpenGlEs>,
    thread_type: xr::AndroidThreadTypeKHR,
) {
    if let Some(thread_settings) = xr_session.instance().exts().khr_android_thread_settings {
        let tid = unsafe { libc::gettid() } as u32;
        let res = unsafe {
            (thread_settings.set_android_application_thread)(xr_session.as_raw(), thread_type, tid)
        };
        if res != xr::sys::Result::SUCCESS {
            alvr_common::warn!("Failed to set Android OpenXR thread type {thread_type:?}: {res:?}");
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn set_android_thread_type(
    _xr_session: &xr::Session<xr::OpenGlEs>,
    _thread_type: xr::AndroidThreadTypeKHR,
) {
}

fn default_view() -> xr::View {
    xr::View {
        pose: xr::Posef {
            orientation: xr::Quaternionf {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                w: 1.0,
            },
            position: xr::Vector3f::default(),
        },
        fov: xr::Fovf {
            angle_left: -1.0,
            angle_right: 1.0,
            angle_up: 1.0,
            angle_down: -1.0,
        },
    }
}

// This exists to circumvent dead-code analysis
fn create_session(
    xr_instance: &xr::Instance,
    xr_system: xr::SystemId,
    graphics_context: &GraphicsContext,
) -> (
    xr::Session<xr::OpenGlEs>,
    xr::FrameWaiter,
    xr::FrameStream<xr::OpenGlEs>,
) {
    #[allow(unreachable_code)]
    unsafe {
        xr_instance
            .create_session(xr_system, &graphics::session_create_info(graphics_context))
            .unwrap()
    }
}

#[cfg(feature = "slice-stream-gpl")]
fn platform_slice_capabilities(platform: Platform) -> Option<SliceClientCapabilities> {
    let (max_concurrent_decoders, max_concurrent_av1_decoders) = match platform {
        Platform::Quest1 => (1, 0),
        Platform::Quest2
        | Platform::QuestPro
        | Platform::PicoNeo3
        | Platform::Pico4
        | Platform::Pico4Pro
        | Platform::Pico4Enterprise
        | Platform::PicoG3
        | Platform::Focus3
        | Platform::FocusVision
        | Platform::XRElite => (4, 0),
        Platform::Quest3
        | Platform::Quest3S
        | Platform::Pico4Ultra
        | Platform::PlayForDreamMR
        | Platform::SamsungGalaxyXR => (4, 2),
        _ => (2, 0),
    };

    Some(SliceClientCapabilities {
        protocol_version: SLICE_PROTOCOL_VERSION,
        max_concurrent_decoders,
        max_concurrent_av1_decoders,
        max_slices: MAX_SLICES as u8,
        supported_layouts: LAYOUT_FLAG_SPLIT_EYE
            | LAYOUT_FLAG_HORIZONTAL_STRIPS
            | LAYOUT_FLAG_VERTICAL_STRIPS
            | LAYOUT_FLAG_TILE_GRID_2D,
        supports_overlap_feathering: true,
        supports_per_slice_idr: true,
        supports_crop_rect: true,
    })
}

const LEGACY_OPENXR_VERSION: xr::Version = xr::Version::new(1, 0, 34);
const PREVIOUS_OPENXR_VERSION: xr::Version = xr::Version::new(1, 1, 36);
const CURRENT_OPENXR_VERSION: xr::Version = xr::Version::new(1, 1, 65);

fn openxr_api_version_candidates(requested: xr::Version) -> &'static [xr::Version] {
    if requested == CURRENT_OPENXR_VERSION {
        &[
            CURRENT_OPENXR_VERSION,
            PREVIOUS_OPENXR_VERSION,
            LEGACY_OPENXR_VERSION,
        ]
    } else {
        &[LEGACY_OPENXR_VERSION]
    }
}

fn negotiate_openxr_instance<T, F>(
    requested: xr::Version,
    mut try_create: F,
) -> xr::Result<(T, xr::Version)>
where
    F: FnMut(xr::Version) -> xr::Result<T>,
{
    let candidates = openxr_api_version_candidates(requested);
    for (idx, &api_version) in candidates.iter().enumerate() {
        match try_create(api_version) {
            Ok(instance) => return Ok((instance, api_version)),
            Err(xr::sys::Result::ERROR_API_VERSION_UNSUPPORTED)
                if let Some(&fallback_version) = candidates.get(idx + 1) =>
            {
                alvr_common::warn!(
                    "OpenXR runtime rejected API version {api_version} \
                    (ERROR_API_VERSION_UNSUPPORTED), falling back to {fallback_version}"
                );
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("openxr_api_version_candidates is always non-empty")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionExitAction {
    Continue,
    RecreateSession,
    ExitApp,
}

fn session_state_exit_action(state: xr::SessionState, quit_requested: bool) -> SessionExitAction {
    match state {
        xr::SessionState::EXITING => SessionExitAction::ExitApp,
        xr::SessionState::LOSS_PENDING if quit_requested => SessionExitAction::ExitApp,
        xr::SessionState::LOSS_PENDING => SessionExitAction::RecreateSession,
        _ if quit_requested => SessionExitAction::ExitApp,
        _ => SessionExitAction::Continue,
    }
}

pub fn entry_point() {
    entry_point_with_quit(Arc::new(AtomicBool::new(false)));
}

fn entry_point_with_quit(quit_requested: Arc<AtomicBool>) {
    alvr_client_core::init_logging();
    alvr_system_info::init_system_language();

    // Using a provisional platform, before we can get the runtime info
    let (loader_suffix, openxr_version) = match alvr_system_info::platform(None, None) {
        Platform::Quest1 => ("_quest1", LEGACY_OPENXR_VERSION),
        Platform::PicoNeo3
        | Platform::PicoG3
        | Platform::Pico4
        | Platform::Pico4Pro
        | Platform::Pico4Enterprise => ("_pico_old", LEGACY_OPENXR_VERSION),
        p if p.is_vive() => ("", LEGACY_OPENXR_VERSION),
        p if p.is_yvr() => ("_yvr", LEGACY_OPENXR_VERSION),
        _ => ("", CURRENT_OPENXR_VERSION),
    };

    #[cfg(target_os = "android")]
    let platform_info = {
        let context = ndk_context::android_context();
        unsafe { xr::AndroidPlatformInfo::new(context.vm(), context.context()) }
    };
    #[cfg(not(target_os = "android"))]
    let platform_info = ();

    let xr_entry = unsafe {
        xr::Entry::load_from(
            Path::new(&format!("libopenxr_loader{loader_suffix}.so")),
            &platform_info,
        )
        .unwrap()
    };

    let available_exts = xr_entry.enumerate_extensions().unwrap();
    info!(
        "OpenXR available extensions: {:#?}",
        available_exts
            .names()
            .iter()
            .map(|s| CStr::from_bytes_with_nul(s).unwrap().to_str().unwrap())
            .collect::<Vec<_>>()
    );

    // todo: switch to vulkan
    assert!(available_exts.khr_opengl_es_enable);

    let mut selected_exts = xr::ExtensionSet::default();
    selected_exts.bd_body_tracking = true;
    selected_exts.bd_controller_interaction = true;
    selected_exts.bd_facial_simulation = true;
    selected_exts.ext_eye_gaze_interaction = true;
    selected_exts.ext_hand_tracking = true;
    selected_exts.ext_interaction_profile_battery_state_display = true;
    selected_exts.ext_local_floor = true;
    selected_exts.ext_performance_settings = true;
    selected_exts.ext_user_presence = true;
    selected_exts.fb_body_tracking = true;
    selected_exts.fb_color_space = true;
    selected_exts.fb_composition_layer_settings = true;
    selected_exts.fb_display_refresh_rate = true;
    selected_exts.fb_eye_tracking_social = true;
    selected_exts.fb_face_tracking2 = true;
    selected_exts.fb_foveation = true;
    selected_exts.fb_foveation_configuration = true;
    selected_exts.fb_passthrough = true;
    selected_exts.fb_swapchain_update_state = true;
    selected_exts.htc_facial_tracking = true;
    selected_exts.htc_passthrough = true;
    selected_exts.htc_vive_focus3_controller_interaction = true;
    #[cfg(target_os = "android")]
    {
        selected_exts.khr_android_create_instance = true;
        selected_exts.khr_android_thread_settings = true;
    }
    selected_exts.khr_convert_timespec_time = true;
    selected_exts.khr_opengl_es_enable = true;
    selected_exts.meta_body_tracking_fidelity = true;
    selected_exts.meta_body_tracking_full_body = true;
    selected_exts.meta_simultaneous_hands_and_controllers = true;
    selected_exts.meta_detached_controllers = true;
    selected_exts.other = [
        BD_MOTION_TRACKING_EXTENSION_NAME,
        PICO_CONFIGURATION_EXTENSION_NAME,
    ]
    .into_iter()
    .map(|s| CString::new(s).unwrap().into_bytes_with_nul())
    .collect();

    selected_exts = selected_exts.intersection(&available_exts);

    let available_layers = xr_entry.enumerate_layers().unwrap();
    info!("OpenXR available layers: {available_layers:#?}");

    let other_exts = selected_exts
        .other
        .iter()
        .map(|vec| {
            CStr::from_bytes_with_nul(vec)
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    info!("OpenXR extra extensions enabled: {other_exts:?}");

    let (xr_instance, negotiated_api_version) =
        negotiate_openxr_instance(openxr_version, |api_version| {
            xr_entry.create_instance(
                &xr::ApplicationInfo {
                    application_name: "ALVR Client",
                    application_version: 0,
                    engine_name: "ALVR",
                    engine_version: 0,
                    api_version,
                },
                &selected_exts,
                &[],
                &platform_info,
            )
        })
        .unwrap();
    info!("OpenXR instance created with API version {negotiated_api_version}");

    let platform = alvr_system_info::platform(
        xr_instance
            .properties()
            .ok()
            .map(|s| s.runtime_name.to_owned()),
        xr_instance
            .properties()
            .ok()
            .map(|s| s.runtime_version.into_raw()),
    );

    let graphics_context = Rc::new(GraphicsContext::new_gl());

    let mut last_lobby_message = String::new();

    'session_loop: loop {
        if quit_requested.load(Ordering::Relaxed) {
            break 'session_loop;
        }

        let xr_system = xr_instance
            .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
            .unwrap();

        // mandatory call
        let _ = xr_instance
            .graphics_requirements::<xr::OpenGlEs>(xr_system)
            .unwrap();

        let (xr_session, mut xr_frame_waiter, mut xr_frame_stream) =
            create_session(&xr_instance, xr_system, &graphics_context);

        let views_config = xr_instance
            .enumerate_view_configuration_views(
                xr_system,
                xr::ViewConfigurationType::PRIMARY_STEREO,
            )
            .unwrap();
        assert_eq!(views_config.len(), 2);

        let default_view_resolution = UVec2::new(
            views_config[0].recommended_image_rect_width,
            views_config[0].recommended_image_rect_height,
        );

        let max_view_resolution = UVec2::new(
            views_config[0].max_image_rect_width,
            views_config[0].max_image_rect_height,
        );

        let refresh_rates = if selected_exts.fb_display_refresh_rate {
            xr_session.enumerate_display_refresh_rates().unwrap()
        } else {
            vec![90.0]
        };

        let color_spaces = if selected_exts.fb_color_space {
            xr_session.enumerate_color_spaces().unwrap_or_else(|err| {
                alvr_common::warn!("[stream-color] xrEnumerateColorSpacesFB failed: {err:?}");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        info!("[stream-color] runtime_color_spaces={color_spaces:?}");
        graphics::set_session_color_space(&xr_session, &color_spaces, false, "lobby");

        let capabilities = ClientCapabilities {
            platform,
            default_view_resolution,
            max_view_resolution,
            refresh_rates,
            foveated_encoding: platform != Platform::Unknown,
            nonlinear_foveation: cfg!(feature = "slice-stream-gpl")
                && platform != Platform::Unknown,
            encoder_high_profile: platform != Platform::Unknown,
            encoder_10_bits: platform != Platform::Unknown,
            encoder_av1: matches!(
                platform,
                Platform::Quest3 | Platform::Quest3S | Platform::Pico4Ultra
            ),
            prefer_10bit: false,
            preferred_encoding_gamma: 1.0,
            prefer_hdr: false,
            #[cfg(feature = "slice-stream-gpl")]
            slice_capabilities: platform_slice_capabilities(platform),
        };

        let permissions = {
            #[cfg(not(target_os = "android"))]
            {
                vec![]
            }
            #[cfg(target_os = "android")]
            {
                let mut permissions = vec![];

                // Eye-tracking permission is needed for gaze input in InteractionContext.
                if extra_extensions::supports_eye_gaze_interaction(&xr_session, xr_system) {
                    match platform {
                        Platform::QuestPro => {
                            permissions.push("com.oculus.permission.EYE_TRACKING");
                        }
                        Platform::PicoNeo3 | Platform::Pico4Pro | Platform::Pico4Enterprise => {
                            permissions.push("com.picovr.permission.EYE_TRACKING");
                        }
                        _ => {}
                    }
                }

                permissions
            }
        };

        let core_context = Arc::new(ClientCoreContext::new(capabilities, permissions));

        let interaction_context = Arc::new(RwLock::new(InteractionContext::new(
            xr_session.clone(),
            other_exts.clone(),
            xr_system,
            platform,
        )));

        let mut lobby = Lobby::new(
            xr_session.clone(),
            Rc::clone(&graphics_context),
            Arc::clone(&interaction_context),
            platform,
            negotiated_api_version,
            UVec2::min(default_view_resolution * 2, max_view_resolution),
            &last_lobby_message,
        );

        // For Meta/Quest enabling body tracking would disable multimodal input
        let lobby_body_tracking_config = if platform.is_pico() {
            Some(BodyTrackingSourcesConfig {
                bd: BodyTrackingBDConfig::BodyTracking {
                    high_accuracy: true,
                    prompt_calibration_on_start: false,
                },
                meta: Default::default(),
            })
        } else {
            None
        };
        let lobby_interaction_sources = InteractionSourcesConfig {
            face_tracking: None,
            body_tracking: lobby_body_tracking_config,
            prefers_multimodal_input: true,
        };
        interaction_context
            .write()
            .select_sources(&lobby_interaction_sources);

        let mut session_running = false;
        let mut stream_context = None::<StreamContext>;
        let mut passthrough_layer = None;

        let mut event_storage = xr::EventDataBuffer::new();
        let mut headset_is_worn = true;
        let mut render_perf = RenderPerfSampler::default();
        'render_loop: loop {
            if quit_requested.load(Ordering::Relaxed) {
                // Forced teardown must stop input before destroying the OpenXR session.
                drop(stream_context.take());
                drop(passthrough_layer.take());
                core_context.pause();
                break 'session_loop;
            }

            while let Some(event) = xr_instance.poll_event(&mut event_storage).unwrap() {
                match event {
                    xr::Event::EventsLost(event) => {
                        error!("OpenXR: lost {} events!", event.lost_event_count());
                    }
                    xr::Event::InstanceLossPending(_) => break 'session_loop,
                    xr::Event::SessionStateChanged(event) => match event.state() {
                        xr::SessionState::READY => {
                            if quit_requested.load(Ordering::Relaxed) {
                                break 'session_loop;
                            }

                            xr_session
                                .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
                                .unwrap();

                            set_android_thread_type(
                                &xr_session,
                                xr::AndroidThreadTypeKHR::RENDERER_MAIN,
                            );

                            core_context.resume();

                            passthrough_layer = PassthroughLayer::new(&xr_session, platform).ok();

                            session_running = true;
                        }
                        xr::SessionState::STOPPING => {
                            session_running = false;

                            // Join the input thread (clones the session and reference
                            // spaces) before ending the session.
                            stream_context = None;
                            passthrough_layer = None;

                            core_context.pause();

                            if let Err(e) = xr_session.end() {
                                error!("xrEndSession during STOPPING failed: {e}");
                            }
                        }
                        state @ (xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING) => {
                            match session_state_exit_action(
                                state,
                                quit_requested.load(Ordering::Relaxed),
                            ) {
                                SessionExitAction::ExitApp => break 'session_loop,
                                SessionExitAction::RecreateSession => break 'render_loop,
                                SessionExitAction::Continue => (),
                            }
                        }
                        _ => (),
                    },
                    xr::Event::ReferenceSpaceChangePending(event) => {
                        info!(
                            "ReferenceSpaceChangePending type: {:?}",
                            event.reference_space_type()
                        );

                        lobby.update_reference_space();

                        if let Some(stream) = &mut stream_context {
                            stream.update_reference_space();
                        }
                    }
                    xr::Event::PerfSettingsEXT(event) => {
                        info!(
                            "Perf: from {:?} to {:?}, domain: {:?}/{:?}",
                            event.from_level(),
                            event.to_level(),
                            event.domain(),
                            event.sub_domain(),
                        );
                    }
                    xr::Event::InteractionProfileChanged(_)
                    | xr::Event::PassthroughStateChangedFB(_) => {
                        // todo
                    }
                    xr::Event::UserPresenceChangedEXT(event) => {
                        debug!("user present: {:?}", event.is_user_present());
                        headset_is_worn = event.is_user_present();

                        core_context.send_proximity_state(event.is_user_present());
                    }
                    _ => (),
                }
            }

            if !session_running {
                if quit_requested.load(Ordering::Relaxed) {
                    break 'session_loop;
                }
                thread::sleep(Duration::from_millis(50));
                continue;
            }

            while let Some(event) = core_context.poll_event() {
                match event {
                    ClientCoreEvent::UpdateHudMessage(message) => {
                        last_lobby_message.clone_from(&message);
                        lobby.update_hud_message(&message);
                    }
                    ClientCoreEvent::StreamingStarted(config) => {
                        let config = ParsedStreamConfig::new(&config);
                        let actual_color_space = graphics::set_session_color_space(
                            &xr_session, &color_spaces, config.enable_hdr, "stream",
                        );

                        let context = StreamContext::new(
                            Arc::clone(&core_context),
                            xr_session.clone(),
                            Rc::clone(&graphics_context),
                            Arc::clone(&interaction_context),
                            config,
                            actual_color_space,
                        );

                        if !context.uses_passthrough() {
                            passthrough_layer = None;
                        }

                        stream_context = Some(context);
                        render_perf = RenderPerfSampler::default();

                        core_context.send_proximity_state(headset_is_worn);
                    }
                    ClientCoreEvent::StreamingStopped => {
                        if passthrough_layer.is_none() {
                            passthrough_layer = PassthroughLayer::new(&xr_session, platform).ok();
                        }

                        interaction_context
                            .write()
                            .select_sources(&lobby_interaction_sources);

                        if let Some(stream) = stream_context.take() {
                            drop(stream);
                            graphics::set_session_color_space(
                                &xr_session, &color_spaces, false, "lobby_reset",
                            );
                            #[cfg(target_os = "android")]
                            alvr_client_core::log_stream_fds("xr_stopped");
                        }
                    }
                    ClientCoreEvent::Haptics {
                        device_id,
                        duration,
                        frequency,
                        amplitude,
                    } => {
                        let idx = if device_id == *HAND_LEFT_ID { 0 } else { 1 };
                        let action =
                            &interaction_context.read().hands_interaction[idx].vibration_action;

                        action
                            .apply_feedback(
                                &xr_session,
                                xr::Path::NULL,
                                &xr::HapticVibration::new()
                                    .amplitude(amplitude.clamp(0.0, 1.0))
                                    .frequency(frequency.max(0.0))
                                    .duration(xr::Duration::from_nanos(duration.as_nanos() as _)),
                            )
                            .unwrap();
                    }
                    ClientCoreEvent::DecoderConfig { codec, config_nal } => {
                        if let Some(stream) = &mut stream_context {
                            stream.maybe_initialize_decoder(codec, config_nal);
                        }
                    }
                    #[cfg(feature = "slice-stream-gpl")]
                    ClientCoreEvent::SliceDecoderConfig {
                        slice_id,
                        codec,
                        config_nal,
                        encoded_width,
                        encoded_height,
                        color_space,
                    } => {
                        if let Some(stream) = &mut stream_context {
                            stream.maybe_initialize_slice_decoder(
                                slice_id,
                                codec,
                                config_nal,
                                encoded_width,
                                encoded_height,
                                color_space,
                            );
                        }
                    }
                    ClientCoreEvent::RealTimeConfig(config) => {
                        if config.passthrough.is_some() && passthrough_layer.is_none() {
                            passthrough_layer = PassthroughLayer::new(&xr_session, platform).ok();
                        } else if config.passthrough.is_none() && passthrough_layer.is_some() {
                            passthrough_layer = None;
                        }

                        if let Some(cpu_performance_level) = &config.cpu_performance_level {
                            set_performance_level(
                                &xr_instance,
                                &xr_session,
                                xr::PerfSettingsDomainEXT::CPU,
                                cpu_performance_level.clone(),
                            );
                        }

                        if let Some(gpu_performance_level) = &config.gpu_performance_level {
                            set_performance_level(
                                &xr_instance,
                                &xr_session,
                                xr::PerfSettingsDomainEXT::GPU,
                                gpu_performance_level.clone(),
                            );
                        }

                        if let Some(stream) = &mut stream_context {
                            stream.update_real_time_config(&config);
                        }
                    }
                }
            }

            if quit_requested.load(Ordering::Relaxed) {
                drop(stream_context.take());
                drop(passthrough_layer.take());
                core_context.pause();
                break 'session_loop;
            }

            let frame_state = match xr_frame_waiter.wait() {
                Ok(state) => state,
                Err(e) => {
                    error!("{e}");
                    panic!();
                }
            };
            let frame_interval =
                Duration::from_nanos(frame_state.predicted_display_period.as_nanos() as _);
            let vsync_time =
                Duration::from_nanos(frame_state.predicted_display_time.as_nanos() as _);

            xr_frame_stream.begin().unwrap();

            if !frame_state.should_render {
                xr_frame_stream
                    .end(
                        frame_state.predicted_display_time,
                        xr::EnvironmentBlendMode::OPAQUE,
                        &[],
                    )
                    .unwrap();

                continue;
            }

            // todo: allow rendering lobby and stream layers at the same time and add cross fade
            let (layer, display_time, frame_timing) = if let Some(stream) = &mut stream_context {
                let (layer, display_time, timing) = stream.render(frame_interval, vsync_time);
                (layer, display_time, Some(timing))
            } else {
                (lobby.render(vsync_time), vsync_time, None)
            };

            let layers: &[&xr::CompositionLayerBase<_>] =
                if let Some(passthrough_layer) = &passthrough_layer {
                    &[passthrough_layer, &layer.build()]
                } else {
                    &[&layer.build()]
                };

            graphics_context.make_current();
            let end_frame_start = std::time::Instant::now();
            let res = xr_frame_stream.end(
                to_xr_time(display_time),
                xr::EnvironmentBlendMode::OPAQUE,
                layers,
            );
            let xr_end_frame = end_frame_start.elapsed();
            if let Some(timing) = frame_timing {
                let logged_window = render_perf.record(timing, xr_end_frame);
                #[cfg(all(feature = "slice-stream-gpl", target_os = "android"))]
                if logged_window && let Some(stream) = &mut stream_context {
                    stream.log_slice_metrics();
                }
                #[cfg(not(all(feature = "slice-stream-gpl", target_os = "android")))]
                let _ = logged_window;
            }

            if let Err(e) = res {
                let time = to_xr_time(display_time);
                error!("End frame failed! {e}, timestamp: {display_time:?}, time: {time:?}");

                if !platform.is_vive() {
                    xr_frame_stream
                        .end(
                            frame_state.predicted_display_time,
                            xr::EnvironmentBlendMode::OPAQUE,
                            &[],
                        )
                        .unwrap();
                }
            }
        }
    }

    // grapics_context is dropped here
}

#[allow(unused)]
fn xr_runtime_now(xr_instance: &xr::Instance) -> Option<xr::Time> {
    xr_instance
        .now()
        .ok()
        .filter(|&time_nanos| time_nanos.as_nanos() > 0)
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    use android_activity::{InputStatus, MainEvent, PollEvent};

    let quit_requested = Arc::new(AtomicBool::new(false));
    let rendering_thread = thread::spawn({
        let quit_requested = Arc::clone(&quit_requested);
        move || {
            // workaround for the Pico runtime
            let context = ndk_context::android_context();
            let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) };
            vm.attach_current_thread(|_env| {
                entry_point_with_quit(quit_requested);

                jni::errors::Result::Ok(())
            })
            .unwrap();
        }
    });

    let mut should_quit = false;
    while !should_quit {
        app.poll_events(Some(Duration::from_millis(100)), |event| match event {
            PollEvent::Main(MainEvent::Destroy) => {
                quit_requested.store(true, Ordering::Relaxed);
                should_quit = true;
            }
            PollEvent::Main(MainEvent::InputAvailable) => {
                if let Ok(mut iter) = app.input_events_iter() {
                    while iter.next(|_| InputStatus::Unhandled) {}
                }
            }
            _ => (),
        });
    }

    // Signal quit explicitly so entry_point_with_quit exits both 'render_loop and 'session_loop
    // promptly without waiting for InstanceLossPending or hanging Activity.onDestroy().
    quit_requested.store(true, Ordering::Relaxed);
    rendering_thread.join().unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_version_negotiation_fallback_order() {
        let mut attempted = vec![];
        let (val, ver) = negotiate_openxr_instance(CURRENT_OPENXR_VERSION, |v| {
            attempted.push(v);
            Ok("ok")
        })
        .unwrap();
        assert_eq!(val, "ok");
        assert_eq!(ver, CURRENT_OPENXR_VERSION);
        assert_eq!(attempted, vec![CURRENT_OPENXR_VERSION]);

        let mut attempted = vec![];
        let (_, ver) = negotiate_openxr_instance(CURRENT_OPENXR_VERSION, |v| {
            attempted.push(v);
            if v == PREVIOUS_OPENXR_VERSION {
                Ok(())
            } else {
                Err(xr::sys::Result::ERROR_API_VERSION_UNSUPPORTED)
            }
        })
        .unwrap();
        assert_eq!(ver, PREVIOUS_OPENXR_VERSION);
        assert_eq!(
            attempted,
            vec![CURRENT_OPENXR_VERSION, PREVIOUS_OPENXR_VERSION]
        );

        let mut attempted = vec![];
        let (_, ver) = negotiate_openxr_instance(CURRENT_OPENXR_VERSION, |v| {
            attempted.push(v);
            if v == LEGACY_OPENXR_VERSION {
                Ok(())
            } else {
                Err(xr::sys::Result::ERROR_API_VERSION_UNSUPPORTED)
            }
        })
        .unwrap();
        assert_eq!(ver, LEGACY_OPENXR_VERSION);
        assert_eq!(
            attempted,
            vec![
                CURRENT_OPENXR_VERSION,
                PREVIOUS_OPENXR_VERSION,
                LEGACY_OPENXR_VERSION
            ]
        );

        let mut attempted = vec![];
        let err = negotiate_openxr_instance(CURRENT_OPENXR_VERSION, |v| {
            attempted.push(v);
            Err::<(), _>(xr::sys::Result::ERROR_RUNTIME_FAILURE)
        })
        .unwrap_err();
        assert_eq!(err, xr::sys::Result::ERROR_RUNTIME_FAILURE);
        assert_eq!(attempted, vec![CURRENT_OPENXR_VERSION]);

        let mut attempted = vec![];
        let err = negotiate_openxr_instance(LEGACY_OPENXR_VERSION, |v| {
            attempted.push(v);
            Err::<(), _>(xr::sys::Result::ERROR_API_VERSION_UNSUPPORTED)
        })
        .unwrap_err();
        assert_eq!(err, xr::sys::Result::ERROR_API_VERSION_UNSUPPORTED);
        assert_eq!(attempted, vec![LEGACY_OPENXR_VERSION]);
    }

    #[test]
    fn session_exit_action_exits_app_on_exiting_or_destroy() {
        assert_eq!(
            session_state_exit_action(xr::SessionState::EXITING, false),
            SessionExitAction::ExitApp
        );
        assert_eq!(
            session_state_exit_action(xr::SessionState::EXITING, true),
            SessionExitAction::ExitApp
        );
        assert_eq!(
            session_state_exit_action(xr::SessionState::LOSS_PENDING, false),
            SessionExitAction::RecreateSession
        );
        assert_eq!(
            session_state_exit_action(xr::SessionState::LOSS_PENDING, true),
            SessionExitAction::ExitApp
        );
        assert_eq!(
            session_state_exit_action(xr::SessionState::IDLE, false),
            SessionExitAction::Continue
        );
        assert_eq!(
            session_state_exit_action(xr::SessionState::IDLE, true),
            SessionExitAction::ExitApp
        );
    }
}
