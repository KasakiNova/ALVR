use openxr::{
    self as xr, raw,
    sys::{self, Handle},
};
use std::ptr;

pub struct BodyTrackerFB {
    handle: sys::BodyTrackerFB,
    ext_fns: raw::BodyTrackingFB,
}

impl BodyTrackerFB {
    pub fn new<G>(
        session: &xr::Session<G>,
        system: xr::SystemId,
        body_joint_set: xr::BodyJointSetFB,
        prefer_high_fidelity: bool,
    ) -> xr::Result<Self> {
        let exts = session.instance().exts();
        let ext_fns = exts
            .fb_body_tracking
            .ok_or(sys::Result::ERROR_EXTENSION_NOT_PRESENT)?;
        let fidelity_ext_fns = exts.meta_body_tracking_fidelity;

        let mut handle = sys::BodyTrackerFB::NULL;
        let info = sys::BodyTrackerCreateInfoFB {
            ty: sys::BodyTrackerCreateInfoFB::TYPE,
            next: ptr::null(),
            body_joint_set,
        };
        let supports_body_tracking_fidelity = if fidelity_ext_fns.is_some() {
            super::get_props(
                session,
                system,
                sys::SystemPropertiesBodyTrackingFidelityMETA {
                    ty: sys::SystemPropertiesBodyTrackingFidelityMETA::TYPE,
                    next: ptr::null_mut(),
                    supports_body_tracking_fidelity: sys::FALSE,
                },
            )?
            .supports_body_tracking_fidelity
                == sys::TRUE
        } else {
            false
        };
        let preferred_fidelity_mode = if prefer_high_fidelity {
            sys::BodyTrackingFidelityMETA::HIGH
        } else {
            sys::BodyTrackingFidelityMETA::LOW
        };
        unsafe {
            super::xr_res((ext_fns.create_body_tracker)(
                session.as_raw(),
                &info,
                &mut handle,
            ))?;

            if supports_body_tracking_fidelity && let Some(fidelity_ext_fns) = fidelity_ext_fns {
                super::xr_res((fidelity_ext_fns.request_body_tracking_fidelity)(
                    handle,
                    preferred_fidelity_mode,
                ))
                .ok(); // This is very unlikely to fail as the void falls back to Low on an invalid call.
            }
        };

        Ok(Self { handle, ext_fns })
    }

    pub fn locate_body_joints(
        &self,
        time: xr::Time,
        reference_space: &xr::Space,
        joint_count: usize,
    ) -> xr::Result<Option<Vec<xr::BodyJointLocationFB>>> {
        let locate_info = sys::BodyJointsLocateInfoFB {
            ty: sys::BodyJointsLocateInfoFB::TYPE,
            next: ptr::null(),
            base_space: reference_space.as_raw(),
            time,
        };
        let mut locations: Vec<sys::BodyJointLocationFB> = Vec::with_capacity(joint_count);
        let mut location_info = sys::BodyJointLocationsFB {
            ty: sys::BodyJointLocationsFB::TYPE,
            next: ptr::null_mut(),
            is_active: sys::FALSE,
            confidence: 0.0,
            joint_count: joint_count as u32,
            joint_locations: locations.as_mut_ptr(),
            skeleton_changed_count: 0,
            time: xr::Time::from_nanos(0),
        };
        unsafe {
            super::xr_res((self.ext_fns.locate_body_joints)(
                self.handle,
                &locate_info,
                &mut location_info,
            ))?;

            Ok(if location_info.is_active.into() {
                locations.set_len(joint_count);

                Some(locations)
            } else {
                None
            })
        }
    }
}

impl Drop for BodyTrackerFB {
    fn drop(&mut self) {
        unsafe {
            (self.ext_fns.destroy_body_tracker)(self.handle);
        }
    }
}
