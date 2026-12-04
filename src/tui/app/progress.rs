use std::time::{Duration, Instant};

use crate::core::{FileAccounting, PackageId, RateEstimator};

use super::App;

/// Idle longer than this, before any measured sample, is startup wait.
/// Counting it makes the first burst look like a very slow transfer.
const LEADING_IDLE_GAP: Duration = Duration::from_secs(2);

pub(super) const fn transfer_rate_estimator() -> RateEstimator {
    RateEstimator::with_leading_idle_gap(LEADING_IDLE_GAP)
}

#[derive(Debug, Clone)]
pub struct FileUiState {
    pub speed: u64,
    pub rate: RateEstimator,
    pub sort_key: Option<crate::tui::visible::CachedFileSortKey>,
    pub package_id: Option<PackageId>,
}

impl Default for FileUiState {
    fn default() -> Self {
        Self {
            speed: 0,
            rate: transfer_rate_estimator(),
            sort_key: None,
            package_id: None,
        }
    }
}

impl App {
    pub(crate) fn core_file_network_downloaded(file: &crate::core::FileState) -> u64 {
        file.progress.downloaded_network_bytes.min(file.size)
    }

    pub(crate) fn apply_cached_totals(&mut self) {
        let mut preexisting_complete_bytes = 0_u64;
        let mut preexisting_complete_files = 0_usize;
        for file in self.core_state.files().values() {
            if file.accounting == FileAccounting::Preexisting && file.lifecycle.is_complete() {
                preexisting_complete_bytes = preexisting_complete_bytes.saturating_add(file.size);
                preexisting_complete_files = preexisting_complete_files.saturating_add(1);
            }
        }
        self.total_size = self
            .core_state
            .totals()
            .run_total_bytes
            .saturating_add(preexisting_complete_bytes)
            .saturating_add(self.overlay_total_size);
        self.total_downloaded = self
            .core_state
            .totals()
            .run_completed_bytes
            .saturating_add(preexisting_complete_bytes)
            .saturating_add(self.overlay_total_downloaded);
        self.files_completed = self
            .core_state
            .totals()
            .run_file_completed
            .saturating_add(preexisting_complete_files)
            .saturating_add(self.overlay_files_completed);
        self.files_total = self
            .core_state
            .totals()
            .run_file_total
            .saturating_add(preexisting_complete_files)
            .saturating_add(self.overlay_files_total);
        self.total_network_downloaded = self
            .core_state
            .totals()
            .displayed_network_bytes
            .saturating_add(self.overlay_total_network_downloaded);
    }

    pub(crate) fn file_speed(&self, file_id: &crate::core::FileId) -> u64 {
        self.file_ui.get(file_id).map_or(0, |state| state.speed)
    }

    fn ensure_file_ui(&mut self, file_id: &crate::core::FileId, downloaded: u64, reset: bool) {
        let state = self.file_ui.entry(file_id.clone()).or_default();
        if reset {
            state.speed = 0;
            state.rate.reset(downloaded, Instant::now());
        }
    }

    pub(crate) fn reset_file_ui_rate(&mut self, file_id: &crate::core::FileId) {
        let downloaded = self
            .visible_file_ref(file_id)
            .map_or(0, |file| file.network_downloaded());
        self.ensure_file_ui(file_id, downloaded, true);
    }

    #[cfg(test)]
    pub(crate) fn update_file_ui_progress(
        &mut self,
        file_id: &crate::core::FileId,
        previous_downloaded: u64,
        downloaded: u64,
        now: Instant,
    ) -> u64 {
        let accepted = downloaded.saturating_sub(previous_downloaded);
        let state = self.file_ui.entry(file_id.clone()).or_default();
        state.rate.record(downloaded, now);
        state.speed = state.rate.bytes_per_sec(now);
        accepted
    }

    pub(crate) fn update_speeds_at(&mut self, now: Instant) {
        self.last_tick = now;

        for file in self
            .core_state
            .files()
            .values()
            .map(super::state::VisibleFileRef::Core)
            .chain(
                self.overlay_files
                    .iter()
                    .filter(|(id, _)| !self.core_state.files().contains_key(*id))
                    .map(|(_, row)| super::state::VisibleFileRef::Overlay(row.file())),
            )
            .filter(super::state::VisibleFileRef::is_downloading)
        {
            let state = self.file_ui.entry(file.id().clone()).or_default();
            state.speed = state.rate.bytes_per_sec(now);
        }

        self.current_speed = if self.core_state.totals().run_file_downloading > 0 {
            self.aggregate_rate
                .record(self.total_network_downloaded, now);
            self.aggregate_rate.bytes_per_sec(now)
        } else {
            0
        };
    }

    pub fn update_speeds(&mut self) {
        self.update_speeds_at(Instant::now());
    }

    pub fn recompute_totals(&mut self) {
        self.overlay_total_size = 0;
        self.overlay_total_downloaded = 0;
        self.overlay_files_completed = 0;
        self.overlay_files_total = 0;
        self.overlay_total_network_downloaded = 0;
        self.apply_cached_totals();
    }

    pub(crate) fn reset_aggregate_rate(&mut self) {
        self.current_speed = 0;
        self.aggregate_rate
            .reset(self.total_network_downloaded, Instant::now());
    }
}
