use super::xr_res;
use openxr::{self as xr, sys};
use std::ptr;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControllerBatteryState {
    pub gauge_value: f32,
    pub is_plugged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ControllerBatterySample {
    Available(ControllerBatteryState),
    ExtensionUnsupported,
    NoActiveInteractionProfile,
    NoBattery,
    Invalid {
        state_flags: sys::BatteryStateDisplayStateFlagsEXT,
        battery_level: f32,
    },
}

fn decode_battery_state(
    state_flags: sys::BatteryStateDisplayStateFlagsEXT,
    battery_level: f32,
) -> ControllerBatterySample {
    if state_flags.contains(sys::BatteryStateDisplayStateFlagsEXT::NO_BATTERY) {
        return ControllerBatterySample::NoBattery;
    }

    let valid = state_flags.contains(sys::BatteryStateDisplayStateFlagsEXT::VALID);
    if !valid || !battery_level.is_finite() {
        return ControllerBatterySample::Invalid {
            state_flags,
            battery_level,
        };
    }

    let is_plugged = state_flags.intersects(
        sys::BatteryStateDisplayStateFlagsEXT::CHARGING
            | sys::BatteryStateDisplayStateFlagsEXT::PLUGGED_IN,
    );

    ControllerBatterySample::Available(ControllerBatteryState {
        gauge_value: battery_level.clamp(0.0, 1.0),
        is_plugged,
    })
}

pub fn get_interaction_profile_battery_state<G>(
    session: &xr::Session<G>,
    top_level_user_path: xr::Path,
) -> xr::Result<ControllerBatterySample> {
    if session
        .instance()
        .exts()
        .ext_interaction_profile_battery_state_display
        .is_none()
    {
        return Ok(ControllerBatterySample::ExtensionUnsupported);
    }

    let mut battery_state = sys::BatteryStateDisplayEXT {
        ty: sys::BatteryStateDisplayEXT::TYPE,
        next: ptr::null_mut(),
        state_flags: sys::BatteryStateDisplayStateFlagsEXT::EMPTY,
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
        return Ok(ControllerBatterySample::NoActiveInteractionProfile);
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
            sys::BatteryStateDisplayEXT::TYPE,
            sys::StructureType::BATTERY_STATE_DISPLAY_EXT
        );
        assert_eq!(sys::BatteryStateDisplayEXT::TYPE.into_raw(), 1_000_836_000);
        assert_eq!(
            decode_battery_state(sys::BatteryStateDisplayStateFlagsEXT::EMPTY, 0.5),
            ControllerBatterySample::Invalid {
                state_flags: sys::BatteryStateDisplayStateFlagsEXT::EMPTY,
                battery_level: 0.5,
            }
        );
        assert_eq!(
            decode_battery_state(
                sys::BatteryStateDisplayStateFlagsEXT::VALID
                    | sys::BatteryStateDisplayStateFlagsEXT::NO_BATTERY,
                0.5,
            ),
            ControllerBatterySample::NoBattery
        );
        assert!(matches!(
            decode_battery_state(sys::BatteryStateDisplayStateFlagsEXT::VALID, f32::NAN),
            ControllerBatterySample::Invalid { .. }
        ));
        assert_eq!(
            decode_battery_state(sys::BatteryStateDisplayStateFlagsEXT::VALID, 0.75),
            ControllerBatterySample::Available(ControllerBatteryState {
                gauge_value: 0.75,
                is_plugged: false,
            })
        );
        assert_eq!(
            decode_battery_state(
                sys::BatteryStateDisplayStateFlagsEXT::VALID
                    | sys::BatteryStateDisplayStateFlagsEXT::CHARGING,
                1.2,
            ),
            ControllerBatterySample::Available(ControllerBatteryState {
                gauge_value: 1.0,
                is_plugged: true,
            })
        );
        assert_eq!(
            decode_battery_state(
                sys::BatteryStateDisplayStateFlagsEXT::VALID
                    | sys::BatteryStateDisplayStateFlagsEXT::PLUGGED_IN,
                0.4,
            ),
            ControllerBatterySample::Available(ControllerBatteryState {
                gauge_value: 0.4,
                is_plugged: true,
            })
        );
        assert_eq!(
            decode_battery_state(sys::BatteryStateDisplayStateFlagsEXT::VALID, -0.25),
            ControllerBatterySample::Available(ControllerBatteryState {
                gauge_value: 0.0,
                is_plugged: false,
            })
        );
    }
}
