use super::{GraphicsContext, ck};
#[cfg(any(feature = "slice-stream-gpl", target_os = "android"))]
use crate::GL_TEXTURE_EXTERNAL_OES;
use alvr_common::glam::{IVec2, UVec2};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{
    BufferExtent, ColorStandard, CropRect, EyeHalf, SliceEyeTarget, SliceStreamConfig,
    bt601_to_bt709_matrix, compute_slice_uv_params,
};
use std::cell::{OnceCell, RefCell};
use glow::{self as gl, HasContext};
use std::{ffi::c_void, rc::Rc, time::Duration};
#[cfg(target_os = "android")]
use std::{cell::Cell, os::fd::OwnedFd, sync::Arc};
#[cfg(target_os = "android")]
use crate::{BufferKey, VideoBufferInvalidations, video_import_cache::VideoImportCache};

#[cfg(feature = "slice-stream-gpl")]
#[derive(Debug)]
pub struct DecodedSliceSurface {
    pub slice_id: u8,
    #[cfg(not(target_os = "android"))]
    pub hardware_buffer: *mut c_void,
    pub buffer_extent: BufferExtent,
    pub crop_rect: CropRect,
    pub color_standard: ColorStandard,
    pub raw_range: Option<i32>,
    #[cfg(target_os = "android")]
    pub import: DecodedVideoSurface,
}

#[cfg(target_os = "android")]
#[derive(Debug)]
pub struct DecodedVideoSurface {
    pub hardware_buffer: *mut c_void,
    pub acquire_fence: Option<OwnedFd>,
    pub reader_generation: u64,
    pub buffer_key: BufferKey,
}

#[cfg(feature = "slice-stream-gpl")]
#[derive(Default)]
pub struct SliceCompletion {
    pub sampled_mask: u32,
    #[cfg(target_os = "android")]
    pub fence: Option<OwnedFd>,
}

#[cfg(target_os = "android")]
#[derive(Default)]
pub struct VideoAcquireMetrics {
    pub waited: u64,
    pub already_signaled: u64,
    pub errors: u64,
}

#[cfg(feature = "slice-stream-gpl")]
struct StagingSliceProgram {
    program: gl::Program,
    egl_cache_cap: usize,
    restore_oes_full_range: bool,
    dst_rect_norm_uloc: gl::UniformLocation,
    uv_offset_uloc: gl::UniformLocation,
    uv_scale_uloc: gl::UniformLocation,
    uv_min_uloc: gl::UniformLocation,
    uv_max_uloc: gl::UniformLocation,
    dst_size_px_uloc: gl::UniformLocation,
    overlap_band_px_uloc: gl::UniformLocation,
    feather_px_uloc: gl::UniformLocation,
    staging_modes_uloc: gl::UniformLocation,
}

#[cfg(any(feature = "slice-stream-gpl", target_os = "android", test))]
pub(crate) fn video_cache_capacity(slice_count: u8) -> usize {
    (usize::from(slice_count) * 24).clamp(64, 256)
}

#[cfg(feature = "slice-stream-gpl")]
pub fn effective_slice_fix_limited_range(is_hdr: bool, raw_range: Option<i32>, fallback: bool) -> bool {
    !is_hdr && match raw_range {
        Some(1) => false, // Android COLOR_RANGE_FULL
        Some(2) => true,  // Android COLOR_RANGE_LIMITED
        _ => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_capacity_covers_large_layouts_with_a_ceiling() {
        for (count, capacity) in [(1, 64), (2, 64), (3, 72), (4, 96), (8, 192), (u8::MAX, 256)] {
            assert_eq!(video_cache_capacity(count), capacity);
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    #[test]
    fn decoder_range_overrides_sdr_fallback_but_never_hdr() {
        assert!(!effective_slice_fix_limited_range(false, Some(1), true));
        assert!(effective_slice_fix_limited_range(false, Some(2), false));
        assert!(effective_slice_fix_limited_range(false, None, true));
        assert!(!effective_slice_fix_limited_range(false, None, false));
        assert!(!effective_slice_fix_limited_range(true, Some(2), true));
    }
}

struct StagingProgram {
    program: gl::Program,
    view_idx_uloc: gl::UniformLocation,
}

const GPU_QUERY_SLOTS: usize = 4;
const GL_TIME_ELAPSED_EXT: u32 = 0x88BF;
const GL_QUERY_RESULT_AVAILABLE_EXT: u32 = 0x8867;
const GL_QUERY_RESULT_EXT: u32 = 0x8866;
const GL_GPU_DISJOINT_EXT: u32 = 0x8FBB;

struct GpuTimer {
    queries: [u32; GPU_QUERY_SLOTS],
    // (valid across disjoint checks, reuse of the previous staging image).
    pending: [Option<(bool, bool)>; GPU_QUERY_SLOTS],
    next: usize,
    checked: [bool; 2],
    begin: unsafe extern "system" fn(u32, u32),
    end: unsafe extern "system" fn(u32),
    available: unsafe extern "system" fn(u32, u32, *mut u32),
    result: unsafe extern "system" fn(u32, u32, *mut u64),
    delete: unsafe extern "system" fn(i32, *const u32),
}

impl GpuTimer {
    #[cfg(target_os = "android")]
    fn new(context: &GraphicsContext) -> Option<Self> {
        if !context.gl_context.supported_extensions().contains("GL_EXT_disjoint_timer_query") {
            return None;
        }
        let adapter = unsafe { context.adapter.as_hal::<wgpu::hal::api::Gles>() }?;
        let egl = adapter.adapter_context().egl_instance()?;
        macro_rules! load {
            ($name:literal, $ty:ty) => {
                unsafe { std::mem::transmute::<_, $ty>(egl.get_proc_address($name)?) }
            };
        }
        let mut timer = Self {
            queries: [0; GPU_QUERY_SLOTS],
            pending: [None; GPU_QUERY_SLOTS],
            next: 0,
            checked: [false; 2],
            begin: load!("glBeginQueryEXT", unsafe extern "system" fn(u32, u32)),
            end: load!("glEndQueryEXT", unsafe extern "system" fn(u32)),
            available: load!("glGetQueryObjectuivEXT", unsafe extern "system" fn(u32, u32, *mut u32)),
            result: load!("glGetQueryObjectui64vEXT", unsafe extern "system" fn(u32, u32, *mut u64)),
            delete: load!("glDeleteQueriesEXT", unsafe extern "system" fn(i32, *const u32)),
        };
        let generate = load!("glGenQueriesEXT", unsafe extern "system" fn(i32, *mut u32));
        unsafe { generate(GPU_QUERY_SLOTS as i32, timer.queries.as_mut_ptr()) };
        (!timer.queries.contains(&0)).then_some(timer)
    }

    #[cfg(not(target_os = "android"))]
    fn new(_: &GraphicsContext) -> Option<Self> {
        None
    }

    fn is_available(&self) -> bool {
        if self.pending[self.next].is_none() {
            return false;
        }
        let mut available = 0;
        unsafe {
            (self.available)(self.queries[self.next], GL_QUERY_RESULT_AVAILABLE_EXT, &mut available)
        };
        available != 0
    }

    fn take_available(&mut self) -> Option<(Duration, bool)> {
        let (valid, reused) = self.pending[self.next].take().unwrap();
        if !valid {
            return None;
        }
        let mut nanos = 0;
        unsafe { (self.result)(self.queries[self.next], GL_QUERY_RESULT_EXT, &mut nanos) };
        (nanos != 0).then(|| (Duration::from_nanos(nanos), reused))
    }

    fn begin(&mut self, reused: bool) -> bool {
        let slot = self.next;
        self.next = (slot + 1) % GPU_QUERY_SLOTS;
        if self.pending[slot].is_some() {
            return false;
        }
        unsafe { (self.begin)(GL_TIME_ELAPSED_EXT, self.queries[slot]) };
        self.pending[slot] = Some((true, reused));
        true
    }

    fn end(&self) {
        unsafe { (self.end)(GL_TIME_ELAPSED_EXT) };
    }
}

impl Drop for GpuTimer {
    fn drop(&mut self) {
        unsafe { (self.delete)(GPU_QUERY_SLOTS as i32, self.queries.as_ptr()) };
    }
}

#[cfg(test)]
#[test]
fn delayed_gpu_query_keeps_original_reuse_tag_and_drops_disjoint_samples() {
    unsafe extern "system" fn begin(_: u32, _: u32) {}
    unsafe extern "system" fn end(_: u32) {}
    unsafe extern "system" fn available(id: u32, _: u32, output: *mut u32) {
        unsafe { *output = u32::from(id != 2) };
    }
    unsafe extern "system" fn result(id: u32, _: u32, output: *mut u64) {
        assert_eq!(id, 1, "must not read unavailable or disjoint queries");
        unsafe { *output = 175_000 };
    }
    unsafe extern "system" fn delete(_: i32, _: *const u32) {}

    let mut timer = GpuTimer {
        queries: [1, 2, 3, 4],
        pending: [None; GPU_QUERY_SLOTS],
        next: 0,
        checked: [false; 2],
        begin,
        end,
        available,
        result,
        delete,
    };
    for reused in [true, false, false, false] {
        assert!(!timer.is_available());
        assert!(timer.begin(reused));
    }
    assert!(timer.is_available());
    assert_eq!(timer.take_available(), Some((Duration::from_micros(175), true)));
    assert!(timer.begin(false));
    assert!(!timer.is_available());
    assert!(!timer.begin(false));
    timer.pending[2] = Some((false, false));
    assert!(timer.is_available());
    assert_eq!(timer.take_available(), None);
}

fn create_program(
    gl: &gl::Context,
    vertex_shader_source: &str,
    fragment_shader_source: &str,
) -> gl::Program {
    unsafe {
        let vertex_shader = ck!(gl.create_shader(gl::VERTEX_SHADER).unwrap());
        ck!(gl.shader_source(vertex_shader, vertex_shader_source));
        ck!(gl.compile_shader(vertex_shader));
        if !gl.get_shader_compile_status(vertex_shader) {
            panic!(
                "Failed to compile vertex shader: {}",
                gl.get_shader_info_log(vertex_shader)
            );
        }

        let fragment_shader = ck!(gl.create_shader(gl::FRAGMENT_SHADER).unwrap());
        ck!(gl.shader_source(fragment_shader, fragment_shader_source));
        ck!(gl.compile_shader(fragment_shader));
        if !gl.get_shader_compile_status(fragment_shader) {
            panic!(
                "Failed to compile fragment shader: {}",
                gl.get_shader_info_log(fragment_shader)
            );
        }

        let program = ck!(gl.create_program().unwrap());
        ck!(gl.attach_shader(program, vertex_shader));
        ck!(gl.attach_shader(program, fragment_shader));
        ck!(gl.link_program(program));
        if !gl.get_program_link_status(program) {
            panic!(
                "Failed to link program: {}",
                gl.get_program_info_log(program)
            );
        }

        ck!(gl.delete_shader(vertex_shader));
        ck!(gl.delete_shader(fragment_shader));

        program
    }
}

pub struct StagingRenderer {
    context: Rc<GraphicsContext>,
    program: OnceCell<StagingProgram>,
    surface_texture: gl::Texture,
    #[cfg(all(feature = "slice-stream-gpl", not(target_os = "android")))]
    slice_textures: OnceCell<[gl::Texture; alvr_slice_stream::MAX_SLICES]>,
    #[cfg(target_os = "android")]
    video_cache: RefCell<VideoImportCache>,
    #[cfg(target_os = "android")]
    video_invalidations: OnceCell<Arc<VideoBufferInvalidations>>,
    #[cfg(target_os = "android")]
    video_acquire_metrics: RefCell<VideoAcquireMetrics>,
    #[cfg(target_os = "android")]
    // Some(None) still needs a completion barrier: GL fence creation failed.
    deferred_release: Cell<Option<Option<gl::Fence>>>,
    framebuffers: [gl::Framebuffer; 2],
    viewport_size: IVec2,
    fix_limited_range: bool,
    high_precision: bool,
    sdr10: bool,
    #[cfg(feature = "slice-stream-gpl")]
    slice_program: OnceCell<StagingSliceProgram>,
    gpu_timers: RefCell<Option<[GpuTimer; 2]>>,
}

impl StagingRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        staging_textures: [gl::Texture; 2],
        view_resolution: UVec2,
        fix_limited_range: bool,
        high_precision: bool,
        sdr10: bool,
    ) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        let gpu_timers = GpuTimer::new(&context)
            .and_then(|staging| GpuTimer::new(&context).map(|eyes| [staging, eyes]));
        #[cfg(target_os = "android")]
        let wgpu_timestamp_query = context
            .adapter
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY);
        #[cfg(not(target_os = "android"))]
        let wgpu_timestamp_query = false;
        alvr_common::info!(
            "[stream-perf] staging_gpu_timer={} stream_gpu_timer={} wgpu_timestamp_query={wgpu_timestamp_query}",
            gpu_timers.is_some(),
            gpu_timers.is_some(),
        );

        unsafe {
            // This is an external surface and storage should not be initialized
            let surface_texture = ck!(gl.create_texture().unwrap());

            let mut framebuffers = vec![];
            for tex in staging_textures {
                let framebuffer = ck!(gl.create_framebuffer().unwrap());
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(framebuffer)));
                ck!(gl.framebuffer_texture_2d(
                    gl::DRAW_FRAMEBUFFER,
                    gl::COLOR_ATTACHMENT0,
                    gl::TEXTURE_2D,
                    Some(tex),
                    0,
                ));

                framebuffers.push(framebuffer);
            }

            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));

            Self {
                context,
                program: OnceCell::new(),
                surface_texture,
                #[cfg(all(feature = "slice-stream-gpl", not(target_os = "android")))]
                slice_textures: OnceCell::new(),
                #[cfg(target_os = "android")]
                video_cache: RefCell::default(),
                #[cfg(target_os = "android")]
                video_invalidations: OnceCell::new(),
                #[cfg(target_os = "android")]
                video_acquire_metrics: RefCell::default(),
                #[cfg(target_os = "android")]
                deferred_release: Cell::new(None),
                framebuffers: framebuffers.try_into().unwrap(),
                viewport_size: view_resolution.as_ivec2(),
                fix_limited_range,
                high_precision,
                sdr10,
                #[cfg(feature = "slice-stream-gpl")]
                slice_program: OnceCell::new(),
                gpu_timers: RefCell::new(gpu_timers),
            }
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub(crate) fn enable_slice_rendering(
        &mut self,
        slice_count: u8,
        is_hdr: bool,
        restore_oes_full_range: bool,
    ) -> usize {
        if let Some(program) = self.slice_program.get() {
            return program.egl_cache_cap;
        }
        let egl_cache_cap = video_cache_capacity(slice_count);
        let restore_oes_full_range = restore_oes_full_range && !is_hdr;
        if is_hdr {
            alvr_common::info!("[stream-color] slice_staging=highp hdr=true oes_range_mode=0");
        } else if self.sdr10 {
            let mode = if restore_oes_full_range { 3 } else { 0 };
            alvr_common::info!("[stream-color] slice_staging=highp sdr10=true full_range_oes_mode={mode}");
        } else if restore_oes_full_range {
            alvr_common::info!("[stream-perf] Quest 2 SDR OES full-range normalization enabled");
        }

        let gl = &self.context.gl_context;
        self.context.make_current();

        let mut frag_lines: Vec<&str> = include_str!(
            "../../../alvr-modules/shaders/staging_slice_fragment.glsl"
        )
        .lines()
        .collect();
        if is_hdr {
            frag_lines.insert(1, "#define STAGING_HDR");
        } else if self.sdr10 {
            frag_lines.insert(1, "#define STAGING_SDR10");
        }
        let frag_str = frag_lines.join("\n");

        let program = create_program(
            gl,
            include_str!(
                "../../../alvr-modules/shaders/staging_slice_vertex.glsl"
            ),
            frag_str.as_str(),
        );

        unsafe {
            let dst_rect_norm_uloc =
                ck!(gl.get_uniform_location(program, "u_dst_rect_norm")).unwrap();
            let uv_offset_uloc = ck!(gl.get_uniform_location(program, "u_uv_offset")).unwrap();
            let uv_scale_uloc = ck!(gl.get_uniform_location(program, "u_uv_scale")).unwrap();
            let uv_min_uloc = ck!(gl.get_uniform_location(program, "u_uv_min")).unwrap();
            let uv_max_uloc = ck!(gl.get_uniform_location(program, "u_uv_max")).unwrap();
            let dst_size_px_uloc = ck!(gl.get_uniform_location(program, "u_dst_size_px")).unwrap();
            let overlap_band_px_uloc =
                ck!(gl.get_uniform_location(program, "u_overlap_band_px")).unwrap();
            let feather_px_uloc = ck!(gl.get_uniform_location(program, "u_feather_px")).unwrap();
            let color_matrix_uloc =
                ck!(gl.get_uniform_location(program, "u_color_matrix")).unwrap();
            let staging_modes_uloc =
                ck!(gl.get_uniform_location(program, "u_staging_modes")).unwrap();
            let m = bt601_to_bt709_matrix();
            // GLSL expects column-major order.
            let columns = [m[0][0], m[1][0], m[2][0], m[0][1], m[1][1], m[2][1], m[0][2], m[1][2], m[2][2]];
            ck!(gl.use_program(Some(program)));
            ck!(gl.uniform_matrix_3_f32_slice(Some(&color_matrix_uloc), false, &columns));
            ck!(gl.use_program(None));

            self.slice_program.set(StagingSliceProgram {
                program,
                egl_cache_cap,
                restore_oes_full_range,
                dst_rect_norm_uloc,
                uv_offset_uloc,
                uv_scale_uloc,
                uv_min_uloc,
                uv_max_uloc,
                dst_size_px_uloc,
                overlap_band_px_uloc,
                feather_px_uloc,
                staging_modes_uloc,
            }).ok();
        }
        egl_cache_cap
    }

    #[cfg(target_os = "android")]
    pub fn video_buffer_invalidations(&self) -> Arc<VideoBufferInvalidations> {
        Arc::clone(self.video_invalidations.get_or_init(Arc::default))
    }

    #[cfg(target_os = "android")]
    pub fn take_video_metrics(&self) -> (crate::VideoImportMetrics, VideoAcquireMetrics) {
        (
            self.video_cache.borrow_mut().take_metrics(),
            std::mem::take(&mut *self.video_acquire_metrics.borrow_mut()),
        )
    }

    #[cfg(target_os = "android")]
    pub fn defer_video_release(&self) {
        let sync = unsafe { self.context.gl_context.fence_sync(gl::SYNC_GPU_COMMANDS_COMPLETE, 0) };
        debug_assert!(self.deferred_release.get().is_none());
        self.deferred_release.set(Some(sync.ok()));
    }

    #[cfg(target_os = "android")]
    pub fn complete_deferred_video_release(&self) {
        let Some(sync) = self.deferred_release.take() else {
            return;
        };
        self.context.make_current();
        let gl = &self.context.gl_context;
        unsafe {
            if !sync.is_some_and(|sync| matches!(
                gl.client_wait_sync(sync, gl::SYNC_FLUSH_COMMANDS_BIT, 0),
                gl::ALREADY_SIGNALED | gl::CONDITION_SATISFIED
            )) {
                // A delayed drop alone does not guarantee that the decoder can reuse the buffer.
                gl.finish();
            }
            if let Some(sync) = sync {
                gl.delete_sync(sync);
            }
        }
    }

    pub(super) fn submit_eyes_timed(
        &self,
        reused: bool,
        submit: impl FnOnce(),
    ) -> (Option<Duration>, Option<(Duration, bool)>) {
        let mut timers = self.gpu_timers.borrow_mut();
        let Some([staging, eyes]) = timers.as_mut() else {
            submit();
            return (None, None);
        };

        self.context.make_current();
        let staging_ready = staging.is_available();
        let eyes_ready = eyes.is_available();
        // Reading GPU_DISJOINT_EXT clears the context-wide flag for both pools.
        if (staging_ready || eyes_ready)
            && unsafe { self.context.gl_context.get_parameter_i32(GL_GPU_DISJOINT_EXT) } != 0
        {
            for (valid, _) in staging
                .pending
                .iter_mut()
                .chain(&mut eyes.pending)
                .flatten()
            {
                *valid = false;
            }
        }
        let staging_gpu = staging_ready
            .then(|| staging.take_available())
            .flatten()
            .map(|(time, _)| time);
        let stream_gpu = eyes_ready.then(|| eyes.take_available()).flatten();

        // Pass 1 has ended. wgpu submits with this same EGL context but unbinds it on unlock.
        let checked = &mut eyes.checked[usize::from(reused)];
        let check = !*checked && eyes.pending[eyes.next].is_none();
        if check {
            *checked = true;
        }
        let gl = &self.context.gl_context;
        let prior_error = check.then(|| unsafe { gl.get_error() });
        let active = eyes.begin(reused);
        let begin_error = check.then(|| unsafe { gl.get_error() });
        submit();
        if active {
            self.context.make_current();
            eyes.end();
            if let (Some(prior), Some(begin)) = (prior_error, begin_error) {
                let end = unsafe { gl.get_error() };
                alvr_common::info!(
                    "[stream-perf] stream_gpu_query_check reuse={reused} gl_errors={prior:#x}/{begin:#x}/{end:#x}"
                );
            }
        }
        (staging_gpu, stream_gpu)
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn render_slices(
        &self,
        slices: &mut [DecodedSliceSurface],
        config: &SliceStreamConfig,
        partial_carryover: bool,
    ) -> SliceCompletion {
        let gl = &self.context.gl_context;
        self.context.make_current();
        let Some(slice_prog) = self.slice_program.get() else {
            return SliceCompletion::default();
        };

        let mut textures = [None; alvr_slice_stream::MAX_SLICES];
        if slices.len() > textures.len() {
            return SliceCompletion::default();
        }
        #[cfg(target_os = "android")]
        let prepared = {
            let mut cache = self.video_cache.borrow_mut();
            if let Some(invalidations) = self.video_invalidations.get() {
                cache.begin_frame(&self.context, invalidations);
            }
            slices.iter_mut().zip(&mut textures).all(|(surface, slot)| {
                *slot = self.prepare_surface(&mut cache, &mut surface.import, slice_prog.egl_cache_cap);
                slot.is_some()
            })
        };

        #[cfg(not(target_os = "android"))]
        let prepared = {
            let slots = self.slice_textures.get_or_init(|| unsafe {
                std::array::from_fn(|_| ck!(gl.create_texture().unwrap()))
            });
            slices.iter().zip(slots).zip(&mut textures).all(|((surface, &texture), slot)| {
                *slot = Some(texture);
                unsafe { self.context.bind_ahardwarebuffer(surface.hardware_buffer, texture) }
            })
        };

        // A failed wait or import must leave both eyes' staging pixels intact.
        if !prepared {
            return SliceCompletion::default();
        }

        let eye_w = self.viewport_size.x.max(1) as u32;
        let eye_h = self.viewport_size.y.max(1) as u32;
        let is_hdr = config.color_space.is_hdr();

        let mut eye_slice_counts = [0usize; 2];
        for desc in &config.slices {
            match desc.eye_target {
                SliceEyeTarget::Left => eye_slice_counts[0] += 1,
                SliceEyeTarget::Right => eye_slice_counts[1] += 1,
                SliceEyeTarget::BothEyesSbs => {
                    eye_slice_counts[0] += 1;
                    eye_slice_counts[1] += 1;
                }
            }
        }
        let mut timers = self.gpu_timers.borrow_mut();
        let mut timer = timers.as_mut().map(|timers| &mut timers[0]);
        let query_active = timer.as_mut().is_some_and(|timer| timer.begin(false));
        let mut sampled_mask = 0;
        unsafe {
            ck!(gl.use_program(Some(slice_prog.program)));
            ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
            ck!(gl.disable(gl::DEPTH_TEST));
            ck!(gl.disable(gl::STENCIL_TEST));
            ck!(gl.depth_mask(false));
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_sampler(0, None));
            ck!(gl.uniform_1_f32(Some(&slice_prog.feather_px_uloc), f32::from(config.feather_px)));
            for (eye_idx, framebuffer) in self.framebuffers.iter().enumerate() {
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(*framebuffer)));

                // Revision #2: For multi-slice-per-eye atomic frames, clear eye FBO once and
                // accumulate weighted slices with GL_ONE, GL_ONE. For 1-slice-per-eye (MVP-A
                // EyeSplit2), skip clear and disable blending (identical cost to stock ALVR).
                // For PartialCarryover frames, retain missing slices' previous pixels in the FBO.
                let use_blend = eye_slice_counts[eye_idx] > 1 && !partial_carryover;
                if use_blend {
                    ck!(gl.disable(gl::SCISSOR_TEST));
                    ck!(gl.clear_color(0.0, 0.0, 0.0, 0.0));
                    ck!(gl.clear(gl::COLOR_BUFFER_BIT));
                    ck!(gl.enable(gl::BLEND));
                    ck!(gl.blend_equation(gl::FUNC_ADD));
                    ck!(gl.blend_func(gl::ONE, gl::ONE));
                } else {
                    ck!(gl.disable(gl::BLEND));
                }
                ck!(gl.enable(gl::SCISSOR_TEST));

                for (surface, texture) in slices.iter().zip(textures.into_iter().flatten()) {
                    let Some(desc) = config.slices.get(usize::from(surface.slice_id)) else {
                        continue;
                    };

                    let (eye_half, dst_x, dst_y, dst_w, dst_h) = match (desc.eye_target, eye_idx) {
                        (SliceEyeTarget::Left, 0) => (
                            EyeHalf::Full,
                            desc.frame_rect.x,
                            desc.frame_rect.y,
                            desc.frame_rect.width,
                            desc.frame_rect.height,
                        ),
                        (SliceEyeTarget::Right, 1) => (
                            EyeHalf::Full,
                            desc.frame_rect.x.saturating_sub(eye_w),
                            desc.frame_rect.y,
                            desc.frame_rect.width,
                            desc.frame_rect.height,
                        ),
                        (SliceEyeTarget::BothEyesSbs, 0) => (
                            EyeHalf::LeftHalf,
                            0,
                            desc.frame_rect.y,
                            eye_w,
                            desc.frame_rect.height,
                        ),
                        (SliceEyeTarget::BothEyesSbs, 1) => (
                            EyeHalf::RightHalf,
                            0,
                            desc.frame_rect.y,
                            eye_w,
                            desc.frame_rect.height,
                        ),
                        _ => continue,
                    };

                    if dst_w == 0 || dst_h == 0 {
                        continue;
                    }

                    // Revision #3: Split BothEyesSbs [0.0, 0.5]/[0.5, 1.0] & 0.5px inward clamp in
                    // pre-crop logical space BEFORE remapping through crop-rect into padded UVs.
                    let uv_params = compute_slice_uv_params(
                        surface.crop_rect,
                        surface.buffer_extent,
                        eye_half,
                    );

                    let dst_rect_norm = [
                        dst_x as f32 / eye_w as f32,
                        dst_y as f32 / eye_h as f32,
                        dst_w as f32 / eye_w as f32,
                        dst_h as f32 / eye_h as f32,
                    ];

                    let overlap_band = if use_blend {
                        [
                            f32::from(desc.overlap_band_px[0]),
                            f32::from(desc.overlap_band_px[1]),
                            f32::from(desc.overlap_band_px[2]),
                            f32::from(desc.overlap_band_px[3]),
                        ]
                    } else {
                        [0.0; 4]
                    };

                    let has_overlap = overlap_band != [0.0; 4];
                    let apply_matrix = !is_hdr && surface.color_standard == ColorStandard::Bt601;
                    let range_mode = match surface.raw_range {
                        // Quest's RGB sampler expands full-range content as studio swing.
                        Some(1) if slice_prog.restore_oes_full_range => 3,
                        range if effective_slice_fix_limited_range(is_hdr, range, self.fix_limited_range) => {
                            if range == Some(2) {
                                2
                            } else {
                                1
                            }
                        }
                        _ => 0,
                    };

                    ck!(gl.scissor(dst_x as i32, dst_y as i32, dst_w as i32, dst_h as i32));

                    // External textures must be rebound after a producer update. For driver
                    // diagnostics, try reattaching the cached EGLImage here if rebinding is stale.
                    ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(texture)));
                    ck!(gl.uniform_4_f32_slice(Some(&slice_prog.dst_rect_norm_uloc), &dst_rect_norm));
                    ck!(gl.uniform_2_f32(Some(&slice_prog.uv_offset_uloc), uv_params.uv_offset[0], uv_params.uv_offset[1]));
                    ck!(gl.uniform_2_f32(Some(&slice_prog.uv_scale_uloc), uv_params.uv_scale[0], uv_params.uv_scale[1]));
                    ck!(gl.uniform_2_f32(Some(&slice_prog.uv_min_uloc), uv_params.uv_min[0], uv_params.uv_min[1]));
                    ck!(gl.uniform_2_f32(Some(&slice_prog.uv_max_uloc), uv_params.uv_max[0], uv_params.uv_max[1]));
                    ck!(gl.uniform_3_i32(
                        Some(&slice_prog.staging_modes_uloc),
                        i32::from(apply_matrix), range_mode, i32::from(has_overlap),
                    ));
                    if has_overlap {
                        ck!(gl.uniform_2_f32(Some(&slice_prog.dst_size_px_uloc), dst_w as f32, dst_h as f32));
                        ck!(gl.uniform_4_f32_slice(Some(&slice_prog.overlap_band_px_uloc), &overlap_band));
                    }
                    if !partial_carryover && eye_slice_counts[eye_idx] == 1
                        && (dst_x, dst_y, dst_w, dst_h) == (0, 0, eye_w, eye_h)
                    {
                        ck!(gl.invalidate_framebuffer(gl::DRAW_FRAMEBUFFER, &[gl::COLOR_ATTACHMENT0]));
                    }
                    ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                    sampled_mask |= 1 << surface.slice_id;
                }
            }

            ck!(gl.disable(gl::BLEND));
            ck!(gl.disable(gl::SCISSOR_TEST));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));
        }
        if query_active {
            timer.as_ref().unwrap().end();
        }
        SliceCompletion {
            sampled_mask,
            #[cfg(target_os = "android")]
            fence: if sampled_mask != 0 {
                self.context.create_completion_native_fence_fd()
            } else {
                None
            },
        }
    }

    #[cfg(target_os = "android")]
    fn prepare_surface(
        &self,
        cache: &mut VideoImportCache,
        surface: &mut DecodedVideoSurface,
        capacity: usize,
    ) -> Option<gl::Texture> {
        let mut metrics = self.video_acquire_metrics.borrow_mut();
        if let Some(fd) = surface.acquire_fence.take() {
            if self.context.wait_native_fence_fd(fd).is_err() {
                metrics.errors += 1;
                return None;
            }
            metrics.waited += 1;
        } else if self.context.supports_native_fence_sync() {
            metrics.already_signaled += 1;
        }
        unsafe {
            cache.texture(
                &self.context,
                (surface.reader_generation, surface.buffer_key),
                surface.hardware_buffer,
                capacity,
            )
        }
    }

    pub fn render(&self, hardware_buffer: *mut c_void) -> bool {
        let gl = &self.context.gl_context;
        self.context.make_current();
        if !unsafe { self.context.bind_ahardwarebuffer(hardware_buffer, self.surface_texture) } {
            return false;
        }
        self.draw_single(gl);
        true
    }

    #[cfg(target_os = "android")]
    pub fn render_video(
        &self,
        mut surface: DecodedVideoSurface,
        release: impl FnOnce(Option<OwnedFd>) -> bool,
    ) -> bool {
        self.context.make_current();
        let mut cache = self.video_cache.borrow_mut();
        if let Some(invalidations) = self.video_invalidations.get() {
            cache.begin_frame(&self.context, invalidations);
        }
        let Some(texture) = self.prepare_surface(&mut cache, &mut surface, video_cache_capacity(1)) else {
            return false;
        };
        drop(cache);

        let gl = &self.context.gl_context;
        // Rebind after the producer wait so the texture sees the latest buffer contents.
        unsafe {
            ck!(gl.active_texture(gl::TEXTURE0));
            ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(texture)));
        }
        self.draw_single(gl);
        if !release(self.context.create_completion_native_fence_fd()) {
            self.defer_video_release();
        }
        true
    }

    fn draw_single(&self, gl: &gl::Context) {
        unsafe {
            let program = self.program.get_or_init(|| {
                let mut frag_lines: Vec<&str> = include_str!("../resources/staging_fragment.glsl")
                    .lines()
                    .collect();
                if self.fix_limited_range {
                    frag_lines.insert(1, "#line 0 1\n#define FIX_LIMITED_RANGE");
                }
                if self.high_precision {
                    frag_lines.insert(1, "#define STAGING_HDR");
                } else if self.sdr10 {
                    frag_lines.insert(1, "#define STAGING_SDR10");
                }
                let fragment_source = frag_lines.join("\n");
                let program = create_program(
                    gl,
                    include_str!("../resources/staging_vertex.glsl"),
                    &fragment_source,
                );
                StagingProgram {
                    program,
                    view_idx_uloc: ck!(gl.get_uniform_location(program, "view_idx")).unwrap(),
                }
            });
            ck!(gl.use_program(Some(program.program)));
            ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
            ck!(gl.disable(gl::SCISSOR_TEST));
            ck!(gl.disable(gl::DEPTH_TEST));
            ck!(gl.disable(gl::STENCIL_TEST));
            ck!(gl.disable(gl::BLEND));
            ck!(gl.depth_mask(false));
            ck!(gl.bind_sampler(0, None));

            let mut timers = self.gpu_timers.borrow_mut();
            let mut timer = timers.as_mut().map(|timers| &mut timers[0]);
            let query_active = timer.as_mut().is_some_and(|timer| timer.begin(false));
            for (i, framebuffer) in self.framebuffers.iter().enumerate() {
                ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(*framebuffer)));
                ck!(gl.invalidate_framebuffer(gl::DRAW_FRAMEBUFFER, &[gl::COLOR_ATTACHMENT0]));
                ck!(gl.uniform_1_i32(Some(&program.view_idx_uloc), i as i32));
                ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
            }
            ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, None));
            if query_active {
                timer.as_ref().unwrap().end();
            }
        }
    }
}

impl Drop for StagingRenderer {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            if let Some(program) = self.program.get() {
                ck!(gl.delete_program(program.program));
            }
            #[cfg(feature = "slice-stream-gpl")]
            if let Some(slice_prog) = self.slice_program.get() {
                ck!(gl.delete_program(slice_prog.program));
            }
            self.gpu_timers.get_mut().take();
            ck!(gl.delete_texture(self.surface_texture));
            #[cfg(target_os = "android")]
            self.video_cache.get_mut().clear(&self.context);
            #[cfg(all(feature = "slice-stream-gpl", not(target_os = "android")))]
            if let Some(textures) = self.slice_textures.get() {
                for &texture in textures {
                    ck!(gl.delete_texture(texture));
                }
            }
            for framebuffer in &self.framebuffers {
                ck!(gl.delete_framebuffer(*framebuffer));
            }
        }
    }
}
