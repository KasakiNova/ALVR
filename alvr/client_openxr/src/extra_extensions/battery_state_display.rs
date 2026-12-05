use super::xr_res;
use openxr::{self as xr, sys};
use std::{ffi::c_void, ptr};

pub const EXT_INTERACTION_PROFILE_BATTERY_STATE_DISPLAY_EXTENSION_NAME: &str =
    "XR_EXT_interaction_profile_battery_state_display";

// OpenXR extension #837 (XR_EXT_interaction_profile_battery_state_display), offset 0:
// 1000000000 + (837 - 1) * 1000 + 0 = 1000836000
const TYPE_BATTERY_STATE_DISPLAY_EXT_RAW: i32 = 1_000_836_000;

const BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT: u64 = 0x0000_0001;
const BATTERY_STATE_DISPLAY_STATE_CHARGING_BIT_EXT: u64 = 0x0000_0002;
const BATTERY_STATE_DISPLAY_STATE_PLUGGED_IN_BIT_EXT: u64 = 0x0000_0004;
const BATTERY_STATE_DISPLAY_STATE_NO_BATTERY_BIT_EXT: u64 = 0x0000_0008;

#[repr(C)]
struct BatteryStateDisplayEXT {
    ty: sys::StructureType,
    next: *mut c_void,
    state_flags: u64,
    battery_level: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerBatteryState {
    pub gauge_value: f32,
    pub is_plugged: bool,
}

fn decode_battery_state(state_flags: u64, battery_level: f32) -> Option<ControllerBatteryState> {
    let valid = (state_flags & BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT) != 0;
    let no_battery = (state_flags & BATTERY_STATE_DISPLAY_STATE_NO_BATTERY_BIT_EXT) != 0;
    if !valid || no_battery || !battery_level.is_finite() {
        return None;
    }

    let is_plugged = (state_flags
        & (BATTERY_STATE_DISPLAY_STATE_CHARGING_BIT_EXT
            | BATTERY_STATE_DISPLAY_STATE_PLUGGED_IN_BIT_EXT))
        != 0;

    Some(ControllerBatteryState {
        gauge_value: battery_level.clamp(0.0, 1.0),
        is_plugged,
    })
}

pub fn get_interaction_profile_battery_state<G>(
    session: &xr::Session<G>,
    top_level_user_path: xr::Path,
) -> xr::Result<Option<ControllerBatteryState>> {
    let mut battery_state = BatteryStateDisplayEXT {
        ty: sys::StructureType::from_raw(TYPE_BATTERY_STATE_DISPLAY_EXT_RAW),
        next: ptr::null_mut(),
        state_flags: 0,
        battery_level: 0.0,
    };
    let mut profile_state = sys::InteractionProfileState {
        ty: sys::InteractionProfileState::TYPE,
        next: (&raw mut battery_state).cast(),
        interaction_profile: sys::Path::NULL,
    };

    let result = unsafe {
        (session.instance().fp().get_current_interaction_profile)(
            session.as_raw(),
            top_level_user_path,
            &mut profile_state,
        )
    };
    xr_res(result)?;

    if profile_state.interaction_profile == sys::Path::NULL {
        return Ok(None);
    }

    Ok(decode_battery_state(
        battery_state.state_flags,
        battery_state.battery_level,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_state_display_constants_and_decoding() {
        assert_eq!(
            sys::StructureType::from_raw(TYPE_BATTERY_STATE_DISPLAY_EXT_RAW).into_raw(),
            1_000_836_000
        );
        assert_eq!(decode_battery_state(0, 0.5), None);
        assert_eq!(
            decode_battery_state(
                BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT
                    | BATTERY_STATE_DISPLAY_STATE_NO_BATTERY_BIT_EXT,
                0.5,
            ),
            None
        );
        assert_eq!(
            decode_battery_state(BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT, f32::NAN),
            None
        );
        assert_eq!(
            decode_battery_state(BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT, 0.75),
            Some(ControllerBatteryState {
                gauge_value: 0.75,
                is_plugged: false,
            })
        );
        assert_eq!(
            decode_battery_state(
                BATTERY_STATE_DISPLAY_STATE_VALID_BIT_EXT
                    | BATTERY_STATE_DISPLAY_STATE_CHARGING_BIT_EXT,
                1.2,
            ),
            Some(ControllerBatteryState {
                gauge_value: 1.0,
                is_plugged: true,
            })
        );
    }
}
