use crate::bindings::SetEyeGaze;
use alvr_common::glam::Vec3;
use alvr_server_core::EyeGazeUpdate;
use std::time::Instant;

#[derive(Default)]
pub(super) struct NativeEyeGaze {
    expires_at: Option<Instant>,
}

impl NativeEyeGaze {
    pub fn update(&mut self, update: EyeGazeUpdate) {
        match self.transition(update, Instant::now()) {
            Some(Some(direction)) => unsafe {
                SetEyeGaze(true, direction.x, direction.y, direction.z)
            },
            Some(None) => unsafe { SetEyeGaze(false, 0.0, 0.0, -1.0) },
            None => (),
        }
    }

    pub fn expire(&mut self) {
        if self.expires_at.is_some_and(|deadline| {
            deadline <= Instant::now()
                || !alvr_server_core::settings()
                    .headset
                    .steamvr_eye_tracking_enabled()
        }) {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.update(EyeGazeUpdate::Invalid);
    }

    // The outer option indicates whether SteamVR needs an update at all.
    fn transition(&mut self, update: EyeGazeUpdate, now: Instant) -> Option<Option<Vec3>> {
        match update {
            EyeGazeUpdate::Sample {
                orientation,
                expires_at,
            } if expires_at > now => {
                self.expires_at = Some(expires_at);
                Some(Some(orientation * Vec3::NEG_Z))
            }
            EyeGazeUpdate::NoSample if self.expires_at.is_some_and(|deadline| deadline > now) => {
                None
            }
            _ => self.expires_at.take().map(|_| None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::glam::Quat;
    use std::{f32::consts::FRAC_1_SQRT_2, time::Duration};

    #[test]
    fn low_rate_gaze_stays_active_until_loss_or_deadline() {
        let now = Instant::now();
        let expires_at = now + Duration::from_millis(60);
        let sample = EyeGazeUpdate::Sample {
            orientation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_4),
            expires_at,
        };
        let mut gaze = NativeEyeGaze::default();
        let direction = gaze.transition(sample, now).unwrap().unwrap();
        assert!(direction.abs_diff_eq(Vec3::new(-FRAC_1_SQRT_2, 0.0, -FRAC_1_SQRT_2), 1e-6));
        assert_eq!(gaze.transition(EyeGazeUpdate::NoSample, now), None);
        assert_eq!(
            gaze.transition(EyeGazeUpdate::NoSample, expires_at),
            Some(None)
        );
        assert_eq!(gaze.transition(sample, expires_at), None);

        gaze.transition(sample, now);
        assert_eq!(gaze.transition(EyeGazeUpdate::Invalid, now), Some(None));
        assert_eq!(gaze.transition(EyeGazeUpdate::NoSample, now), None);
    }
}
