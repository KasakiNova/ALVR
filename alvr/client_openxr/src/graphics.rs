use alvr_common::glam::UVec2;
use alvr_graphics::GraphicsContext;
use alvr_session::ClientsidePostProcessingConfig;
use openxr as xr;
use xr::sys::Handle as _;
use std::ptr;

#[allow(unused)]
pub fn session_create_info(ctx: &GraphicsContext) -> xr::opengles::SessionCreateInfo {
    #[cfg(target_os = "android")]
    {
        xr::opengles::SessionCreateInfo::Android {
            display: ctx.egl_display.as_ptr(),
            config: ctx.egl_config.as_ptr(),
            context: ctx.egl_context.as_ptr(),
        }
    }
    #[cfg(not(target_os = "android"))]
    unimplemented!()
}

pub fn swapchain_format(
    gfx_ctx: &GraphicsContext,
    session: &xr::Session<xr::OpenGlEs>,
    enable_hdr: bool,
) -> u32 {
    gfx_ctx.make_current();

    let formats = session.enumerate_swapchain_formats().unwrap();
    let selected = alvr_graphics::choose_swapchain_format(&formats, enable_hdr);
    alvr_common::info!(
        "[stream-color] swapchain_formats={formats:#x?} hdr={enable_hdr} selected={selected:#x}"
    );
    selected
}

fn color_space_preference(hdr: bool) -> [xr::ColorSpaceFB; 4] {
    use xr::ColorSpaceFB as Cs;
    if hdr {
        [Cs::REC2020, Cs::P3, Cs::QUEST, Cs::REC709]
    } else {
        [Cs::REC709, Cs::P3, Cs::QUEST, Cs::REC2020]
    }
}

fn supported_color_spaces(
    supported: &[xr::ColorSpaceFB],
    hdr: bool,
) -> impl Iterator<Item = xr::ColorSpaceFB> + '_ {
    color_space_preference(hdr)
        .into_iter()
        .filter(move |space| supported.contains(space))
}

pub(crate) fn set_session_color_space(
    session: &xr::Session<xr::OpenGlEs>,
    supported: &[xr::ColorSpaceFB],
    hdr: bool,
    phase: &str,
) -> Option<xr::ColorSpaceFB> {
    let requested = color_space_preference(hdr)[0];
    let actual = supported_color_spaces(supported, hdr).find(|&space| {
        session.set_color_space(space).inspect_err(|err| {
            alvr_common::warn!("[stream-color] setting {space:?} failed: {err:?}");
        }).is_ok()
    });
    alvr_common::info!("[stream-color] phase={phase} requested={requested:?} actual={actual:?}");
    actual
}

#[test]
fn hdr_and_sdr_choose_supported_gamut_independently_on_reconnect() {
    use xr::ColorSpaceFB as Cs;
    let supported = [Cs::QUEST, Cs::REC709, Cs::REC2020, Cs::P3];
    assert_eq!(
        [false, true, false].map(|hdr| supported_color_spaces(&supported, hdr).next()),
        [Some(Cs::REC709), Some(Cs::REC2020), Some(Cs::REC709)],
    );
    let fallback = [Cs::REC709, Cs::QUEST, Cs::P3];
    assert_eq!(
        supported_color_spaces(&fallback, true).collect::<Vec<_>>(),
        [Cs::P3, Cs::QUEST, Cs::REC709],
    );
    assert_eq!(supported_color_spaces(&[Cs::UNMANAGED], true).next(), None);
}

pub fn create_swapchain(
    session: &xr::Session<xr::OpenGlEs>,
    gfx_ctx: &GraphicsContext,
    resolution: UVec2,
    format: u32,
    foveation: Option<&xr::FoveationProfileFB>,
) -> (xr::Swapchain<xr::OpenGlEs>, bool) {
    gfx_ctx.make_current();

    let swapchain_info = xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format,
        sample_count: 1,
        width: resolution.x,
        height: resolution.y,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };
    let exts = session.instance().exts();
    if let (Some(profile), Some(update)) = (foveation, &exts.fb_swapchain_update_state)
        && exts.fb_foveation.is_some()
    {
        let foveation_info = xr::sys::SwapchainCreateInfoFoveationFB {
            ty: xr::sys::SwapchainCreateInfoFoveationFB::TYPE,
            next: ptr::null_mut(),
            flags: xr::sys::SwapchainCreateFoveationFlagsFB::EMPTY,
        };
        let create_info = xr::sys::SwapchainCreateInfo {
            ty: xr::sys::SwapchainCreateInfo::TYPE,
            next: ptr::from_ref(&foveation_info).cast(),
            create_flags: swapchain_info.create_flags,
            usage_flags: swapchain_info.usage_flags,
            format: i64::from(swapchain_info.format),
            sample_count: swapchain_info.sample_count,
            width: swapchain_info.width,
            height: swapchain_info.height,
            face_count: swapchain_info.face_count,
            array_size: swapchain_info.array_size,
            mip_count: swapchain_info.mip_count,
        };
        let mut handle = xr::sys::Swapchain::NULL;
        let result = unsafe {
            (session.instance().fp().create_swapchain)(session.as_raw(), &create_info, &mut handle)
        };
        if result.into_raw() >= 0 {
            let swapchain = unsafe { xr::Swapchain::from_raw(session.clone(), handle) };
            let state = xr::sys::SwapchainStateFoveationFB {
                ty: xr::sys::SwapchainStateFoveationFB::TYPE,
                next: ptr::null_mut(),
                flags: xr::sys::SwapchainStateFoveationFlagsFB::EMPTY,
                profile: profile.as_raw(),
            };
            let update_result = unsafe {
                (update.update_swapchain)(swapchain.as_raw(), ptr::from_ref(&state).cast())
            };
            if update_result.into_raw() >= 0 {
                return (swapchain, true);
            }
            alvr_common::warn!("OpenXR swapchain foveation update failed: {update_result:?}");
        } else {
            alvr_common::warn!("OpenXR foveated swapchain creation failed: {result:?}");
        }
    }

    (session.create_swapchain(&swapchain_info).unwrap(), false)
}

pub struct ProjectionLayerAlphaConfig {
    pub premultiplied: bool,
}

// This is needed to work around lifetime limitations. Deref cannot be implemented because there are
// nested references, and in a way or the other I would get `cannot return reference to temporary
// value`
pub struct ProjectionLayerBuilder<'a> {
    reference_space: &'a xr::Space,
    layers: [xr::CompositionLayerProjectionView<'a, xr::OpenGlEs>; 2],
    alpha: Option<ProjectionLayerAlphaConfig>,
    composition_layer_settings: Option<xr::sys::CompositionLayerSettingsFB>,
}

impl<'a> ProjectionLayerBuilder<'a> {
    pub fn new(
        reference_space: &'a xr::Space,
        layers: [xr::CompositionLayerProjectionView<'a, xr::OpenGlEs>; 2],
        alpha: Option<ProjectionLayerAlphaConfig>,
        clientside_post_processing_config: Option<ClientsidePostProcessingConfig>,
    ) -> Self {
        let composition_layer_settings = clientside_post_processing_config
            .map(|post_processing| {
                xr::CompositionLayerSettingsFlagsFB::from_raw(
                    (post_processing.sharpening as u64) | (post_processing.super_sampling as u64),
                )
            })
            .filter(|&flags| flags != xr::CompositionLayerSettingsFlagsFB::EMPTY)
            .map(|flags| xr::sys::CompositionLayerSettingsFB {
                ty: xr::StructureType::COMPOSITION_LAYER_SETTINGS_FB,
                next: std::ptr::null(),
                layer_flags: flags,
            });
        Self {
            reference_space,
            layers,
            alpha,
            composition_layer_settings,
        }
    }

    pub fn build(&self) -> xr::CompositionLayerProjection<'_, xr::OpenGlEs> {
        let mut flags = xr::CompositionLayerFlags::EMPTY;

        if let Some(alpha) = &self.alpha {
            flags |= xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA;

            if !alpha.premultiplied {
                flags |= xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA;
            }
        }

        let layer = xr::CompositionLayerProjection::new()
            .layer_flags(flags)
            .space(self.reference_space)
            .views(&self.layers);

        if let Some(composition_layer_settings) = self.composition_layer_settings.as_ref() {
            unsafe {
                xr::CompositionLayerProjection::from_raw(xr::sys::CompositionLayerProjection {
                    next: ptr::from_ref(composition_layer_settings).cast(),
                    ..layer.into_raw()
                })
            }
        } else {
            layer
        }
    }
}
