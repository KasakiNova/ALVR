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

pub struct StatisticsManager {
    history_buffer: VecDeque<HistoryFrame>,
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
    pub fn report_slice_packet_received(
        &mut self,
        target_timestamp: Duration,
        slice_id: u8,
        slice_count: u8,
    ) {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            if frame.slice_timing.t_first_slice_rx_ns.is_none() {
                frame.video_packet_received = now;
                frame.slice_timing.t_first_slice_rx_ns = Some(now_ns);
            }
            frame.slice_timing.slice_count = slice_count;
            frame.slice_timing.rx_mask |= 1u32 << slice_id;
            frame.slice_timing.t_last_slice_rx_ns =
                frame.slice_timing.t_last_slice_rx_ns.max(now_ns);
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_idr_requested(&mut self, target_timestamp: Duration, slice_mask: u32) {
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.slice_timing.idr_requested_mask |= slice_mask;
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn report_slice_decoded(
        &mut self,
        target_timestamp: Duration,
        slice_id: u8,
        frame_completed: bool,
    ) {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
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
        target_timestamp: Duration,
        decoded_mask: u32,
        carried_over_mask: u32,
    ) {
        let now = Instant::now();
        let now_ns = self.monotonic_ns(now);
        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            frame.slice_timing.t_compositor_start_ns = now_ns;
            frame.slice_timing.decoded_mask |= decoded_mask;
            frame.slice_timing.carried_over_mask = carried_over_mask;
            frame.client_stats.video_decoder_queue = now.saturating_duration_since(
                frame.video_packet_received + frame.client_stats.video_decode,
            );
        }
    }

    #[cfg(feature = "slice-stream-gpl")]
    pub fn slice_summary(&self, target_timestamp: Duration) -> Option<SliceClientFrameMetrics> {
        let frame = self
            .history_buffer
            .iter()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)?;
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
                target_timestamp_ns: target_timestamp.as_nanos().min(u128::from(u64::MAX)) as u64,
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

    // vsync_queue is the latency between this call and the vsync. it cannot be measured by ALVR and
    // should be reported by the VR runtime
    pub fn report_submit(&mut self, target_timestamp: Duration, vsync_queue: Duration) {
        let now = Instant::now();
        #[cfg(feature = "slice-stream-gpl")]
        let now_ns = self.monotonic_ns(now);

        if let Some(frame) = self
            .history_buffer
            .iter_mut()
            .find(|frame| frame.client_stats.target_timestamp == target_timestamp)
        {
            #[cfg(feature = "slice-stream-gpl")]
            {
                frame.slice_timing.t_composite_present_ns = now_ns;
                frame.slice_timing.vsync_queue_ns =
                    vsync_queue.as_nanos().min(u128::from(u64::MAX)) as u64;
            }
            frame.client_stats.rendering = now.saturating_duration_since(
                frame.video_packet_received
                    + frame.client_stats.video_decode
                    + frame.client_stats.video_decoder_queue,
            );
            frame.client_stats.vsync_queue = vsync_queue;
            frame.client_stats.total_pipeline_latency =
                now.saturating_duration_since(frame.input_acquired) + vsync_queue;
            self.total_pipeline_latency_average
                .submit_sample(frame.client_stats.total_pipeline_latency);

            let vsync = now + vsync_queue;
            frame.client_stats.frame_interval = vsync.saturating_duration_since(self.prev_vsync);
            self.prev_vsync = vsync;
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
