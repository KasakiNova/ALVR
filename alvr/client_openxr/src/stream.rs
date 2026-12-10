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
    alvr_slice_stream::{SliceColorSpace, SliceIdrRequestReason, SliceStreamConfig},
    video_decoder::{SliceDecoderEvent, SliceDecoderPoolConfig, SliceDecoderPoolSource},
};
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
use alvr_graphics::{GraphicsContext, StreamRenderer, StreamViewParams};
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

pub struct ParsedStreamConfig {
    pub view_resolution: UVec2,
    pub refresh_rate_hint: f32,
    pub encoding_gamma: f32,
    pub enable_hdr: bool,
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
        #[cfg(feature = "slice-stream-gpl")]
        let slice_config = negotiated_ext
            .and_then(|ext| ext.slice_stream)
            .filter(|cfg| cfg.validate().is_ok());

        Self {
            view_resolution: config.negotiated_config.view_resolution,
            refresh_rate_hint: config.negotiated_config.refresh_rate_hint,
            encoding_gamma: config.negotiated_config.encoding_gamma,
            enable_hdr: config.negotiated_config.enable_hdr,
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
    use_custom_reprojection: bool,
}

impl StreamContext {
    pub fn new(
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        gfx_ctx: Rc<GraphicsContext>,
        interaction_ctx: Arc<RwLock<InteractionContext>>,
        config: ParsedStreamConfig,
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

        let foveation_profile = if let Some(config) = &config.clientside_foveation_config
            && xr_exts.fb_swapchain_update_state.is_some()
            && xr_exts.fb_foveation.is_some()
            && xr_exts.fb_foveation_configuration.is_some()
        {
            let (level, dynamic) = match config.mode {
                ClientsideFoveationMode::Static { level } => (level, false),
                ClientsideFoveationMode::Dynamic { max_level } => (max_level, true),
            };

            xr_session
                .create_foveation_profile(Some(xr::FoveationLevelProfile {
                    level: xr::FoveationLevelFB::from_raw(level as i32),
                    vertical_offset: config.vertical_offset_deg,
                    dynamic: xr::FoveationDynamicFB::from_raw(dynamic as i32),
                }))
                .ok()
        } else {
            None
        };

        let target_view_resolution = alvr_graphics::compute_target_view_resolution(
            config.view_resolution,
            &config.upscaling,
        );
        let format = graphics::swapchain_format(&gfx_ctx, &xr_session, config.enable_hdr);

        let swapchains = [
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
            graphics::create_swapchain(
                &xr_session,
                &gfx_ctx,
                target_view_resolution,
                format,
                foveation_profile.as_ref(),
            ),
        ];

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
            !((core_ctx.platform().is_pico()
                || (core_ctx.platform() == Platform::SamsungGalaxyXR))
                && config.enable_hdr),
            // TODO: Find a driver heuristic for the limited range bug instead?
            core_ctx.platform() != Platform::SamsungGalaxyXR && !config.enable_hdr,
            config.encoding_gamma,
            config.upscaling.clone(),
        );

        #[cfg(feature = "slice-stream-gpl")]
        if config.slice_config.is_some() {
            renderer.enable_slice_rendering();
        }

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
            let (mut sink, source) = video_decoder::create_decoder(config.clone(), {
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

        if self.slice_decoder_pool.is_none() {
            let frame_interval =
                Duration::from_secs_f32(1.0 / self.config.refresh_rate_hint.max(1.0));
            let pool_cfg = SliceDecoderPoolConfig {
                codec,
                slice_config: slice_cfg,
                force_software_decoder: self.config.force_software_decoder,
                max_buffering_frames: self.config.max_buffering_frames,
                buffering_history_weight: self.config.buffering_history_weight,
                options: self.config.decoder_options.clone(),
                frame_interval,
            };

            let ctx = Arc::clone(&self.core_context);
            match video_decoder::create_slice_decoder_pool(pool_cfg, move |event| match event {
                SliceDecoderEvent::SliceDecoded {
                    timestamp,
                    slice_id,
                    frame_completed,
                } => {
                    ctx.report_slice_decoded(timestamp, slice_id, frame_completed);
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
                        Box::new(move |timestamp, buffer| -> bool {
                            sink.push_nal(timestamp, buffer)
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
    ) -> (ProjectionLayerBuilder<'_>, Duration) {
        let frame_poll_deadline = Instant::now()
            + Duration::from_secs_f32(
                frame_interval.as_secs_f32() * DECODER_MAX_TIMEOUT_MULTIPLIER,
            );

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
        let (timestamp, frame_metadata, buffer_ptr, has_new_frame, slice_frame_to_render) =
            if let Some(maybe_assembled) = slice_frame_result {
                if let Some(assembled) = maybe_assembled {
                    if let Some(metadata) = self.core_context.report_slice_compositor_start(
                        assembled.timestamp,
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
                if let Some((timestamp, buffer_ptr)) = frame_result {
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
            if let Some((timestamp, buffer_ptr)) = frame_result {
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

        let left_swapchain_idx = self.swapchains[0].acquire_image().unwrap();
        let right_swapchain_idx = self.swapchains[1].acquire_image().unwrap();

        self.swapchains[0]
            .wait_image(xr::Duration::INFINITE)
            .unwrap();
        self.swapchains[1]
            .wait_image(xr::Duration::INFINITE)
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
        if let Some(slice_cfg) = &self.config.slice_config {
            let (surfaces, partial_carryover) = match &slice_frame_to_render {
                Some(assembled) => (
                    assembled.surfaces.as_slice(),
                    assembled.is_carryover_partial,
                ),
                None => (&[][..], false),
            };
            self.renderer.render_slices(
                surfaces,
                slice_cfg,
                partial_carryover,
                stream_view_params,
                self.config.passthrough.as_ref(),
                foveation_shifts,
            );
        } else {
            self.renderer.render(
                buffer_ptr,
                stream_view_params,
                self.config.passthrough.as_ref(),
                foveation_shifts,
            );
        }

        #[cfg(not(feature = "slice-stream-gpl"))]
        self.renderer.render(
            buffer_ptr,
            stream_view_params,
            self.config.passthrough.as_ref(),
            foveation_shifts,
        );

        self.swapchains[0].release_image().unwrap();
        self.swapchains[1].release_image().unwrap();

        #[cfg(feature = "slice-stream-gpl")]
        if self.config.slice_config.is_some() {
            if has_new_frame {
                self.has_presented_slice_frame = true;
            } else if self.has_presented_slice_frame {
                self.core_context.report_slice_deadline_missed(vsync_time);
            }
        }

        if has_new_frame && let Some(xr_now) = crate::xr_runtime_now(self.xr_session.instance()) {
            self.core_context.report_submit(
                timestamp,
                vsync_time.saturating_sub(Duration::from_nanos(xr_now.as_nanos() as u64)),
            );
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

        (layer, openxr_display_time)
    }
}

impl Drop for StreamContext {
    fn drop(&mut self) {
        self.input_thread_running.set(false);
        self.input_thread.take().unwrap().join().ok();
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
    let frame_interval = Duration::from_secs_f32(1.0 / refresh_rate);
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

        let now_instant = Instant::now();
        deadline = (deadline + frame_interval / 3).max(now_instant);
        thread::sleep(deadline.saturating_duration_since(now_instant));
    }
}
