use glam::Vec2;
use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};

pub struct SlidingWindowAverage<T> {
    history_buffer: VecDeque<T>,
    max_history_size: usize,
}

impl<T> SlidingWindowAverage<T> {
    pub fn new(initial_value: T, max_history_size: usize) -> Self {
        let mut history_buffer = VecDeque::with_capacity(max_history_size);
        history_buffer.push_back(initial_value);

        Self {
            history_buffer,
            max_history_size,
        }
    }

    pub fn submit_sample(&mut self, sample: T) {
        self.push(sample);
    }

    fn push(&mut self, sample: T) -> Option<T> {
        let evicted = if self.history_buffer.len() >= self.max_history_size {
            self.history_buffer.pop_front()
        } else {
            None
        };

        self.history_buffer.push_back(sample);
        evicted
    }

    pub fn retain(&mut self, count: NonZeroUsize) {
        self.history_buffer
            .drain(0..self.history_buffer.len().saturating_sub(count.get()));
    }
}

impl SlidingWindowAverage<f32> {
    pub fn get_average(&self) -> f32 {
        self.history_buffer.iter().sum::<f32>() / self.history_buffer.len() as f32
    }
}

impl SlidingWindowAverage<Duration> {
    pub fn get_average(&self) -> Duration {
        self.history_buffer.iter().sum::<Duration>() / self.history_buffer.len() as u32
    }
}

impl SlidingWindowAverage<Vec2> {
    pub fn get_average(&self) -> Vec2 {
        self.history_buffer.iter().sum::<Vec2>() / self.history_buffer.len() as f32
    }
}

// Prediction reads outnumber frame submissions. Sum whole nanoseconds, not rounded averages.
pub struct PredictionLatencyAverage {
    window: SlidingWindowAverage<Duration>,
    sum_ns: u128,
}

impl PredictionLatencyAverage {
    pub fn new(max_history_size: usize) -> Self {
        Self {
            window: SlidingWindowAverage::new(Duration::ZERO, max_history_size),
            sum_ns: 0,
        }
    }

    pub fn submit_sample(&mut self, sample: Duration) {
        if let Some(evicted) = self.window.push(sample) {
            self.sum_ns -= evicted.as_nanos();
        }
        self.sum_ns += sample.as_nanos();
    }

    pub fn get_average(&self) -> Duration {
        Duration::from_nanos_u128(self.sum_ns / self.window.history_buffer.len() as u128)
    }
}

pub struct AngleSlidingWindowAverage {
    inner: SlidingWindowAverage<Vec2>,
}

impl AngleSlidingWindowAverage {
    pub fn new(initial_value: f32, max_history_size: usize) -> Self {
        Self {
            inner: SlidingWindowAverage::new(Vec2::from_angle(initial_value), max_history_size),
        }
    }

    pub fn submit_sample(&mut self, sample: f32) {
        self.inner.submit_sample(Vec2::from_angle(sample));
    }

    pub fn get_average(&self) -> f32 {
        self.inner.get_average().to_angle()
    }
}

#[test]
fn prediction_matches_duration_window_through_warmup_and_eviction() {
    for size in [0, 1, 3, 256] {
        let mut reference = SlidingWindowAverage::new(Duration::ZERO, size);
        let mut prediction = PredictionLatencyAverage::new(size);
        assert_eq!(prediction.get_average(), Duration::ZERO);
        for i in 0..600 {
            let sample = Duration::from_nanos((i * 999_999_937) % 2_000_000_003);
            reference.submit_sample(sample);
            prediction.submit_sample(sample);
            assert_eq!(prediction.get_average(), reference.get_average());
        }
    }
}
