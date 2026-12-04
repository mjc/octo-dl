use std::time::{Duration, Instant};

use crate::core::model::FileId;
use crate::stats::FileStats;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProgressDelta {
    pub network_bytes_delta: u64,
    pub local_bytes_delta: u64,
}

impl ProgressDelta {
    #[must_use]
    pub const fn network(bytes: u64) -> Self {
        Self {
            network_bytes_delta: bytes,
            local_bytes_delta: 0,
        }
    }

    #[must_use]
    pub const fn local(bytes: u64) -> Self {
        Self {
            network_bytes_delta: 0,
            local_bytes_delta: bytes,
        }
    }

    #[must_use]
    pub const fn from_parts(network_bytes_delta: u64, local_bytes_delta: u64) -> Self {
        Self {
            network_bytes_delta,
            local_bytes_delta,
        }
    }

    #[must_use]
    pub const fn total_bytes_delta(self) -> u64 {
        self.network_bytes_delta
            .saturating_add(self.local_bytes_delta)
    }

    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            network_bytes_delta: self
                .network_bytes_delta
                .saturating_add(other.network_bytes_delta),
            local_bytes_delta: self
                .local_bytes_delta
                .saturating_add(other.local_bytes_delta),
        }
    }

    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.network_bytes_delta == 0 && self.local_bytes_delta == 0
    }
}

pub trait DownloadProgressSink: Send + Sync {
    fn on_file_start(&self, _file_id: &FileId, _size: u64) {}
    fn on_progress(&self, _file_id: &FileId, _delta: ProgressDelta) {}
    fn on_reuse_detected(&self, _file_id: &FileId, _reused_chunks: usize, _reused_bytes: u64) {}
    fn on_complete(&self, _file_id: &FileId, _stats: &FileStats) {}
    fn on_error(&self, _file_id: &FileId, _error: &str) {}
}

#[derive(Debug, Clone)]
enum RateEstimatorState {
    Uninitialized,
    Primed {
        start_time: Instant,
        last_time: Instant,
        last_total: u64,
    },
    Active {
        start_time: Instant,
        last_time: Instant,
        last_total: u64,
        smoothed_bytes_per_sec: f64,
        double_smoothed_bytes_per_sec: f64,
    },
}

#[derive(Debug, Clone)]
pub struct RateEstimator {
    state: RateEstimatorState,
    min_sample_span: Duration,
    decay: Duration,
    leading_idle_gap: Option<Duration>,
}

impl Default for RateEstimator {
    fn default() -> Self {
        Self {
            state: RateEstimatorState::Uninitialized,
            min_sample_span: Duration::from_secs(1),
            decay: Duration::from_secs(30),
            leading_idle_gap: None,
        }
    }
}

impl RateEstimator {
    #[must_use]
    pub const fn with_leading_idle_gap(leading_idle_gap: Duration) -> Self {
        Self {
            state: RateEstimatorState::Uninitialized,
            min_sample_span: Duration::from_secs(1),
            decay: Duration::from_secs(30),
            leading_idle_gap: Some(leading_idle_gap),
        }
    }

    pub const fn reset(&mut self, total: u64, now: Instant) {
        self.state = RateEstimatorState::Primed {
            start_time: now,
            last_time: now,
            last_total: total,
        };
    }

    #[must_use]
    pub const fn is_unmeasured(&self) -> bool {
        match self.state {
            RateEstimatorState::Uninitialized | RateEstimatorState::Primed { .. } => true,
            RateEstimatorState::Active { .. } => false,
        }
    }

    pub fn record(&mut self, total: u64, now: Instant) {
        match &mut self.state {
            RateEstimatorState::Uninitialized => {
                self.reset(total, now);
            }
            RateEstimatorState::Primed {
                start_time,
                last_time,
                last_total,
            } => {
                if total < *last_total || now < *last_time {
                    self.reset(total, now);
                    return;
                }
                if now == *last_time {
                    return;
                }
                if total == *last_total {
                    if self.leading_idle_gap.is_some() {
                        *start_time = now;
                        *last_time = now;
                    }
                    return;
                }
                if let Some(leading_idle_gap) = self.leading_idle_gap
                    && now.duration_since(*last_time) > leading_idle_gap
                {
                    self.reset(total, now);
                    return;
                }

                let delta_bytes = total - *last_total;
                let elapsed = now.duration_since(*last_time);
                let delta_secs = elapsed.as_secs_f64();
                if delta_secs <= f64::EPSILON {
                    return;
                }

                #[expect(
                    clippy::cast_precision_loss,
                    reason = "Rate estimation requires fractional bytes-per-second arithmetic"
                )]
                let instant_bps = delta_bytes as f64 / delta_secs;
                let weight = throughput_weight(elapsed, self.decay);
                let smoothed_bytes_per_sec = instant_bps * (1.0 - weight);
                let sample_span = now.duration_since(*start_time);
                let total_weight = 1.0 - throughput_weight(sample_span, self.decay);
                let double_smoothed_bytes_per_sec = if total_weight > f64::EPSILON {
                    let normalized = smoothed_bytes_per_sec / total_weight;
                    normalized * (1.0 - weight)
                } else {
                    0.0
                };

                self.state = RateEstimatorState::Active {
                    start_time: *start_time,
                    last_time: now,
                    last_total: total,
                    smoothed_bytes_per_sec,
                    double_smoothed_bytes_per_sec,
                };
            }
            RateEstimatorState::Active {
                start_time,
                last_time,
                last_total,
                smoothed_bytes_per_sec,
                double_smoothed_bytes_per_sec,
            } => {
                if total < *last_total || now < *last_time {
                    self.reset(total, now);
                    return;
                }
                if now == *last_time || total == *last_total {
                    return;
                }

                let delta_bytes = total - *last_total;
                let elapsed = now.duration_since(*last_time);
                let delta_secs = elapsed.as_secs_f64();
                if delta_secs <= f64::EPSILON {
                    return;
                }

                #[expect(
                    clippy::cast_precision_loss,
                    reason = "Rate estimation requires fractional bytes-per-second arithmetic"
                )]
                let instant_bps = delta_bytes as f64 / delta_secs;
                let weight = throughput_weight(elapsed, self.decay);
                *smoothed_bytes_per_sec =
                    (*smoothed_bytes_per_sec).mul_add(weight, instant_bps * (1.0 - weight));

                let sample_span = now.duration_since(*start_time);
                let total_weight = 1.0 - throughput_weight(sample_span, self.decay);
                if total_weight > f64::EPSILON {
                    let normalized = *smoothed_bytes_per_sec / total_weight;
                    *double_smoothed_bytes_per_sec = (*double_smoothed_bytes_per_sec)
                        .mul_add(weight, normalized * (1.0 - weight));
                }

                *last_total = total;
                *last_time = now;
            }
        }
    }

    #[must_use]
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn bytes_per_sec(&self, now: Instant) -> u64 {
        let RateEstimatorState::Active {
            start_time,
            last_time,
            smoothed_bytes_per_sec,
            double_smoothed_bytes_per_sec,
            ..
        } = self.state
        else {
            return 0;
        };
        let sample_span = now.duration_since(start_time);
        if sample_span < self.min_sample_span {
            return 0;
        }

        let total_weight = 1.0 - throughput_weight(sample_span, self.decay);
        if total_weight <= f64::EPSILON {
            return 0;
        }

        let reweight = throughput_weight(now.duration_since(last_time), self.decay);
        let single_smoothed = smoothed_bytes_per_sec * reweight / total_weight;
        let double_smoothed =
            double_smoothed_bytes_per_sec.mul_add(reweight, single_smoothed * (1.0 - reweight));
        let bps = double_smoothed / total_weight;
        if !bps.is_finite() || bps < 1.0 {
            return 0;
        }
        if bps >= u64::MAX as f64 {
            u64::MAX
        } else {
            bps as u64
        }
    }
}

fn throughput_weight(elapsed: Duration, decay: Duration) -> f64 {
    0.1_f64.powf(elapsed.as_secs_f64() / decay.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::{ProgressDelta, RateEstimator};
    use proptest::prelude::*;
    use std::time::{Duration, Instant};

    proptest! {
        #[test]
        fn progress_delta_round_trips_fields(network_bytes_delta in any::<u64>(), local_bytes_delta in any::<u64>()) {
            let delta = ProgressDelta::from_parts(network_bytes_delta, local_bytes_delta);
            prop_assert_eq!(delta.network_bytes_delta, network_bytes_delta);
            prop_assert_eq!(delta.local_bytes_delta, local_bytes_delta);
            prop_assert_eq!(delta.total_bytes_delta(), network_bytes_delta.saturating_add(local_bytes_delta));
            prop_assert!(delta.total_bytes_delta() >= delta.network_bytes_delta);
        }

        #[test]
        fn throughput_weight_stays_in_unit_interval(
            decay_secs in 1u64..1_001,
            elapsed_secs in 0u64..10_001,
        ) {
            let weight =
                super::throughput_weight(Duration::from_secs(elapsed_secs), Duration::from_secs(decay_secs));
            prop_assert!(weight.is_finite());
            prop_assert!(weight >= 0.0);
            prop_assert!(weight <= 1.0);
        }

        #[test]
        fn throughput_weight_decreases_with_elapsed(
            decay_secs in 1u64..1_001,
            first_secs in 0u64..5_001,
            extra_secs in 0u64..5_001,
        ) {
            let decay = Duration::from_secs(decay_secs);
            let first = super::throughput_weight(Duration::from_secs(first_secs), decay);
            let second = super::throughput_weight(Duration::from_secs(first_secs + extra_secs), decay);
            prop_assert!(second <= first);
        }

        #[test]
        fn rate_estimator_reports_zero_before_min_sample_span(
            total in any::<u64>(),
            millis in 0u64..1_000,
        ) {
            let mut rate = RateEstimator::default();
            let start = Instant::now();
            rate.reset(total, start);
            prop_assert_eq!(rate.bytes_per_sec(start + Duration::from_millis(millis)), 0);
        }

        #[test]
        fn rate_estimator_reports_positive_after_at_least_one_byte_per_second(
            start_total in 0u64..1_000_001,
            delta in 1u64..1_000_001,
            secs in 1u64..121,
        ) {
            prop_assume!(delta >= secs);
            let mut rate = RateEstimator::default();
            let start = Instant::now();
            let now = start + Duration::from_secs(secs);
            rate.reset(start_total, start);
            rate.record(start_total + delta, now);
            prop_assert!(rate.bytes_per_sec(now) > 0);
        }

        #[test]
        fn rate_estimator_rounds_sub_byte_per_second_rates_down_to_zero(
            start_total in 0u64..1_000_001,
            delta in 1u64..121,
            secs in 2u64..122,
        ) {
            prop_assume!(delta < secs);
            let mut rate = RateEstimator::default();
            let start = Instant::now();
            let now = start + Duration::from_secs(secs);
            rate.reset(start_total, start);
            rate.record(start_total + delta, now);
            prop_assert_eq!(rate.bytes_per_sec(now), 0);
        }

        #[test]
        fn rate_estimator_resets_when_total_goes_backwards(
            start_total in 1u64..1_000_001,
            lower_total in 0u64..1_000_001,
            secs in 1u64..121,
        ) {
            prop_assume!(lower_total < start_total);
            let mut rate = RateEstimator::default();
            let start = Instant::now();
            let now = start + Duration::from_secs(secs);
            rate.reset(start_total, start);
            rate.record(lower_total, now);
            prop_assert_eq!(rate.bytes_per_sec(now + Duration::from_secs(1)), 0);
        }

        #[test]
        fn rate_estimator_resets_when_time_goes_backwards(
            delta in 1u64..1_000_001,
            initial_secs in 2u64..121,
            earlier_secs in 0u64..120,
        ) {
            prop_assume!(earlier_secs < initial_secs);
            let mut rate = RateEstimator::default();
            let start = Instant::now();
            let first = start + Duration::from_secs(initial_secs);
            let earlier = start + Duration::from_secs(earlier_secs);
            rate.reset(0, start);
            rate.record(delta, first);
            rate.record(delta.saturating_add(1), earlier);
            prop_assert_eq!(rate.bytes_per_sec(earlier + Duration::from_secs(1)), 0);
        }
    }

    #[test]
    fn rate_estimator_leading_idle_gap_preserves_unmeasured_startup_window() {
        let start = Instant::now();
        let mut rate = RateEstimator::with_leading_idle_gap(Duration::from_secs(2));
        rate.reset(0, start);
        assert!(rate.is_unmeasured());

        // Equal totals before any measurement slide the baseline forward.
        rate.record(0, start + Duration::from_secs(10));
        assert!(rate.is_unmeasured());

        // A late first non-zero sample beyond the leading gap rebases the baseline.
        rate.record(1_000_000, start + Duration::from_secs(20));
        assert!(rate.is_unmeasured());
        assert_eq!(rate.bytes_per_sec(start + Duration::from_secs(20)), 0);

        // Same-timestamp record is ignored rather than resetting state.
        rate.record(1_000_000, start + Duration::from_secs(20));
        rate.record(2_000_000, start + Duration::from_secs(21));
        assert!(!rate.is_unmeasured());
        let rate_bps = rate.bytes_per_sec(start + Duration::from_secs(21));
        assert!((950_000..=1_050_000).contains(&rate_bps));

        // Same-timestamp record after measurement does not wipe the smoothed throughput.
        rate.record(2_000_500, start + Duration::from_secs(21));
        assert_eq!(
            rate.bytes_per_sec(start + Duration::from_secs(21)),
            rate_bps
        );
    }
}
