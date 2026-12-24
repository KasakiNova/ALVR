mod body;
mod eye_gaze;
mod face;
mod vmc;

pub use body::*;
pub use eye_gaze::EyeGazeUpdate;
pub use face::*;
pub use vmc::*;

use crate::{
    ConnectionContext, ServerCoreEvent,
    connection::STREAMING_RECV_TIMEOUT,
    hand_gestures::{self, HAND_GESTURE_BUTTON_SET, HandGestureManager},
    input_mapping::ButtonMappingManager,
};
use alvr_common::{
    ConnectionError, DEVICE_ID_TO_PATH, DeviceMotion, Pose, ViewParams,
    glam::{Quat, Vec3},
    inputs as inp, warn,
};
use alvr_events::{EventType, TrackingEvent};
use alvr_packets::TrackingData;
use alvr_session::{
    BodyTrackingConfig, HeadsetConfig, RecenteringMode, Settings, VMCConfig,
    settings_schema::Switch,
};
use alvr_sockets::StreamReceiver;
use eye_gaze::EyeGazeReceiver;
use std::{
    cmp::Ordering,
    collections::{HashMap, VecDeque},
    f32::consts::PI,
    sync::LazyLock,
    time::{Duration, Instant},
};

const DEG_TO_RAD: f32 = PI / 180.0;

#[derive(Debug)]
pub enum HandType {
    Left = 0,
    Right = 1,
}

static BODY_IDS: LazyLock<[u64; 8]> = LazyLock::new(|| {
    [
        *inp::BODY_CHEST_ID,
        *inp::BODY_HIPS_ID,
        *inp::BODY_LEFT_ELBOW_ID,
        *inp::BODY_RIGHT_ELBOW_ID,
        *inp::BODY_LEFT_KNEE_ID,
        *inp::BODY_LEFT_FOOT_ID,
        *inp::BODY_RIGHT_KNEE_ID,
        *inp::BODY_RIGHT_FOOT_ID,
    ]
});

pub struct TrackingManager {
    last_head_pose: Pose,             // client's reference space
    inverse_recentering_origin: Pose, // client's reference space
    device_motions_history: HashMap<u64, VecDeque<(Duration, DeviceMotion)>>,
    hand_skeletons_history: [VecDeque<(Duration, [Pose; 26])>; 2],
    combined_eye_gaze_history: VecDeque<(Duration, Option<Quat>)>,
    max_history_size: usize,
}

impl TrackingManager {
    pub fn new(max_history_size: usize) -> TrackingManager {
        TrackingManager {
            last_head_pose: Pose::IDENTITY,
            inverse_recentering_origin: Pose::IDENTITY,
            device_motions_history: HashMap::new(),
            hand_skeletons_history: [VecDeque::new(), VecDeque::new()],
            combined_eye_gaze_history: VecDeque::new(),
            max_history_size,
        }
    }

    pub fn recenter(&mut self, recentering_mode: &RecenteringMode) {
        let position = match recentering_mode {
            RecenteringMode::Stage => Vec3::ZERO,
            RecenteringMode::LocalFloor => {
                let mut pos = self.last_head_pose.position;
                pos.y = 0.0;

                pos
            }
            RecenteringMode::Local { view_height } | RecenteringMode::Tilted { view_height } => {
                self.last_head_pose.position - Vec3::new(0.0, *view_height, 0.0)
            }
        };

        let orientation = match recentering_mode {
            RecenteringMode::Stage => Quat::IDENTITY,
            RecenteringMode::LocalFloor | RecenteringMode::Local { .. } => {
                let mut rot = self.last_head_pose.orientation;
                // extract yaw rotation
                rot.x = 0.0;
                rot.z = 0.0;
                rot = rot.normalize();

                rot
            }
            RecenteringMode::Tilted { .. } => self.last_head_pose.orientation,
        };

        self.inverse_recentering_origin = Pose {
            position,
            orientation,
        }
        .inverse();
    }

    pub fn recenter_pose(&self, pose: Pose) -> Pose {
        self.inverse_recentering_origin * pose
    }

    pub fn recenter_motion(&self, motion: DeviceMotion) -> DeviceMotion {
        self.inverse_recentering_origin * motion
    }

    // Performs all kinds of tracking transformations, driven by settings.
    pub fn report_device_motions(
        &mut self,
        headset_config: &HeadsetConfig,
        timestamp: Duration,
        device_motions: &[(u64, DeviceMotion)],
    ) {
        let hand_cutoffs = headset_config.controllers.as_option().map(|config| {
            (
                config.linear_velocity_cutoff,
                config.angular_velocity_cutoff * DEG_TO_RAD,
            )
        });

        for &(device_id, mut motion) in device_motions {
            let cutoffs = if device_id == *inp::HEAD_ID {
                self.last_head_pose = motion.pose;
                Some((0.0, 0.0))
            } else if device_id == *inp::HAND_LEFT_ID || device_id == *inp::HAND_RIGHT_ID {
                hand_cutoffs
            } else {
                BODY_IDS.contains(&device_id).then_some((0.0, 0.0))
            };

            if let Some((linear_cutoff, angular_cutoff)) = cutoffs {
                motion = self.recenter_motion(motion);
                // Keep the original offset math: even identity changes signed zeros and NaNs.
                motion.pose = motion.pose * Pose::IDENTITY;

                fn cutoff(v: Vec3, threshold: f32) -> Vec3 {
                    if v.length_squared() > threshold * threshold {
                        v
                    } else {
                        Vec3::ZERO
                    }
                }

                motion.linear_velocity = cutoff(motion.linear_velocity, linear_cutoff);
                motion.angular_velocity = cutoff(motion.angular_velocity, angular_cutoff);
            }

            if let Some(motions) = self.device_motions_history.get_mut(&device_id) {
                motions.push_front((timestamp, motion));

                if motions.len() > self.max_history_size {
                    motions.pop_back();
                }
            } else {
                self.device_motions_history
                    .insert(device_id, VecDeque::from(vec![(timestamp, motion)]));
            }
        }
    }

    // If the exact sample_timestamp is not found, use the closest one if it's not older. This makes
    // sure that we return None if there is no newer sample and always return Some otherwise.
    pub fn get_device_motion(
        &self,
        device_id: u64,
        sample_timestamp: Duration,
    ) -> Option<DeviceMotion> {
        self.device_motions_history
            .get(&device_id)
            .and_then(|motions| {
                // Get first element to initialize a valid motion reference
                if let Some((_, motion)) = motions.front() {
                    let mut best_timestamp_diff = Duration::MAX;
                    let mut best_motion_ref = motion;

                    // Note: we are iterating from most recent to oldest
                    for (ts, m) in motions {
                        match ts.cmp(&sample_timestamp) {
                            Ordering::Equal => return Some(*m),
                            Ordering::Greater => {
                                let diff = ts.saturating_sub(sample_timestamp);
                                if diff < best_timestamp_diff {
                                    best_timestamp_diff = diff;
                                    best_motion_ref = m;
                                }
                            }
                            Ordering::Less => continue,
                        }
                    }

                    (best_timestamp_diff != Duration::MAX).then_some(*best_motion_ref)
                } else {
                    None
                }
            })
    }

    pub fn report_hand_skeleton(
        &mut self,
        hand_type: HandType,
        timestamp: Duration,
        mut skeleton: [Pose; 26],
    ) {
        for pose in &mut skeleton {
            *pose = self.recenter_pose(*pose);
        }

        let skeleton_history = &mut self.hand_skeletons_history[hand_type as usize];

        skeleton_history.push_back((timestamp, skeleton));

        if skeleton_history.len() > self.max_history_size {
            skeleton_history.pop_front();
        }
    }

    pub fn get_hand_skeleton(
        &self,
        hand_type: HandType,
        sample_timestamp: Duration,
    ) -> Option<&[Pose; 26]> {
        self.hand_skeletons_history[hand_type as usize]
            .iter()
            .find(|(timestamp, _)| *timestamp == sample_timestamp)
            .map(|(_, skeleton)| skeleton)
    }

    pub fn report_combined_eye_gaze(&mut self, timestamp: Duration, gaze: Option<Quat>) {
        self.combined_eye_gaze_history.push_back((timestamp, gaze));

        if self.combined_eye_gaze_history.len() > self.max_history_size {
            self.combined_eye_gaze_history.pop_front();
        }
    }

    pub fn get_combined_eye_gaze(&self, sample_timestamp: Duration) -> Option<Quat> {
        self.combined_eye_gaze_history
            .iter()
            .find(|(timestamp, _)| *timestamp == sample_timestamp)
            .and_then(|(_, gaze)| *gaze)
    }

    pub fn unrecenter_view_params(&self, view_params: &mut [ViewParams; 2]) {
        for params in view_params {
            params.pose = self.inverse_recentering_origin.inverse() * params.pose;
        }
    }
}

pub fn tracking_loop(
    ctx: &ConnectionContext,
    initial_settings: Settings,
    mut tracking_receiver: StreamReceiver<TrackingData>,
    is_streaming: impl Fn() -> bool,
) {
    let mut hand_gesture_manager = HandGestureManager::new();

    let mut gestures_button_mapping_manager =
        initial_settings
            .headset
            .controllers
            .as_option()
            .map(|config| {
                ButtonMappingManager::new_automatic(
                    &HAND_GESTURE_BUTTON_SET,
                    &config.emulation_mode,
                    &config.button_mapping_config,
                )
            });

    let eye_tracking_osc_config = initial_settings
        .headset
        .face_tracking
        .as_option()
        .and_then(|config| config.eye_tracking_osc_override.as_option());
    let use_external_gaze = eye_tracking_osc_config.is_some();
    let mut eye_gaze_receiver = eye_tracking_osc_config.and_then(|config| {
        let port = config.port;
        EyeGazeReceiver::new(port, config.accept_vrc_native)
            .inspect_err(|error| warn!("Failed to bind external gaze OSC port {port}: {error}"))
            .ok()
    });
    let forward_steamvr_gaze = initial_settings.headset.steamvr_eye_tracking_enabled();

    let mut face_tracking_sink = initial_settings
        .headset
        .face_tracking
        .into_option()
        .and_then(|config| config.sink.social_presence.into_option())
        .and_then(|config| {
            FaceTrackingSink::new(config, initial_settings.connection.osc_local_port)
                .inspect_err(|error| warn!("Failed to initialize social presence sink: {error}"))
                .ok()
        });

    let mut body_tracking_sink = initial_settings
        .headset
        .body_tracking
        .into_option()
        .and_then(|config| {
            BodyTrackingSink::new(config.sink, initial_settings.connection.osc_local_port).ok()
        });

    let mut vmc_sink = initial_settings
        .headset
        .vmc
        .into_option()
        .and_then(|config| VMCSink::new(config).ok());

    while is_streaming() {
        let data = match tracking_receiver.recv(STREAMING_RECV_TIMEOUT) {
            Ok(tracking) => tracking,
            Err(ConnectionError::TryAgain(_)) => continue,
            Err(ConnectionError::Other(_)) => return,
        };
        let Ok(mut tracking) = data.get_header() else {
            return;
        };

        let timestamp = tracking.poll_timestamp;

        let eye_gaze = if use_external_gaze {
            // Never fall back to headset gaze when the external source is silent or unavailable.
            let update = if let Some(receiver) = &mut eye_gaze_receiver {
                match receiver.receive(timestamp) {
                    Ok(update) => update,
                    Err(error) => {
                        warn!("External gaze OSC receiver stopped: {error}");
                        eye_gaze_receiver = None;
                        EyeGazeUpdate::Invalid
                    }
                }
            } else {
                EyeGazeUpdate::Invalid
            };
            tracking.face.eyes_social = [None; 2];
            tracking.face.eyes_combined = update.orientation();
            update
        } else if forward_steamvr_gaze {
            EyeGazeUpdate::from_headset(tracking.face.eyes_combined, Instant::now())
        } else {
            EyeGazeUpdate::NoSample
        };

        if let Some(stats) = &mut *ctx.statistics_manager.write() {
            stats.report_tracking_received(timestamp);
        }

        let settings = crate::settings();
        let controllers_config = settings.headset.controllers.as_option();

        {
            let mut tracking_manager_lock = ctx.tracking_manager.write();
            let headset_config = &settings.headset;

            tracking.device_motions.extend_from_slice(
                &body::get_default_body_trackers_from_detached_controllers(
                    &tracking.device_motions,
                ),
            );
            tracking.device_motions.extend_from_slice(
                &body::get_default_body_trackers_from_motion_trackers_bd(&tracking.device_motions),
            );
            if let Some(skeleton) = &tracking.body {
                tracking
                    .device_motions
                    .extend_from_slice(&body::extract_default_trackers(skeleton));
            }

            let velocity_multiplier = settings.extra.velocities_multiplier;
            tracking.device_motions.iter_mut().for_each(|(_, motion)| {
                motion.linear_velocity *= velocity_multiplier;
                motion.angular_velocity *= velocity_multiplier;
            });

            tracking_manager_lock.report_device_motions(
                headset_config,
                timestamp,
                &tracking.device_motions,
            );

            if let Some(skeleton) = tracking.hand_skeletons[0] {
                tracking_manager_lock.report_hand_skeleton(HandType::Left, timestamp, skeleton);
            }
            if let Some(skeleton) = tracking.hand_skeletons[1] {
                tracking_manager_lock.report_hand_skeleton(HandType::Right, timestamp, skeleton);
            }

            tracking_manager_lock.report_combined_eye_gaze(timestamp, tracking.face.eyes_combined);

            if let Some(sink) = &mut face_tracking_sink {
                sink.send_tracking(&tracking.face);
            }

            if settings.extra.logging.log_tracking {
                let device_motions = tracking
                    .device_motions
                    .iter()
                    .filter_map(move |(id, _)| {
                        Some((
                            (*DEVICE_ID_TO_PATH.get(id)?).into(),
                            tracking_manager_lock
                                .get_device_motion(*id, timestamp)
                                .unwrap(),
                        ))
                    })
                    .collect::<Vec<(String, DeviceMotion)>>();

                alvr_events::send_event(EventType::Tracking(Box::new(TrackingEvent {
                    device_motions,
                    hand_skeletons: tracking.hand_skeletons,
                    face: tracking.face,
                })))
            }
        };

        // Handle hand gestures
        if let (Some(gestures_config), Some(gestures_button_mapping_manager)) = (
            controllers_config.and_then(|c| c.hand_tracking_interaction.as_option()),
            &mut gestures_button_mapping_manager,
        ) {
            let has_motion = |hand| tracking.device_motions.iter().any(|(id, _)| *id == hand);
            if !has_motion(*inp::HAND_LEFT_ID)
                && let Some(hand_skeleton) = tracking.hand_skeletons[0]
            {
                ctx.events_sender
                    .send(ServerCoreEvent::Buttons(
                        hand_gestures::trigger_hand_gesture_actions(
                            gestures_button_mapping_manager,
                            *inp::HAND_LEFT_ID,
                            &hand_gesture_manager.get_active_gestures(
                                &hand_skeleton,
                                gestures_config,
                                *inp::HAND_LEFT_ID,
                            ),
                            gestures_config.only_touch,
                        ),
                    ))
                    .ok();
            }
            if !has_motion(*inp::HAND_RIGHT_ID)
                && let Some(hand_skeleton) = tracking.hand_skeletons[1]
            {
                ctx.events_sender
                    .send(ServerCoreEvent::Buttons(
                        hand_gestures::trigger_hand_gesture_actions(
                            gestures_button_mapping_manager,
                            *inp::HAND_RIGHT_ID,
                            &hand_gesture_manager.get_active_gestures(
                                &hand_skeleton,
                                gestures_config,
                                *inp::HAND_RIGHT_ID,
                            ),
                            gestures_config.only_touch,
                        ),
                    ))
                    .ok();
            }
        }

        ctx.events_sender
            .send(ServerCoreEvent::Tracking {
                poll_timestamp: tracking.poll_timestamp,
                eye_gaze: if forward_steamvr_gaze {
                    eye_gaze
                } else {
                    EyeGazeUpdate::NoSample
                },
            })
            .ok();

        let publish_vmc = matches!(
            settings.headset.vmc,
            Switch::Enabled(VMCConfig { publish: true, .. })
        );
        if publish_vmc {
            let orientation_correction = matches!(
                settings.headset.vmc,
                Switch::Enabled(VMCConfig {
                    orientation_correction: true,
                    ..
                })
            );

            if let Some(sink) = &mut vmc_sink {
                let tracking_manager_lock = ctx.tracking_manager.read();
                let device_motions = tracking
                    .device_motions
                    .iter()
                    .map(move |(id, _)| {
                        (
                            *id,
                            tracking_manager_lock
                                .get_device_motion(*id, timestamp)
                                .unwrap(),
                        )
                    })
                    .collect::<Vec<(u64, DeviceMotion)>>();

                if let Some(skeleton) = tracking.hand_skeletons[0] {
                    sink.send_hand_tracking(HandType::Left, &skeleton, orientation_correction);
                }
                if let Some(skeleton) = tracking.hand_skeletons[1] {
                    sink.send_hand_tracking(HandType::Right, &skeleton, orientation_correction);
                }
                sink.send_tracking(&device_motions, orientation_correction);
            }
        }

        let track_body = matches!(
            settings.headset.body_tracking,
            Switch::Enabled(BodyTrackingConfig { tracked: true, .. })
        );
        if track_body && let Some(sink) = &mut body_tracking_sink {
            let tracking_manager_lock = ctx.tracking_manager.read();
            let device_motions = tracking
                .device_motions
                .iter()
                .map(move |(id, _)| {
                    (
                        *id,
                        tracking_manager_lock
                            .get_device_motion(*id, timestamp)
                            .unwrap(),
                    )
                })
                .collect::<Vec<_>>();
            sink.send_tracking(&device_motions);
        }
    }
}

#[test]
fn recenter_and_cutoffs_follow_device_and_live_settings() {
    let mut session = alvr_session::SessionConfig::default();
    let controllers = &mut session.session_settings.headset.controllers;
    controllers.enabled = true;
    controllers.content.linear_velocity_cutoff = 1.0;
    controllers.content.angular_velocity_cutoff = 90.0;
    let mut headset = session.to_settings().headset;
    let mut manager = TrackingManager::new(2);
    let mut motion = DeviceMotion::IDENTITY;
    motion.pose.position = Vec3::X;
    motion.linear_velocity = Vec3::X;
    motion.angular_velocity = Vec3::Y * 2.0;
    manager.report_device_motions(&headset, Duration::ZERO, &[(*inp::HEAD_ID, motion)]);
    manager.recenter(&RecenteringMode::LocalFloor);

    let hand = *inp::HAND_LEFT_ID;
    let body = *inp::BODY_HIPS_ID;
    let other = *inp::GENERIC_TRACKER_1_ID;
    let ts = Duration::from_millis(1);
    manager.report_device_motions(
        &headset,
        ts,
        &[(hand, motion), (body, motion), (other, motion)],
    );
    let filtered = manager.get_device_motion(hand, ts).unwrap();
    assert_eq!(filtered.pose.position, Vec3::ZERO);
    assert_eq!(filtered.linear_velocity, Vec3::ZERO);
    assert_eq!(filtered.angular_velocity, motion.angular_velocity);
    let body_motion = manager.get_device_motion(body, ts).unwrap();
    let passthrough = manager.get_device_motion(other, ts).unwrap();
    assert_eq!(body_motion.pose.position, Vec3::ZERO);
    assert_eq!(passthrough.pose.position, Vec3::X);

    headset.controllers = Switch::Disabled;
    manager.report_device_motions(&headset, ts, &[(hand, motion)]);
    let unfiltered = manager.get_device_motion(hand, ts).unwrap();
    assert_eq!(unfiltered.pose.position, Vec3::X);
    assert_eq!(unfiltered.linear_velocity, Vec3::X);
}
