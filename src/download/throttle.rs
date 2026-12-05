//! Shared async/blocking bandwidth limiter, speed schedule evaluation, and per-host concurrency guards.

use std::collections::HashMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Timelike, Weekday};
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

const MIN_BURST_BYTES: f64 = 64.0 * 1024.0;
const BLOCKING_SLEEP_SLICE: Duration = Duration::from_millis(25);

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

/// Shared token-bucket byte rate limiter with live-updatable throughput ceiling.
///
/// A rate of `0` disables throttling completely.
#[derive(Debug)]
pub struct BandwidthLimiter {
    rate_bps: AtomicU64,
    bucket: Mutex<BucketState>,
}

impl BandwidthLimiter {
    /// Creates a new limiter with an optional bytes-per-second ceiling.
    #[must_use]
    pub fn new(rate_bps: Option<NonZeroU64>) -> Self {
        let rate = rate_bps.map_or(0, NonZeroU64::get);
        Self {
            rate_bps: AtomicU64::new(rate),
            bucket: Mutex::new(BucketState {
                tokens: burst_capacity(rate),
                last_refill: Instant::now(),
            }),
        }
    }

    /// Updates the rate ceiling immediately for in-flight and future transfers.
    pub fn set_rate(&self, rate_bps: Option<NonZeroU64>) {
        let rate = rate_bps.map_or(0, NonZeroU64::get);
        let previous = self.rate_bps.swap(rate, Ordering::Release);
        if previous != rate {
            let mut guard = self
                .bucket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.last_refill = Instant::now();
            guard.tokens = guard.tokens.min(burst_capacity(rate));
        }
    }

    /// Returns the currently active bytes-per-second ceiling, or `None` when unlimited.
    #[must_use]
    pub fn rate_bps(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.rate_bps.load(Ordering::Acquire))
    }

    /// Reserves `bytes` from the token bucket and returns the delay needed to respect the rate.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "Token bucket pacing operates on approximate byte rates where f64 precision is ample"
    )]
    pub fn reserve_delay(&self, bytes: u64) -> Duration {
        let rate = self.rate_bps.load(Ordering::Acquire);
        if rate == 0 || bytes == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let rate_f = rate as f64;
        let capacity = burst_capacity(rate);
        let mut guard = self
            .bucket
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(guard.last_refill);
        guard.last_refill = now;
        guard.tokens = elapsed
            .as_secs_f64()
            .mul_add(rate_f, guard.tokens)
            .min(capacity);
        guard.tokens -= bytes as f64;
        if guard.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64((-guard.tokens) / rate_f)
        }
    }

    /// Asynchronously waits until `bytes` are permitted by the rate ceiling.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] if `cancel` fires while waiting.
    pub async fn acquire(&self, bytes: u64, cancel: Option<&CancellationToken>) -> Result<()> {
        let delay = self.reserve_delay(bytes);
        if delay.is_zero() {
            return Ok(());
        }
        if let Some(token) = cancel {
            tokio::select! {
                () = tokio::time::sleep(delay) => Ok(()),
                () = token.cancelled() => Err(Error::Cancelled),
            }
        } else {
            tokio::time::sleep(delay).await;
            Ok(())
        }
    }

    /// Paces a synchronous callback (such as MEGA chunk progress) without starving Tokio workers.
    pub fn pace_callback(&self, bytes: u64, cancel: Option<&CancellationToken>) {
        let delay = self.reserve_delay(bytes);
        if delay.is_zero() {
            return;
        }
        let sleep_fn = || {
            let deadline = Instant::now() + delay;
            loop {
                if cancel.is_some_and(CancellationToken::is_cancelled) {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(remaining.min(BLOCKING_SLEEP_SLICE));
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(sleep_fn);
        } else {
            sleep_fn();
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Burst capacity is an approximate pacing bound"
)]
const fn burst_capacity(rate_bps: u64) -> f64 {
    if rate_bps == 0 {
        0.0
    } else {
        (rate_bps as f64).max(MIN_BURST_BYTES)
    }
}

/// Day-of-week selector for speed schedule rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleWeekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl ScheduleWeekday {
    #[must_use]
    pub const fn from_chrono(day: Weekday) -> Self {
        match day {
            Weekday::Mon => Self::Mon,
            Weekday::Tue => Self::Tue,
            Weekday::Wed => Self::Wed,
            Weekday::Thu => Self::Thu,
            Weekday::Fri => Self::Fri,
            Weekday::Sat => Self::Sat,
            Weekday::Sun => Self::Sun,
        }
    }
}

/// Time-of-day speed schedule rule evaluated against local wall-clock time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedScheduleRule {
    /// Weekdays on which this rule applies. Empty means every day.
    #[serde(default)]
    pub days: Vec<ScheduleWeekday>,
    /// Start minute from midnight (`0..=1439`).
    pub start_minute: u16,
    /// End minute from midnight (`0..=1439`). May be smaller than `start_minute` for overnight windows.
    pub end_minute: u16,
    /// Download rate ceiling in bytes/sec during this window (`None` = unlimited).
    #[serde(default)]
    pub max_download_bytes_per_sec: Option<NonZeroU64>,
}

impl SpeedScheduleRule {
    /// Returns whether this rule matches `now`.
    #[must_use]
    pub fn matches<Tz: chrono::TimeZone>(&self, now: &DateTime<Tz>) -> bool {
        let day = ScheduleWeekday::from_chrono(now.weekday());
        if !self.days.is_empty() && !self.days.contains(&day) {
            return false;
        }
        let minute = u16::try_from(now.hour() * 60 + now.minute()).unwrap_or(0);
        if self.start_minute <= self.end_minute {
            minute >= self.start_minute && minute < self.end_minute
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

/// Explicit rate-limit override distinguishing unlimited from a concrete ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitOverride {
    Unlimited,
    BytesPerSec(NonZeroU64),
}

impl RateLimitOverride {
    #[must_use]
    pub const fn from_option(rate: Option<NonZeroU64>) -> Self {
        match rate {
            Some(bytes) => Self::BytesPerSec(bytes),
            None => Self::Unlimited,
        }
    }

    #[must_use]
    pub const fn into_option(self) -> Option<NonZeroU64> {
        match self {
            Self::Unlimited => None,
            Self::BytesPerSec(bytes) => Some(bytes),
        }
    }
}

/// Evaluates the effective download rate limit at `now`.
///
/// The first matching rule in `rules` overrides `base_rate`; otherwise `base_rate` applies.
#[must_use]
pub fn effective_rate_at<Tz: chrono::TimeZone>(
    base_rate: Option<NonZeroU64>,
    rules: &[SpeedScheduleRule],
    now: &DateTime<Tz>,
) -> Option<NonZeroU64> {
    rules
        .iter()
        .find(|rule| rule.matches(now))
        .map_or(base_rate, |rule| rule.max_download_bytes_per_sec)
}

/// Parses a human-friendly byte rate string like `10M`, `500K`, `250000`, or `0`/`unlimited`.
///
/// # Errors
///
/// Returns a descriptive error string when the rate cannot be parsed.
pub fn parse_rate_limit(input: &str) -> std::result::Result<Option<NonZeroU64>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("rate limit must not be empty".to_string());
    }
    if trimmed.eq_ignore_ascii_case("unlimited") || trimmed.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let normalized = trimmed
        .strip_suffix("/s")
        .or_else(|| trimmed.strip_suffix("/S"))
        .unwrap_or(trimmed);
    let normalized = normalized
        .strip_suffix('B')
        .or_else(|| normalized.strip_suffix('b'))
        .unwrap_or(normalized);
    let (number_part, multiplier) = match normalized.as_bytes().last().copied() {
        Some(b'k' | b'K') => (&normalized[..normalized.len() - 1], 1024_u64),
        Some(b'm' | b'M') => (&normalized[..normalized.len() - 1], 1024_u64 * 1024),
        Some(b'g' | b'G') => (&normalized[..normalized.len() - 1], 1024_u64 * 1024 * 1024),
        _ => (normalized, 1_u64),
    };
    let value = number_part
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("invalid rate limit '{input}' (expected e.g. 10M, 500K, or 0)"))?;
    let bytes_per_sec = value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("rate limit '{input}' overflows u64"))?;
    Ok(NonZeroU64::new(bytes_per_sec))
}

/// Bounds concurrent active transfers per normalized host key.
#[derive(Debug, Default)]
pub struct PerHostConcurrencyGuard {
    limit: Mutex<Option<NonZeroUsize>>,
    semaphores: Mutex<HashMap<String, (usize, Arc<Semaphore>)>>,
}

impl PerHostConcurrencyGuard {
    #[must_use]
    pub fn new(limit: Option<NonZeroUsize>) -> Self {
        Self {
            limit: Mutex::new(limit),
            semaphores: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_limit(&self, limit: Option<NonZeroUsize>) {
        *self
            .limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = limit;
    }

    /// Acquires a per-host transfer permit if a per-host cap is configured.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Cancelled`] if `cancel` fires while waiting for a slot.
    pub async fn acquire(
        &self,
        host: &str,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<OwnedSemaphorePermit>> {
        let Some(limit) = *self
            .limit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        else {
            return Ok(None);
        };
        let key = host.to_ascii_lowercase();
        let sem = {
            let mut map = self
                .semaphores
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match map.get(&key) {
                Some((configured, existing)) if *configured == limit.get() => Arc::clone(existing),
                _ => {
                    let created = Arc::new(Semaphore::new(limit.get()));
                    map.insert(key, (limit.get(), Arc::clone(&created)));
                    created
                }
            }
        };
        let permit = match cancel {
            Some(token) => tokio::select! {
                res = sem.acquire_owned() => res.map_err(|_| Error::Cancelled)?,
                () = token.cancelled() => return Err(Error::Cancelled),
            },
            None => sem.acquire_owned().await.map_err(|_| Error::Cancelled)?,
        };
        Ok(Some(permit))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    #[test]
    fn parse_rate_limit_handles_units_and_unlimited() {
        assert_eq!(parse_rate_limit("0").unwrap(), None);
        assert_eq!(parse_rate_limit("unlimited").unwrap(), None);
        assert_eq!(
            parse_rate_limit("500K").unwrap(),
            NonZeroU64::new(500 * 1024)
        );
        assert_eq!(
            parse_rate_limit("10M/s").unwrap(),
            NonZeroU64::new(10 * 1024 * 1024)
        );
        assert_eq!(
            parse_rate_limit("2MB/s").unwrap(),
            NonZeroU64::new(2 * 1024 * 1024)
        );
        assert!(parse_rate_limit("abc").is_err());
    }

    #[test]
    fn bandwidth_limiter_paces_and_allows_live_updates() {
        let limiter = BandwidthLimiter::new(NonZeroU64::new(100_000));
        assert_eq!(limiter.reserve_delay(100_000), Duration::ZERO);
        let delay = limiter.reserve_delay(50_000);
        assert!(delay >= Duration::from_millis(450), "delay={delay:?}");

        limiter.set_rate(None);
        assert_eq!(limiter.reserve_delay(1_000_000), Duration::ZERO);
    }

    #[test]
    fn speed_schedule_evaluates_daytime_and_overnight_windows() {
        let daytime = SpeedScheduleRule {
            days: vec![ScheduleWeekday::Mon],
            start_minute: 9 * 60,
            end_minute: 17 * 60,
            max_download_bytes_per_sec: NonZeroU64::new(5 * 1024 * 1024),
        };
        let overnight = SpeedScheduleRule {
            days: Vec::new(),
            start_minute: 23 * 60,
            end_minute: 7 * 60,
            max_download_bytes_per_sec: None,
        };
        let base = NonZeroU64::new(20 * 1024 * 1024);
        // 2026-12-07 is a Monday.
        let monday_noon = chrono::Utc.with_ymd_and_hms(2026, 12, 7, 12, 0, 0).unwrap();
        let monday_late = chrono::Utc
            .with_ymd_and_hms(2026, 12, 7, 23, 30, 0)
            .unwrap();
        let tuesday_noon = chrono::Utc.with_ymd_and_hms(2026, 12, 8, 12, 0, 0).unwrap();

        assert_eq!(
            effective_rate_at(base, &[daytime.clone(), overnight.clone()], &monday_noon),
            NonZeroU64::new(5 * 1024 * 1024)
        );
        assert_eq!(
            effective_rate_at(base, &[daytime.clone(), overnight.clone()], &monday_late),
            None
        );
        assert_eq!(
            effective_rate_at(base, &[daytime, overnight], &tuesday_noon),
            base
        );
    }

    #[tokio::test]
    async fn per_host_guard_bounds_concurrency_and_honors_cancel() {
        let guard = PerHostConcurrencyGuard::new(NonZeroUsize::new(1));
        let permit = guard.acquire("MEGA.NZ", None).await.unwrap().unwrap();

        let token = CancellationToken::new();
        token.cancel();
        let err = guard.acquire("mega.nz", Some(&token)).await.unwrap_err();
        assert!(err.is_cancelled());

        drop(permit);
        assert!(guard.acquire("mega.nz", None).await.unwrap().is_some());
    }
}
