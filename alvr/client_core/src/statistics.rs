use alvr_common::SlidingWindowAverage;
use alvr_packets::ClientStatistics;
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{ClientFrameTimestampsNs, SliceClientFrameMetrics};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

#[cfg(feature = "slice-stream-gpl")]
#[derive(Default)]
struct SliceTimingState {
    slice_count: u8,
    rx_mask: u32,
    decoded_mask: u32,
    carried_over_mask: u32,
    idr_requested_mask: u32,
    t_first_slice_rx_ns: Option<u64>,
    t_last_slice_rx_ns: u64,
    t_first_slice_dec_done_ns: Option<u64>,
    t_last_slice_dec_done_ns: u64,
    t_compositor_start_ns: u64,
    t_composite_present_ns: u64,
    vsync_queue_ns: u64,
}

struct HistoryFrame {
    input_acquired: Instant,
    video_packet_received: Instant,
    client_stats: ClientStatistics,
    #[cfg(feature = "slice-stream-gpl")]
    slice_timing: SliceTimingState,
}

// Slice video is identified by frame index: the server reuses one tracking timestamp for several
// video frames, so timestamps cannot key a frame here without merging distinct video frames.
#[cfg(feature = "slice-stream-gpl")]
struct SliceHistoryFrame {
    frame_index: u64,
    frame: HistoryFrame,
}

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_history: VecDeque<SliceHistoryFrame>,
    max_history_size: usize,
    prev_vsync: Instant,
    total_pipeline_latency_average: SlidingWindowAverage<Duration>,
    #[cfg(feature = "slice-stream-gpl")]
    epoch: Instant,
}

impl StatisticsManager {
    pub fn new(max_history_size: usize) -> Self {
        let now = Instant::now();
        Self {
            max_history_size,
            history_buffer: VecDeque::new(),
            #[cfg(feature = "slice-stream-gpl")]
            slice_history: VecDeque::new(),
            prev_vsync: now,
            total_pipeline_latency_average: SlidingWindowAverage::new(
                Duration::ZERO,
                max_history_size,
            ),
            #[cfg(feature = "slice-stream-gpl")]
            epoch: now,
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    fn monotonic_ns(&self, instant: Instant) -> u64 {
        instant
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64
    }

    pub fn report_input_acquired(&mut self, target_timestamp: Duration) {
        if !self
            .history_buffer
            .iter()
            .any(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            self.history_buffer.push_front(HistoryFrame {
                input_acquired: Instant::now(),
                // this is just a placeholder because Instant does not have a default value
                video_packet_received: Instant::now(),
                client_stats: ClientStatistics {
                    target_timestamp,
                    ..Default::default()
                },
                #[cfg(feature = "slice-stream-gpl")]
                slice_timing: SliceTimingState::default(),
            });
        }

        if self.history_buffer.len() > self.max_history_size {
            self.history_buffer.pop_back();
        }
    }

    pub fn report_video_packet_received(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.video_packet_received = Instant::now();
        }
    }

    pub fn report_frame_decoded(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.video_decode =
                Instant::now().saturating_duration_since(frame.video_packet_received);
        }
    }

    pub fn report_compositor_start(&mut self, target_timestamp: Duration) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.client_stats.video_decoder_queue = Instant::now().saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    fn pose_input_acquired(&self, target_timestamp: Duration) -> Option<Instant> {
        self.history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
            .map(|frame| frame.input_acquired)
    }

    #[cfg(feature = "slice-stream-gpl")]
    fn slice_frame_mut(
        &mut self,
        frame_index: u64,
        target_timestamp: Duration,
        now: Instant,
    ) -> Option<&mut HistoryFrame> {
        let index = match self
            .slice_history
            .iter()
            .position(|entry| entry.frame_index == frame_index)
        {
            Some(index) => index,
            None => {
                // A receive timestamp cannot stand in for the pose/input sample.
                let input_acquired = self.pose_input_acquired(target_timestamp)?;
                self.slice_history.push_front(SliceHistoryFrame {
                    frame_index,
                    frame: HistoryFrame {
                        input_acquired,
                        video_packet_received: now,
                        client_stats: ClientStatistics {
                            target_timestamp,
                            ..Default::default()
                        },
                        slice_timing: SliceTimingState::default(),
                    },
                });
                while self.slice_history.len() > self.max_history_size.max(1) {
                    self.slice_history.pop_back();
                }
                0
            }
        };

        let frame = &mut self.slice_history[index].frame;
        (frame.client_stats.target_timestamp == target_timestamp).then_some(frame)
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_packet_received(
        &mut self,
        frame_index: u64,
        target_timestamp: Duration,
        slice_id: u8,
        slice_count: u8,
    ) {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        let Some(frame) = self.slice_frame_mut(frame_index, target_timestamp, now) else {
            return;
        };
        if frame.slice_timing.t_first_slice_rx_ns.is_none() {
            frame.slice_timing.t_first_slice_rx_ns = Some(now_ns);
        }
        frame.slice_timing.slice_count = slice_count;
        frame.slice_timing.rx_mask |= 1u32 << slice_id;
        frame.slice_timing.t_last_slice_rx_ns = frame.slice_timing.t_last_slice_rx_ns.max(now_ns);
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_idr_requested(&mut self, frame_index: u64, slice_mask: u32) {
        if let Some(entry) = self
            .slice_history
            .iter_mut()
            .find(|entry| entry.frame_index == frame_index)
        {
            entry.frame.slice_timing.idr_requested_mask |= slice_mask;
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_decoded(
        &mut self,
        frame_index: u64,
        now: Instant,
        slice_id: u8,
        frame_completed: bool,
    ) {
        let now_ns = self.monotonic_ns(now);
        if let Some(entry) = self
            .slice_history
            .iter_mut()
            .find(|entry| entry.frame_index == frame_index)
        {
            let frame = &mut entry.frame;
            if frame.slice_timing.t_first_slice_dec_done_ns.is_none() {
                frame.slice_timing.t_first_slice_dec_done_ns = Some(now_ns);
            }
            frame.slice_timing.decoded_mask |= 1u32 << slice_id;
            frame.slice_timing.t_last_slice_dec_done_ns =
                frame.slice_timing.t_last_slice_dec_done_ns.max(now_ns);
            if frame_completed {
                frame.client_stats.video_decode =
                    now.saturating_duration_since(frame.video_packet_received);
            }
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_compositor_start(
        &mut self,
        frame_index: u64,
        decoded_mask: u32,
        carried_over_mask: u32,
    ) {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        if let Some(entry) = self
            .slice_history
            .iter_mut()
            .find(|entry| entry.frame_index == frame_index)
        {
            let frame = &mut entry.frame;
            frame.slice_timing.t_compositor_start_ns = now_ns;
            frame.slice_timing.decoded_mask |= decoded_mask;
            frame.slice_timing.carried_over_mask = carried_over_mask;
            frame.client_stats.video_decoder_queue = now.saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn slice_summary(&self, frame_index: u64) -> Option<SliceClientFrameMetrics> {
        let entry = self
            .slice_history
            .iter()
            .find(|entry| entry.frame_index == frame_index)?;
        let frame = &entry.frame;
        if frame.slice_timing.slice_count == 0 {
            return None;
        }
        let first_rx = frame.slice_timing.t_first_slice_rx_ns?;
        let first_dec = frame
            .slice_timing
            .t_first_slice_dec_done_ns
            .unwrap_or(first_rx);
        let input_ns = self.monotonic_ns(frame.input_acquired);
        Some(SliceClientFrameMetrics::from_timestamps(
            ClientFrameTimestampsNs {
                target_timestamp_ns: frame
                    .client_stats
                    .target_timestamp
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64,
                slice_count: frame.slice_timing.slice_count,
                rx_mask: frame.slice_timing.rx_mask,
                decoded_mask: frame.slice_timing.decoded_mask,
                carried_over_mask: frame.slice_timing.carried_over_mask,
                idr_requested_mask: frame.slice_timing.idr_requested_mask,
                t_input_acquired_ns: input_ns,
                t_first_slice_rx_ns: first_rx,
                t_last_slice_rx_ns: frame.slice_timing.t_last_slice_rx_ns.max(first_rx),
                t_first_slice_dec_done_ns: first_dec,
                t_last_slice_dec_done_ns: frame.slice_timing.t_last_slice_dec_done_ns.max(first_dec),
                t_compositor_start_ns: frame.slice_timing.t_compositor_start_ns,
                t_composite_present_ns: frame.slice_timing.t_composite_present_ns,
                vsync_queue_ns: frame.slice_timing.vsync_queue_ns,
            },
        ))
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_submit(
        &mut self,
        frame_index: u64,
        vsync_queue: Duration,
    ) -> Option<ClientStatistics> {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        let entry = self
            .slice_history
            .iter_mut()
            .find(|entry| entry.frame_index == frame_index)?;
        entry.frame.slice_timing.t_composite_present_ns = now_ns;
        entry.frame.slice_timing.vsync_queue_ns =
            vsync_queue.as_nanos().min(u128::from(u64::MAX)) as u64;
        let input_acquired = entry.frame.input_acquired;
        update_submit_timing(
            &mut entry.frame,
            input_acquired,
            now,
            vsync_queue,
            &mut self.prev_vsync,
            &mut self.total_pipeline_latency_average,
        );
        Some(entry.frame.client_stats.clone())
    }

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by ALVR and
    // should be reported by the VR runtime
    pub fn report_submit(&mut self, target_timestamp: Duration, vsync_queue: Duration) {
        let now = Instant::now();

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            let input_acquired = frame.input_acquired;
            update_submit_timing(
                frame,
                input_acquired,
                now,
                vsync_queue,
                &mut self.prev_vsync,
                &mut self.total_pipeline_latency_average,
            );
        }
    }

    pub fn summary(&self, target_timestamp: Duration) -> Option<ClientStatistics> {
        self.history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
            .map(|frame| frame.client_stats.clone())
    }

    // latency used for head prediction
    pub fn average_total_pipeline_latency(&self) -> Duration {
        self.total_pipeline_latency_average.get_average()
    }
}

fn update_submit_timing(
    frame: &mut HistoryFrame,
    input_acquired: Instant,
    now: Instant,
    vsync_queue: Duration,
    prev_vsync: &mut Instant,
    latency_average: &mut SlidingWindowAverage<Duration>,
) {
    frame.client_stats.rendering = now.saturating_duration_since(
        frame.video_packet_received
            + frame.client_stats.video_decode
            + frame.client_stats.video_decoder_queue,
    );
    frame.client_stats.vsync_queue = vsync_queue;
    frame.client_stats.total_pipeline_latency =
        now.saturating_duration_since(input_acquired) + vsync_queue;
    latency_average.submit_sample(frame.client_stats.total_pipeline_latency);

    let vsync = now + vsync_queue;
    frame.client_stats.frame_interval = vsync.saturating_duration_since(*prev_vsync);
    *prev_vsync = vsync;
}

#[cfg(all(test, feature = "slice-stream-gpl"))]
mod tests {
    use super::*;

    #[test]
    fn repeated_target_timestamp_keeps_distinct_slice_frames() {
        let mut stats = StatisticsManager::new(8);
        let target_timestamp = Duration::from_nanos(100);
        stats.report_input_acquired(target_timestamp);

        // Newer frame arrives first; both reuse one tracking timestamp.
        for frame_index in [2, 1] {
            stats.report_slice_packet_received(frame_index, target_timestamp, 0, 1);
            stats.report_slice_decoded(frame_index, Instant::now(), 0, true);
            stats.report_slice_compositor_start(frame_index, 1, 0);
        }

        for frame_index in [1, 2] {
            let submitted = stats
                .report_slice_submit(frame_index, Duration::ZERO)
                .expect("frame submitted");
            assert_eq!(submitted.target_timestamp, target_timestamp);
            let summary = stats.slice_summary(frame_index).expect("slice summary");
            assert_eq!(summary.target_timestamp_ns, 100);
            assert_eq!(summary.slice_count, 1);
        }
    }

    #[test]
    fn slice_history_is_bounded_and_idr_mask_targets_the_named_frame() {
        let mut stats = StatisticsManager::new(2);
        for frame_index in 1..=3 {
            stats.report_input_acquired(Duration::from_nanos(frame_index * 10));
            stats.report_slice_packet_received(
                frame_index,
                Duration::from_nanos(frame_index * 10),
                0,
                1,
            );
        }
        stats.report_slice_idr_requested(2, 1);

        assert_eq!(stats.slice_history.len(), 2);
        assert!(stats.slice_summary(1).is_none());
        assert_eq!(stats.slice_summary(2).unwrap().idr_requested_mask, 1);
        assert_eq!(stats.slice_summary(3).unwrap().idr_requested_mask, 0);
    }

    #[test]
    fn slice_latency_is_not_reported_without_the_pose_input_sample() {
        let mut stats = StatisticsManager::new(8);
        stats.report_slice_packet_received(10, Duration::from_nanos(123), 0, 1);
        assert!(stats.report_slice_submit(10, Duration::ZERO).is_none());
        assert!(stats.slice_summary(10).is_none());
    }
}
