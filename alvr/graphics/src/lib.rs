mod lobby;
#[cfg(all(feature = "slice-stream-gpl", any(target_os = "android", test)))]
mod slice_import_cache;
mod staging;
mod stream;

pub use lobby::*;
#[cfg(feature = "slice-stream-gpl")]
pub use staging::{DecodedSliceSurface, SliceCompletion, effective_slice_fix_limited_range};
#[cfg(all(feature = "slice-stream-gpl", target_os = "android"))]
pub use slice_import_cache::{
    BufferKey, SliceBufferInvalidations, SliceImportMetrics, ahb_get_id_available, hardware_buffer_key,
};
#[cfg(all(feature = "slice-stream-gpl", target_os = "android"))]
pub use staging::SliceAcquireMetrics;
pub use stream::*;

use alvr_common::{
    DeviceMotion, Fov, Pose,
    glam::{Mat4, UVec2, Vec4},
};
use glow::{self as gl, HasContext};
use khronos_egl as egl;
use std::{ffi::c_void, ptr};
#[cfg(target_os = "android")]
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd};
use wgpu::{
    Device, Extent3d, Instance, Queue, Texture, TextureDescriptor, TextureDimension, TextureFormat,
    TextureUsages, TextureView,
};

pub const SDR_FORMAT: TextureFormat = TextureFormat::Rgba8Unorm;
pub const SDR_FORMAT_GL: u32 = gl::RGBA8;
pub const GL_TEXTURE_EXTERNAL_OES: u32 = 0x8D65;
pub const MAX_IMMEDIATE_SIZE: u32 = 128;

type CreateImageFn = unsafe extern "C" fn(
    egl::EGLDisplay,
    egl::EGLContext,
    egl::Enum,
    egl::EGLClientBuffer,
    *const egl::Int,
) -> egl::EGLImage;
type DestroyImageFn = unsafe extern "C" fn(egl::EGLDisplay, egl::EGLImage) -> egl::Boolean;
type GetNativeClientBufferFn = unsafe extern "C" fn(*const c_void) -> egl::EGLClientBuffer;
type ImageTargetTexture2DFn = unsafe extern "C" fn(egl::Enum, egl::EGLImage);
type GetErrorFn = unsafe extern "C" fn() -> egl::Int;

#[cfg(target_os = "android")]
const EGL_SYNC_NATIVE_FENCE_ANDROID: egl::Enum = 0x3144;
#[cfg(target_os = "android")]
const EGL_SYNC_NATIVE_FENCE_FD_ANDROID: egl::Int = 0x3145;

#[cfg(target_os = "android")]
struct NativeFenceSync {
    create: unsafe extern "system" fn(egl::EGLDisplay, egl::Enum, *const egl::Int) -> egl::EGLSync,
    destroy: unsafe extern "system" fn(egl::EGLDisplay, egl::EGLSync) -> egl::Boolean,
    wait: unsafe extern "system" fn(egl::EGLDisplay, egl::EGLSync, egl::Int) -> egl::Int,
    dup_fd: unsafe extern "system" fn(egl::EGLDisplay, egl::EGLSync) -> egl::Int,
}

pub struct HandData {
    pub grip_motion: Option<DeviceMotion>,
    pub detached_grip_motion: Option<DeviceMotion>,
    pub skeleton_joints: Option<[Pose; 26]>,
}

pub fn check_error(gl: &gl::Context, message_context: &str) {
    let err = unsafe { gl.get_error() };
    if err != glow::NO_ERROR {
        alvr_common::error!("gl error {message_context} -> {err}");
        std::process::abort();
    }
}

macro_rules! ck {
    ($gl_ctx:ident.$($gl_cmd:tt)*) => {{
        let res = $gl_ctx.$($gl_cmd)*;

        #[cfg(debug_assertions)]
        crate::check_error(&$gl_ctx, &format!("{}:{}: {}", file!(), line!(), stringify!($($gl_cmd)*)));

        res
    }};
}
pub(crate) use ck;

fn projection_from_fov(fov: Fov) -> Mat4 {
    const NEAR: f32 = 0.1;

    let tanl = f32::tan(fov.left);
    let tanr = f32::tan(fov.right);
    let tanu = f32::tan(fov.up);
    let tand = f32::tan(fov.down);
    let a = 2.0 / (tanr - tanl);
    let b = 2.0 / (tanu - tand);
    let c = (tanr + tanl) / (tanr - tanl);
    let d = (tanu + tand) / (tanu - tand);

    // note: for wgpu compatibility, the b and d components should be flipped. Maybe a bug in the
    // viewport handling in wgpu?
    Mat4::from_cols(
        Vec4::new(a, 0.0, c, 0.0),
        Vec4::new(0.0, -b, -d, 0.0),
        Vec4::new(0.0, 0.0, -1.0, -NEAR),
        Vec4::new(0.0, 0.0, -1.0, 0.0),
    )
    .transpose()
}

pub fn choose_swapchain_format(supported_formats: &[u32], enable_hdr: bool) -> u32 {
    // Priority-sorted list of swapchain formats we'll accept--
    let mut app_supported_swapchain_formats = vec![gl::SRGB8_ALPHA8, gl::RGBA8];

    // float16 is required for HDR output. However, float16 swapchains
    // have a high perf cost, so only use these if HDR is enabled.
    if enable_hdr {
        app_supported_swapchain_formats.insert(0, gl::RGBA16F);
    }

    for format in app_supported_swapchain_formats {
        if supported_formats.contains(&format) {
            return format;
        }
    }

    // If we can't enumerate, default to a required format
    gl::RGBA8
}

pub fn gl_format_to_wgpu(format: u32) -> TextureFormat {
    match format {
        gl::SRGB8_ALPHA8 => TextureFormat::Rgba8UnormSrgb,
        gl::RGBA8 => TextureFormat::Rgba8Unorm,
        gl::RGBA16F => TextureFormat::Rgba16Float,
        gl::RGB10_A2 => TextureFormat::Rgb10a2Unorm,
        _ => panic!("Unsupported GL format: {format}"),
    }
}

pub fn create_texture(device: &Device, resolution: UVec2, format: TextureFormat) -> Texture {
    device.create_texture(&TextureDescriptor {
        label: None,
        size: Extent3d {
            width: resolution.x,
            height: resolution.y,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: TextureDimension::D2,
        format,
        usage: TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn create_texture_from_gles(
    device: &Device,
    texture: u32,
    resolution: UVec2,
    format: TextureFormat,
) -> Texture {
    use std::num::NonZeroU32;
    use wgpu::{
        TextureUses,
        hal::{self, MemoryFlags, api},
    };

    let size = Extent3d {
        width: resolution.x,
        height: resolution.y,
        depth_or_array_layers: 1,
    };

    unsafe {
        let hal_device = device.as_hal::<hal::api::Gles>();
        let hal_texture = hal_device.unwrap().texture_from_raw(
            NonZeroU32::new(texture).unwrap(),
            &hal::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUses::COLOR_TARGET,
                memory_flags: MemoryFlags::empty(),
                view_formats: vec![],
            },
            Some(Box::new(|| ())),
        );

        device.create_texture_from_hal::<api::Gles>(
            hal_texture,
            &TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format,
                usage: TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        )
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn create_texture_from_gles(_: &Device, _: u32, _: UVec2, _: TextureFormat) -> Texture {
    unimplemented!()
}

// This is used to convert OpenXR swapchains to wgpu
pub fn create_gl_swapchain(
    device: &Device,
    gl_textures: &[u32],
    resolution: UVec2,
    format: TextureFormat,
) -> Vec<TextureView> {
    gl_textures
        .iter()
        .map(|gl_tex| {
            create_texture_from_gles(device, *gl_tex, resolution, format)
                .create_view(&Default::default())
        })
        .collect()
}

pub struct GraphicsContext {
    _instance: Instance,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    adapter: wgpu::Adapter,

    device: Device,
    queue: Queue,
    pub egl_display: egl::Display,
    pub egl_config: egl::Config,
    pub egl_context: egl::Context,
    pub gl_context: gl::Context,

    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    dummy_surface: egl::Surface,

    create_image: Option<CreateImageFn>,
    destroy_image: Option<DestroyImageFn>,
    get_native_client_buffer: Option<GetNativeClientBufferFn>,
    image_target_texture_2d: Option<ImageTargetTexture2DFn>,
    get_error: Option<GetErrorFn>,
    #[cfg(target_os = "android")]
    native_fence_sync: Option<NativeFenceSync>,
}

impl GraphicsContext {
    #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
    pub fn new_gl() -> Self {
        use std::mem;
        use wgpu::{
            Backends, DeviceDescriptor, Features, InstanceDescriptor, InstanceFlags, Limits,
            MemoryHints, Trace, hal::api,
        };

        const CREATE_IMAGE_FN_STR: &str = "eglCreateImageKHR";
        const DESTROY_IMAGE_FN_STR: &str = "eglDestroyImageKHR";
        const GET_NATIVE_CLIENT_BUFFER_FN_STR: &str = "eglGetNativeClientBufferANDROID";
        const IMAGE_TARGET_TEXTURE_2D_FN_STR: &str = "glEGLImageTargetTexture2DOES";

        let flags = if cfg!(debug_assertions) {
            InstanceFlags::DEBUG | InstanceFlags::VALIDATION
        } else {
            InstanceFlags::empty()
        };

        let instance = Instance::new(InstanceDescriptor {
            backends: Backends::GL,
            flags,
            memory_budget_thresholds: Default::default(),
            backend_options: Default::default(),
            display: Default::default(),
        });

        let adapter = pollster::block_on(instance.enumerate_adapters(Backends::GL)).remove(0);
        let (device, queue) = pollster::block_on(adapter.request_device(&DeviceDescriptor {
            label: None,
            required_features: Features::IMMEDIATES,
            required_limits: Limits {
                max_immediate_size: MAX_IMMEDIATE_SIZE,
                ..adapter.limits()
            },
            experimental_features: unsafe { wgpu::ExperimentalFeatures::enabled() }, // Vulkan Video, might need this???
            memory_hints: MemoryHints::Performance,
            trace: Trace::Off,
        }))
        .unwrap();

        let raw_instance = unsafe { instance.as_hal::<api::Gles>() }.unwrap();

        let egl_display = raw_instance.raw_display();
        let egl_config = raw_instance.egl_config();

        #[cfg(target_os = "android")]
        let native_fence_sync;
        let (
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
            get_error,
        ) = unsafe {
            let raw_adapter = adapter.as_hal::<api::Gles>().unwrap();
            let adapter_context = raw_adapter.adapter_context();
            let egl_instance = adapter_context.egl_instance().unwrap();

            let egl_context = egl::Context::from_ptr(adapter_context.raw_context());

            const PBUFFER_ATTRIBS: [i32; 5] = [egl::WIDTH, 16, egl::HEIGHT, 16, egl::NONE];
            let dummy_surface = egl_instance
                .create_pbuffer_surface(egl_display, egl_config, &PBUFFER_ATTRIBS)
                .unwrap();

            egl_instance
                .make_current(
                    egl_display,
                    Some(dummy_surface),
                    Some(dummy_surface),
                    Some(egl_context),
                )
                .unwrap();

            let gl_context = gl::Context::from_loader_function(|fn_name| {
                egl_instance
                    .get_proc_address(fn_name)
                    .map_or(ptr::null(), |f| f as *const c_void)
            });

            let get_fn_ptr = |fn_name| {
                let function = egl_instance.get_proc_address(fn_name);
                if function.is_none() {
                    alvr_common::error!("Missing EGL/GL entrypoint {fn_name}");
                }
                function
            };
            let create_image = get_fn_ptr(CREATE_IMAGE_FN_STR)
                .map(|f| mem::transmute::<_, CreateImageFn>(f));
            let destroy_image = get_fn_ptr(DESTROY_IMAGE_FN_STR)
                .map(|f| mem::transmute::<_, DestroyImageFn>(f));
            let get_native_client_buffer = get_fn_ptr(GET_NATIVE_CLIENT_BUFFER_FN_STR)
                .map(|f| mem::transmute::<_, GetNativeClientBufferFn>(f));
            let image_target_texture_2d = get_fn_ptr(IMAGE_TARGET_TEXTURE_2D_FN_STR)
                .map(|f| mem::transmute::<_, ImageTargetTexture2DFn>(f));
            let get_error = get_fn_ptr("eglGetError").map(|f| mem::transmute::<_, GetErrorFn>(f));

            #[cfg(target_os = "android")]
            {
                native_fence_sync = (|| {
                    let extensions = egl_instance.query_string(Some(egl_display), egl::EXTENSIONS).ok()?;
                    let required = [
                        b"EGL_KHR_fence_sync".as_slice(),
                        b"EGL_KHR_wait_sync",
                        b"EGL_ANDROID_native_fence_sync",
                    ];
                    if !required.iter().all(|name| {
                        extensions.to_bytes().split(|&b| b == b' ').any(|ext| ext == *name)
                    }) || !gl_context.supported_extensions().contains("GL_OES_EGL_sync")
                    {
                        return None;
                    }
                    Some(NativeFenceSync {
                        create: mem::transmute::<_, _>(get_fn_ptr("eglCreateSyncKHR")?),
                        destroy: mem::transmute::<_, _>(get_fn_ptr("eglDestroySyncKHR")?),
                        wait: mem::transmute::<_, _>(get_fn_ptr("eglWaitSyncKHR")?),
                        dup_fd: mem::transmute::<_, _>(get_fn_ptr("eglDupNativeFenceFDANDROID")?),
                    })
                })();
            }

            (
                egl_context,
                gl_context,
                dummy_surface,
                create_image,
                destroy_image,
                get_native_client_buffer,
                image_target_texture_2d,
                get_error,
            )
        };

        Self {
            _instance: instance,
            adapter,
            device,
            queue,
            egl_display,
            egl_config,
            egl_context,
            gl_context,
            dummy_surface,
            create_image,
            destroy_image,
            get_native_client_buffer,
            image_target_texture_2d,
            get_error,
            #[cfg(target_os = "android")]
            native_fence_sync,
        }
    }

    #[cfg(any(windows, target_os = "macos", target_os = "ios"))]
    pub fn new_gl() -> Self {
        unimplemented!()
    }

    pub fn make_current(&self) {
        #[cfg(not(any(windows, target_os = "macos", target_os = "ios")))]
        unsafe {
            let raw_adapter = self.adapter.as_hal::<wgpu::hal::api::Gles>().unwrap();
            let egl_instance = raw_adapter.adapter_context().egl_instance().unwrap();

            egl_instance
                .make_current(
                    self.egl_display,
                    Some(self.dummy_surface),
                    Some(self.dummy_surface),
                    Some(self.egl_context),
                )
                .unwrap();
        };
    }

    pub fn supports_native_fence_sync(&self) -> bool {
        #[cfg(target_os = "android")]
        {
            self.native_fence_sync.is_some()
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }

    /// Queue a server wait in this context, which must be current.
    #[cfg(target_os = "android")]
    pub fn wait_native_fence_fd(&self, fd: OwnedFd) -> Result<(), &'static str> {
        let api = self.native_fence_sync.as_ref().ok_or("native fence sync unavailable")?;
        let display = self.egl_display.as_ptr();
        // EGL_ANDROID_native_fence_sync transfers the FD at the call boundary.
        let attrs = [EGL_SYNC_NATIVE_FENCE_FD_ANDROID, fd.into_raw_fd(), egl::NONE];
        let sync = unsafe { (api.create)(display, EGL_SYNC_NATIVE_FENCE_ANDROID, attrs.as_ptr()) };
        if sync.is_null() {
            return Err("eglCreateSyncKHR(acquire)");
        }
        let waited = unsafe { (api.wait)(display, sync, 0) } != egl::FALSE as egl::Int;
        let destroyed = unsafe { (api.destroy)(display, sync) } != egl::FALSE;
        if !waited {
            return Err("eglWaitSyncKHR");
        }
        if !destroyed {
            return Err("eglDestroySyncKHR(acquire)");
        }
        Ok(())
    }

    /// Export a fence covering preceding commands in this context, which must be current.
    #[cfg(target_os = "android")]
    pub fn create_completion_native_fence_fd(&self) -> Option<OwnedFd> {
        let api = self.native_fence_sync.as_ref()?;
        let display = self.egl_display.as_ptr();
        let sync = unsafe { (api.create)(display, EGL_SYNC_NATIVE_FENCE_ANDROID, &egl::NONE) };
        if sync.is_null() {
            return None;
        }
        // The native fence FD is not created until the first flush after fence insertion.
        unsafe { self.gl_context.flush() };
        let raw_fd = unsafe { (api.dup_fd)(display, sync) };
        let fd = (raw_fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(raw_fd) });
        if unsafe { (api.destroy)(display, sync) } == egl::FALSE {
            return None;
        }
        fd
    }

    fn log_egl_import_error(&self, operation: &str) {
        if let Some(get_error) = self.get_error {
            let error = unsafe { get_error() };
            alvr_common::error!("{operation} failed: EGL error 0x{error:x}");
        } else {
            alvr_common::error!("{operation} failed (eglGetError unavailable)");
        }
    }

    /// # Safety
    /// `buffer` must be a valid AHardwareBuffer and `texture` a valid GL texture.
    pub(crate) unsafe fn bind_ahardwarebuffer(
        &self,
        buffer: *const c_void,
        texture: gl::Texture,
    ) -> bool {
        let Some(image) = (unsafe { self.import_ahardwarebuffer(buffer, texture) }) else {
            return false;
        };
        // The GL texture retains its EGLImage sibling after the EGL image handle is destroyed.
        unsafe { self.destroy_ahardwarebuffer_image(image) }
    }

    /// # Safety
    /// `buffer` and `texture` must be live, and this context must be current.
    unsafe fn import_ahardwarebuffer(
        &self,
        buffer: *const c_void,
        texture: gl::Texture,
    ) -> Option<egl::EGLImage> {
        const EGL_NATIVE_BUFFER_ANDROID: u32 = 0x3140;
        self.destroy_image?;

        let (
            Some(get_native_client_buffer),
            Some(create_image),
            Some(image_target_texture_2d),
        ) = (
            self.get_native_client_buffer,
            self.create_image,
            self.image_target_texture_2d,
        )
        else {
            return None;
        };
        if buffer.is_null() {
            return None;
        }

        let client_buffer = unsafe { get_native_client_buffer(buffer) };
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "get_native_client_buffer");
        if client_buffer.is_null() {
            alvr_common::error!("eglGetNativeClientBufferANDROID returned null");
            return None;
        }
        let image = unsafe {
            create_image(
                self.egl_display.as_ptr(),
                egl::NO_CONTEXT,
                EGL_NATIVE_BUFFER_ANDROID,
                client_buffer,
                ptr::null(),
            )
        };
        if image.is_null() {
            self.log_egl_import_error("eglCreateImageKHR");
            return None;
        }
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "create_image");

        unsafe {
            self.gl_context.active_texture(gl::TEXTURE0);
            self.gl_context
                .bind_texture(GL_TEXTURE_EXTERNAL_OES, Some(texture));
            image_target_texture_2d(GL_TEXTURE_EXTERNAL_OES, image);
        }
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "image_target_texture_2d");

        Some(image)
    }

    unsafe fn destroy_ahardwarebuffer_image(&self, image: egl::EGLImage) -> bool {
        if unsafe { self.destroy_image.unwrap()(self.egl_display.as_ptr(), image) } == egl::FALSE {
            self.log_egl_import_error("eglDestroyImageKHR");
            return false;
        }
        #[cfg(debug_assertions)]
        check_error(&self.gl_context, "destroy_image");
        true
    }

    /// # Safety
    /// `buffer` must be a valid AHardwareBuffer and `texture` a valid GL texture.
    pub unsafe fn render_ahardwarebuffer_using_texture(
        &self,
        buffer: *const c_void,
        texture: gl::Texture,
        render_cb: impl FnOnce(),
    ) -> bool {
        if !unsafe { self.bind_ahardwarebuffer(buffer, texture) } {
            return false;
        }
        render_cb();
        true
    }
}

#[cfg(not(windows))]
impl Default for GraphicsContext {
    fn default() -> Self {
        Self::new_gl()
    }
}
