use crate::{
    extra_extensions::ControllerBatterySample,
    graphics::{self, ProjectionLayerAlphaConfig, ProjectionLayerBuilder},
    interaction::{self, InteractionContext, InteractionSourcesConfig},
};
use alvr_client_core::{
    ClientCoreContext, VideoFrameMetadata,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_client_core::{
    alvr_slice_stream::{SliceColorSpace, SliceEyeTarget, SliceIdrRequestReason, SliceStreamConfig},
    video_decoder::{SliceDecoderEvent, SliceDecoderPoolConfig, SliceDecoderPoolSource},
};
#[cfg(target_os = "android")]
use alvr_client_core::video_decoder::{DecoderGraphics, VideoReaderMetrics};
use alvr_common::{
    AlvrFoveatedEncodingParams, DETACHED_CONTROLLER_LEFT_ID, DETACHED_CONTROLLER_RIGHT_ID,
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    anyhow::Result,
    debug, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::RwLock,
    warn,
};
use alvr_graphics::{GraphicsContext, PqOutputGamut, Sdr10Rendering, StreamRenderer, StreamViewParams};
use alvr_packets::{ClientStreamConfig, RealTimeConfig, TrackingData};
use alvr_session::{
    ClientsideFoveationConfig, ClientsideFoveationMode, ClientsidePostProcessingConfig, CodecType,
    MediacodecProperty, PassthroughMode, UpscalingConfig,
};
use alvr_system_info::Platform;
use openxr as xr;
use std::{
    ptr,
    rc::Rc,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const DECODER_MAX_TIMEOUT_MULTIPLIER: f32 = 0.8;

#[cfg(feature = "slice-stream-gpl")]
fn slice_layout_mode_name(config: &SliceStreamConfig) -> &'static str {
    let eye_split = config.slices.len() == 2
        && config.slices.iter().any(|slice| slice.eye_target == SliceEyeTarget::Left)
        && config.slices.iter().any(|slice| slice.eye_target == SliceEyeTarget::Right);
    if eye_split {
        return "EyeSplit2";
    }
    if !config.slices.is_empty()
        && config
            .slices
            .iter()
            .all(|slice| slice.eye_target == SliceEyeTarget::BothEyesSbs)
    {
        return "FullFrameHorizontalStrips";
    }

    let mut eye_spans = [None; 2];
    for slice in &config.slices {
        let (eye, span) = match slice.eye_target {
            SliceEyeTarget::Left => (0, (slice.frame_rect.x, slice.frame_rect.width)),
            SliceEyeTarget::Right => (1, (slice.frame_rect.x, slice.frame_rect.width)),
            SliceEyeTarget::BothEyesSbs => return "unknown",
        };
        if eye_spans[eye].is_some_and(|existing| existing != span) {
            return "PerEyeTileGrid";
        }
        eye_spans[eye] = Some(span);
    }
    if eye_spans.iter().all(Option::is_some) {
        "PerEyeHorizontalStrips"
    } else {
        "unknown"
    }
}

pub struct ParsedStreamConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
    pub hdr_pq: bool,
    pub sdr_10bit: bool,
    pub passthrough: Option<PassthroughMode>,
    pub foveated_encoding_config: Option<AlvrFoveatedEncodingParams>,
    pub nonlinear_foveation: bool,
    pub clientside_foveation_config: Option<ClientsideFoveationConfig>,
    pub clientside_post_processing: Option<ClientsidePostProcessingConfig>,
    pub upscaling: Option<UpscalingConfig>,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub decoder_options: Vec<(String, MediacodecProperty)>,
    pub interaction_sources: InteractionSourcesConfig,
    #[cfg(feature = "slice-stream-gpl")]
    pub slice_config: Option<SliceStreamConfig>,
}

impl ParsedStreamConfig {
    pub fn new(config: &ClientStreamConfig) -> Self {
        let negotiated_ext = config.negotiated_config.ext().ok();
        let nonlinear_foveation = negotiated_ext
            .as_ref()
            .is_some_and(|ext| ext.nonlinear_foveation);
        let hdr_pq = config.negotiated_config.enable_hdr
            && negotiated_ext.as_ref().is_some_and(|ext| ext.hdr_pq);
        let sdr_10bit = !config.negotiated_config.enable_hdr
            && negotiated_ext.as_ref().is_some_and(|ext| ext.sdr_10bit);
        #[cfg(feature = "slice-stream-gpl")]
        let slice_config = negotiated_ext
            .and_then(|ext| ext.slice_stream)
            .filter(|cfg| cfg.validate().is_ok());

        Self {
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
            hdr_pq,
            sdr_10bit,
            passthrough: config.settings.video.passthrough.as_option().cloned(),
            foveated_encoding_config: config.negotiated_config.foveated_encoding,
            nonlinear_foveation,
            clientside_foveation_config: config
                .settings
                .video
                .clientside_foveation
                .as_option()
                .cloned(),
            clientside_post_processing: config
                .settings
                .video
                .clientside_post_processing
                .as_option()
                .cloned(),
            upscaling: config.settings.video.upscaling.as_option().cloned(),
            force_software_decoder: config.settings.video.force_software_decoder,
            max_buffering_frames: config.settings.video.max_buffering_frames,
            buffering_history_weight: config.settings.video.buffering_history_weight,
            decoder_options: config.settings.video.mediacodec_extra_options.clone(),
            interaction_sources: InteractionSourcesConfig::new(config),
            #[cfg(feature = "slice-stream-gpl")]
            slice_config,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamFrameTiming {
    pub last_ready_to_render: Option<Duration>,
    pub staging_cpu: Option<Duration>,
    pub staging_gpu: Option<Duration>,
    pub stream_gpu: Option<(Duration, bool)>,
    pub stream_submit_cpu: Duration,
    pub swapchain_wait: Duration,
    pub frame_poll_wait: Duration,
    pub complete_frame: bool,
    pub partial_frame: bool,
    pub reuse_frame: bool,
    pub deadline_miss: bool,
}

#[derive(Clone, Copy, Default)]
struct WindowSample {
    last_ready_to_render_us: Option<u64>,
    staging_cpu_us: Option<u64>,
    staging_gpu_us: Option<u64>,
    stream_gpu_us: Option<(u64, bool)>,
    stream_submit_cpu_us: u64,
    swapchain_wait_us: u64,
    frame_poll_wait_us: u64,
    xr_end_frame_us: u64,
    complete_frame: bool,
    partial_frame: bool,
    reuse_frame: bool,
    deadline_miss: bool,
}

const PERF_WINDOW_FRAMES: usize = 300;

pub struct RenderPerfSampler {
    samples: [WindowSample; PERF_WINDOW_FRAMES],
    cursor: usize,
    frames_since_log: usize,
}

impl Default for RenderPerfSampler {
    fn default() -> Self {
        Self {
            samples: [WindowSample::default(); PERF_WINDOW_FRAMES],
            cursor: 0,
            frames_since_log: 0,
        }
    }
}

impl RenderPerfSampler {
    pub fn record(&mut self, timing: StreamFrameTiming, xr_end_frame: Duration) -> bool {
        self.samples[self.cursor] = WindowSample {
            last_ready_to_render_us: timing
                .last_ready_to_render
                .map(|time| time.as_micros() as u64),
            staging_cpu_us: timing.staging_cpu.map(|time| time.as_micros() as u64),
            staging_gpu_us: timing.staging_gpu.map(|time| time.as_micros() as u64),
            stream_gpu_us: timing.stream_gpu.map(|(time, reused)| (time.as_micros() as u64, reused)),
            stream_submit_cpu_us: timing.stream_submit_cpu.as_micros() as u64,
            swapchain_wait_us: timing.swapchain_wait.as_micros() as u64,
            frame_poll_wait_us: timing.frame_poll_wait.as_micros() as u64,
            xr_end_frame_us: xr_end_frame.as_micros() as u64,
            complete_frame: timing.complete_frame,
            partial_frame: timing.partial_frame,
            reuse_frame: timing.reuse_frame,
            deadline_miss: timing.deadline_miss,
        };
        self.cursor = (self.cursor + 1) % PERF_WINDOW_FRAMES;
        self.frames_since_log += 1;
        if self.frames_since_log == PERF_WINDOW_FRAMES {
            self.frames_since_log = 0;
            self.log_window();
            true
        } else {
            false
        }
    }

    fn log_window(&self) {
        let mut ready = [0; PERF_WINDOW_FRAMES];
        let mut staging_cpu = [0; PERF_WINDOW_FRAMES];
        let mut staging_gpu = [0; PERF_WINDOW_FRAMES];
        let mut stream_gpu = [0; PERF_WINDOW_FRAMES];
        let mut submit = [0; PERF_WINDOW_FRAMES];
        let mut swapchain = [0; PERF_WINDOW_FRAMES];
        let mut frame_poll = [0; PERF_WINDOW_FRAMES];
        let mut end_frame = [0; PERF_WINDOW_FRAMES];
        let mut ready_count = 0;
        let mut staging_cpu_count = 0;
        let mut staging_gpu_count = 0;
        let mut stream_gpu_count = 0;
        let mut stream_gpu_reuse_count = 0;
        let mut complete = 0;
        let mut partial = 0;
        let mut reuse = 0;
        let mut deadline_miss = 0;

        for (index, sample) in self.samples.iter().enumerate() {
            if let Some(time) = sample.last_ready_to_render_us {
                ready[ready_count] = time;
                ready_count += 1;
            }
            submit[index] = sample.stream_submit_cpu_us;
            swapchain[index] = sample.swapchain_wait_us;
            frame_poll[index] = sample.frame_poll_wait_us;
            end_frame[index] = sample.xr_end_frame_us;
            if let Some(time) = sample.staging_cpu_us {
                staging_cpu[staging_cpu_count] = time;
                staging_cpu_count += 1;
            }
            if let Some(time) = sample.staging_gpu_us {
                staging_gpu[staging_gpu_count] = time;
                staging_gpu_count += 1;
            }
            if let Some((time, reused)) = sample.stream_gpu_us {
                stream_gpu[stream_gpu_count] = time;
                stream_gpu_count += 1;
                stream_gpu_reuse_count += usize::from(reused);
            }
            complete += u32::from(sample.complete_frame);
            partial += u32::from(sample.partial_frame);
            reuse += u32::from(sample.reuse_frame);
            deadline_miss += u32::from(sample.deadline_miss);
        }

        info!(
            "[stream-perf] 300-frame p50/p95/p99 us: last_ready_to_render={:?} staging_cpu={:?} staging_gpu={:?} stream_gpu_us={:?} stream_submit_cpu={:?} frame_poll_wait_us={:?} swapchain_wait={:?} xr_end_frame={:?}; gpu_samples={staging_gpu_count} stream_gpu_samples={stream_gpu_count} stream_gpu_reuse_samples={stream_gpu_reuse_count} deadline_miss={deadline_miss} complete={complete} partial={partial} reuse={reuse}",
            percentiles(&mut ready[..ready_count]),
            percentiles(&mut staging_cpu[..staging_cpu_count]),
            percentiles(&mut staging_gpu[..staging_gpu_count]),
            percentiles(&mut stream_gpu[..stream_gpu_count]),
            percentiles(&mut submit),
            percentiles(&mut frame_poll),
            percentiles(&mut swapchain),
            percentiles(&mut end_frame),
        );
    }
}

fn percentiles(values: &mut [u64]) -> Option<(u64, u64, u64)> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let percentile = |rank: usize| values[(values.len() * rank).div_ceil(100) - 1];
    Some((percentile(50), percentile(95), percentile(99)))
}

#[cfg(test)]
#[test]
fn render_percentiles_handle_empty_and_sparse_samples() {
    assert_eq!(percentiles(&mut []), None);
    assert_eq!(percentiles(&mut [800, 12]), Some((12, 800, 800)));
}

// Outer None skips the extension; Some(None) creates the base spec's no-foveation profile.
fn foveation_profile_request(
    config: Option<&ClientsideFoveationConfig>,
    supports_foveation: bool,
    supports_levels: bool,
) -> Option<Option<xr::FoveationLevelProfile>> {
    if !supports_foveation {
        return None;
    }

    match (config, supports_levels) {
        (None, false) => Some(None),
        (None, true) => Some(Some(xr::FoveationLevelProfile {
            level: xr::FoveationLevelFB::NONE,
            vertical_offset: 0.0,
            dynamic: xr::FoveationDynamicFB::DISABLED,
        })),
        (Some(config), true) => {
            let (level, dynamic) = match config.mode {
                ClientsideFoveationMode::Static { level } => {
                    (level, xr::FoveationDynamicFB::DISABLED)
                }
                ClientsideFoveationMode::Dynamic { max_level } => {
                    (max_level, xr::FoveationDynamicFB::LEVEL_ENABLED)
                }
            };
            Some(Some(xr::FoveationLevelProfile {
                level: xr::FoveationLevelFB::from_raw(level as i32),
                vertical_offset: config.vertical_offset_deg,
                dynamic,
            }))
        }
        (Some(_), false) => None,
    }
}

#[cfg(test)]
#[test]
fn foveation_off_requests_an_explicit_reset_and_preserves_enabled_profiles() {
    use alvr_session::ClientsideFoveationLevel;

    assert!(foveation_profile_request(None, false, true).is_none());
    assert!(matches!(
        foveation_profile_request(None, true, false),
        Some(None)
    ));
    let profile = foveation_profile_request(None, true, true)
        .unwrap()
        .unwrap();
    assert_eq!(profile.level, xr::FoveationLevelFB::NONE);
    assert_eq!(profile.dynamic, xr::FoveationDynamicFB::DISABLED);
    assert_eq!(profile.vertical_offset, 0.0);

    let mut config = ClientsideFoveationConfig {
        mode: ClientsideFoveationMode::Static {
            level: ClientsideFoveationLevel::High,
        },
        vertical_offset_deg: -4.0,
    };
    assert!(foveation_profile_request(Some(&config), true, false).is_none());
    let profile = foveation_profile_request(Some(&config), true, true)
        .unwrap()
        .unwrap();
    assert_eq!(profile.level, xr::FoveationLevelFB::HIGH);
    assert_eq!(profile.dynamic, xr::FoveationDynamicFB::DISABLED);
    assert_eq!(profile.vertical_offset, -4.0);

    config.mode = ClientsideFoveationMode::Dynamic {
        max_level: ClientsideFoveationLevel::Medium,
    };
    let profile = foveation_profile_request(Some(&config), true, true)
        .unwrap()
        .unwrap();
    assert_eq!(profile.level, xr::FoveationLevelFB::MEDIUM);
    assert_eq!(profile.dynamic, xr::FoveationDynamicFB::LEVEL_ENABLED);
}

// Only private staging textures may be written between acquisition and both waits.
fn prepare_eyes<S, T, E>(
    swapchains: &mut [S; 2],
    acquire: impl Fn(&mut S) -> Result<u32, E>,
    stage: impl FnOnce() -> T,
    wait: impl Fn(&mut S) -> Result<(), E>,
) -> Result<([u32; 2], T, Duration), E> {
    let [left, right] = swapchains;
    let indices = [acquire(left)?, acquire(right)?];
    let staged = stage();
    let start = Instant::now();
    wait(left)?;
    wait(right)?;
    Ok((indices, staged, start.elapsed()))
}

#[test]
fn both_eyes_must_be_acquired_before_staging_and_ready_before_submission() {
    use std::cell::RefCell;

    let order = ["acquire L", "acquire R", "stage", "wait L", "wait R", "submit"];
    for failure in [None, Some("acquire L"), Some("acquire R"), Some("wait L"), Some("wait R")] {
        let events = RefCell::new(Vec::new());
        let record = |event| {
            events.borrow_mut().push(event);
            if Some(event) == failure {
                Err(event)
            } else {
                Ok(())
            }
        };
        let result = prepare_eyes(
            &mut [("acquire L", "wait L", 2), ("acquire R", "wait R", 1)],
            |eye| record(eye.0).map(|()| eye.2),
            || events.borrow_mut().push("stage"),
            |eye| record(eye.1),
        );
        if let Ok((indices, (), _)) = result {
            assert_eq!(indices, [2, 1]);
            events.borrow_mut().push("submit");
        }
        assert_eq!(result.err(), failure);
        let count = failure.map_or(order.len(), |f| {
            order.iter().position(|&event| event == f).unwrap() + 1
        });
        assert_eq!(*events.borrow(), order[..count]);
    }
}

pub struct StreamContext {
    core_context: Arc<ClientCoreContext>,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_context: Arc<RwLock<InteractionContext>>,
    stage_reference_space: Arc<xr::Space>,
    view_reference_space: Arc<xr::Space>,
    swapchains: [xr::Swapchain<xr::OpenGlEs>; 2],
    last_good_video_frame_metadata: VideoFrameMetadata,
    input_thread: Option<JoinHandle<()>>,
    input_thread_running: Arc<RelaxedAtomic>,
    config: ParsedStreamConfig,
    target_view_resolution: UVec2,
    renderer: StreamRenderer,
    decoder: Option<(VideoDecoderConfig, VideoDecoderSource)>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_decoder_pool: Option<SliceDecoderPoolSource>,
    #[cfg(feature = "slice-stream-gpl")]
    has_presented_slice_frame: bool,
    has_presented_frame: bool,
    use_custom_reprojection: bool,
}

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
        actual_color_space: Option<xr::ColorSpaceFB>,
    ) -> StreamContext {
        interaction_ctx
            .write()
            .select_sources(&config.interaction_sources);

        let xr_exts = xr_session.instance().exts();

        if xr_exts.fb_display_refresh_rate.is_some() {
            xr_session
                .request_display_refresh_rate(config.refresh_rate_hint)
                .unwrap();
        }

        let foveation_requested = config.clientside_foveation_config.is_some();
        let profile_request = foveation_profile_request(
            config.clientside_foveation_config.as_ref(),
            xr_exts.fb_swapchain_update_state.is_some() && xr_exts.fb_foveation.is_some(),
            xr_exts.fb_foveation_configuration.is_some(),
        );
        let foveation_supported = profile_request.is_some();
        let level = profile_request
            .as_ref()
            .and_then(Option::as_ref)
            .map_or(xr::FoveationLevelFB::NONE, |profile| profile.level);
        let foveation_profile = profile_request.and_then(|profile| {
            xr_session
                .create_foveation_profile(profile)
                .inspect_err(|err| warn!("OpenXR foveation profile creation failed: {err:?}"))
                .ok()
        });

        let target_view_resolution = alvr_graphics::compute_target_view_resolution(
            config.view_resolution,
            &config.upscaling,
        );
        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, config.enable_hdr);
        let fix_limited_range = core_ctx.platform() != Platform::SamsungGalaxyXR && !config.enable_hdr;
        #[cfg(feature = "slice-stream-gpl")]
        let negotiated_color_space = config.slice_config.as_ref().map(|cfg| cfg.color_space);
        #[cfg(not(feature = "slice-stream-gpl"))]
        let negotiated_color_space = None::<()>;
        #[cfg(feature = "slice-stream-gpl")]
        let layout_mode = config
            .slice_config
            .as_ref()
            .map(slice_layout_mode_name)
            .unwrap_or("single-stream");
        #[cfg(not(feature = "slice-stream-gpl"))]
        let layout_mode = "single-stream";
        let create_swapchain = |profile| {
            graphics::create_swapchain(&xr_session, &gfx_ctx, target_view_resolution, format, profile)
        };
        let (left, left_updated) = create_swapchain(foveation_profile.as_ref());
        let (right, right_updated) = create_swapchain(if left_updated {
            foveation_profile.as_ref()
        } else {
            None
        });
        let swapchains = if left_updated && !right_updated {
            drop(left);
            [create_swapchain(None).0, right]
        } else {
            [left, right]
        };
        // The update copies the profile state; the handle is not needed during rendering or teardown.
        drop(foveation_profile);
        let updated = left_updated && right_updated;
        let active = updated && foveation_requested;
        let foveation_mode = match (foveation_supported, updated, foveation_requested) {
            (false, _, _) => "unsupported",
            (true, false, _) => "update_failed",
            (true, true, false) => "disabled_explicit_reset",
            (true, true, true) => "enabled",
        };
        info!(
            "[stream] OpenXR swapchain foveation requested={foveation_requested} active={active} foveation_mode={foveation_mode} level={level:?}"
        );

        let pq_gamut = config.hdr_pq.then(|| match actual_color_space {
            Some(xr::ColorSpaceFB::REC2020) => PqOutputGamut::Rec2020,
            Some(xr::ColorSpaceFB::P3) => PqOutputGamut::P3,
            Some(xr::ColorSpaceFB::QUEST) => PqOutputGamut::Quest,
            _ => PqOutputGamut::Rec709,
        });

        #[allow(unused_mut)]
        let mut renderer = StreamRenderer::new(
            gfx_ctx,
            config.view_resolution,
            target_view_resolution,
            [
                swapchains[0]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
                swapchains[1]
                    .enumerate_images()
                    .unwrap()
                    .iter()
                    .map(|i| *i as _)
                    .collect(),
            ],
            format,
            config.foveated_encoding_config,
            config.nonlinear_foveation,
            !(matches!(core_ctx.platform(), Platform::SamsungGalaxyXR) || core_ctx.platform().is_pico())
                || !config.enable_hdr,
            if config.sdr_10bit {
                core_ctx.platform() == Platform::Quest2
            } else {
                fix_limited_range
            },
            config.encoding_gamma,
            config.upscaling.clone(),
            pq_gamut,
            config.sdr_10bit.then_some(Sdr10Rendering {
                packed_staging: true,
                dither: true,
            }),
        );

        let egl_cache_cap = renderer.single_video_cache_capacity();
        #[cfg(feature = "slice-stream-gpl")]
        let egl_cache_cap = config.slice_config.as_ref().map_or(egl_cache_cap, |slice_config| {
            renderer.enable_slice_rendering(
                slice_config.slice_count,
                slice_config.color_space.is_hdr(),
                core_ctx.platform() == Platform::Quest2,
            )
        });
        info!(
            target: "alvr::stream_diagnostics",
            "[stream-perf] renderer init color_space={negotiated_color_space:?} raw_range=pending_decoder_output fix_limited_range={fix_limited_range} slice_layout={layout_mode} egl_cache_cap={egl_cache_cap} swapchain_gl_format={format:#x}"
        );
        #[cfg(target_os = "android")]
        info!(
            target: "alvr::stream_diagnostics",
            "[stream-perf] native_fence_sync_active={} ahb_get_id_available={}",
            renderer.supports_native_fence_sync(),
            alvr_graphics::ahb_get_id_available(),
        );

        {
            let int_ctx = interaction_ctx.read();
            core_ctx.send_active_interaction_profile(
                *HAND_LEFT_ID,
                int_ctx.hands_interaction[0].controllers_profile_id,
                int_ctx.hands_interaction[0].input_ids.clone(),
            );
            core_ctx.send_active_interaction_profile(
                *HAND_RIGHT_ID,
                int_ctx.hands_interaction[1].controllers_profile_id,
                int_ctx.hands_interaction[1].input_ids.clone(),
            );
        }

        let input_thread_running = Arc::new(RelaxedAtomic::new(false));

        let stage_reference_space = Arc::new(interaction::get_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::STAGE,
        ));
        let view_reference_space = Arc::new(interaction::get_reference_space(
            &xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        let mut this = StreamContext {
            use_custom_reprojection: core_ctx.platform().is_yvr(),
            core_context: core_ctx,
            xr_session,
            interaction_context: interaction_ctx,
            stage_reference_space,
            view_reference_space,
            swapchains,
            last_good_video_frame_metadata: VideoFrameMetadata {
                view_params: [ViewParams::DUMMY; 2],
                foveation_center_shifts: None,
            },
            input_thread: None,
            input_thread_running,
            config,
            target_view_resolution,
            renderer,
            decoder: None,
            #[cfg(feature = "slice-stream-gpl")]
            slice_decoder_pool: None,
            #[cfg(feature = "slice-stream-gpl")]
            has_presented_slice_frame: false,
            has_presented_frame: false,
        };

        this.update_reference_space();

        this
    }

    pub fn uses_passthrough(&self) -> bool {
        self.config.passthrough.is_some()
    }

    pub fn update_reference_space(&mut self) {
        self.input_thread_running.set(false);

        self.stage_reference_space = Arc::new(interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::STAGE,
        ));
        self.view_reference_space = Arc::new(interaction::get_reference_space(
            &self.xr_session,
            xr::ReferenceSpaceType::VIEW,
        ));

        self.core_context.send_playspace(
            self.xr_session
                .reference_space_bounds_rect(xr::ReferenceSpaceType::STAGE)
                .unwrap()
                .map(|a| Vec2::new(a.width, a.height)),
        );

        if let Some(running) = self.input_thread.take() {
            running.join().ok();
        }

        self.input_thread_running.set(true);

        self.input_thread = Some(thread::spawn({
            let core_ctx = Arc::clone(&self.core_context);
            let xr_session = self.xr_session.clone();
            let interaction_ctx = Arc::clone(&self.interaction_context);
            let stage_reference_space = Arc::clone(&self.stage_reference_space);
            let view_reference_space = Arc::clone(&self.view_reference_space);
            let refresh_rate = self.config.refresh_rate_hint;
            let running = Arc::clone(&self.input_thread_running);
            move || {
                stream_input_loop(
                    &core_ctx,
                    xr_session,
                    &interaction_ctx,
                    &stage_reference_space,
                    &view_reference_space,
                    refresh_rate,
                    running,
                )
            }
        }));
    }

    pub fn maybe_initialize_decoder(&mut self, codec: CodecType, config_nal: Vec<u8>) {
        let new_config = VideoDecoderConfig {
            codec,
            force_software_decoder: self.config.force_software_decoder,
            max_buffering_frames: self.config.max_buffering_frames,
            buffering_history_weight: self.config.buffering_history_weight,
            options: self.config.decoder_options.clone(),
            config_buffer: config_nal,
        };

        let maybe_config = if let Some((config, _)) = &self.decoder {
            (new_config != *config).then_some(new_config)
        } else {
            Some(new_config)
        };

        if let Some(config) = maybe_config {
            #[cfg(target_os = "android")]
            let graphics = {
                // Reinitializing a codec can drop its last pinned image before the next poll.
                self.renderer.complete_deferred_video_release();
                Some(DecoderGraphics {
                    native_fence_sync: self.renderer.supports_native_fence_sync(),
                    buffer_invalidations: self.renderer.video_buffer_invalidations(),
                })
            };
            let (mut sink, source) = video_decoder::create_decoder(config.clone(), #[cfg(target_os = "android")] graphics, {
                let ctx = Arc::clone(&self.core_context);
                move |maybe_timestamp: Result<Duration>| match maybe_timestamp {
                    Ok(timestamp) => ctx.report_frame_decoded(timestamp),
                    Err(e) => ctx.report_fatal_decoder_error(&e.to_string()),
                }
            });
            self.decoder = Some((config, source));

            self.core_context.set_decoder_input_callback(Box::new(
                move |timestamp, buffer| -> bool { sink.push_nal(timestamp, buffer) },
            ));
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn maybe_initialize_slice_decoder(
        &mut self,
        slice_id: u8,
        codec: CodecType,
        config_nal: Vec<u8>,
        encoded_width: u32,
        encoded_height: u32,
        color_space: SliceColorSpace,
    ) {
        let Some(slice_cfg) = self.config.slice_config.clone() else {
            return;
        };

        #[cfg(target_os = "android")]
        self.renderer.complete_deferred_video_release();

        if self.slice_decoder_pool.is_none() {
            let frame_interval =
                Duration::from_secs_f32(1.0 / self.config.refresh_rate_hint.max(1.0));
            let layout_mode = slice_layout_mode_name(&slice_cfg);
            let fix_limited_range = self.core_context.platform() != Platform::SamsungGalaxyXR
                && !self.config.enable_hdr;
            let pool_cfg = SliceDecoderPoolConfig {
                codec,
                slice_config: slice_cfg,
                force_software_decoder: self.config.force_software_decoder,
                max_buffering_frames: self.config.max_buffering_frames,
                buffering_history_weight: self.config.buffering_history_weight,
                options: self.config.decoder_options.clone(),
                frame_interval,
                fallback_fix_limited_range: fix_limited_range,
                layout_mode,
                #[cfg(target_os = "android")]
                native_fence_sync: self.renderer.supports_native_fence_sync(),
                #[cfg(target_os = "android")]
                buffer_invalidations: self.renderer.video_buffer_invalidations(),
            };

            let ctx = Arc::clone(&self.core_context);
            match video_decoder::create_slice_decoder_pool(pool_cfg, move |event| match event {
                SliceDecoderEvent::SliceDecoded {
                    frame_index,
                    timestamp: _,
                    ready_at,
                    slice_id,
                    frame_completed,
                } => {
                    ctx.report_slice_decoded(frame_index, ready_at, slice_id, frame_completed);
                }
                SliceDecoderEvent::SliceError {
                    slice_id,
                    is_malformed,
                    detail,
                } => {
                    error!("[slice-stream] slice {slice_id} decode error: {detail}");
                    if is_malformed {
                        ctx.request_slice_idr(
                            1u32 << slice_id,
                            SliceIdrRequestReason::DecoderMalformed,
                            0,
                        );
                    }
                }
                SliceDecoderEvent::FatalError(err) => {
                    ctx.report_slice_decoder_failure(&err);
                }
            }) {
                Ok(pool) => self.slice_decoder_pool = Some(pool),
                Err(e) => {
                    self.core_context.report_slice_decoder_failure(&format!(
                        "slice decoder pool init failed: {e}"
                    ));
                    return;
                }
            }
        }

        if let Some(pool) = &mut self.slice_decoder_pool {
            match pool.initialize_slice(
                slice_id,
                codec,
                config_nal,
                encoded_width,
                encoded_height,
                color_space,
            ) {
                Ok(Some(mut sink)) => {
                    self.core_context.set_slice_decoder_input_callback(
                        slice_id,
                        Box::new(move |frame_index, timestamp, buffer| -> bool {
                            sink.push_nal(frame_index, timestamp, buffer)
                        }),
                    );
                }
                Ok(None) => {}
                Err(e) => {
                    self.core_context.report_slice_decoder_failure(&format!(
                        "slice {slice_id} decoder init failed: {e}"
                    ));
                }
            }
        }
    }

    pub fn update_real_time_config(&mut self, config: &RealTimeConfig) {
        self.config.passthrough = config.passthrough.clone();
        self.config.clientside_post_processing = config.clientside_post_processing.clone();
    }

    pub fn render(
        &mut self,
        frame_interval: Duration,
        vsync_time: Duration,
    ) -> (ProjectionLayerBuilder<'_>, Duration, StreamFrameTiming) {
        #[cfg(target_os = "android")]
        self.renderer.complete_deferred_video_release();

        let poll_start = Instant::now();
        let frame_poll_deadline = poll_start
            + Duration::from_secs_f32(
                frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER,
            );

        let mut frame_ready_at = None;
        let frame_poll_wait;
        #[cfg(feature = "slice-stream-gpl")]
        let slice_frame_result = if self.config.slice_config.is_some() {
            Some(
                self.slice_decoder_pool
                    .as_mut()
                    .and_then(|pool| pool.wait_for_assembled_frame(frame_poll_deadline)),
            )
        } else {
            None
        };

        #[cfg(feature = "slice-stream-gpl")]
        let (timestamp, frame_metadata, buffer_ptr, has_new_frame, mut slice_frame_to_render) =
            if let Some(maybe_assembled) = slice_frame_result {
                frame_poll_wait = poll_start.elapsed();
                if let Some(assembled) = maybe_assembled {
                    frame_ready_at = Some(assembled.ready_at);
                    if let Some(metadata) = self.core_context.report_slice_compositor_start(
                        assembled.frame_index,
                        assembled.decoded_mask,
                        assembled.carried_over_mask,
                    ) {
                        self.last_good_video_frame_metadata = VideoFrameMetadata {
                            foveation_center_shifts: metadata
                                .foveation_center_shifts
                                .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                            ..metadata
                        };
                    }
                    (
                        assembled.timestamp,
                        self.last_good_video_frame_metadata,
                        ptr::null_mut(),
                        true,
                        Some(assembled),
                    )
                } else {
                    (
                        vsync_time,
                        self.last_good_video_frame_metadata,
                        ptr::null_mut(),
                        false,
                        None,
                    )
                }
            } else {
                let frame_result = self
                    .decoder
                    .as_mut()
                    .and_then(|(_, source)| source.wait_for_frame(frame_poll_deadline));
                frame_poll_wait = poll_start.elapsed();
                if let Some((timestamp, buffer_ptr, ready_at)) = frame_result {
                    frame_ready_at = Some(ready_at);
                    if let Some(metadata) = self.core_context.report_compositor_start(timestamp) {
                        self.last_good_video_frame_metadata = VideoFrameMetadata {
                            foveation_center_shifts: metadata
                                .foveation_center_shifts
                                .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                            ..metadata
                        };
                    }
                    (
                        timestamp,
                        self.last_good_video_frame_metadata,
                        buffer_ptr,
                        !buffer_ptr.is_null(),
                        None,
                    )
                } else {
                    (
                        vsync_time,
                        self.last_good_video_frame_metadata,
                        ptr::null_mut(),
                        false,
                        None,
                    )
                }
            };

        #[cfg(not(feature = "slice-stream-gpl"))]
        let (timestamp, frame_metadata, buffer_ptr, has_new_frame) = {
            let frame_result = self
                .decoder
                .as_mut()
                .and_then(|(_, source)| source.wait_for_frame(frame_poll_deadline));
            frame_poll_wait = poll_start.elapsed();
            if let Some((timestamp, buffer_ptr, ready_at)) = frame_result {
                frame_ready_at = Some(ready_at);
                if let Some(metadata) = self.core_context.report_compositor_start(timestamp) {
                    self.last_good_video_frame_metadata = VideoFrameMetadata {
                        foveation_center_shifts: metadata
                            .foveation_center_shifts
                            .or(self.last_good_video_frame_metadata.foveation_center_shifts),
                        ..metadata
                    };
                }

                // Keep displaying new images even when their metadata is unavailable.
                (
                    timestamp,
                    self.last_good_video_frame_metadata,
                    buffer_ptr,
                    !buffer_ptr.is_null(),
                )
            } else {
                (
                    vsync_time,
                    self.last_good_video_frame_metadata,
                    ptr::null_mut(),
                    false,
                )
            }
        };
        let view_params = frame_metadata.view_params;
        let last_ready_to_render = frame_ready_at.map(|ready_at| ready_at.elapsed());

        let renderer = &self.renderer;
        let stage = || {
            #[cfg(feature = "slice-stream-gpl")]
            if let Some(slice_cfg) = &self.config.slice_config {
                let (surfaces, partial_carryover) = match &mut slice_frame_to_render {
                    Some(frame) => (frame.surfaces.as_mut_slice(), frame.is_carryover_partial),
                    None => (&mut [][..], false),
                };
                return renderer.stage_slices(
                    surfaces,
                    slice_cfg,
                    partial_carryover,
                    #[cfg(target_os = "android")]
                    |completion| {
                        self.slice_decoder_pool
                            .as_mut()
                            .is_none_or(|pool| pool.release_completed_frame(completion))
                    },
                    #[cfg(not(target_os = "android"))]
                    |_| true,
                );
            }

            #[cfg(target_os = "android")]
            {
                let mut source = self.decoder.as_mut().map(|(_, source)| source);
                let surface = if buffer_ptr.is_null() {
                    None
                } else {
                    source.as_deref_mut().and_then(VideoDecoderSource::render_surface)
                };
                renderer.stage_video(surface, |fence| {
                    source.unwrap().release_rendered_frame(fence)
                })
            }
            #[cfg(not(target_os = "android"))]
            renderer.stage_raw(buffer_ptr)
        };
        let ([left_swapchain_idx, right_swapchain_idx], staged, swapchain_wait) = prepare_eyes(
            &mut self.swapchains,
            |eye| eye.acquire_image(),
            stage,
            |eye| eye.wait_image(xr::Duration::INFINITE),
        )
        .unwrap();

        // The poses and FoVs we received from the PC runtime, which may differ and/or include
        // altered FoVs based on settings and view conversions done for canting.
        let input_view_params = view_params;
        let mut output_view_params = input_view_params;
        // Avoid passing invalid timestamp to runtime.
        // `timestamp` is generally a current vsync time, but may be repeated if frames are
        // dropped. Some runtimes dislike it if the timestamp is repeated for too long, so after
        // one second we begin presenting a lagged vsync time instead.
        let mut openxr_display_time =
            Duration::max(timestamp, vsync_time.saturating_sub(Duration::from_secs(1)));

        // (shinyquagsire23) I don't entirely trust runtimes to implement CompositionLayerProjectionView
        // correctly, but if we do trust them, avoid doing rotation ourselves. Otherwise, rerender.
        // Ex: YVR/PFDMR has issues with aspect ratio mismatches and passthrough compositing.
        if self.use_custom_reprojection {
            let xr_vsync_time = xr::Time::from_nanos(vsync_time.as_nanos() as _);
            let (flags, maybe_views) = self
                .xr_session
                .locate_views(
                    xr::ViewConfigurationType::PRIMARY_STEREO,
                    xr_vsync_time,
                    &self.stage_reference_space,
                )
                .unwrap();

            let current_headset_views = if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) {
                maybe_views
            } else {
                vec![crate::default_view(), crate::default_view()]
            };

            output_view_params = [
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[0].pose),
                    fov: crate::from_xr_fov(current_headset_views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(current_headset_views[1].pose),
                    fov: crate::from_xr_fov(current_headset_views[1].fov),
                },
            ];

            openxr_display_time = vsync_time;
        }

        let stream_view_params = [
            StreamViewParams {
                swapchain_index: left_swapchain_idx,
                input_view_params: input_view_params[0],
                output_view_params: output_view_params[0],
            },
            StreamViewParams {
                swapchain_index: right_swapchain_idx,
                input_view_params: input_view_params[1],
                output_view_params: output_view_params[1],
            },
        ];
        let foveation_shifts = frame_metadata
            .foveation_center_shifts
            .map(|centers| centers.map(Vec2::from_array));

        #[cfg(feature = "slice-stream-gpl")]
        let partial_frame = slice_frame_to_render
            .as_ref()
            .is_some_and(|frame| frame.is_carryover_partial);
        #[cfg(not(feature = "slice-stream-gpl"))]
        let partial_frame = false;

        let stream_render_timing = staged.render(
            stream_view_params,
            self.config.passthrough.as_ref(),
            foveation_shifts,
        );

        #[cfg(feature = "slice-stream-gpl")]
        let submitted_frame_index = slice_frame_to_render
            .as_ref()
            .map(|frame| frame.frame_index);

        let staging_updated = stream_render_timing.staging_updated;
        let frame_timing = StreamFrameTiming {
            last_ready_to_render,
            staging_cpu: stream_render_timing.staging_cpu,
            staging_gpu: stream_render_timing.staging_gpu,
            stream_gpu: stream_render_timing.stream_gpu,
            stream_submit_cpu: stream_render_timing.stream_submit_cpu,
            swapchain_wait,
            frame_poll_wait,
            complete_frame: staging_updated && !partial_frame,
            partial_frame: staging_updated && partial_frame,
            reuse_frame: !staging_updated && self.has_presented_frame,
            deadline_miss: !has_new_frame && self.has_presented_frame,
        };

        self.swapchains[0].release_image().unwrap();
        self.swapchains[1].release_image().unwrap();
        #[cfg(target_os = "android")]
        if staging_updated && !self.has_presented_frame {
            alvr_client_core::log_stream_fds("started");
        }
        self.has_presented_frame |= staging_updated;

        #[cfg(feature = "slice-stream-gpl")]
        if self.config.slice_config.is_some() {
            if has_new_frame {
                self.has_presented_slice_frame = true;
            } else if self.has_presented_slice_frame {
                self.core_context.report_slice_deadline_missed(vsync_time);
            }
        }

        if has_new_frame && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance()) {
            let vsync_queue =
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64));
            #[cfg(feature = "slice-stream-gpl")]
            if let Some(frame_index) = submitted_frame_index {
                self.core_context.report_slice_submit(frame_index, vsync_queue);
            } else {
                self.core_context.report_submit(timestamp, vsync_queue);
            }
            #[cfg(not(feature = "slice-stream-gpl"))]
            self.core_context.report_submit(timestamp, vsync_queue);
        }

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.target_view_resolution.x as _,
                height: self.target_view_resolution.y as _,
            },
        };

        let clientside_post_processing = self
            .xr_session
            .instance()
            .exts()
            .fb_composition_layer_settings
            .and(self.config.clientside_post_processing.clone());

        let layer = ProjectionLayerBuilder::new(
            &self.stage_reference_space,
            [
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[0].pose))
                    .fov(crate::to_xr_fov(output_view_params[0].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[0])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
                xr::CompositionLayerProjectionView::new()
                    .pose(crate::to_xr_pose(output_view_params[1].pose))
                    .fov(crate::to_xr_fov(output_view_params[1].fov))
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&self.swapchains[1])
                            .image_array_index(0)
                            .image_rect(rect),
                    ),
            ],
            self.config
                .passthrough
                .clone()
                .map(|mode| ProjectionLayerAlphaConfig {
                    premultiplied: matches!(
                        mode,
                        PassthroughMode::Blend {
                            premultiplied_alpha: true,
                            ..
                        } | PassthroughMode::RgbChromaKey(_)
                            | PassthroughMode::HsvChromaKey(_)
                    ),
                }),
            clientside_post_processing,
        );

        #[cfg(all(target_os = "android", feature = "slice-stream-gpl"))]
        if let (Some(pool), Some(frame)) = (&mut self.slice_decoder_pool, slice_frame_to_render) {
            pool.recycle_surfaces(frame.surfaces);
        }

        (layer, openxr_display_time, frame_timing)
    }

    #[cfg(target_os = "android")]
    pub fn log_video_metrics(&mut self) {
        let (cache, acquire) = self.renderer.take_video_metrics();
        let reader = self.take_video_reader_metrics();
        let acq_err = acquire.errors + reader.acquire_dup_errors;
        let level = if acq_err != 0 || reader.rel_err != 0 || reader.max_images_acquired_errs != 0 {
            alvr_common::log::Level::Warn
        } else {
            alvr_common::log::Level::Info
        };
        alvr_common::log::log!(
            target: "alvr::stream_diagnostics",
            level,
            "[stream-perf] 300-frame egl_cache hits={} misses={} evictions={} invalidations={} active_entries={}; native_fence acq_waited={} acq_already_signaled={} acq_err={} rel_ok={} rel_err={}; reader max_images_acquired_errs={}",
            cache.hits, cache.misses, cache.evictions, cache.invalidations, cache.active_entries,
            acquire.waited, acquire.already_signaled, acq_err, reader.rel_ok, reader.rel_err,
            reader.max_images_acquired_errs,
        );
    }

    #[cfg(target_os = "android")]
    fn take_video_reader_metrics(&mut self) -> VideoReaderMetrics {
        #[cfg(feature = "slice-stream-gpl")]
        if let Some(pool) = &mut self.slice_decoder_pool {
            return pool.take_reader_metrics();
        }
        self.decoder.as_mut().map_or_else(VideoReaderMetrics::default, |(_, source)| source.take_reader_metrics())
    }
}

impl Drop for StreamContext {
    fn drop(&mut self) {
        #[cfg(target_os = "android")]
        self.renderer.complete_deferred_video_release();
        self.input_thread_running.set(false);
        self.input_thread.take().unwrap().join().ok();
        self.renderer.prepare_swapchain_destruction();
    }
}

fn stream_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_ctx: &RwLock<InteractionContext>,
    stage_reference_space: &xr::Space,
    view_reference_space: &xr::Space,
    refresh_rate: f32,
    running: Arc<RelaxedAtomic>,
) {
    crate::set_android_thread_type(&xr_session, xr::AndroidThreadTypeKHR::APPLICATION_MAIN);

    let mut last_controller_poses = [Pose::IDENTITY; 2];
    let mut last_palm_poses = [Pose::IDENTITY; 2];
    let mut last_view_params = [ViewParams::DUMMY; 2];

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BatteryLogState {
        Available,
        ExtensionUnsupported,
        NoActiveProfile,
        NoBattery,
        Invalid(u64),
        Error(i32),
    }

    const IPD_CHECK_INTERVAL: Duration = Duration::from_millis(100);
    let mut deadline = Instant::now();
    let mut battery_deadline = Instant::now();
    let mut last_battery_log_state: [Option<BatteryLogState>; 2] = [None, None];
    let mut ipd_check_deadline = Instant::now();
    let poll_interval = Duration::from_secs_f32(1.0 / refresh_rate) / 3;
    let mut wait_for_next_poll = || {
        let now = Instant::now();
        deadline = (deadline + poll_interval).max(now);
        thread::sleep(deadline.saturating_duration_since(now));
    };

    while running.value() {
        let int_ctx_lock = interaction_ctx.read();
        let int_ctx = &*int_ctx_lock;
        // Streaming related inputs are updated here. Make sure every input poll is done in this
        // thread
        if let Err(e) = xr_session.sync_actions(&[(&int_ctx.action_set).into()]) {
            error!("{e}");
            return;
        }

        let Some(now) = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time)
        else {
            error!("Cannot poll tracking: invalid time");
            return;
        };

        let target_time = now + core_ctx.get_total_prediction_offset();

        let check_views = Instant::now() >= ipd_check_deadline;
        let Some((head_motion, local_views)) = interaction::get_head_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            view_reference_space,
            now,
            target_time,
            &last_view_params,
            check_views,
        ) else {
            drop(int_ctx_lock);
            wait_for_next_poll();
            continue;
        };

        if check_views {
            ipd_check_deadline = Instant::now() + IPD_CHECK_INTERVAL;
        }

        if let Some(views) = local_views {
            core_ctx.send_view_params(views);
            last_view_params = views;
        }

        let mut device_motions = Vec::with_capacity(3);

        device_motions.push((*HEAD_ID, head_motion));

        let left_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            now,
            &int_ctx.hands_interaction[0],
            &mut last_controller_poses[0],
            &mut last_palm_poses[0],
        );
        let right_hand_data = crate::interaction::get_hand_data(
            &xr_session,
            core_ctx.platform(),
            stage_reference_space,
            now,
            target_time,
            now,
            &int_ctx.hands_interaction[1],
            &mut last_controller_poses[1],
            &mut last_palm_poses[1],
        );

        // Note: When multimodal input is enabled, we are sure that when free hands are used
        // (not holding controllers) the controller data is None.
        if (int_ctx.multimodal_hands_enabled || left_hand_data.skeleton_joints.is_none())
            && let Some(motion) = left_hand_data.grip_motion
        {
            device_motions.push((*HAND_LEFT_ID, motion));
        }
        if (int_ctx.multimodal_hands_enabled || right_hand_data.skeleton_joints.is_none())
            && let Some(motion) = right_hand_data.grip_motion
        {
            device_motions.push((*HAND_RIGHT_ID, motion));
        }

        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = left_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_LEFT_ID, detached_controller));
        }
        if int_ctx.multimodal_hands_enabled
            && let Some(detached_controller) = right_hand_data.detached_grip_motion
        {
            device_motions.push((*DETACHED_CONTROLLER_RIGHT_ID, detached_controller));
        }

        let face = interaction::get_face_data(
            &xr_session,
            core_ctx.platform(),
            &int_ctx.face_sources,
            stage_reference_space,
            view_reference_space,
            head_motion.pose.orientation,
            now,
        );

        let body = int_ctx
            .body_source
            .as_ref()
            .and_then(|source| interaction::get_body_skeleton(source, stage_reference_space, now));

        if let Some(source) = &int_ctx.body_source {
            device_motions.append(&mut interaction::get_bd_motion_trackers(source, now));
        }

        let controller_batteries = if Instant::now() >= battery_deadline {
            battery_deadline = Instant::now() + Duration::from_secs(5);
            Some(int_ctx.get_controller_batteries())
        } else {
            None
        };

        let button_entries = interaction::update_buttons(&xr_session, &int_ctx.button_actions);

        drop(int_ctx_lock);

        if let Some(samples) = controller_batteries {
            const HANDS: [(&str, fn() -> u64); 2] =
                [("left", || *HAND_LEFT_ID), ("right", || *HAND_RIGHT_ID)];
            for (idx, sample) in samples.into_iter().enumerate() {
                let (hand_name, device_id_fn) = HANDS[idx];
                match sample {
                    Ok(ControllerBatterySample::Available(battery)) => {
                        if last_battery_log_state[idx] != Some(BatteryLogState::Available) {
                            info!(
                                "Controller battery ({hand_name}): {}% ({})",
                                (battery.gauge_value * 100.0).round() as u32,
                                if battery.is_plugged {
                                    "plugged"
                                } else {
                                    "unplugged"
                                }
                            );
                            last_battery_log_state[idx] = Some(BatteryLogState::Available);
                        }
                        core_ctx.send_battery(
                            device_id_fn(),
                            battery.gauge_value,
                            battery.is_plugged,
                        );
                    }
                    Ok(ControllerBatterySample::ExtensionUnsupported) => {
                        if idx == 0
                            && last_battery_log_state[idx]
                                != Some(BatteryLogState::ExtensionUnsupported)
                        {
                            warn!(
                                "OpenXR runtime does not support XR_EXT_interaction_profile_battery_state_display; \
                                client cannot report controller battery via OpenXR"
                            );
                            last_battery_log_state[idx] =
                                Some(BatteryLogState::ExtensionUnsupported);
                        }
                    }
                    Ok(ControllerBatterySample::NoActiveInteractionProfile) => {
                        if last_battery_log_state[idx] != Some(BatteryLogState::NoActiveProfile) {
                            debug!(
                                "Controller battery ({hand_name}) unavailable: no active interaction profile"
                            );
                            last_battery_log_state[idx] = Some(BatteryLogState::NoActiveProfile);
                        }
                    }
                    Ok(ControllerBatterySample::NoBattery) => {
                        if last_battery_log_state[idx] != Some(BatteryLogState::NoBattery) {
                            debug!("Controller battery ({hand_name}) reports NO_BATTERY");
                            last_battery_log_state[idx] = Some(BatteryLogState::NoBattery);
                        }
                    }
                    Ok(ControllerBatterySample::Invalid {
                        state_flags,
                        battery_level,
                    }) => {
                        let key = BatteryLogState::Invalid(state_flags.into_raw());
                        if last_battery_log_state[idx] != Some(key) {
                            debug!(
                                "Controller battery ({hand_name}) invalid: flags={state_flags:?}, level={battery_level}"
                            );
                            last_battery_log_state[idx] = Some(key);
                        }
                    }
                    Err(err) => {
                        let key = BatteryLogState::Error(err.into_raw());
                        if last_battery_log_state[idx] != Some(key) {
                            warn!(
                                "Failed to query {hand_name} controller battery via OpenXR: {err:?}"
                            );
                            last_battery_log_state[idx] = Some(key);
                        }
                    }
                }
            }
        }

        // Even though the server is already adding the motion-to-photon latency, here we use
        // target_time as the poll_timestamp to compensate for the fact that video frames are sent
        // with the poll timestamp instead of the vsync time. This is to ensure correctness when
        // submitting frames to OpenXR. This won't cause any desync with the server because no time
        // sync step is performed between client and server.
        core_ctx.send_tracking(TrackingData {
            poll_timestamp: target_time,
            device_motions,
            hand_skeletons: [
                left_hand_data.skeleton_joints,
                right_hand_data.skeleton_joints,
            ],
            face,
            body,
        });

        if !button_entries.is_empty() {
            core_ctx.send_buttons(button_entries);
        }

        wait_for_next_poll();
    }
}
