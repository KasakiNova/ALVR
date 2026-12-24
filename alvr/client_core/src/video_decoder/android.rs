use super::{DecoderGraphics, VideoDecoderConfig, VideoReaderMetrics, release_rendered_image};
#[cfg(feature = "slice-stream-gpl")]
use super::{AssembledSliceFrame, SliceDecoderEvent, SliceDecoderPoolConfig, take_pending_slice_frame};
use alvr_common::{
    RelaxedAtomic, ToAny,
    anyhow::{Context, Result, anyhow, bail},
    error, info,
    parking_lot::{Condvar, Mutex},
    warn,
};
#[cfg(feature = "slice-stream-gpl")]
use alvr_common::parking_lot::RwLock;
use alvr_graphics::{DecodedVideoSurface, VideoBufferInvalidations, hardware_buffer_key};
#[cfg(feature = "slice-stream-gpl")]
use alvr_graphics::{DecodedSliceSurface, SliceCompletion, effective_slice_fix_limited_range};
use alvr_session::{CodecType, MediacodecPropType};
#[cfg(feature = "slice-stream-gpl")]
use alvr_session::MediacodecProperty;
#[cfg(feature = "slice-stream-gpl")]
use alvr_slice_stream::{
    AssemblerConfig, BufferExtent, ColorStandard, CropRect, SliceColorSpace, SliceFrameAssembler,
    assembler::{DEFAULT_MAX_READER_IMAGES, DEFAULT_WINDOW_SLOTS},
};
use ndk::{
    hardware_buffer::HardwareBufferUsage,
    media::{
        image_reader::{AcquireResult, Image, ImageFormat, ImageReader},
        media_codec::{
            DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodec,
            MediaCodecDirection, MediaFormat,
        },
    },
};
#[cfg(feature = "slice-stream-gpl")]
use ndk::media::media_codec::AsyncNotifyCallback;
use ndk::media_error::MediaError;
use std::{
    collections::VecDeque,
    ffi::c_void,
    ops::Deref,
    os::fd::OwnedFd,
    ptr,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(feature = "slice-stream-gpl")]
use std::sync::atomic::{AtomicBool, AtomicU32};

const MAX_BUFFERING_FRAMES: usize = 10;
const INPUT_BUFFER_DEQUEUE_TIMEOUT: Duration = Duration::from_millis(4);

struct FakeThreadSafe<T>(T);
unsafe impl<T> Send for FakeThreadSafe<T> {}
unsafe impl<T> Sync for FakeThreadSafe<T> {}

impl<T> Deref for FakeThreadSafe<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

type SharedMediaCodec = Arc<FakeThreadSafe<MediaCodec>>;

pub struct VideoDecoderSink {
    inner: Arc<Mutex<Option<SharedMediaCodec>>>,
    #[cfg(feature = "slice-stream-gpl")]
    slice_async: Option<Arc<SliceAsyncInput>>,
}

unsafe impl Send for VideoDecoderSink {}

impl VideoDecoderSink {
    #[cfg(feature = "slice-stream-gpl")]
    pub fn push_slice_frame_nal(
        &mut self,
        frame_index: u64,
        timestamp: Duration,
        data: &[u8],
    ) -> Result<bool> {
        if let Some(async_input) = &self.slice_async {
            async_input.push_frame_nal(frame_index, timestamp, data)
        } else {
            Ok(false)
        }
    }

    // Block until an input buffer is available or timeout is reached. Returns false if timeout.
    pub fn push_frame_nal(&mut self, timestamp: Duration, data: &[u8]) -> Result<bool> {
        let Some(decoder) = self.inner.lock().as_ref().map(Arc::clone) else {
            // This might happen only during destruction
            return Ok(false);
        };

        match decoder.dequeue_input_buffer(INPUT_BUFFER_DEQUEUE_TIMEOUT) {
            Ok(DequeuedInputBufferResult::Buffer(mut buffer)) => {
                unsafe {
                    ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        buffer.buffer_mut().as_mut_ptr().cast(),
                        data.len(),
                    )
                };

                // NB: the function expects the timestamp in micros, but nanos is used to have
                // complete precision, so when converted back to Duration it can compare correctly
                // to other Durations
                decoder.queue_input_buffer(buffer, 0, data.len(), timestamp.as_nanos() as _, 0)?;

                Ok(true)
            }
            Ok(DequeuedInputBufferResult::TryAgainLater) => Ok(false),
            Err(e) => bail!("{e}"),
        }
    }
}

struct QueuedImage {
    timestamp: Duration,
    ready_at: Instant,
    image: AcquiredImage,
    hardware_buffer: *mut c_void,
}
unsafe impl Send for QueuedImage {}

// Access the image queue synchronously.
pub struct VideoDecoderSource {
    running: Arc<RelaxedAtomic>,
    dequeue_thread: Option<JoinHandle<()>>,
    image_queue: Arc<Mutex<VecDeque<QueuedImage>>>,
    image_available_notifier: Arc<Condvar>,
    // Held separately from `image_queue` so `ImageReader` callback overflow/error eviction can
    // never drop the AImage/AHardwareBuffer currently being rendered on the render thread.
    current_image: Option<QueuedImage>,
    reader_generation: Option<u64>,
    max_images_acquired_errs: Arc<AtomicU64>,
    metrics: VideoReaderMetrics,
    source_dropped: Arc<(Mutex<bool>, Condvar)>,
    config: VideoDecoderConfig,
    buffering_running_average: f32,
}

unsafe impl Send for VideoDecoderSource {}

impl VideoDecoderSource {
    // The application MUST finish using the returned buffer before calling this function again
    pub fn dequeue_frame(
        &mut self,
        deadline: Option<Instant>,
    ) -> Option<(Duration, *mut c_void, Instant)> {
        // Previous image is released and ready to be reused by the decoder
        self.current_image = None;

        let mut image_queue_lock = self.image_queue.lock();

        if image_queue_lock.is_empty()
            && let Some(deadline) = deadline
        {
            while image_queue_lock.is_empty() && self.running.value() {
                if self
                    .image_available_notifier
                    .wait_until(&mut image_queue_lock, deadline)
                    .timed_out()
                {
                    break;
                }
            }
        }

        // Update running average once per display frame to give more weight to recent samples
        self.buffering_running_average = self.buffering_running_average
            * self.config.buffering_history_weight
            + image_queue_lock.len() as f32 * (1. - self.config.buffering_history_weight);
        let skipped = if self.buffering_running_average > self.config.max_buffering_frames
            && image_queue_lock.len() > 1
        {
            image_queue_lock.pop_front()
        } else {
            None
        };
        self.current_image = image_queue_lock.pop_front();
        drop(image_queue_lock);
        // Returning a skipped AImage to the reader must not block the producer.
        drop(skipped);

        self.current_image
            .as_ref()
            .map(|image| (image.timestamp, image.hardware_buffer, image.ready_at))
    }
}

impl VideoDecoderSource {
    pub fn render_surface(&mut self) -> Option<DecodedVideoSurface> {
        let image = self.current_image.as_ref()?;
        let generation = self.reader_generation?;
        match image.image.surface(generation, image.hardware_buffer) {
            Ok(surface) => Some(surface),
            Err(_) => {
                self.metrics.acquire_dup_errors += 1;
                None
            }
        }
    }

    pub fn release_rendered_frame(&mut self, fence: Option<OwnedFd>) -> bool {
        let released = release_rendered_image(&mut self.current_image, fence, |image, fd| {
            image.image.release(fd);
        });
        if released {
            self.metrics.rel_ok += 1;
        } else {
            self.metrics.rel_err += 1;
        }
        released
    }

    pub fn take_reader_metrics(&mut self) -> VideoReaderMetrics {
        let mut metrics = std::mem::take(&mut self.metrics);
        metrics.max_images_acquired_errs = self.max_images_acquired_errs.swap(0, Ordering::Relaxed);
        metrics
    }
}

impl Drop for VideoDecoderSource {
    fn drop(&mut self) {
        self.current_image = None;
        self.running.set(false);
        self.image_available_notifier.notify_all();

        let (dropped, notify) = &*self.source_dropped;
        *dropped.lock() = true;
        notify.notify_one();

        // Destruction of decoder, buffered images and ImageReader
        self.dequeue_thread.take().map(|t| t.join());
    }
}

fn mime_for_codec(codec: CodecType) -> &'static str {
    match codec {
        CodecType::H264 => "video/avc",
        CodecType::Hevc => "video/hevc",
        CodecType::AV1 => "video/av01",
    }
}

// Attempts to create a MediaCodec, and then configure and start it.
fn decoder_setup(
    codec_type: CodecType,
    is_software: bool,
    format: &MediaFormat,
    image_reader: &ImageReader,
) -> Result<MediaCodec> {
    let decoder = if is_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
        };
        MediaCodec::from_codec_name(&sw_codec_name)
            .ok_or(anyhow!("no such codec: {}", &sw_codec_name))?
    } else {
        let mime = mime_for_codec(codec_type);
        MediaCodec::from_decoder_type(&mime)
            .ok_or(anyhow!("unable to find decoder for mime type: {}", &mime))?
    };
    decoder
        .configure(
            &format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        )
        .with_context(|| format!("failed to configure decoder"))?;

    decoder
        .start()
        .with_context(|| format!("failed to start decoder"))?;

    Ok(decoder)
}

// Since we leak the ImageReader, and we pass frame_result_callback to it which contains a reference
// to ClientCoreContext, to avoid circular references we need to use a Weak reference.
fn decoder_lifecycle(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    frame_result_callback: Weak<impl Fn(Result<Duration>) + Send + Sync + 'static>,
    running: Arc<RelaxedAtomic>,
    decoder_sink: Arc<Mutex<Option<SharedMediaCodec>>>,
    decoder_ready_notifier: Arc<Condvar>,
    image_queue: Arc<Mutex<VecDeque<QueuedImage>>>,
    image_available_notifier: Arc<Condvar>,
    image_reader: &mut ImageReader,
    native_fence_sync: bool,
    max_images_acquired_errs: Arc<AtomicU64>,
) -> Result<()> {
    // 2x: keep the target buffering in the middle of the max amount of queuable frames, while
    // leaving headroom for `current_image` and the next acquire within `MAX_BUFFERING_FRAMES`.
    let available_buffering_frames =
        ((2. * config.max_buffering_frames).ceil() as usize).clamp(1, MAX_BUFFERING_FRAMES - 2);

    image_reader.set_image_listener(Box::new({
        let image_queue = Arc::clone(&image_queue);
        let image_available_notifier = Arc::clone(&image_available_notifier);
        let running = Arc::clone(&running);
        move |image_reader| {
            let mut image_queue_lock = image_queue.lock();

            if !running.value() {
                return;
            }

            if image_queue_lock.len() >= available_buffering_frames {
                warn!("Video frame queue overflow!");
                image_queue_lock.pop_front();
            }

            match acquire_image(image_reader, native_fence_sync) {
                Ok(AcquireResult::Image(image)) => {
                    let handle = image.image.as_ref().unwrap();
                    let (Ok(timestamp), Ok(buffer)) = (handle.timestamp(), handle.hardware_buffer()) else {
                        return;
                    };
                    let timestamp = Duration::from_nanos(timestamp as u64);
                    let hardware_buffer = buffer.as_ptr().cast();

                    if let Some(callback) = frame_result_callback.upgrade() {
                        callback(Ok(timestamp));
                    }

                    image_queue_lock.push_back(QueuedImage {
                        timestamp,
                        ready_at: Instant::now(),
                        image,
                        hardware_buffer,
                    });
                    image_available_notifier.notify_one();
                }
                Ok(AcquireResult::NoBufferAvailable) => (),
                Ok(AcquireResult::MaxImagesAcquired) => {
                    max_images_acquired_errs.fetch_add(1, Ordering::Relaxed);
                    image_queue_lock.pop_front();
                }
                Err(e) => {
                    error!("ImageReader error: {e}");

                    image_queue_lock.clear();
                }
            }
        }
    }))?;

    let mime = mime_for_codec(config.codec);

    let mut format = MediaFormat::new();
    format.set_str("mime", mime);
    // Given https://github.com/alvr-org/ALVR/pull/1933#discussion_r1431902906 - change at own risk.
    // It might be harmless, it might not be, but it's definitely a risk.
    format.set_i32("width", 512);
    format.set_i32("height", 1024);
    format.set_buffer("csd-0", &csd_0);

    for (key, prop) in &config.options {
        let maybe_error = match prop.ty {
            MediacodecPropType::Float => prop
                .value
                .parse()
                .map(|value| format.set_f32(key, value))
                .to_any(),
            MediacodecPropType::Int32 => prop
                .value
                .parse()
                .map(|value| format.set_i32(key, value))
                .to_any(),
            MediacodecPropType::Int64 => prop
                .value
                .parse()
                .map(|value| format.set_i64(key, value))
                .to_any(),
            MediacodecPropType::String => Ok(format.set_str(key, &prop.value)),
        };

        if let Err(e) = maybe_error {
            error!("Failed to set property {key} to {}: {e}", prop.value);
        }
    }

    info!("Using AMediaCodec format:{} ", format);

    let decoder = if config.force_software_decoder {
        decoder_setup(config.codec, true, &format, &image_reader)?
    } else {
        // Hardware decoders sometimes fail at the CSD-0.
        // May as well fall back if this occurs.
        match decoder_setup(config.codec, false, &format, &image_reader) {
            Ok(d) => d,
            Err(e) => {
                // would be "warn!" but this is a severe caveat and a pretty major error.
                error!("Attempting software fallback due to error in default decoder: {e:#}");

                decoder_setup(config.codec, true, &format, &image_reader)?
            }
        }
    };

    let decoder = Arc::new(FakeThreadSafe(decoder));

    {
        let mut decoder_lock = decoder_sink.lock();

        *decoder_lock = Some(Arc::clone(&decoder));

        decoder_ready_notifier.notify_one();
    }

    let mut error_counter = 0;
    while running.value() {
        match decoder.dequeue_output_buffer(Duration::from_millis(1)) {
            Ok(DequeuedOutputBufferInfoResult::Buffer(buffer)) => {
                // The buffer timestamp is actually nanoseconds
                let presentation_time_ns = buffer.info().presentation_time_us();

                if let Err(e) = decoder.release_output_buffer_at_time(buffer, presentation_time_ns)
                {
                    error!("Decoder dequeue error: {e}");
                }
            }
            Ok(DequeuedOutputBufferInfoResult::TryAgainLater) => continue,
            Ok(i) => info!("Decoder dequeue event: {i:?}"),
            Err(e) => {
                error!("Decoder dequeue error: {e}");

                error_counter += 1;
                if error_counter > 10 {
                    bail!("Too many decoder errors: {e}");
                }

                // lessen logcat flood (just in case)
                thread::sleep(Duration::from_millis(50));

                continue;
            }
        }

        error_counter = 0;
    }

    // Destroy all resources
    decoder_sink.lock().take(); // Make sure the shared ref is deleted first
    decoder.stop()?;
    drop(decoder);

    Ok(())
}

// Create a sink/source pair
pub fn video_decoder_split(
    config: VideoDecoderConfig,
    csd_0: Vec<u8>,
    graphics: Option<DecoderGraphics>,
    frame_result_callback: impl Fn(Result<Duration>) + Send + Sync + 'static,
) -> Result<(VideoDecoderSink, VideoDecoderSource)> {
    let running = Arc::new(RelaxedAtomic::new(true));
    let decoder_sink = Arc::new(Mutex::new(None::<SharedMediaCodec>));
    let decoder_ready_notifier = Arc::new(Condvar::new());
    let image_queue = Arc::new(Mutex::new(VecDeque::<QueuedImage>::new()));
    let image_available_notifier = Arc::new(Condvar::new());

    let generation = graphics.as_ref().map(|graphics| ReaderGeneration::new(Arc::clone(&graphics.buffer_invalidations)));
    let reader_generation = generation.as_ref().map(|generation| generation.0);
    let native_fence_sync = graphics.is_some_and(|graphics| graphics.native_fence_sync);
    let max_images_acquired_errs = Arc::new(AtomicU64::new(0));
    let source_dropped = Arc::new((Mutex::new(false), Condvar::new()));
    let dequeue_thread = thread::spawn({
        let source_dropped = Arc::clone(&source_dropped);
        let max_images_acquired_errs = Arc::clone(&max_images_acquired_errs);
        let config = config.clone();
        let running = Arc::clone(&running);
        let decoder_sink = Arc::clone(&decoder_sink);
        let decoder_ready_notifier = Arc::clone(&decoder_ready_notifier);
        let image_queue = Arc::clone(&image_queue);
        let image_available_notifier = Arc::clone(&image_available_notifier);
        move || {
            let generation = generation;
            let mut image_reader = match ImageReader::new_with_usage(
                1,
                1,
                ImageFormat::PRIVATE,
                HardwareBufferUsage::GPU_SAMPLED_IMAGE,
                MAX_BUFFERING_FRAMES as i32,
            ) {
                Ok(reader) => reader,
                Err(e) => {
                    frame_result_callback(Err(anyhow!("{e}")));
                    running.set(false);
                    {
                        let _decoder_lock = decoder_sink.lock();
                        decoder_ready_notifier.notify_one();
                    }
                    {
                        let _queue_lock = image_queue.lock();
                        image_available_notifier.notify_all();
                    }
                    return;
                }
            };

            let frame_result_callback = Arc::new(frame_result_callback);

            if let Err(e) = register_buffer_removal(&mut image_reader, generation.as_ref()).map_err(Into::into).and_then(|()| decoder_lifecycle(
                config,
                csd_0,
                Arc::downgrade(&frame_result_callback),
                Arc::clone(&running),
                Arc::clone(&decoder_sink),
                Arc::clone(&decoder_ready_notifier),
                Arc::clone(&image_queue),
                Arc::clone(&image_available_notifier),
                &mut image_reader,
                native_fence_sync,
                max_images_acquired_errs,
            )) {
                frame_result_callback(Err(e));
            }

            running.set(false);
            {
                let _decoder_lock = decoder_sink.lock();
                decoder_ready_notifier.notify_one();
            }
            {
                let mut queue_lock = image_queue.lock();
                queue_lock.clear();
                image_available_notifier.notify_all();
            }
            // The current AImage can outlive a decoder error. Its ImageReader cannot.
            let (dropped, notify) = &*source_dropped;
            let mut dropped = dropped.lock();
            while !*dropped {
                notify.wait(&mut dropped);
            }
        }
    });

    // Make sure the decoder is ready: we don't want to try to enqueue frame and lose them, to avoid
    // image corruption.
    {
        let mut decoder_lock = decoder_sink.lock();

        if decoder_lock.is_none() && running.value() {
            decoder_ready_notifier.wait(&mut decoder_lock);
        }
    }

    let sink = VideoDecoderSink {
        inner: decoder_sink,
        #[cfg(feature = "slice-stream-gpl")]
        slice_async: None,
    };
    let source = VideoDecoderSource {
        running,
        dequeue_thread: Some(dequeue_thread),
        image_queue,
        image_available_notifier,
        current_image: None,
        reader_generation,
        max_images_acquired_errs,
        metrics: VideoReaderMetrics::default(),
        source_dropped,
        config,
        buffering_running_average: 0.0,
    };

    Ok((sink, source))
}

// Adapted from WiVRn (client/decoder/android/android_decoder.cpp):
// Pass realistic 10 ms microsecond PTS steps to AMediaCodec (so vendor VPU clock/low-latency
// heuristics see ~100 Hz pacing instead of 11-second gaps from raw nanosecond timestamps) and
// resolve the original frame index and target_timestamp_ns when AImageReader delivers the buffer.
// Timestamps alone cannot identify the frame because the server may reuse one tracking timestamp.
#[cfg(feature = "slice-stream-gpl")]
const SLICE_PTS_STEP_US: u64 = 10_000;
#[cfg(feature = "slice-stream-gpl")]
const SLICE_PTS_STEP_NS: u64 = SLICE_PTS_STEP_US * 1_000;
#[cfg(feature = "slice-stream-gpl")]
const SLICE_PTS_ROUNDING_NS: u64 = SLICE_PTS_STEP_NS / 2;
#[cfg(feature = "slice-stream-gpl")]
const MAX_PENDING_SLICE_TIMESTAMPS: usize = 64;

#[cfg(feature = "slice-stream-gpl")]
fn monotonic_ns(epoch: Instant) -> u64 {
    Instant::now()
        .saturating_duration_since(epoch)
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(feature = "slice-stream-gpl")]
struct SliceAsyncInput {
    slice_id: u8,
    running: Arc<RelaxedAtomic>,
    codec: Arc<RwLock<Option<SharedMediaCodec>>>,
    available_inputs: Arc<Mutex<VecDeque<usize>>>,
    input_available_cv: Arc<Condvar>,
    pending_timestamps: Arc<Mutex<VecDeque<(u64, u64, u64)>>>,
    next_seq: AtomicU64,
}

#[cfg(feature = "slice-stream-gpl")]
impl SliceAsyncInput {
    fn wake_all(&self) {
        let _guard = self.available_inputs.lock();
        self.input_available_cv.notify_all();
    }

    // Adapted from WiVRn (client/decoder/android/android_decoder.cpp):
    // consumes an input buffer index pre-notified by on_input_available without polling
    // dequeueInputBuffer, eliminating input/output lock contention on AMediaCodec.
    fn push_frame_nal(
        &self,
        frame_index: u64,
        timestamp: Duration,
        data: &[u8],
    ) -> Result<bool> {
        if !self.running.value() {
            return Ok(false);
        }

        let index = {
            let mut queue = self.available_inputs.lock();
            if queue.is_empty() {
                let deadline = Instant::now() + INPUT_BUFFER_DEQUEUE_TIMEOUT;
                while queue.is_empty() && self.running.value() {
                    if self
                        .input_available_cv
                        .wait_until(&mut queue, deadline)
                        .timed_out()
                    {
                        break;
                    }
                }
            }
            if !self.running.value() {
                return Ok(false);
            }
            match queue.pop_front() {
                Some(idx) => idx,
                None => return Ok(false),
            }
        };

        let codec_guard = self.codec.read();
        let Some(decoder) = codec_guard.as_ref() else {
            return Ok(false);
        };

        let Some(buf) = decoder.input_buffer(index) else {
            warn!(
                "[slice-stream] slice {} input_buffer({index}) returned None",
                self.slice_id
            );
            return Ok(false);
        };
        if data.len() > buf.len() {
            error!(
                "[slice-stream] slice {} NAL size {} exceeds input buffer capacity {}; dropping",
                self.slice_id,
                data.len(),
                buf.len()
            );
            let mut queue = self.available_inputs.lock();
            queue.push_front(index);
            self.input_available_cv.notify_one();
            return Ok(false);
        }

        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), buf.as_mut_ptr().cast(), data.len());
        }

        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let pts_us = seq.saturating_mul(SLICE_PTS_STEP_US);
        let ts_ns = timestamp.as_nanos().min(u128::from(u64::MAX)) as u64;
        {
            let mut pending = self.pending_timestamps.lock();
            while pending.len() >= MAX_PENDING_SLICE_TIMESTAMPS {
                pending.pop_front();
            }
            pending.push_back((seq, frame_index, ts_ns));
        }

        if let Err(e) = decoder.queue_input_buffer_by_index(index, 0, data.len(), pts_us, 0) {
            let _ = take_pending_slice_frame(&mut self.pending_timestamps.lock(), seq);
            bail!(
                "[slice-stream] slice {} queue_input_buffer_by_index failed: {e}",
                self.slice_id
            );
        }

        Ok(true)
    }
}

#[cfg(feature = "slice-stream-gpl")]
enum SliceWorkerJob {
    ReleaseOutput(usize),
    Shutdown,
}

#[cfg(feature = "slice-stream-gpl")]
struct DecodedSliceImage {
    frame_index: u64,
    slice_id: u8,
    image: AcquiredImage,
    reader_generation: u64,
    hardware_buffer: *mut c_void,
    buffer_extent: BufferExtent,
    crop_rect: CropRect,
    color_standard: ColorStandard,
    raw_range: Option<i32>,
}

#[cfg(feature = "slice-stream-gpl")]
unsafe impl Send for DecodedSliceImage {}

struct AcquiredImage {
    image: Option<Image>,
    acquire_fence: Option<OwnedFd>,
}

impl AcquiredImage {
    fn surface(&self, reader_generation: u64, hardware_buffer: *mut c_void) -> std::io::Result<DecodedVideoSurface> {
        // Retain the producer fence so discarding an unsampled image preserves its pending write.
        let acquire_fence = self.acquire_fence.as_ref().map(OwnedFd::try_clone).transpose()?;
        Ok(DecodedVideoSurface {
            hardware_buffer,
            acquire_fence,
            reader_generation,
            buffer_key: unsafe { hardware_buffer_key(hardware_buffer) },
        })
    }

    fn release(mut self, fence: OwnedFd) {
        self.image.take().unwrap().delete_async(fence);
    }
}

impl Drop for AcquiredImage {
    fn drop(&mut self) {
        if let (Some(image), Some(fd)) = (self.image.take(), self.acquire_fence.take()) {
            // A discarded async acquire still carries the producer's pending write.
            image.delete_async(fd);
        }
    }
}

fn acquire_image(reader: &ImageReader, native_fence_sync: bool) -> Result<AcquireResult<AcquiredImage>, MediaError> {
    let acquired = if native_fence_sync {
        // Only queue/allocation metadata may be read until the render thread waits on the fence.
        unsafe { reader.acquire_next_image_async() }?
    } else {
        match reader.acquire_next_image()? {
            AcquireResult::Image(image) => AcquireResult::Image((image, None)),
            AcquireResult::NoBufferAvailable => AcquireResult::NoBufferAvailable,
            AcquireResult::MaxImagesAcquired => AcquireResult::MaxImagesAcquired,
        }
    };
    Ok(match acquired {
        AcquireResult::Image((image, acquire_fence)) => AcquireResult::Image(AcquiredImage { image: Some(image), acquire_fence }),
        AcquireResult::NoBufferAvailable => AcquireResult::NoBufferAvailable,
        AcquireResult::MaxImagesAcquired => AcquireResult::MaxImagesAcquired,
    })
}

struct ReaderGeneration(u64, Arc<VideoBufferInvalidations>);

impl ReaderGeneration {
    fn new(invalidations: Arc<VideoBufferInvalidations>) -> Self {
        static NEXT_READER_GENERATION: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_READER_GENERATION.fetch_add(1, Ordering::Relaxed), invalidations)
    }
}

fn register_buffer_removal(reader: &mut ImageReader, generation: Option<&ReaderGeneration>) -> Result<(), MediaError> {
    let generation = generation.map(|g| (g.0, Arc::clone(&g.1)));
    reader.set_buffer_removed_listener(Box::new(move |_, buffer| {
        if let Some((generation, invalidations)) = &generation {
            let key = unsafe { hardware_buffer_key(buffer.as_ptr().cast()) };
            invalidations.invalidate_buffer(*generation, key);
        }
    }))
}

impl Drop for ReaderGeneration {
    fn drop(&mut self) {
        self.1.purge_generation(self.0);
    }
}

#[cfg(feature = "slice-stream-gpl")]
#[derive(Clone, Copy)]
struct SliceOutputFormatMeta {
    format_crop: Option<CropRect>,
    color_standard: ColorStandard,
    raw_std: Option<i32>,
    raw_range: Option<i32>,
    raw_transfer: Option<i32>,
}

#[cfg(feature = "slice-stream-gpl")]
struct SliceDecoderSlot {
    csd_0: Vec<u8>,
    running: Arc<RelaxedAtomic>,
    async_input: Arc<SliceAsyncInput>,
    worker_jobs: Arc<Mutex<VecDeque<SliceWorkerJob>>>,
    worker_cv: Arc<Condvar>,
    dequeue_thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "slice-stream-gpl")]
impl SliceDecoderSlot {
    fn shutdown(&mut self) {
        self.running.set(false);
        self.async_input.wake_all();
        {
            let mut jobs = self.worker_jobs.lock();
            jobs.push_back(SliceWorkerJob::Shutdown);
        }
        self.worker_cv.notify_all();
        if let Some(handle) = self.dequeue_thread.take() {
            handle.join().ok();
        }
    }
}

#[cfg(feature = "slice-stream-gpl")]
fn is_software_decoder_name(name: &str) -> bool {
    name.starts_with("OMX.google") || name.starts_with("c2.android")
}

#[cfg(feature = "slice-stream-gpl")]
fn default_color_standard(color_space: SliceColorSpace) -> ColorStandard {
    if color_space.is_hdr() {
        ColorStandard::Bt2020
    } else {
        ColorStandard::Bt709
    }
}

#[cfg(feature = "slice-stream-gpl")]
fn apply_slice_color_format_keys(format: &mut MediaFormat, color_space: SliceColorSpace) {
    // Android MediaFormat standard constants (MediaFormat.java):
    // COLOR_STANDARD_BT709 = 1, COLOR_STANDARD_BT2020 = 6
    // COLOR_RANGE_FULL = 1, COLOR_RANGE_LIMITED = 2
    // COLOR_TRANSFER_SDR_VIDEO = 3, COLOR_TRANSFER_ST2084 = 6
    let (color_standard, color_transfer) = if color_space.is_hdr() {
        (6, 6)
    } else {
        (1, 3)
    };
    let color_range = if color_space.is_full_range() { 1 } else { 2 };

    format.set_i32("color-standard", color_standard);
    format.set_i32("color-range", color_range);
    format.set_i32("color-transfer", color_transfer);
}

#[cfg(feature = "slice-stream-gpl")]
fn parse_output_format_meta(
    fmt: &MediaFormat,
    expected_color_space: SliceColorSpace,
) -> SliceOutputFormatMeta {
    let format_crop = fmt.rect("crop").and_then(|(l, t, r, b)| {
        if l >= 0 && t >= 0 && r >= l && b >= t {
            Some(CropRect::from_inclusive(l as u32, t as u32, r as u32, b as u32))
        } else {
            None
        }
    });
    let raw_std = fmt.i32("color-standard");
    let raw_range = fmt.i32("color-range");
    let raw_transfer = fmt.i32("color-transfer");
    // Android MediaFormat: COLOR_STANDARD_BT601_PAL = 2, COLOR_STANDARD_BT601_NTSC = 4
    let color_standard = match raw_std {
        Some(2 | 4) => ColorStandard::Bt601,
        Some(6) => ColorStandard::Bt2020,
        Some(1) => ColorStandard::Bt709,
        _ => default_color_standard(expected_color_space),
    };
    SliceOutputFormatMeta {
        format_crop,
        color_standard,
        raw_std,
        raw_range,
        raw_transfer,
    }
}

#[cfg(feature = "slice-stream-gpl")]
struct SliceMediaFormatParams<'a> {
    slice_id: u8,
    codec: CodecType,
    width: u32,
    height: u32,
    csd_0: &'a [u8],
    color_space: SliceColorSpace,
    operating_rate_hz: i32,
    options: &'a [(String, MediacodecProperty)],
}

#[cfg(feature = "slice-stream-gpl")]
fn build_slice_media_format(
    params: &SliceMediaFormatParams<'_>,
    include_low_latency: bool,
) -> MediaFormat {
    let mut format = MediaFormat::new();
    format.set_str("mime", mime_for_codec(params.codec));
    format.set_i32("width", params.width as i32);
    format.set_i32("height", params.height as i32);
    if !params.csd_0.is_empty() {
        format.set_buffer("csd-0", params.csd_0);
    }
    apply_slice_color_format_keys(&mut format, params.color_space);

    // Apply low-latency defaults BEFORE user `options` so user settings can always override.
    if include_low_latency {
        format.set_i32("low-latency", 1);
    }
    format.set_i32("priority", 0);
    format.set_i32("operating-rate", params.operating_rate_hz);
    format.set_i32("vendor.qti-ext-dec-low-latency.enable", 1);
    format.set_i32("vendor.low-latency.enable", 1);
    format.set_i32("vendor.rtc-ext-dec-low-latency.enable", 1);
    format.set_i32("max-bframes", 0);

    for (key, prop) in params.options {
        let maybe_error = match prop.ty {
            MediacodecPropType::Float => prop
                .value
                .parse()
                .map(|value| format.set_f32(key, value))
                .to_any(),
            MediacodecPropType::Int32 => prop
                .value
                .parse()
                .map(|value| format.set_i32(key, value))
                .to_any(),
            MediacodecPropType::Int64 => prop
                .value
                .parse()
                .map(|value| format.set_i64(key, value))
                .to_any(),
            MediacodecPropType::String => {
                format.set_str(key, &prop.value);
                Ok(())
            }
        };
        if let Err(e) = maybe_error {
            error!(
                "[slice-stream] slice {} failed to set MediaFormat {key}={}: {e}",
                params.slice_id, prop.value
            );
        }
    }

    format
}

#[cfg(feature = "slice-stream-gpl")]
fn create_slice_mediacodec_instance(
    slice_id: u8,
    codec_type: CodecType,
    force_software: bool,
) -> Result<(MediaCodec, String)> {
    let decoder = if force_software {
        let sw_codec_name = match codec_type {
            CodecType::H264 => "OMX.google.h264.decoder",
            CodecType::Hevc => "OMX.google.hevc.decoder",
            CodecType::AV1 => bail!("AV1 is not supported for software decoding"),
        };
        MediaCodec::from_codec_name(sw_codec_name)
            .ok_or_else(|| anyhow!("no such software codec: {sw_codec_name}"))?
    } else {
        let mime = mime_for_codec(codec_type);
        let hw = MediaCodec::from_decoder_type(mime)
            .ok_or_else(|| anyhow!("unable to find hardware decoder for mime type: {mime}"))?;
        let codec_name = hw.name().unwrap_or_else(|_| "<unknown>".to_owned());
        if is_software_decoder_name(&codec_name) {
            bail!(
                "[slice-stream] slice {slice_id} resolved to software decoder '{codec_name}' while force_software_decoder=false; refusing mixed HW/SW pool"
            );
        }
        hw
    };

    let codec_name = decoder.name().unwrap_or_else(|_| "<unknown>".to_owned());
    Ok((decoder, codec_name))
}

#[cfg(feature = "slice-stream-gpl")]
fn setup_slice_mediacodec_async(
    params: &SliceMediaFormatParams<'_>,
    force_software: bool,
    image_reader: &ImageReader,
    make_callback: impl Fn() -> AsyncNotifyCallback,
) -> Result<(MediaCodec, String, MediaFormat)> {
    let slice_id = params.slice_id;
    let user_set_low_latency = params.options.iter().any(|(k, _)| k == "low-latency");
    let attempts: &[bool] = if user_set_low_latency {
        &[true]
    } else {
        &[true, false]
    };

    let mut last_err = None;
    for (attempt_idx, &include_low_latency) in attempts.iter().enumerate() {
        let format = build_slice_media_format(params, include_low_latency);
        let (mut decoder, codec_name) =
            create_slice_mediacodec_instance(slice_id, params.codec, force_software)?;

        decoder
            .set_async_notify_callback(Some(make_callback()))
            .with_context(|| {
                format!("failed to set async callback for slice {slice_id} decoder ({codec_name})")
            })?;

        match decoder.configure(
            &format,
            Some(&image_reader.window()?),
            MediaCodecDirection::Decoder,
        ) {
            Ok(()) => {
                decoder.start().with_context(|| {
                    format!("failed to start slice {slice_id} decoder ({codec_name})")
                })?;
                return Ok((decoder, codec_name, format));
            }
            Err(e) => {
                let err = anyhow!(e).context(format!(
                    "failed to configure slice {slice_id} decoder ({codec_name})"
                ));
                if attempt_idx + 1 < attempts.len() {
                    warn!(
                        "[slice-stream] slice {slice_id} configure with low-latency=1 failed ({err:#}); retrying without low-latency key"
                    );
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow!("failed to configure slice {slice_id} decoder")))
}

#[cfg(feature = "slice-stream-gpl")]
pub struct SliceDecoderPoolSource {
    config: SliceDecoderPoolConfig,
    epoch: Instant,
    running: Arc<RelaxedAtomic>,
    assembler: Arc<Mutex<SliceFrameAssembler<DecodedSliceImage>>>,
    active_frame: Option<alvr_slice_stream::AssembledFrame<DecodedSliceImage>>,
    surfaces: Vec<DecodedSliceSurface>,
    frame_ready_notifier: Arc<Condvar>,
    first_frame_logged: Arc<AtomicBool>,
    event_callback: Arc<dyn Fn(SliceDecoderEvent) + Send + Sync + 'static>,
    slots: Vec<Option<SliceDecoderSlot>>,
    buffering_running_average: f32,
    max_images_acquired_errs: Arc<AtomicU64>,
    acquire_dup_errors: u64,
    rel_ok: u64,
    rel_err: u64,
}

#[cfg(feature = "slice-stream-gpl")]
unsafe impl Send for SliceDecoderPoolSource {}

#[cfg(feature = "slice-stream-gpl")]
impl SliceDecoderPoolSource {
    pub fn new(
        config: SliceDecoderPoolConfig,
        event_callback: impl Fn(SliceDecoderEvent) + Send + Sync + 'static,
    ) -> Result<Self> {
        let slice_count = config.slice_config.slice_count;
        let timeout_ns = ((config.frame_interval.as_nanos() as u64).saturating_mul(6) / 10)
            .clamp(4_000_000, 12_000_000);
        let assembler_cfg = AssemblerConfig {
            slice_count,
            window_slots: DEFAULT_WINDOW_SLOTS,
            max_reader_images: DEFAULT_MAX_READER_IMAGES,
            timeout_ns,
            policy: config.slice_config.assembly_policy,
            carryover_grace_frames: 2,
        };
        let assembler = SliceFrameAssembler::new(assembler_cfg)
            .map_err(|e| anyhow!("invalid slice frame assembler config: {e}"))?;

        let mut slots = Vec::with_capacity(usize::from(slice_count));
        slots.resize_with(usize::from(slice_count), || None);

        info!(
            "[slice-stream] decoder pool created: slices={} policy={:?} window={} max_images={} timeout_ms={:.2}",
            slice_count,
            config.slice_config.assembly_policy,
            DEFAULT_WINDOW_SLOTS,
            DEFAULT_MAX_READER_IMAGES,
            timeout_ns as f64 / 1_000_000.0,
        );

        Ok(Self {
            config,
            epoch: Instant::now(),
            running: Arc::new(RelaxedAtomic::new(true)),
            assembler: Arc::new(Mutex::new(assembler)),
            active_frame: None,
            surfaces: Vec::with_capacity(usize::from(slice_count)),
            frame_ready_notifier: Arc::new(Condvar::new()),
            first_frame_logged: Arc::new(AtomicBool::new(false)),
            event_callback: Arc::new(event_callback),
            slots,
            buffering_running_average: 0.0,
            max_images_acquired_errs: Arc::default(),
            acquire_dup_errors: 0,
            rel_ok: 0,
            rel_err: 0,
        })
    }

    pub fn initialize_slice(
        &mut self,
        slice_id: u8,
        codec: CodecType,
        csd_0: Vec<u8>,
        encoded_width: u32,
        encoded_height: u32,
        color_space: SliceColorSpace,
    ) -> Result<Option<VideoDecoderSink>> {
        let idx = usize::from(slice_id);
        let Some(slot_entry) = self.slots.get_mut(idx) else {
            bail!("slice_id {slice_id} out of range for pool of {}", self.slots.len());
        };

        if let Some(existing) = slot_entry
            && existing.csd_0 == csd_0
        {
            return Ok(None);
        }

        if let Some(mut old_slot) = slot_entry.take() {
            old_slot.running.set(false);
            self.active_frame = None;
            self.assembler.lock().clear();
            old_slot.shutdown();
        }

        let (valid_w, valid_h, fallback_enc_w, fallback_enc_h) = self
            .config
            .slice_config
            .slices
            .get(idx)
            .map(|d| {
                (
                    d.frame_rect.width,
                    d.frame_rect.height,
                    d.encoded_width,
                    d.encoded_height,
                )
            })
            .unwrap_or((encoded_width, encoded_height, encoded_width, encoded_height));

        let target_enc_w = if encoded_width > 0 {
            encoded_width
        } else {
            fallback_enc_w
        }
        .max(16);
        let target_enc_h = if encoded_height > 0 {
            encoded_height
        } else {
            fallback_enc_h
        }
        .max(16);

        let slot_running = Arc::new(RelaxedAtomic::new(true));
        let codec_lock = Arc::new(RwLock::new(None::<SharedMediaCodec>));
        let available_inputs = Arc::new(Mutex::new(VecDeque::<usize>::new()));
        let input_available_cv = Arc::new(Condvar::new());
        let pending_timestamps = Arc::new(Mutex::new(VecDeque::<(u64, u64, u64)>::new()));
        let async_input = Arc::new(SliceAsyncInput {
            slice_id,
            running: Arc::clone(&slot_running),
            codec: Arc::clone(&codec_lock),
            available_inputs: Arc::clone(&available_inputs),
            input_available_cv: Arc::clone(&input_available_cv),
            pending_timestamps: Arc::clone(&pending_timestamps),
            next_seq: AtomicU64::new(0),
        });
        let worker_jobs = Arc::new(Mutex::new(VecDeque::<SliceWorkerJob>::new()));
        let worker_cv = Arc::new(Condvar::new());
        let init_ready = Arc::new(Mutex::new(false));
        let decoder_ready_notifier = Arc::new(Condvar::new());
        let init_error = Arc::new(Mutex::new(None::<String>));
        let operating_rate_hz = (1.0 / self.config.frame_interval.as_secs_f32().max(1e-4))
            .ceil()
            .clamp(60.0, 1000.0) as i32;

        let thread_name = format!("slice-dec-{slice_id}");
        let worker_closure = {
            let pool_running = Arc::clone(&self.running);
            let slot_running = Arc::clone(&slot_running);
            let codec_lock = Arc::clone(&codec_lock);
            let available_inputs = Arc::clone(&available_inputs);
            let input_available_cv = Arc::clone(&input_available_cv);
            let pending_timestamps = Arc::clone(&pending_timestamps);
            let worker_jobs = Arc::clone(&worker_jobs);
            let worker_cv = Arc::clone(&worker_cv);
            let init_ready = Arc::clone(&init_ready);
            let decoder_ready_notifier = Arc::clone(&decoder_ready_notifier);
            let init_error = Arc::clone(&init_error);
            let assembler = Arc::clone(&self.assembler);
            let frame_ready_notifier = Arc::clone(&self.frame_ready_notifier);
            let first_frame_logged = Arc::clone(&self.first_frame_logged);
            let event_callback = Arc::clone(&self.event_callback);
            let options = self.config.options.clone();
            let force_software = self.config.force_software_decoder;
            let slice_count = self.config.slice_config.slice_count;
            let fallback_fix_limited_range = self.config.fallback_fix_limited_range;
            let layout_mode = self.config.layout_mode;
            let epoch = self.epoch;
            let csd_0_clone = csd_0.clone();
            let generation = ReaderGeneration::new(Arc::clone(&self.config.buffer_invalidations));
            let reader_generation = generation.0;
            let native_fence_sync = self.config.native_fence_sync;
            let max_images_acquired_errs = Arc::clone(&self.max_images_acquired_errs);

            move || {
                let signal_ready = || {
                    *init_ready.lock() = true;
                    decoder_ready_notifier.notify_one();
                };

                let generation = generation;
                let mut image_reader = match ImageReader::new_with_usage(
                    target_enc_w as i32,
                    target_enc_h as i32,
                    ImageFormat::PRIVATE,
                    HardwareBufferUsage::GPU_SAMPLED_IMAGE,
                    DEFAULT_MAX_READER_IMAGES as i32,
                ) {
                    Ok(reader) => reader,
                    Err(e) => {
                        let msg = format!(
                            "[slice-stream] slice {slice_id} ImageReader init failed: {e}"
                        );
                        error!("{msg}");
                        *init_error.lock() = Some(msg.clone());
                        slot_running.set(false);
                        signal_ready();
                        event_callback(SliceDecoderEvent::FatalError(msg));
                        return;
                    }
                };

                let format_meta = Arc::new(Mutex::new(SliceOutputFormatMeta {
                    format_crop: None,
                    color_standard: default_color_standard(color_space),
                    raw_std: None,
                    raw_range: None,
                    raw_transfer: None,
                }));

                let listener_res = image_reader.set_image_listener(Box::new({
                    let pool_running = Arc::clone(&pool_running);
                    let slot_running = Arc::clone(&slot_running);
                    let assembler = Arc::clone(&assembler);
                    let frame_ready_notifier = Arc::clone(&frame_ready_notifier);
                    let first_frame_logged = Arc::clone(&first_frame_logged);
                    let format_meta = Arc::clone(&format_meta);
                    let pending_timestamps = Arc::clone(&pending_timestamps);
                    let event_callback = Arc::downgrade(&event_callback);
                    let mut previous_color = None;
                    move |reader| {
                        if !pool_running.value() || !slot_running.value() {
                            return;
                        }

                        // Drain all available images from AImageReader immediately so no decoded
                        // slice lingers across frames inside the BufferQueue.
                        for _ in 0..DEFAULT_MAX_READER_IMAGES {
                            if !pool_running.value() || !slot_running.value() {
                                break;
                            }

                            match acquire_image(reader, native_fence_sync) {
                                Ok(AcquireResult::Image(acquired)) => {
                                    let image = acquired.image.as_ref().unwrap();
                                    let fake_ts_ns = match image.timestamp() {
                                        Ok(ts) if ts >= 0 => ts as u64,
                                        Ok(_) | Err(_) => continue,
                                    };
                                    let decode_seq = fake_ts_ns.saturating_add(SLICE_PTS_ROUNDING_NS)
                                        / SLICE_PTS_STEP_NS;
                                    let Some((frame_index, ts_ns)) =
                                        take_pending_slice_frame(&mut pending_timestamps.lock(), decode_seq)
                                    else {
                                        warn!(
                                            "[slice-stream] slice {slice_id} unmatched decode_seq={decode_seq} (raw_ts={fake_ts_ns}); dropping image"
                                        );
                                        continue;
                                    };

                                    let Ok(hw_buf) = image.hardware_buffer() else {
                                        continue;
                                    };
                                    let desc = hw_buf.describe();
                                    let buffer_extent = BufferExtent::new(desc.width, desc.height);
                                    let aimage_crop = image.crop_rect().ok().and_then(|r| {
                                        if r.left >= 0
                                            && r.top >= 0
                                            && r.right > r.left
                                            && r.bottom > r.top
                                        {
                                            Some(CropRect::new(
                                                r.left as u32,
                                                r.top as u32,
                                                r.right as u32,
                                                r.bottom as u32,
                                            ))
                                        } else {
                                            None
                                        }
                                    });
                                    let meta = *format_meta.lock();
                                    let crop_rect = CropRect::resolve_with_fallback(
                                        aimage_crop,
                                        meta.format_crop,
                                        valid_w,
                                        valid_h,
                                        buffer_extent,
                                    );
                                    let raw_color = (meta.raw_std, meta.raw_range, meta.raw_transfer);
                                    if previous_color != Some(raw_color) {
                                        let effective_fix_limited_range = effective_slice_fix_limited_range(
                                            color_space.is_hdr(), meta.raw_range, fallback_fix_limited_range,
                                        );
                                        info!(
                                            target: "alvr::stream_diagnostics",
                                            "[slice-stream] slice {slice_id} output frame: negotiated_color_space={color_space:?} color_std={:?} raw_std={:?} raw_range={:?} raw_transfer={:?} hwbuf_format={:?} effective_fix_limited_range={effective_fix_limited_range} slice_layout={layout_mode} crop={crop_rect:?}",
                                            meta.color_standard, meta.raw_std, meta.raw_range, meta.raw_transfer, desc.format,
                                        );
                                        previous_color = Some(raw_color);
                                    }
                                    let hardware_buffer = hw_buf.as_ptr().cast();
                                    let decoded = DecodedSliceImage {
                                        frame_index,
                                        slice_id,
                                        image: acquired,
                                        reader_generation,
                                        hardware_buffer,
                                        buffer_extent,
                                        crop_rect,
                                        color_standard: meta.color_standard,
                                        raw_range: meta.raw_range,
                                    };

                                    let frame_completed = {
                                        let mut guard = assembler.lock();
                                        if !pool_running.value() || !slot_running.value() {
                                            break;
                                        }
                                        let ready_at = Instant::now();
                                        let now_ns = ready_at.duration_since(epoch).as_nanos() as u64;
                                        let frame_index = decoded.frame_index;
                                        let outcome = guard
                                            .push_slice(slice_id, frame_index, ts_ns, now_ns, decoded);
                                        let frame_completed =
                                            outcome.completed_frame_index.is_some();
                                        // A renderer may see the frame before waiting on the condvar.
                                        // Publish its timing before releasing the assembler lock.
                                        if outcome.events.iter().any(|event| matches!(
                                            event, alvr_slice_stream::AssemblerEvent::Inserted { .. }
                                        )) && let Some(cb) = event_callback.upgrade() {
                                            cb(SliceDecoderEvent::SliceDecoded {
                                                frame_index,
                                                timestamp: Duration::from_nanos(ts_ns),
                                                ready_at,
                                                slice_id,
                                                frame_completed,
                                            });
                                        }
                                        frame_completed
                                    };

                                    if frame_completed {
                                        frame_ready_notifier.notify_one();
                                        if !first_frame_logged.swap(true, Ordering::Relaxed) {
                                            info!(
                                                "[slice-stream] first assembled frame ts={ts_ns} slices={slice_count} crop={crop_rect:?} buf={buffer_extent:?} color={:?}",
                                                meta.color_standard,
                                            );
                                        }
                                    }
                                }
                                Ok(AcquireResult::NoBufferAvailable) => break,
                                Ok(AcquireResult::MaxImagesAcquired) => {
                                    max_images_acquired_errs.fetch_add(1, Ordering::Relaxed);
                                    let now_ns = monotonic_ns(epoch);
                                    assembler.lock().prune_expired(now_ns);
                                    break;
                                }
                                Err(e) => {
                                    error!(
                                        "[slice-stream] slice {slice_id} ImageReader error: {e}"
                                    );
                                    break;
                                }
                            }
                        }
                    }
                }));

                if let Err(e) = listener_res.and_then(|()| register_buffer_removal(&mut image_reader, Some(&generation)))
                {
                    let msg = format!(
                        "[slice-stream] slice {slice_id} ImageReader listener setup failed: {e}"
                    );
                    error!("{msg}");
                    *init_error.lock() = Some(msg.clone());
                    slot_running.set(false);
                    signal_ready();
                    event_callback(SliceDecoderEvent::FatalError(msg));
                    return;
                }

                let error_counter = Arc::new(AtomicU32::new(0));
                let make_callback = || AsyncNotifyCallback {
                    on_input_available: Some(Box::new({
                        let pool_running = Arc::clone(&pool_running);
                        let slot_running = Arc::clone(&slot_running);
                        let available_inputs = Arc::clone(&available_inputs);
                        let input_available_cv = Arc::clone(&input_available_cv);
                        move |index| {
                            if !pool_running.value() || !slot_running.value() {
                                return;
                            }
                            available_inputs.lock().push_back(index);
                            input_available_cv.notify_one();
                        }
                    })),
                    on_output_available: Some(Box::new({
                        let pool_running = Arc::clone(&pool_running);
                        let slot_running = Arc::clone(&slot_running);
                        let worker_jobs = Arc::clone(&worker_jobs);
                        let worker_cv = Arc::clone(&worker_cv);
                        let error_counter = Arc::clone(&error_counter);
                        move |index, _info| {
                            if !pool_running.value() || !slot_running.value() {
                                return;
                            }
                            error_counter.store(0, Ordering::Relaxed);
                            worker_jobs
                                .lock()
                                .push_back(SliceWorkerJob::ReleaseOutput(index));
                            worker_cv.notify_one();
                        }
                    })),
                    on_format_changed: Some(Box::new({
                        let format_meta = Arc::clone(&format_meta);
                        move |out_fmt| {
                            *format_meta.lock() = parse_output_format_meta(out_fmt, color_space);
                        }
                    })),
                    on_error: Some(Box::new({
                        let pool_running = Arc::clone(&pool_running);
                        let slot_running = Arc::clone(&slot_running);
                        let error_counter = Arc::clone(&error_counter);
                        let event_callback = Arc::downgrade(&event_callback);
                        move |err, action_code, detail| {
                            if !pool_running.value() || !slot_running.value() {
                                return;
                            }
                            let detail_str = detail.to_string_lossy();
                            let is_malformed = matches!(err, MediaError::ErrorMalformed)
                                || detail_str.contains("MALFORMED")
                                || detail_str.contains("-1007");
                            let recoverable = action_code.is_recoverable();
                            let transient = action_code.is_transient();
                            let fatal = !recoverable && !transient;
                            let msg = format!(
                                "{err:?} (recoverable={recoverable}, transient={transient}): {detail_str}"
                            );
                            error!(
                                "[slice-stream] slice {slice_id} async codec error (malformed={is_malformed}, fatal={fatal}): {msg}"
                            );
                            if let Some(cb) = event_callback.upgrade() {
                                cb(SliceDecoderEvent::SliceError {
                                    slice_id,
                                    is_malformed,
                                    detail: msg.clone(),
                                });
                                let count = error_counter.fetch_add(1, Ordering::Relaxed) + 1;
                                if fatal || count > 10 {
                                    cb(SliceDecoderEvent::FatalError(format!(
                                        "slice {slice_id} fatal/excessive decoder error (count={count}): {msg}"
                                    )));
                                }
                            }
                        }
                    })),
                };

                let format_params = SliceMediaFormatParams {
                    slice_id,
                    codec,
                    width: target_enc_w,
                    height: target_enc_h,
                    csd_0: &csd_0_clone,
                    color_space,
                    operating_rate_hz,
                    options: &options,
                };
                let (decoder, codec_name, format) = match setup_slice_mediacodec_async(
                    &format_params,
                    force_software,
                    &image_reader,
                    make_callback,
                ) {
                    Ok(triple) => triple,
                    Err(e) => {
                        let msg = format!("{e:#}");
                        error!("{msg}");
                        *init_error.lock() = Some(msg.clone());
                        slot_running.set(false);
                        signal_ready();
                        event_callback(SliceDecoderEvent::FatalError(msg));
                        return;
                    }
                };

                info!(
                    "[slice-stream] slice {slice_id} async decoder initialized: codec={codec_name} enc={target_enc_w}x{target_enc_h} valid={valid_w}x{valid_h} color={color_space:?} format={format}"
                );

                let decoder = Arc::new(FakeThreadSafe(decoder));
                *codec_lock.write() = Some(Arc::clone(&decoder));
                signal_ready();

                // Adapted from WiVRn (client/decoder/android/android_decoder.cpp):
                // Offload AMediaCodec_releaseOutputBuffer(idx, true) off the NDK callback thread
                // onto this per-slice worker to eliminate 1 ms polling jitter and releaseAtTime hold.
                while pool_running.value() && slot_running.value() {
                    let job = {
                        let mut jobs = worker_jobs.lock();
                        while jobs.is_empty() && pool_running.value() && slot_running.value() {
                            worker_cv.wait(&mut jobs);
                        }
                        jobs.pop_front()
                    };

                    match job {
                        Some(SliceWorkerJob::ReleaseOutput(index)) => {
                            let codec_guard = codec_lock.read();
                            if let Some(active_decoder) = codec_guard.as_ref()
                                && let Err(e) =
                                    active_decoder.release_output_buffer_by_index(index, true)
                            {
                                error!(
                                    "[slice-stream] slice {slice_id} async release error (idx={index}): {e}"
                                );
                            }
                        }
                        Some(SliceWorkerJob::Shutdown) | None => break,
                    }
                }

                // Wait for any active push_frame_nal read lock before stopping/deleting MediaCodec.
                let _ = codec_lock.write().take();
                let _ = decoder.stop();
                drop(decoder);
                drop(image_reader);
            }
        };

        let dequeue_thread = thread::Builder::new()
            .name(thread_name)
            .spawn(worker_closure)
            .with_context(|| format!("failed to spawn slice {slice_id} decoder worker thread"))?;

        {
            let mut ready = init_ready.lock();
            while !*ready && slot_running.value() {
                decoder_ready_notifier.wait(&mut ready);
            }
        }

        if let Some(err_msg) = init_error.lock().take() {
            let _ = dequeue_thread.join();
            bail!("{err_msg}");
        }

        let sink = VideoDecoderSink {
            inner: Arc::new(Mutex::new(None)),
            slice_async: Some(Arc::clone(&async_input)),
        };
        *slot_entry = Some(SliceDecoderSlot {
            csd_0,
            running: slot_running,
            async_input,
            worker_jobs,
            worker_cv,
            dequeue_thread: Some(dequeue_thread),
        });

        Ok(Some(sink))
    }

    pub fn recycle_surfaces(&mut self, mut surfaces: Vec<DecodedSliceSurface>) {
        // Only reuse the allocation, never a previous frame's buffers or acquire fences.
        surfaces.clear();
        self.surfaces = surfaces;
    }

    pub fn release_completed_frame(&mut self, completion: SliceCompletion) -> bool {
        let Some(master) = completion.fence else {
            if completion.sampled_mask != 0 {
                self.rel_err += 1;
                return false;
            }
            return true;
        };
        let mask = completion.sampled_mask;
        debug_assert_ne!(mask, 0);
        let last = mask.ilog2() as usize;
        let mut fences: [Option<OwnedFd>; alvr_slice_stream::MAX_SLICES] = Default::default();
        for (idx, slot) in fences[..last].iter_mut().enumerate() {
            if mask & (1 << idx) != 0 {
                let Ok(fd) = master.try_clone() else {
                    // Keep the frame pinned. No image has been returned yet.
                    self.rel_err += 1;
                    return false;
                };
                *slot = Some(fd);
            }
        }
        fences[last] = Some(master);
        let frame = self.active_frame.take().unwrap();
        debug_assert_eq!(mask & !frame.present_mask, 0);
        for (image, fence) in frame.slices.into_iter().zip(fences) {
            if let (Some(image), Some(fence)) = (image, fence) {
                image.image.release(fence);
            }
        }
        self.rel_ok += 1;
        true
    }

    pub fn take_reader_metrics(&mut self) -> super::VideoReaderMetrics {
        super::VideoReaderMetrics {
            max_images_acquired_errs: self.max_images_acquired_errs.swap(0, Ordering::Relaxed),
            acquire_dup_errors: std::mem::take(&mut self.acquire_dup_errors),
            rel_ok: std::mem::take(&mut self.rel_ok),
            rel_err: std::mem::take(&mut self.rel_err),
        }
    }

    pub fn wait_for_assembled_frame(&mut self, deadline: Instant) -> Option<AssembledSliceFrame> {
        // Release previous render frame's AImages back to their AImageReaders first.
        self.active_frame = None;
        let mut guard = self.assembler.lock();

        // Wait until at least one complete frame is ready or deadline expires.
        let mut ready_count = guard.ready_frame_count();
        while ready_count == 0 && self.running.value() {
            let wait = self.frame_ready_notifier.wait_until(&mut guard, deadline);
            ready_count = guard.ready_frame_count();
            if wait.timed_out() {
                break;
            }
        }

        if !self.running.value() {
            return None;
        }

        // Sample ready backlog BEFORE pinning so `buffering_running_average` tracks real queue
        // depth (matching stock `VideoDecoderSource::dequeue_frame` semantics).
        self.buffering_running_average = self.buffering_running_average
            * self.config.buffering_history_weight
            + ready_count as f32 * (1.0 - self.config.buffering_history_weight);

        let cur_ns = monotonic_ns(self.epoch);
        self.active_frame = if ready_count > 1
            || (ready_count == 1
                && self.buffering_running_average > self.config.max_buffering_frames)
        {
            // Drain excess backlog immediately to the newest complete frame, dropping all older
            // slots and returning their AImages to their AImageReaders.
            guard.try_pin_latest_ready(cur_ns)?;
            guard.release_active_frame()
        } else {
            guard.try_take_ready(cur_ns)
        };
        drop(guard);

        // Keep images pinned even if preparing a surface or duplicating a fence fails.
        let frame = self.active_frame.as_ref()?;
        let timestamp = Duration::from_nanos(frame.timestamp_ns);
        let decoded_mask = frame.present_mask;
        let carried_over_mask = if frame.is_carryover_partial {
            frame.missing_mask()
        } else {
            0
        };
        let is_carryover_partial = frame.is_carryover_partial;

        for slice in frame.slices.iter().flatten() {
            let import = match slice.image.surface(slice.reader_generation, slice.hardware_buffer) {
                Ok(surface) => surface,
                Err(_) => {
                    self.acquire_dup_errors += 1;
                    self.surfaces.clear();
                    return None;
                }
            };
            self.surfaces.push(DecodedSliceSurface {
                slice_id: slice.slice_id,
                buffer_extent: slice.buffer_extent,
                crop_rect: slice.crop_rect,
                color_standard: slice.color_standard,
                raw_range: slice.raw_range,
                import,
            });
        }

        Some(AssembledSliceFrame {
            frame_index: frame.frame_index,
            timestamp,
            ready_at: self.epoch + Duration::from_nanos(frame.last_arrival_ns),
            surfaces: std::mem::take(&mut self.surfaces),
            decoded_mask,
            carried_over_mask,
            is_carryover_partial,
        })
    }
}

#[cfg(feature = "slice-stream-gpl")]
impl Drop for SliceDecoderPoolSource {
    fn drop(&mut self) {
        // Strict teardown order:
        // 1. Stop accepting new images and wake any waiting render thread.
        self.running.set(false);
        self.frame_ready_notifier.notify_all();
        // 2. Release active_frame and all window slots (returns all AImages to AImageReaders
        //    BEFORE stopping any AMediaCodec).
        self.active_frame = None;
        self.assembler.lock().clear();
        // 3. Stop and join all per-slice MediaCodec + ImageReader worker threads.
        for slot in self.slots.iter_mut().flatten() {
            slot.shutdown();
        }
        // 4. Final sweep in case an AImage callback raced with step 1.
        self.assembler.lock().clear();
    }
}
