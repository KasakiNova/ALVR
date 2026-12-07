use alvr_common::{HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, SlidingWindowAverage};
use alvr_events::{BitrateDirectives, GraphStatistics, StatisticsSummary};
use alvr_packets::ClientStatistics;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

const FULL_REPORT_INTERVAL: Duration = Duration::from_millis(500);
const EPS_INTERVAL: Duration = Duration::from_micros(1);

pub struct ReportedStatistics {
    pub network_latency: Duration,
    pub game_time_latency: Duration,
    pub summary: Option<StatisticsSummary>,
    pub graph: Option<GraphStatistics>,
}

pub struct HistoryFrame {
    target_timestamp: Duration,
    tracking_received: Instant,
    frame_present: Instant,
    frame_composed: Instant,
    frame_encoded: Instant,
    #[cfg(feature = "slice-stream-gpl")]
    slice_first_enc_latency: Option<Duration>,
    video_packet_bytes: usize,
    total_pipeline_latency: Duration,
}

impl Default for HistoryFrame {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            target_timestamp: Duration::ZERO,
            tracking_received: now,
            frame_present: now,
            frame_composed: now,
            frame_encoded: now,
            #[cfg(feature = "slice-stream-gpl")]
            slice_first_enc_latency: None,
            video_packet_bytes: 0,
            total_pipeline_latency: Duration::ZERO,
        }
    }
}

fn gauge_to_percent(gauge_value: f32) -> u32 {
    if !gauge_value.is_finite() {
        return 0;
    }
    (gauge_value.clamp(0.0, 1.0) * 100.0).round() as u32
}

#[derive(Default, Clone)]
struct BatteryData {
    gauge_value: f32,
    is_plugged: bool,
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    max_history_size: usize,
    last_full_report_instant: Instant,
    last_frame_present_instant: Instant,
    last_frame_present_interval: Duration,
    video_packets_total: usize,
    video_packets_partial_sum: usize,
    video_bytes_total: usize,
    video_bytes_partial_sum: usize,
    battery_gauges: HashMap<u64, BatteryData>,
    steamvr_pipeline_latency: Duration,
    motion_to_photon_latency_average: SlidingWindowAverage<Duration>,
    last_vsync_time: Instant,
    frame_interval: Duration,
    last_throughput_directives: BitrateDirectives,
}

impl StatisticsManager {
    // history size used to calculate average total pipeline latency
    pub fn new(
        max_history_size: usize,
        nominal_server_frame_interval: Duration,
        steamvr_pipeline_frames: f32,
    ) -> Self {
        Self {
            history_buffer: VecDeque::new(),
            max_history_size,
            last_full_report_instant: Instant::now(),
            last_frame_present_instant: Instant::now(),
            last_frame_present_interval: Duration::ZERO,
            video_packets_total: 0,
            video_packets_partial_sum: 0,
            video_bytes_total: 0,
            video_bytes_partial_sum: 0,
            battery_gauges: HashMap::new(),
            steamvr_pipeline_latency: Duration::from_secs_f32(
                steamvr_pipeline_frames * nominal_server_frame_interval.as_secs_f32(),
            ),
            motion_to_photon_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
            last_vsync_time: Instant::now(),
            frame_interval: nominal_server_frame_interval,
            last_throughput_directives: BitrateDirectives::default(),
        }
    }

    pub fn report_tracking_received(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                target_timestamp,
                tracking_received: Instant::now(),
                ..Default::default()
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_frame_present(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            let now = Instant::now() - offset;

            self.last_frame_present_interval =
                now.saturating_duration_since(self.last_frame_present_instant);
            self.last_frame_present_instant = now;

            frame.frame_present = now;
        }
    }

    pub fn report_frame_composed(&mut self, target_timestamp: Duration, offset: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.frame_composed = Instant::now() - offset;
        }
    }

    // returns encoding interval
    pub fn report_frame_encoded(
        &mut self,
        target_timestamp: Duration,
        bytes_count: usize,
    ) -> Duration {
        self.video_packets_total += 1;
        self.video_packets_partial_sum += 1;
        self.video_bytes_total += bytes_count;
        self.video_bytes_partial_sum += bytes_count;

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.frame_encoded = Instant::now();

            frame.video_packet_bytes = bytes_count;

            frame
                .frame_encoded
                .saturating_duration_since(frame.frame_composed)
        } else {
            Duration::ZERO
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn frame_stage_timings_us(&self, target_timestamp: Duration) -> (u32, u32) {
        if let Some(frame) = self
            .history_buffer
            .iter()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            let game_time_us = u32::try_from(
                frame
                    .frame_present
                    .saturating_duration_since(frame.tracking_received)
                    .as_micros(),
            )
            .unwrap_or(u32::MAX);
            let server_compositor_us = u32::try_from(
                frame
                    .frame_composed
                    .saturating_duration_since(frame.frame_present)
                    .as_micros(),
            )
            .unwrap_or(u32::MAX);
            (game_time_us, server_compositor_us)
        } else {
            (0, 0)
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_frame_encoded(
        &mut self,
        target_timestamp: Duration,
        total_bytes: usize,
        first_slice_enc_latency: Duration,
        total_enc_latency: Duration,
    ) {
        self.video_packets_total += 1;
        self.video_packets_partial_sum += 1;
        self.video_bytes_total += total_bytes;
        self.video_bytes_partial_sum += total_bytes;

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == target_timestamp)
        {
            frame.frame_encoded = frame.frame_composed + total_enc_latency;
            frame.slice_first_enc_latency = Some(first_slice_enc_latency);
            frame.video_packet_bytes = total_bytes;
        }
    }

    pub fn report_battery(&mut self, device_id: u64, gauge_value: f32, is_plugged: bool) {
        if !gauge_value.is_finite() {
            return;
        }
        *self.battery_gauges.entry(device_id).or_default() = BatteryData {
            gauge_value: gauge_value.clamp(0.0, 1.0),
            is_plugged,
        };
    }

    pub fn report_throughput_stats(&mut self, stats: BitrateDirectives) {
        self.last_throughput_directives = stats;
    }

    // Called every frame. Returns latencies plus any dashboard statistics events to emit
    // after releasing the statistics_manager lock.
    pub fn report_statistics(&mut self, client_stats: ClientStatistics) -> ReportedStatistics {
        self.motion_to_photon_latency_average
            .submit_sample(client_stats.total_pipeline_latency);

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.target_timestamp == client_stats.target_timestamp)
        {
            frame.total_pipeline_latency = client_stats.total_pipeline_latency;

            let game_time_latency = frame
                .frame_present
                .saturating_duration_since(frame.tracking_received);

            let server_compositor_latency = frame
                .frame_composed
                .saturating_duration_since(frame.frame_present);

            let encoder_latency = frame
                .frame_encoded
                .saturating_duration_since(frame.frame_composed);

            // In sliced mode, client `video_decode` (`client_full_dec_span_us`) already spans
            // server encode tail while slices 1..N finish encoding; subtract non-overlapping
            // `slice_first_enc_latency` so causal network_latency & throughput_bps are not clamped to 0.
            #[cfg(feature = "slice-stream-gpl")]
            let causal_encoder_latency = frame.slice_first_enc_latency.unwrap_or(encoder_latency);
            #[cfg(not(feature = "slice-stream-gpl"))]
            let causal_encoder_latency = encoder_latency;

            // The network latency cannot be estiamed directly. It is what's left of the total
            // latency after subtracting all other latency intervals. In particular it contains the
            // transport latency of the tracking packet and the interval between the first video
            // packet is sent and the last video packet is received for a specific frame.
            // For safety, use saturating_sub to avoid a crash if for some reason the network
            // latency is miscalculated as negative.
            let network_latency = frame.total_pipeline_latency.saturating_sub(
                game_time_latency
                    + server_compositor_latency
                    + causal_encoder_latency
                    + client_stats.video_decode
                    + client_stats.video_decoder_queue
                    + client_stats.rendering
                    + client_stats.vsync_queue,
            );

            let has_subscribers = alvr_events::has_subscribers();
            let client_fps =
                1.0 / Duration::max(client_stats.frame_interval, EPS_INTERVAL).as_secs_f32();
            let server_fps =
                1.0 / Duration::max(self.last_frame_present_interval, EPS_INTERVAL).as_secs_f32();

            let mut summary = None;
            if self.last_full_report_instant + FULL_REPORT_INTERVAL < Instant::now() {
                self.last_full_report_instant += FULL_REPORT_INTERVAL;

                if has_subscribers {
                    let interval_secs = FULL_REPORT_INTERVAL.as_secs_f32();
                    let head_battery = self
                        .battery_gauges
                        .get(&HEAD_ID)
                        .cloned()
                        .unwrap_or_default();
                    let left_controller_battery = self.battery_gauges.get(&HAND_LEFT_ID);
                    let right_controller_battery = self.battery_gauges.get(&HAND_RIGHT_ID);

                    summary = Some(StatisticsSummary {
                        video_packets_total: self.video_packets_total,
                        video_packets_per_sec: (self.video_packets_partial_sum as f32
                            / interval_secs) as _,
                        video_mbytes_total: (self.video_bytes_total as f32 / 1e6) as usize,
                        video_mbits_per_sec: self.video_bytes_partial_sum as f32 * 8.
                            / 1e6
                            / interval_secs,
                        total_latency_ms: client_stats.total_pipeline_latency.as_secs_f32() * 1000.,
                        network_latency_ms: network_latency.as_secs_f32() * 1000.,
                        encode_latency_ms: encoder_latency.as_secs_f32() * 1000.,
                        decode_latency_ms: client_stats.video_decode.as_secs_f32() * 1000.,
                        client_fps: client_fps as _,
                        server_fps: server_fps as _,
                        battery_hmd: gauge_to_percent(head_battery.gauge_value),
                        hmd_plugged: head_battery.is_plugged,
                        battery_left_controller: left_controller_battery
                            .map(|b| gauge_to_percent(b.gauge_value)),
                        left_controller_plugged: left_controller_battery
                            .is_some_and(|b| b.is_plugged),
                        battery_right_controller: right_controller_battery
                            .map(|b| gauge_to_percent(b.gauge_value)),
                        right_controller_plugged: right_controller_battery
                            .is_some_and(|b| b.is_plugged),
                    });
                }

                self.video_packets_partial_sum = 0;
                self.video_bytes_partial_sum = 0;
            }

            let graph = if has_subscribers {
                let packet_bits = frame.video_packet_bytes as f32 * 8.0;
                let throughput_bps =
                    packet_bits / Duration::max(network_latency, EPS_INTERVAL).as_secs_f32();
                let bitrate_bps = packet_bits
                    / Duration::max(self.last_frame_present_interval, EPS_INTERVAL).as_secs_f32();

                // todo: use target timestamp in nanoseconds. the dashboard needs to use the first
                // timestamp as the graph time origin.
                Some(GraphStatistics {
                    total_pipeline_latency_s: client_stats.total_pipeline_latency.as_secs_f32(),
                    game_time_s: game_time_latency.as_secs_f32(),
                    server_compositor_s: server_compositor_latency.as_secs_f32(),
                    encoder_s: causal_encoder_latency.as_secs_f32(),
                    network_s: network_latency.as_secs_f32(),
                    decoder_s: client_stats.video_decode.as_secs_f32(),
                    decoder_queue_s: client_stats.video_decoder_queue.as_secs_f32(),
                    client_compositor_s: client_stats.rendering.as_secs_f32(),
                    vsync_queue_s: client_stats.vsync_queue.as_secs_f32(),
                    client_fps,
                    server_fps,
                    bitrate_directives: self.last_throughput_directives.clone(),
                    throughput_bps,
                    bitrate_bps,
                })
            } else {
                None
            };

            ReportedStatistics {
                network_latency,
                game_time_latency,
                summary,
                graph,
            }
        } else {
            ReportedStatistics {
                network_latency: Duration::ZERO,
                game_time_latency: Duration::ZERO,
                summary: None,
                graph: None,
            }
        }
    }

    pub fn motion_to_photon_latency_average(&self) -> Duration {
        self.motion_to_photon_latency_average.get_average()
    }

    pub fn tracker_pose_time_offset(&self) -> Duration {
        // This is the opposite of the client's StatisticsManager::tracker_prediction_offset().
        self.steamvr_pipeline_latency
    }

    // NB: this call is non-blocking, waiting should be done externally
    pub fn duration_until_next_vsync(&mut self) -> Duration {
        let now = Instant::now();

        // update the last vsync if it's too old
        while self.last_vsync_time + self.frame_interval < now {
            self.last_vsync_time += self.frame_interval;
        }

        (self.last_vsync_time + self.frame_interval).saturating_duration_since(now)
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn apply_vsync_phase_shift_us(&mut self, delta_us: i32) {
        let clamped = delta_us.clamp(-300, 300);
        if clamped > 0 {
            self.last_vsync_time += Duration::from_micros(clamped as u64);
        } else if clamped < 0 {
            let d = Duration::from_micros((-clamped) as u64);
            self.last_vsync_time = self
                .last_vsync_time
                .checked_sub(d)
                .unwrap_or(self.last_vsync_time);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_percentage_rounding_and_clamping() {
        assert_eq!(gauge_to_percent(0.0), 0);
        assert_eq!(gauge_to_percent(0.29), 29);
        assert_eq!(gauge_to_percent(0.855), 86);
        assert_eq!(gauge_to_percent(1.0), 100);
        assert_eq!(gauge_to_percent(1.5), 100);
        assert_eq!(gauge_to_percent(-0.2), 0);
        assert_eq!(gauge_to_percent(f32::NAN), 0);
        assert_eq!(gauge_to_percent(f32::INFINITY), 0);
    }

    #[test]
    fn report_battery_sanitizes_and_tracks_controllers() {
        let mut stats = StatisticsManager::new(16, Duration::from_millis(11), 3.0);
        assert!(stats.battery_gauges.get(&HAND_LEFT_ID).is_none());
        assert!(stats.battery_gauges.get(&HAND_RIGHT_ID).is_none());

        stats.report_battery(*HAND_LEFT_ID, f32::NAN, true);
        assert!(stats.battery_gauges.get(&HAND_LEFT_ID).is_none());

        stats.report_battery(*HAND_LEFT_ID, 0.29, false);
        stats.report_battery(*HAND_RIGHT_ID, 1.25, true);

        let left = stats.battery_gauges.get(&HAND_LEFT_ID).unwrap();
        assert_eq!(gauge_to_percent(left.gauge_value), 29);
        assert!(!left.is_plugged);

        let right = stats.battery_gauges.get(&HAND_RIGHT_ID).unwrap();
        assert_eq!(gauge_to_percent(right.gauge_value), 100);
        assert!(right.is_plugged);
    }
}
