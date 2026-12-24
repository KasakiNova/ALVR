#[cfg(target_os = "android")]
mod android;

use alvr_common::anyhow::Result;
#[cfg(target_os = "android")]
use alvr_graphics::{DecodedVideoSurface, VideoBufferInvalidations};
#[cfg(target_os = "android")]
use std::{os::fd::OwnedFd, sync::Arc};

#[cfg(target_os = "android")]
#[derive(Clone)]
pub struct DecoderGraphics {
    pub native_fence_sync: bool,
    pub buffer_invalidations: Arc<VideoBufferInvalidations>,
}
#[cfg(feature = "slice-stream-gpl")]
use alvr_graphics::DecodedSliceSurface;
use alvr_session::{CodecType, MediacodecProperty};
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{SliceColorSpace, SliceStreamConfig};
use std::time::{Duration, Instant};

#[derive(Clone, Default, PartialEq)]
pub struct VideoDecoderConfig {
    pub codec: CodecType,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub options: Vec<(String, MediacodecProperty)>,
    pub config_buffer: Vec<u8>,
}

pub struct VideoDecoderSink {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSink,
}

impl VideoDecoderSink {
    // returns true if frame has been successfully enqueued
    #[allow(unused_variables)]
    pub fn push_nal(&mut self, timestamp: Duration, nal: &[u8]) -> bool {
        #[cfg(target_os = "android")]
        {
            alvr_common::show_err(self.inner.push_frame_nal(timestamp, nal)).unwrap_or(false)
        }
        #[cfg(not(target_os = "android"))]
        false
    }
}

pub struct VideoDecoderSource {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSource,
}

impl VideoDecoderSource {
    /// If a frame is available, return the timestamp and the AHardwareBuffer.
    pub fn get_frame(&mut self) -> Option<(Duration, *mut std::ffi::c_void)> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame(None).map(|(timestamp, buffer, _)| (timestamp, buffer))
        }
        #[cfg(not(target_os = "android"))]
        None
    }

    #[cfg(target_os = "android")]
    pub fn render_surface(&mut self) -> Option<DecodedVideoSurface> {
        self.inner.render_surface()
    }

    #[cfg(target_os = "android")]
    pub fn release_rendered_frame(&mut self, fence: Option<OwnedFd>) -> bool {
        self.inner.release_rendered_frame(fence)
    }

    #[cfg(target_os = "android")]
    pub fn take_reader_metrics(&mut self) -> VideoReaderMetrics {
        self.inner.take_reader_metrics()
    }

    /// Wait until `deadline` for a frame, returning its timestamp, buffer and local ready time.
    #[allow(unused_variables)]
    pub fn wait_for_frame(
        &mut self,
        deadline: Instant,
    ) -> Option<(Duration, *mut std::ffi::c_void, Instant)> {
        #[cfg(target_os = "android")]
        {
            self.inner.dequeue_frame(Some(deadline))
        }
        #[cfg(not(target_os = "android"))]
        None
    }
}

// report_frame_decoded: (target_timestamp: Duration) -> ()
#[allow(unused_variables)]
pub fn create_decoder(
    config: VideoDecoderConfig,
    #[cfg(target_os = "android")] graphics: Option<DecoderGraphics>,
    report_frame_decoded: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> (VideoDecoderSink, VideoDecoderSource) {
    #[cfg(target_os = "android")]
    {
        let (sink, source) = android::video_decoder_split(
            config.clone(),
            config.config_buffer,
            graphics,
            report_frame_decoded,
        )
        .unwrap();

        (
            VideoDecoderSink { inner: sink },
            VideoDecoderSource { inner: source },
        )
    }
    #[cfg(not(target_os = "android"))]
    (VideoDecoderSink {}, VideoDecoderSource {})
}

#[cfg(feature = "slice-stream-gpl")]
#[derive(Clone)]
pub struct SliceDecoderPoolConfig {
    pub codec: CodecType,
    pub slice_config: SliceStreamConfig,
    pub force_software_decoder: bool,
    pub max_buffering_frames: f32,
    pub buffering_history_weight: f32,
    pub options: Vec<(String, MediacodecProperty)>,
    pub frame_interval: Duration,
    pub fallback_fix_limited_range: bool,
    pub layout_mode: &'static str,
    #[cfg(target_os = "android")]
    pub native_fence_sync: bool,
    #[cfg(target_os = "android")]
    pub buffer_invalidations: Arc<VideoBufferInvalidations>,
}

#[cfg(feature = "slice-stream-gpl")]
#[derive(Debug, Clone)]
pub enum SliceDecoderEvent {
    SliceDecoded {
        frame_index: u64,
        timestamp: Duration,
        ready_at: Instant,
        slice_id: u8,
        frame_completed: bool,
    },
    SliceError {
        slice_id: u8,
        is_malformed: bool,
        detail: String,
    },
    FatalError(String),
}

#[cfg(feature = "slice-stream-gpl")]
pub struct AssembledSliceFrame {
    pub frame_index: u64,
    pub timestamp: Duration,
    pub ready_at: Instant,
    pub surfaces: Vec<DecodedSliceSurface>,
    pub decoded_mask: u32,
    pub carried_over_mask: u32,
    pub is_carryover_partial: bool,
}

#[cfg(target_os = "android")]
#[derive(Default)]
pub struct VideoReaderMetrics {
    pub max_images_acquired_errs: u64,
    pub acquire_dup_errors: u64,
    pub rel_ok: u64,
    pub rel_err: u64,
}

#[cfg(feature = "slice-stream-gpl")]
pub struct SliceDecoderSliceSink {
    #[cfg(target_os = "android")]
    inner: android::VideoDecoderSink,
}

#[cfg(feature = "slice-stream-gpl")]
impl SliceDecoderSliceSink {
    #[allow(unused_variables)]
    pub fn push_nal(&mut self, frame_index: u64, timestamp: Duration, nal: &[u8]) -> bool {
        #[cfg(target_os = "android")]
        {
            alvr_common::show_err(self.inner.push_slice_frame_nal(frame_index, timestamp, nal))
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "android"))]
        false
    }
}

#[cfg(feature = "slice-stream-gpl")]
pub struct SliceDecoderPoolSource {
    #[cfg(target_os = "android")]
    inner: android::SliceDecoderPoolSource,
}

#[cfg(feature = "slice-stream-gpl")]
impl SliceDecoderPoolSource {
    #[allow(unused_variables)]
    pub fn initialize_slice(
        &mut self,
        slice_id: u8,
        codec: CodecType,
        csd_0: Vec<u8>,
        encoded_width: u32,
        encoded_height: u32,
        color_space: SliceColorSpace,
    ) -> Result<Option<SliceDecoderSliceSink>> {
        #[cfg(target_os = "android")]
        {
            Ok(self
                .inner
                .initialize_slice(
                    slice_id,
                    codec,
                    csd_0,
                    encoded_width,
                    encoded_height,
                    color_space,
                )?
                .map(|inner| SliceDecoderSliceSink { inner }))
        }
        #[cfg(not(target_os = "android"))]
        Ok(None)
    }

    #[allow(unused_variables)]
    pub fn wait_for_assembled_frame(&mut self, deadline: Instant) -> Option<AssembledSliceFrame> {
        #[cfg(target_os = "android")]
        {
            self.inner.wait_for_assembled_frame(deadline)
        }
        #[cfg(not(target_os = "android"))]
        None
    }

    #[cfg(target_os = "android")]
    pub fn recycle_surfaces(&mut self, surfaces: Vec<DecodedSliceSurface>) {
        self.inner.recycle_surfaces(surfaces);
    }

    #[cfg(target_os = "android")]
    pub fn release_completed_frame(&mut self, completion: alvr_graphics::SliceCompletion) -> bool {
        self.inner.release_completed_frame(completion)
    }

    #[cfg(target_os = "android")]
    pub fn take_reader_metrics(&mut self) -> VideoReaderMetrics {
        self.inner.take_reader_metrics()
    }
}

#[cfg(feature = "slice-stream-gpl")]
#[allow(unused_variables)]
pub fn create_slice_decoder_pool(
    config: SliceDecoderPoolConfig,
    event_callback: impl Fn(SliceDecoderEvent) + Send + Sync + 'static,
) -> Result<SliceDecoderPoolSource> {
    #[cfg(target_os = "android")]
    {
        Ok(SliceDecoderPoolSource {
            inner: android::SliceDecoderPoolSource::new(config, event_callback)?,
        })
    }
    #[cfg(not(target_os = "android"))]
    Ok(SliceDecoderPoolSource {})
}

#[cfg(all(feature = "slice-stream-gpl", any(target_os = "android", test)))]
fn take_pending_slice_frame(
    pending: &mut std::collections::VecDeque<(u64, u64, u64)>,
    seq: u64,
) -> Option<(u64, u64)> {
    // Out-of-order callbacks must not discard the earlier frame's association.
    let position = pending.iter().position(|&(entry_seq, _, _)| entry_seq == seq)?;
    let (_, frame_index, timestamp_ns) = pending.remove(position)?;
    Some((frame_index, timestamp_ns))
}

#[cfg(all(test, feature = "slice-stream-gpl"))]
mod slice_pts_tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn fake_pts_keeps_repeated_pose_timestamps_and_out_of_order_outputs() {
        let mut pending = VecDeque::from([(1, 10, 100), (2, 11, 100), (3, 12, 200)]);
        assert_eq!(take_pending_slice_frame(&mut pending, 2), Some((11, 100)));
        assert_eq!(take_pending_slice_frame(&mut pending, 1), Some((10, 100)));
        assert_eq!(take_pending_slice_frame(&mut pending, 3), Some((12, 200)));
        assert_eq!(take_pending_slice_frame(&mut pending, 3), None);
    }
}

#[cfg(any(target_os = "android", test))]
fn release_rendered_image<T, F>(
    current: &mut Option<T>,
    fence: Option<F>,
    release: impl FnOnce(T, F),
) -> bool {
    let Some(fence) = fence else {
        return false;
    };
    release(current.take().unwrap(), fence);
    true
}

#[cfg(test)]
#[test]
fn failed_completion_keeps_rendered_image_pinned_until_release() {
    let mut pinned = Some(String::from("rendered image"));
    assert!(!release_rendered_image(&mut pinned, None::<u32>, |_, _| {
        panic!("released a sampled image without a fence");
    }));
    assert_eq!(pinned.as_deref(), Some("rendered image"));
    assert!(release_rendered_image(&mut pinned, Some(7), |image, fence| {
        assert_eq!((image.as_str(), fence), ("rendered image", 7));
    }));
    assert!(pinned.is_none());
}
