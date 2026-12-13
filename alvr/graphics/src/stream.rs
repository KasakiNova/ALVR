use super::{GraphicsContext, MAX_IMMEDIATE_SIZE, staging::StagingRenderer};
#[cfg(feature = "slice-stream-gpl")]
use super::staging::{DecodedSliceSurface, SliceCompletion};
#[cfg(target_os = "android")]
use super::staging::{DecodedVideoSurface, video_cache_capacity};
#[cfg(target_os = "android")]
use std::os::fd::OwnedFd;
use alvr_common::{
    AlvrFoveatedEncodingParams, ViewParams,
    glam::{Mat4, UVec2, Vec2, Vec3, Vec4},
};
use alvr_session::{PassthroughMode, UpscalingConfig};
use glow::{self as gl, HasContext};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::SliceStreamConfig;
use std::time::{Duration, Instant};
use std::{cell::Cell, ffi::c_void, iter, mem, rc::Rc};
use wgpu::{
    BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayoutDescriptor,
    BindGroupLayoutEntry, BindingResource, BindingType, Buffer, BufferBindingType,
    BufferDescriptor, BufferUsages, Color, ColorTargetState, ColorWrites, FragmentState, LoadOp,
    PipelineCompilationOptions, PipelineLayoutDescriptor, PrimitiveState, PrimitiveTopology,
    RenderPass, RenderPassColorAttachment, RenderPassDescriptor, RenderPipeline,
    RenderPipelineDescriptor, SamplerBindingType, SamplerDescriptor, ShaderModuleDescriptor,
    ShaderSource, ShaderStages, StoreOp, TextureSampleType, TextureView, TextureViewDescriptor,
    TextureViewDimension, VertexState,
};

const FLOAT_SIZE: u32 = mem::size_of::<f32>() as u32;
const U32_SIZE: u32 = mem::size_of::<u32>() as u32;
const VEC4_SIZE: u32 = mem::size_of::<Vec4>() as u32;
const TRANSFORM_SIZE: u32 = mem::size_of::<Mat4>() as u32;

const TRANSFORM_CONST_OFFSET: u32 = 0;
const VIEW_INDEX_CONST_OFFSET: u32 = TRANSFORM_SIZE;
const PASSTHROUGH_MODE_OFFSET: u32 = VIEW_INDEX_CONST_OFFSET + U32_SIZE;
const ALPHA_CONST_OFFSET: u32 = PASSTHROUGH_MODE_OFFSET + U32_SIZE;
const CK_CHANNEL0_CONST_OFFSET: u32 = ALPHA_CONST_OFFSET + FLOAT_SIZE + U32_SIZE;
const CK_CHANNEL1_CONST_OFFSET: u32 = CK_CHANNEL0_CONST_OFFSET + VEC4_SIZE;
const CK_CHANNEL2_CONST_OFFSET: u32 = CK_CHANNEL1_CONST_OFFSET + VEC4_SIZE;
const IMMEDIATE_SIZE: u32 = CK_CHANNEL2_CONST_OFFSET + VEC4_SIZE;
const FOVEATION_EYE_UNIFORM_VEC4_COUNT: usize = 5;
const FOVEATION_UNIFORM_VEC4_COUNT: usize = 1 + FOVEATION_EYE_UNIFORM_VEC4_COUNT * 2;
const FOVEATION_UNIFORM_SIZE: usize = FOVEATION_UNIFORM_VEC4_COUNT * mem::size_of::<Vec4>();
const _: () = assert!(
    IMMEDIATE_SIZE <= MAX_IMMEDIATE_SIZE,
    "Immediate size exceeds the maximum size"
);

pub struct StreamViewParams {
    pub swapchain_index: u32,
    pub input_view_params: ViewParams,
    pub output_view_params: ViewParams,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StreamRenderTiming {
    pub staging_cpu: Option<Duration>,
    pub staging_gpu: Option<Duration>,
    pub stream_gpu: Option<(Duration, bool)>,
    pub stream_submit_cpu: Duration,
    pub staging_updated: bool,
}

#[derive(Debug)]
struct ViewObjects {
    bind_group: BindGroup,
    render_target: Vec<TextureView>,
}

// Discriminants are the HDR_PQ_GAMUT shader override values.
#[derive(Clone, Copy, Debug)]
pub enum PqOutputGamut {
    Rec2020 = 1,
    P3,
    Quest,
    Rec709,
}

fn stream_transfer_settings(pq: bool, srgb: bool, gamma: f32) -> (bool, f32) {
    if pq { (false, 0.0) } else { (srgb, gamma) }
}

#[test]
fn negotiated_pq_replaces_both_legacy_transfers() {
    assert_eq!(stream_transfer_settings(true, true, 1.4), (false, 0.0));
    assert_eq!(stream_transfer_settings(false, true, 1.4), (true, 1.4));
    assert_eq!(stream_transfer_settings(false, false, 1.0), (false, 1.0));
}

#[derive(Clone, Copy)]
pub struct Sdr10Rendering {
    pub packed_staging: bool,
    pub dither: bool,
}

fn stream_formats(
    target: u32,
    pq: bool,
    fp16: bool,
    sdr10: Option<Sdr10Rendering>,
    packed_supported: bool,
) -> (u32, bool) {
    if pq {
        (if fp16 { gl::RGBA16F } else { target }, false)
    } else if let Some(sdr10) = sdr10 {
        let staging = if sdr10.packed_staging && packed_supported {
            gl::RGB10_A2
        } else {
            target
        };
        (staging, sdr10.dither && target == gl::SRGB8_ALPHA8)
    } else {
        (target, false)
    }
}

fn supports_packed_staging(context: &GraphicsContext) -> bool {
    context.make_current();
    let gl = &context.gl_context;
    unsafe {
        let Ok(texture) = gl.create_texture() else {
            return false;
        };
        let Ok(fbo) = gl.create_framebuffer() else {
            gl.delete_texture(texture);
            return false;
        };
        gl.bind_texture(gl::TEXTURE_2D, Some(texture));
        gl.tex_storage_2d(gl::TEXTURE_2D, 1, gl::RGB10_A2, 1, 1);
        gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(gl::DRAW_FRAMEBUFFER, gl::COLOR_ATTACHMENT0, gl::TEXTURE_2D, Some(texture), 0);
        let status = gl.check_framebuffer_status(gl::DRAW_FRAMEBUFFER);
        let error = gl.get_error();
        gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, None);
        gl.bind_texture(gl::TEXTURE_2D, None);
        gl.delete_framebuffer(fbo);
        gl.delete_texture(texture);
        alvr_common::info!("[stream-color] RGB10_A2 framebuffer_status={status:#x} gl_error={error:#x}");
        status == gl::FRAMEBUFFER_COMPLETE && error == gl::NO_ERROR
    }
}

#[test]
fn sdr10_targets_only_sdr_and_keeps_the_srgb_swapchain() {
    let settings = Some(Sdr10Rendering { packed_staging: true, dither: true });
    let sdr = gl::SRGB8_ALPHA8;
    assert_eq!(stream_formats(sdr, false, true, None, true), (sdr, false));
    assert_eq!(stream_formats(sdr, false, true, settings, true), (gl::RGB10_A2, true));
    assert_eq!(stream_formats(sdr, false, true, settings, false), (sdr, true));
    assert_eq!(stream_formats(gl::RGBA8, false, true, settings, true), (gl::RGB10_A2, false));
    assert_eq!(stream_formats(gl::RGBA16F, true, true, settings, true), (gl::RGBA16F, false));
    assert_eq!(super::gl_format_to_wgpu(gl::RGB10_A2), wgpu::TextureFormat::Rgb10a2Unorm);
}

pub struct StreamRenderer {
    context: Rc<GraphicsContext>,
    staging_renderer: StagingRenderer,
    pipeline: RenderPipeline,
    views_objects: [ViewObjects; 2],
    foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    nonlinear_foveation: bool,
    foveation_buffer: Buffer,
    last_foveation_center_shifts: Cell<Option<[Vec2; 2]>>,
}

impl StreamRenderer {
    #[expect(clippy::too_many_arguments)]
    #[cfg_attr(any(target_os = "macos", target_os = "ios"), expect(unused))]
    pub fn new(
        context: Rc<GraphicsContext>,
        base_view_resolution: UVec2,
        target_view_resolution: UVec2,
        swapchain_textures: [Vec<u32>; 2],
        target_format: u32,
        foveated_encoding: Option<AlvrFoveatedEncodingParams>,
        nonlinear_foveation: bool,
        enable_srgb_correction: bool,
        fix_limited_range: bool,
        encoding_gamma: f32,
        upscaling: Option<UpscalingConfig>,
        pq_gamut: Option<PqOutputGamut>,
        sdr10: Option<Sdr10Rendering>,
    ) -> Self {
        let device = &context.device;

        let extensions = context.gl_context.supported_extensions();
        let fp16 = extensions.contains("GL_EXT_color_buffer_half_float")
            || extensions.contains("GL_EXT_color_buffer_float");
        let sdr10 = sdr10.filter(|_| pq_gamut.is_none());
        let packed_supported =
            sdr10.is_some_and(|s| s.packed_staging) && supports_packed_staging(&context);
        let (staging_gl_format, dither) =
            stream_formats(target_format, pq_gamut.is_some(), fp16, sdr10, packed_supported);
        if let Some(sdr10) = sdr10 {
            let fallback = sdr10.packed_staging && !packed_supported;
            alvr_common::info!("[stream-color] sdr_10bit_staging={staging_gl_format:#x} fallback={fallback} swapchain={target_format:#x} dither={dither}");
        }
        // Both staging formats contain SDR video codes after texture sampling. RGB10_A2 has
        // no hardware sRGB sampling conversion, so the video EOTF still runs exactly once.
        let (enable_srgb_correction, encoding_gamma) = stream_transfer_settings(
            pq_gamut.is_some(), enable_srgb_correction || sdr10.is_some(), encoding_gamma,
        );
        alvr_common::info!(
            "[stream-color] pq_gamut={pq_gamut:?} staging_gl_format={staging_gl_format:#x} swapchain_gl_format={target_format:#x} srgb_correction={enable_srgb_correction} encoding_gamma={encoding_gamma}"
        );
        let staging_format = super::gl_format_to_wgpu(staging_gl_format);
        let target_format = super::gl_format_to_wgpu(target_format);

        let bind_group_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(SamplerBindingType::Filtering),
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Buffer {
                        ty: BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let shader_source = concat!(
            include_str!("../resources/stream.wgsl"),
            "\n",
            include_str!("../../../alvr-modules/shaders/nonlinear_foveation.wgsl"),
        );
        let shader_module = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("stream"),
            source: ShaderSource::Wgsl(shader_source.into()),
        });

        let nonlinear_foveation = cfg!(feature = "slice-stream-gpl")
            && nonlinear_foveation
            && foveated_encoding.is_some();

        let mut constants = vec![];

        constants.extend([
            ("ENABLE_SRGB_CORRECTION", enable_srgb_correction.into()),
            ("SDR10_DITHER", dither.into()),
            ("ENCODING_GAMMA", encoding_gamma.into()),
            ("HDR_PQ_GAMUT", pq_gamut.map_or(0.0, |gamut| f64::from(gamut as u32))),
        ]);

        let (staging_resolution, initial_foveation_uniforms) =
            if let Some(config) = &foveated_encoding {
                (
                    UVec2::from_array(config.encoded_view_resolution),
                    foveated_encoding_data(
                        config,
                        config.center_shifts.map(Vec2::from_array),
                        nonlinear_foveation,
                    ),
                )
            } else {
                (
                    base_view_resolution,
                    [Vec4::ZERO; FOVEATION_UNIFORM_VEC4_COUNT],
                )
            };

        constants.push(("ENABLE_FFE", foveated_encoding.is_some().into()));
        constants.push(("ENABLE_NONLINEAR_FOVEATION", nonlinear_foveation.into()));

        let foveation_buffer = device.create_buffer(&BufferDescriptor {
            label: Some("stream foveation uniforms"),
            size: FOVEATION_UNIFORM_SIZE as u64,
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        context.queue.write_buffer(
            &foveation_buffer,
            0,
            &foveation_uniform_bytes(&initial_foveation_uniforms),
        );

        if foveated_encoding.is_none() {
            debug_assert_eq!(staging_resolution, base_view_resolution);
        }

        if let Some(upscaling) = upscaling {
            constants.extend([
                ("ENABLE_UPSCALING", true.into()),
                (
                    "UPSCALE_USE_EDGE_DIRECTION",
                    upscaling.edge_direction.into(),
                ),
                (
                    "UPSCALE_EDGE_THRESHOLD",
                    (upscaling.edge_threshold / 255.0).into(),
                ),
                ("UPSCALE_EDGE_SHARPNESS", upscaling.edge_sharpness.into()),
            ]);
        };

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: None,
            // Note: Layout cannot be inferred because of a bug with push constants
            layout: Some(&device.create_pipeline_layout(&PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: IMMEDIATE_SIZE,
            })),
            vertex: VertexState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                buffers: &[],
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(FragmentState {
                module: &shader_module,
                entry_point: None,
                compilation_options: PipelineCompilationOptions {
                    constants: &constants,
                    zero_initialize_workgroup_memory: false,
                },
                targets: &[Some(ColorTargetState {
                    format: target_format,
                    blend: None,
                    write_mask: ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let mut view_objects = vec![];
        let mut staging_textures_gl = vec![];
        for target_swapchain in &swapchain_textures {
            let staging_texture = super::create_texture(device, staging_resolution, staging_format);

            let bind_group = device.create_bind_group(&BindGroupDescriptor {
                label: None,
                layout: &bind_group_layout,
                entries: &[
                    BindGroupEntry {
                        binding: 0,
                        resource: BindingResource::TextureView(
                            &staging_texture.create_view(&TextureViewDescriptor::default()),
                        ),
                    },
                    BindGroupEntry {
                        binding: 1,
                        resource: BindingResource::Sampler(&sampler),
                    },
                    BindGroupEntry {
                        binding: 2,
                        resource: foveation_buffer.as_entire_binding(),
                    },
                ],
            });

            let render_target = super::create_gl_swapchain(
                device,
                target_swapchain,
                target_view_resolution,
                target_format,
            );

            view_objects.push(ViewObjects {
                bind_group,
                render_target,
            });

            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            {
                let staging_texture_gl = unsafe {
                    let tex = staging_texture.as_hal::<wgpu::hal::api::Gles>();
                    let wgpu::hal::gles::TextureInner::Texture { raw, .. } = tex.unwrap().inner
                    else {
                        panic!("invalid texture type");
                    };
                    raw
                };
                staging_textures_gl.push(staging_texture_gl);
            }
        }

        let staging_renderer = StagingRenderer::new(
            Rc::clone(&context),
            staging_textures_gl.try_into().unwrap(),
            staging_resolution,
            fix_limited_range,
            pq_gamut.is_some(),
            sdr10.is_some(),
        );

        Self {
            context,
            staging_renderer,
            pipeline,
            views_objects: view_objects.try_into().unwrap(),
            foveated_encoding,
            nonlinear_foveation,
            foveation_buffer,
            last_foveation_center_shifts: Cell::new(None),
        }
    }

    /// Release the render targets before destroying their OpenXR swapchains. Do not render again.
    pub fn prepare_swapchain_destruction(&mut self) {
        for view in &mut self.views_objects {
            view.render_target.clear();
        }

        // OpenXR requires all submitted work using the images to have completed.
        if let Err(error) = self.context.device.poll(wgpu::PollType::wait_indefinitely()) {
            alvr_common::warn!("Failed to drain stream swapchain rendering: {error}");
        }

        // GLES HAL calls can unbind the context, including when retiring the views above.
        // The Quest runtime needs it current to release the swapchain's EGL allocations.
        self.context.make_current();
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn enable_slice_rendering(
        &mut self,
        slice_count: u8,
        is_hdr: bool,
        restore_oes_full_range: bool,
    ) -> usize {
        self.staging_renderer
            .enable_slice_rendering(slice_count, is_hdr, restore_oes_full_range)
    }

    pub fn supports_native_fence_sync(&self) -> bool {
        self.context.supports_native_fence_sync()
    }

    #[cfg(target_os = "android")]
    pub fn complete_deferred_video_release(&self) {
        self.staging_renderer.complete_deferred_video_release();
    }

    #[cfg(target_os = "android")]
    pub fn video_buffer_invalidations(&self) -> std::sync::Arc<crate::VideoBufferInvalidations> {
        self.staging_renderer.video_buffer_invalidations()
    }

    #[cfg(target_os = "android")]
    pub fn take_video_metrics(&self) -> (crate::VideoImportMetrics, crate::VideoAcquireMetrics) {
        self.staging_renderer.take_video_metrics()
    }

    #[cfg(feature = "slice-stream-gpl")]
    #[expect(clippy::too_many_arguments)]
    pub fn render_slices(
        &self,
        slices: &mut [DecodedSliceSurface],
        config: &SliceStreamConfig,
        partial_carryover: bool,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        foveation_center_shifts: Option<[Vec2; 2]>,
        release: impl FnOnce(SliceCompletion) -> bool,
    ) -> StreamRenderTiming {
        let staging_start = Instant::now();
        let (completion, staging_cpu) = if slices.is_empty() {
            (SliceCompletion::default(), None)
        } else {
            let completion = self
                .staging_renderer
                .render_slices(slices, config, partial_carryover);
            (completion, Some(staging_start.elapsed()))
        };
        let staging_updated = completion.sampled_mask != 0;
        let released = release(completion);
        #[cfg(target_os = "android")]
        if !released {
            self.staging_renderer.defer_video_release();
        }
        #[cfg(not(target_os = "android"))]
        let _ = released;

        let submit_start = std::time::Instant::now();
        let (staging_gpu, stream_gpu) = self.render_eyes(
            view_params,
            passthrough,
            foveation_center_shifts,
            !staging_updated,
        );
        StreamRenderTiming {
            staging_cpu,
            staging_gpu,
            stream_gpu,
            stream_submit_cpu: submit_start.elapsed(),
            staging_updated,
        }
    }

    pub fn single_video_cache_capacity(&self) -> usize {
        #[cfg(target_os = "android")]
        { video_cache_capacity(1) }
        #[cfg(not(target_os = "android"))]
        { 0 }
    }

    #[cfg(target_os = "android")]
    pub fn render_video(
        &self,
        surface: Option<DecodedVideoSurface>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        foveation_center_shifts: Option<[Vec2; 2]>,
        release: impl FnOnce(Option<OwnedFd>) -> bool,
    ) -> StreamRenderTiming {
        self.render_single(surface.map(|surface| move || self.staging_renderer.render_video(surface, release)),
            view_params, passthrough, foveation_center_shifts)
    }

    /// Runtime foveation centers must already be encoder-aligned. `None` uses the negotiated centers.
    ///
    /// # Safety
    /// `hardware_buffer` must be a valid pointer to a ANativeWindowBuffer.
    pub fn render(
        &self,
        hardware_buffer: *mut c_void,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        foveation_center_shifts: Option<[Vec2; 2]>,
    ) -> StreamRenderTiming {
        self.render_single(
            (!hardware_buffer.is_null()).then_some(|| self.staging_renderer.render(hardware_buffer)),
            view_params, passthrough, foveation_center_shifts,
        )
    }

    fn render_single(
        &self,
        stage: Option<impl FnOnce() -> bool>,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        foveation_center_shifts: Option<[Vec2; 2]>,
    ) -> StreamRenderTiming {
        let (staging_updated, staging_cpu) = if let Some(stage) = stage {
            let start = Instant::now();
            let updated = stage();
            (updated, Some(start.elapsed()))
        } else {
            (false, None)
        };
        let submit_start = Instant::now();
        let (staging_gpu, stream_gpu) = self.render_eyes(
            view_params,
            passthrough,
            foveation_center_shifts,
            !staging_updated,
        );
        StreamRenderTiming {
            staging_cpu,
            staging_gpu,
            stream_gpu,
            stream_submit_cpu: submit_start.elapsed(),
            staging_updated,
        }
    }

    fn render_eyes(
        &self,
        view_params: [StreamViewParams; 2],
        passthrough: Option<&PassthroughMode>,
        foveation_center_shifts: Option<[Vec2; 2]>,
        reused: bool,
    ) -> (Option<Duration>, Option<(Duration, bool)>) {
        if let Some(config) = &self.foveated_encoding
            && self.last_foveation_center_shifts.get() != foveation_center_shifts
        {
            let center_shifts = foveation_center_shifts
                .unwrap_or_else(|| config.center_shifts.map(Vec2::from_array));
            let uniforms = foveated_encoding_data(config, center_shifts, self.nonlinear_foveation);
            self.context.queue.write_buffer(
                &self.foveation_buffer,
                0,
                &foveation_uniform_bytes(&uniforms),
            );
            self.last_foveation_center_shifts
                .set(foveation_center_shifts);
        }

        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());

        for (view_idx, view_params) in view_params.iter().enumerate() {
            let mut render_pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: &self.views_objects[view_idx].render_target
                        [view_params.swapchain_index as usize],
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: LoadOp::Clear(Color::BLACK),
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });

            let input_fov = view_params.input_view_params.fov;

            let tanl = f32::tan(input_fov.left);
            let tanr = f32::tan(input_fov.right);
            let tanu = f32::tan(input_fov.up);
            let tand = f32::tan(input_fov.down);

            let width = tanr - tanl;
            let height = tanu - tand;
            let quad_depth = 1000.0;

            let output_mat4 = Mat4::from_translation(view_params.output_view_params.pose.position)
                * Mat4::from_quat(view_params.output_view_params.pose.orientation);
            let input_mat4 = Mat4::from_translation(view_params.input_view_params.pose.position)
                * Mat4::from_quat(view_params.input_view_params.pose.orientation);

            // The image is at z = -1.0, so we use tangents for the size
            let model_mat =
                Mat4::from_translation(Vec3 {
                    x: 0.0,
                    y: 0.0,
                    z: -quad_depth * 0.5,
                }) * Mat4::from_scale(Vec3::new(quad_depth, quad_depth, quad_depth * 0.5))
                    * Mat4::from_translation(Vec3::new(
                        width / 2.0 + tanl,
                        height / 2.0 + tand,
                        -1.0,
                    ))
                    * Mat4::from_scale(Vec3::new(width, height, 1.));
            let view_mat = output_mat4.inverse() * input_mat4;
            let proj_mat = super::projection_from_fov(view_params.output_view_params.fov);

            let transform = proj_mat * view_mat * model_mat;

            let transform_bytes = transform
                .to_cols_array()
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<u8>>();

            render_pass.set_pipeline(&self.pipeline);
            render_pass.set_immediates(TRANSFORM_CONST_OFFSET, &transform_bytes);
            render_pass.set_immediates(VIEW_INDEX_CONST_OFFSET, &(view_idx as u32).to_le_bytes());
            render_pass.set_bind_group(0, &self.views_objects[view_idx].bind_group, &[]);
            set_passthrough_immediates(&mut render_pass, passthrough);
            render_pass.draw(0..4, 0..1);
        }

        let commands = encoder.finish();
        self.staging_renderer.submit_eyes_timed(reused, || {
            self.context.queue.submit(iter::once(commands));
        })
    }
}

fn set_passthrough_immediates(render_pass: &mut RenderPass, config: Option<&PassthroughMode>) {
    const DEG_TO_NORM: f32 = 1. / 360.;

    fn set_u32(render_pass: &mut RenderPass, offset: u32, value: u32) {
        render_pass.set_immediates(offset, &value.to_le_bytes());
    }

    fn set_float(render_pass: &mut RenderPass, offset: u32, value: f32) {
        render_pass.set_immediates(offset, &value.to_le_bytes());
    }

    fn set_vec4(render_pass: &mut RenderPass, offset: u32, value: Vec4) {
        render_pass.set_immediates(offset, &value.x.to_le_bytes());
        render_pass.set_immediates(offset + FLOAT_SIZE, &value.y.to_le_bytes());
        render_pass.set_immediates(offset + 2 * FLOAT_SIZE, &value.z.to_le_bytes());
        render_pass.set_immediates(offset + 3 * FLOAT_SIZE, &value.w.to_le_bytes());
    }

    match config {
        None => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1.);
        }
        Some(PassthroughMode::Blend { threshold, .. }) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 0);
            set_float(render_pass, ALPHA_CONST_OFFSET, 1. - threshold);
        }
        Some(PassthroughMode::RgbChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 1);

            let norm = |v| v as f32 / 255.;

            let red = norm(config.red);
            let green = norm(config.green);
            let blue = norm(config.blue);

            let thresh = norm(config.distance_threshold);

            let up_feather = 1. + config.feathering;
            let down_feather = 1. - config.feathering;

            let range_vec =
                thresh * Vec4::new(-up_feather, -down_feather, down_feather, up_feather);

            set_vec4(render_pass, CK_CHANNEL0_CONST_OFFSET, red + range_vec);
            set_vec4(render_pass, CK_CHANNEL1_CONST_OFFSET, green + range_vec);
            set_vec4(render_pass, CK_CHANNEL2_CONST_OFFSET, blue + range_vec);
        }
        Some(PassthroughMode::HsvChromaKey(config)) => {
            set_u32(render_pass, PASSTHROUGH_MODE_OFFSET, 2);

            set_vec4(
                render_pass,
                CK_CHANNEL0_CONST_OFFSET,
                Vec4::new(
                    config.hue_start_max_deg,
                    config.hue_start_min_deg,
                    config.hue_end_min_deg,
                    config.hue_end_max_deg,
                ) * DEG_TO_NORM,
            );

            set_vec4(
                render_pass,
                CK_CHANNEL1_CONST_OFFSET,
                Vec4::new(
                    config.saturation_start_max,
                    config.saturation_start_min,
                    config.saturation_end_min,
                    config.saturation_end_max,
                ),
            );

            set_vec4(
                render_pass,
                CK_CHANNEL2_CONST_OFFSET,
                Vec4::new(
                    config.value_start_max,
                    config.value_start_min,
                    config.value_end_min,
                    config.value_end_max,
                ),
            );
        }
    }
}

fn foveated_encoding_data(
    config: &AlvrFoveatedEncodingParams,
    center_shifts: [Vec2; 2],
    nonlinear: bool,
) -> [Vec4; FOVEATION_UNIFORM_VEC4_COUNT] {
    let center_size_aligned = Vec2::from_array(config.center_size);
    let edge_ratio = Vec2::from_array(config.edge_ratio);
    let view_ratio_aligned = Vec2::from_array(config.view_ratio);

    let c0 = (1. - center_size_aligned) * 0.5;
    let c2 = (edge_ratio - 1.) * center_size_aligned + 1.;

    let mut uniforms = [Vec4::ZERO; FOVEATION_UNIFORM_VEC4_COUNT];
    let [common_uniform, eye_uniforms @ ..] = &mut uniforms;
    *common_uniform = Vec4::new(
        view_ratio_aligned.x,
        view_ratio_aligned.y,
        edge_ratio.x,
        edge_ratio.y,
    );

    for (uniforms, center_shift) in eye_uniforms
        .as_chunks_mut::<FOVEATION_EYE_UNIFORM_VEC4_COUNT>()
        .0
        .iter_mut()
        .zip(center_shifts)
    {
        if nonlinear {
            let [x, y] = center_shift.clamp(-Vec2::ONE, Vec2::ONE).to_array();
            let (ax, bx) = alvr_slice_stream::foveation::coefficients(config.view_ratio[0], x);
            let (ay, by) = alvr_slice_stream::foveation::coefficients(config.view_ratio[1], y);
            uniforms[0] = Vec4::new(ax, ay, bx, by);
            uniforms[1] = Vec4::new(x, y, 0.0, 0.0);
            continue;
        }

        let c1 = (edge_ratio - 1.) * c0 * (center_shift + 1.) / edge_ratio;
        let lo_bound = c0 * (center_shift + 1.);
        let hi_bound = c0 * (center_shift - 1.) + 1.;
        let lo_bound_c = c0 * (center_shift + 1.) / c2;
        let hi_bound_c = c0 * (center_shift - 1.) / c2 + 1.;

        let a_left = c2 * (1. - edge_ratio) / (edge_ratio * lo_bound_c);
        let b_left = (c1 + c2 * lo_bound_c) / lo_bound_c;

        let a_right = c2 * (edge_ratio - 1.) / (edge_ratio * (1. - hi_bound_c));
        let b_right = (c2 - edge_ratio * c1 - 2. * edge_ratio * c2
            + c2 * edge_ratio * (1. - hi_bound_c)
            + edge_ratio)
            / (edge_ratio * (1. - hi_bound_c));
        let c_right = (c2 * edge_ratio - c2) * (c1 - hi_bound_c + c2 * hi_bound_c)
            / (edge_ratio * (1. - hi_bound_c) * (1. - hi_bound_c));

        let [center, bounds, left, right, right_curve] = uniforms;
        *center = Vec4::new(c1.x, c1.y, c2.x, c2.y);
        *bounds = Vec4::new(lo_bound.x, lo_bound.y, hi_bound.x, hi_bound.y);
        *left = Vec4::new(a_left.x, a_left.y, b_left.x, b_left.y);
        *right = Vec4::new(a_right.x, a_right.y, b_right.x, b_right.y);
        *right_curve = Vec4::new(c_right.x, c_right.y, 0.0, 0.0);
    }

    uniforms
}

fn foveation_uniform_bytes(
    uniforms: &[Vec4; FOVEATION_UNIFORM_VEC4_COUNT],
) -> [u8; FOVEATION_UNIFORM_SIZE] {
    let mut bytes = [0; FOVEATION_UNIFORM_SIZE];

    for (chunk, value) in bytes
        .as_chunks_mut::<{ mem::size_of::<f32>() }>()
        .0
        .iter_mut()
        .zip(uniforms.iter().flat_map(|value| value.to_array()))
    {
        *chunk = value.to_ne_bytes();
    }

    bytes
}

pub fn compute_target_view_resolution(
    resolution: UVec2,
    upscaling: &Option<UpscalingConfig>,
) -> UVec2 {
    let mut target_resolution = resolution.as_vec2();
    if let Some(upscaling) = upscaling {
        target_resolution *= upscaling.upscale_factor;
    }
    target_resolution.as_uvec2()
}
