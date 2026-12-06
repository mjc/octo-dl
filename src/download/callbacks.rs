use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::core::ProgressDelta;
use crate::stats::{DownloadStatsTracker, FileStats};

/// Tracks a cumulative byte counter and yields monotonic deltas.
#[derive(Debug, Default)]
struct CumulativeProgress {
    high_water: AtomicU64,
}

impl CumulativeProgress {
    #[must_use]
    const fn with_high_water(high_water: u64) -> Self {
        Self {
            high_water: AtomicU64::new(high_water),
        }
    }

    #[must_use]
    fn delta(&self, cumulative: u64) -> u64 {
        let previous = self.high_water.fetch_max(cumulative, Ordering::Relaxed);
        cumulative.saturating_sub(previous)
    }
}

use tokio_util::sync::CancellationToken;

use super::sidecar_writer::{LazySidecarWriter, ResumeTracker, SidecarWriterShutdown};
use super::throttle::BandwidthLimiter;

/// Trait for receiving download progress updates.
///
/// Implement this trait to receive callbacks during download operations.
/// All methods have default no-op implementations for convenience.
pub trait DownloadProgress: Send + Sync {
    /// Called when a file download starts.
    fn on_file_start(&self, _name: &str, _size: u64) {}

    /// Called when resume validation starts for a local partial download.
    fn on_resume_validation_start(&self, _name: &str) {}

    /// Called periodically while disk resume validation scans local partial data.
    fn on_resume_validation_progress(&self, _name: &str, _checked_bytes: u64, _total_bytes: u64) {}

    /// Called as local partial data is read during resume validation.
    fn on_resume_validation_chunk(&self, name: &str, bytes_delta: u64) {
        self.on_progress(name, ProgressDelta::local(bytes_delta));
    }

    /// Called periodically with the number of bytes advanced since the last call.
    ///
    /// `total_bytes_delta` includes any locally reused bytes revealed by
    /// resume revalidation, while `network_bytes_delta` counts only fresh
    /// bytes received from the network during this callback interval.
    fn on_progress(&self, _name: &str, _delta: ProgressDelta) {}

    /// Called when a file download completes successfully.
    fn on_file_complete(&self, _name: &str, _stats: &FileStats) {}

    /// Called when a file download fails.
    fn on_error(&self, _name: &str, _error: &str) {}

    /// Called when a partial `.part` file is detected from a previous run.
    fn on_partial_detected(&self, _name: &str, _existing_size: u64, _expected_size: u64) {}

    /// Called when previously verified chunks will be reused.
    fn on_resume_reused(&self, _name: &str, _chunks: usize, _bytes: u64) {}
}

/// A null progress implementation that ignores all events.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;

impl DownloadProgress for NoProgress {}

pub(super) struct ProgressCallbackState {
    name: String,
    pub(super) stats: DownloadStatsTracker,
    cumulative: CumulativeProgress,
    progress: Arc<dyn DownloadProgress>,
    limiter: Option<Arc<BandwidthLimiter>>,
    cancel: Option<CancellationToken>,
}

impl ProgressCallbackState {
    pub(super) fn new(
        name: String,
        expected_network_bytes: u64,
        trusted_bytes: u64,
        progress: Arc<dyn DownloadProgress>,
    ) -> Self {
        Self {
            name,
            stats: DownloadStatsTracker::new(expected_network_bytes),
            cumulative: CumulativeProgress::with_high_water(trusted_bytes),
            progress,
            limiter: None,
            cancel: None,
        }
    }

    pub(super) fn with_throttling(
        mut self,
        limiter: Arc<BandwidthLimiter>,
        cancel: Option<CancellationToken>,
    ) -> Self {
        self.limiter = Some(limiter);
        self.cancel = cancel;
        self
    }

    fn record_cumulative(&self, cumulative_bytes: u64) {
        let delta = self.cumulative.delta(cumulative_bytes);
        if delta == 0 {
            return;
        }
        if let Some(limiter) = &self.limiter {
            limiter.pace_callback(delta, self.cancel.as_ref());
        }
        let _ = self.stats.record_bytes(delta);
        self.progress
            .on_progress(&self.name, ProgressDelta::network(delta));
    }
}

struct ChunkVerifiedTracker {
    tracker: ResumeTracker,
    last_checkpoint_at: Option<Instant>,
}

pub(super) struct ChunkVerifiedState {
    tracker: Mutex<ChunkVerifiedTracker>,
    pub(super) sidecar_writer: LazySidecarWriter,
}

impl ChunkVerifiedState {
    pub(super) fn new(tracker: ResumeTracker, sidecar_writer: LazySidecarWriter) -> Self {
        let last_checkpoint_at =
            (!sidecar_writer.checkpoint_interval().is_zero()).then(Instant::now);
        Self {
            tracker: Mutex::new(ChunkVerifiedTracker {
                tracker,
                last_checkpoint_at,
            }),
            sidecar_writer,
        }
    }

    pub(super) fn mark_verified(&self, index: u32, mac: [u8; 16]) {
        let interval = self.sidecar_writer.checkpoint_interval();
        let snapshot = {
            let mut guard = super::sidecar_writer::lock_unpoisoned(&self.tracker);
            if !guard.tracker.mark_verified(index, mac) {
                return;
            }
            let generation = guard.tracker.next_generation();
            let due = if interval.is_zero() {
                true
            } else {
                let now = Instant::now();
                let elapsed = guard
                    .last_checkpoint_at
                    .is_none_or(|last| now.saturating_duration_since(last) >= interval);
                if elapsed {
                    guard.last_checkpoint_at = Some(now);
                }
                elapsed
            };
            let snapshot = due.then(|| (generation, guard.tracker.snapshot()));
            drop(guard);
            snapshot
        };
        if let Some((generation, snapshot)) = snapshot {
            self.sidecar_writer
                .persist_verified_snapshot(generation, snapshot);
        }
    }

    pub(super) fn verified_chunks_map(&self) -> BTreeMap<u32, [u8; 16]> {
        let guard = super::sidecar_writer::lock_unpoisoned(&self.tracker);
        guard.tracker.verified_chunks_map()
    }

    pub(super) async fn finish_sidecar_writer(
        &self,
        shutdown: SidecarWriterShutdown,
    ) -> std::io::Result<()> {
        if shutdown == SidecarWriterShutdown::Flush {
            let snapshot = {
                let guard = super::sidecar_writer::lock_unpoisoned(&self.tracker);
                (guard.tracker.current_generation(), guard.tracker.snapshot())
            };
            self.sidecar_writer
                .persist_final_snapshot(snapshot.0, snapshot.1);
        }
        self.sidecar_writer.finish(shutdown).await
    }
}

pub(super) struct DownloadCallbackState {
    pub(super) progress: ProgressCallbackState,
    pub(super) chunk_verified: ChunkVerifiedState,
}

impl DownloadCallbackState {
    pub(super) const fn new(
        progress: ProgressCallbackState,
        chunk_verified: ChunkVerifiedState,
    ) -> Self {
        Self {
            progress,
            chunk_verified,
        }
    }
}

impl mega::ParallelDownloadCallbacks for DownloadCallbackState {
    fn progress(&self, cumulative_bytes: u64) {
        self.progress.record_cumulative(cumulative_bytes);
    }

    fn chunk_verified(&self, index: u32, mac: [u8; 16]) {
        self.chunk_verified.mark_verified(index, mac);
    }

    fn tracks_chunk_verification(&self) -> bool {
        // Avoid per-chunk `fdatasync()` calls during active transfers, which
        // stall spinning-disk and copy-on-write pools. `octo-dl` syncs the
        // `.part` file once on completion, pause, or recoverable failure, and
        // mid-transfer sidecar checkpoints omit `part_fingerprint` so unclean
        // crashes always re-verify chunk MACs from disk.
        false
    }
}

#[cfg(test)]
mod tests;
