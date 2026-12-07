use super::{GraphicsContext, ck};
use crate::GL_TEXTURE_EXTERNAL_OES;
use alvr_common::glam::{IVec2, UVec2};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{
    BufferExtent, ColorStandard, CropRect, EyeHalf, SliceEyeTarget, SliceStreamConfig,
    bt601_to_bt709_matrix, compute_slice_uv_params, uv_math::identity_color_matrix,
};
use glow::{self as gl, HasContext};
use std::{ffi::c_void, rc::Rc};

#[cfg(feature = "slice-stream-gpl")]
#[derive(Clone, Copy, Debug)]
pub struct DecodedSliceSurface {
    pub slice_id: u8,
    pub hardware_buffer: *mut c_void,
    pub buffer_extent: BufferExtent,
    pub crop_rect: CropRect,
    pub color_standard: ColorStandard,
}

#[cfg(feature = "slice-stream-gpl")]
struct StagingSliceProgram {
    program: gl::Program,
    dst_rect_norm_uloc: gl::UniformLocation,
    uv_offset_uloc: gl::UniformLocation,
    uv_scale_uloc: gl::UniformLocation,
    uv_min_uloc: gl::UniformLocation,
    uv_max_uloc: gl::UniformLocation,
    dst_size_px_uloc: gl::UniformLocation,
    overlap_band_px_uloc: gl::UniformLocation,
    feather_px_uloc: gl::UniformLocation,
    color_matrix_uloc: gl::UniformLocation,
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
    program: gl::Program,
    view_idx_uloc: gl::UniformLocation,
    surface_texture: gl::Texture,
    framebuffers: [gl::Framebuffer; 2],
    viewport_size: IVec2,
    #[cfg(feature = "slice-stream-gpl")]
    fix_limited_range: bool,
    #[cfg(feature = "slice-stream-gpl")]
    slice_program: Option<StagingSliceProgram>,
}

impl StagingRenderer {
    pub fn new(
        context: Rc<GraphicsContext>,
        staging_textures: [gl::Texture; 2],
        view_resolution: UVec2,
        fix_limited_range: bool,
    ) -> Self {
        let gl = &context.gl_context;
        context.make_current();

        // Add #defines into the shader after the first line
        let mut frag_lines: Vec<&str> = include_str!("../resources/staging_fragment.glsl")
            .lines()
            .collect();
        if fix_limited_range {
            frag_lines.insert(1, "#line 0 1\n#define FIX_LIMITED_RANGE");
        }
        let frag_str = frag_lines.join("\n");

        let program = create_program(
            gl,
            include_str!("../resources/staging_vertex.glsl"),
            frag_str.as_str(),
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

            let view_idx_uloc = ck!(gl.get_uniform_location(program, "view_idx")).unwrap();

            Self {
                context,
                program,
                surface_texture,
                view_idx_uloc,
                framebuffers: framebuffers.try_into().unwrap(),
                viewport_size: view_resolution.as_ivec2(),
                #[cfg(feature = "slice-stream-gpl")]
                fix_limited_range,
                #[cfg(feature = "slice-stream-gpl")]
                slice_program: None,
            }
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn enable_slice_rendering(&mut self) {
        if self.slice_program.is_some() {
            return;
        }

        let gl = &self.context.gl_context;
        self.context.make_current();

        let mut frag_lines: Vec<&str> = include_str!(
            "../../../alvr-modules/shaders/staging_slice_fragment.glsl"
        )
        .lines()
        .collect();
        if self.fix_limited_range {
            frag_lines.insert(1, "#line 0 1\n#define FIX_LIMITED_RANGE");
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

            self.slice_program = Some(StagingSliceProgram {
                program,
                dst_rect_norm_uloc,
                uv_offset_uloc,
                uv_scale_uloc,
                uv_min_uloc,
                uv_max_uloc,
                dst_size_px_uloc,
                overlap_band_px_uloc,
                feather_px_uloc,
                color_matrix_uloc,
            });
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn render_slices(
        &self,
        slices: &[DecodedSliceSurface],
        config: &SliceStreamConfig,
        partial_carryover: bool,
    ) {
        let Some(slice_prog) = &self.slice_program else {
            return;
        };

        let gl = &self.context.gl_context;
        self.context.make_current();

        let eye_w = self.viewport_size.x.max(1) as u32;
        let eye_h = self.viewport_size.y.max(1) as u32;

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

        unsafe {
            ck!(gl.use_program(Some(slice_prog.program)));
            ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
            ck!(gl.disable(gl::STENCIL_TEST));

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

                for surface in slices {
                    if surface.hardware_buffer.is_null() {
                        continue;
                    }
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

                    let color_mat = if !config.color_space.is_hdr()
                        && surface.color_standard == ColorStandard::Bt601
                    {
                        bt601_to_bt709_matrix()
                    } else {
                        identity_color_matrix()
                    };
                    // Upload in GLSL column-major order with transpose = false for max driver safety.
                    let color_mat_col_major = [
                        color_mat[0][0],
                        color_mat[1][0],
                        color_mat[2][0],
                        color_mat[0][1],
                        color_mat[1][1],
                        color_mat[2][1],
                        color_mat[0][2],
                        color_mat[1][2],
                        color_mat[2][2],
                    ];

                    ck!(gl.enable(gl::SCISSOR_TEST));
                    ck!(gl.scissor(dst_x as i32, dst_y as i32, dst_w as i32, dst_h as i32));

                    self.context.render_ahardwarebuffer_using_texture(
                        surface.hardware_buffer,
                        self.surface_texture,
                        || {
                            ck!(gl.active_texture(gl::TEXTURE0));
                            ck!(gl.bind_texture(
                                GL_TEXTURE_EXTERNAL_OES,
                                Some(self.surface_texture),
                            ));
                            ck!(gl.bind_sampler(0, None));

                            ck!(gl.uniform_4_f32_slice(
                                Some(&slice_prog.dst_rect_norm_uloc),
                                &dst_rect_norm,
                            ));
                            ck!(gl.uniform_2_f32(
                                Some(&slice_prog.uv_offset_uloc),
                                uv_params.uv_offset[0],
                                uv_params.uv_offset[1],
                            ));
                            ck!(gl.uniform_2_f32(
                                Some(&slice_prog.uv_scale_uloc),
                                uv_params.uv_scale[0],
                                uv_params.uv_scale[1],
                            ));
                            ck!(gl.uniform_2_f32(
                                Some(&slice_prog.uv_min_uloc),
                                uv_params.uv_min[0],
                                uv_params.uv_min[1],
                            ));
                            ck!(gl.uniform_2_f32(
                                Some(&slice_prog.uv_max_uloc),
                                uv_params.uv_max[0],
                                uv_params.uv_max[1],
                            ));
                            ck!(gl.uniform_2_f32(
                                Some(&slice_prog.dst_size_px_uloc),
                                dst_w as f32,
                                dst_h as f32,
                            ));
                            ck!(gl.uniform_4_f32_slice(
                                Some(&slice_prog.overlap_band_px_uloc),
                                &overlap_band,
                            ));
                            ck!(gl.uniform_1_f32(
                                Some(&slice_prog.feather_px_uloc),
                                f32::from(config.feather_px),
                            ));
                            ck!(gl.uniform_matrix_3_f32_slice(
                                Some(&slice_prog.color_matrix_uloc),
                                false,
                                &color_mat_col_major,
                            ));

                            ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                        },
                    );
                }
            }

            ck!(gl.disable(gl::BLEND));
            ck!(gl.disable(gl::SCISSOR_TEST));
            ck!(gl.bind_framebuffer(gl::FRAMEBUFFER, None));
        }
    }

    #[allow(unused_variables)]
    pub fn render(&self, hardware_buffer: *mut c_void) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            self.context.render_ahardwarebuffer_using_texture(
                hardware_buffer,
                self.surface_texture,
                || {
                    ck!(gl.use_program(Some(self.program)));

                    ck!(gl.viewport(0, 0, self.viewport_size.x, self.viewport_size.y));
                    ck!(gl.disable(gl::SCISSOR_TEST));
                    ck!(gl.disable(gl::STENCIL_TEST));

                    for (i, framebuffer) in self.framebuffers.iter().enumerate() {
                        ck!(gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, Some(*framebuffer)));

                        ck!(gl.active_texture(gl::TEXTURE0));
                        ck!(gl.bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(self.surface_texture)));
                        ck!(gl.bind_sampler(0, None));
                        ck!(gl.uniform_1_i32(Some(&self.view_idx_uloc), i as i32));
                        ck!(gl.draw_arrays(gl::TRIANGLE_STRIP, 0, 4));
                    }
                },
            )
        };
    }
}

impl Drop for StagingRenderer {
    fn drop(&mut self) {
        let gl = &self.context.gl_context;
        self.context.make_current();

        unsafe {
            ck!(gl.delete_program(self.program));
            #[cfg(feature = "slice-stream-gpl")]
            if let Some(slice_prog) = &self.slice_program {
                ck!(gl.delete_program(slice_prog.program));
            }
            ck!(gl.delete_texture(self.surface_texture));
            for framebuffer in &self.framebuffers {
                ck!(gl.delete_framebuffer(*framebuffer));
            }
        }
    }
}
