//! Application state model.

#[path = "app/actions.rs"]
mod actions;
#[path = "app/bootstrap.rs"]
mod bootstrap;
#[path = "app/overlay.rs"]
mod overlay;
#[path = "app/persistence.rs"]
mod persistence;
#[path = "app/progress.rs"]
mod progress;
#[path = "app/runtime.rs"]
mod runtime;
#[path = "app/state.rs"]
mod state;
#[cfg(test)]
#[path = "app/tests.rs"]
mod tests;
#[path = "app/types.rs"]
mod types;

#[path = "app/file_runtime.rs"]
mod file_runtime;
use std::path::PathBuf;
use std::time::Instant;

use bytes::Bytes;
use indexmap::IndexMap;
use ratatui::widgets::ListState;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::{mpsc, watch};

use crate::config::ApiKey;
use crate::core::{
    DownloadState, FileId, PackageId, ProgressDelta, RateEstimator, SavedMegaSession,
};
use crate::tui::dashboard::{DashboardUiMode, SharedDashboardSnapshot};

pub use self::actions::RetryTarget;
use self::persistence::SessionPersistence;
pub use self::progress::FileUiState;
pub use self::state::{VisibleFileRef, VisibleFileStatusRef};
pub use self::types::{ApiMode, AuthState};
pub use self::types::{
    ConfigActivation, ConfigPersistence, ConfigUpdateOutcome, ConfigUpdateRejection,
    SharedStateChannels, TransientRow, VisibleFileContext,
};
pub use self::types::{
    ConfigField, ConfigState, ConfirmAction, ExpansionOverride, FileEntry, FileStatus, FilterState,
    LoginField, LoginState, NoCredentialsFallback, Popup, QueueTarget, QuitPolicy, SharedAppState,
    SortDirection, SortField, SortKey, SortState, StatusBanner, UiAction,
};

use super::event::DownloadRequest;
pub use super::event::VerificationTarget;
use super::event::{DownloadEvent, QueuedFile, TokenMessage};
use super::visible;

pub type FileUiMap = FxHashMap<FileId, FileUiState>;
pub type FileIdSet = FxHashSet<FileId>;
pub type PackageExpansionOverrides = FxHashMap<PackageId, ExpansionOverride>;
pub type FileIdMap<V> = FxHashMap<FileId, V>;

#[cfg(test)]
pub(super) use self::file_runtime::VerificationState;
pub(super) use self::file_runtime::{FileRuntimeState, VerificationOwner};

#[derive(Clone, Copy, PartialEq, Eq)]
struct VisibleRowsCacheKey {
    revision: u64,
    sort_key: SortKey,
    sort_direction: SortDirection,
    filter_revision: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DashboardCacheKey {
    revision: u64,
    ui_mode: DashboardUiMode,
}

#[derive(Default)]
pub(super) struct BatchState {
    pub(super) depth: usize,
    pub(super) visible_sync_pending: bool,
    pending_visible_selection: Option<visible::TuiRow>,
    pub(super) session_persist_pending: bool,
    pub(super) scheduler_pending_order_sync: bool,
    pub(super) pending_enqueued_urls: Vec<String>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "The app aggregates independent UI, runtime, and persistence state"
)]
pub(super) struct App {
    pub(super) popup: Popup,
    pub(super) should_quit: bool,
    pub(super) quit_policy: QuitPolicy,
    // Auth
    pub(super) login: LoginState,
    pub(super) auth: AuthState,
    pub(super) saved_mega_session: Option<SavedMegaSession>,
    pub(super) last_user_activity: Instant,
    // URL input (Add Download modal)
    pub(super) url_input: tui_input::Input,
    // Filter tabs + search query
    pub(super) filter: FilterState,
    // Bottom / overlay item inspector
    pub(super) inspector_open: bool,
    pub(super) inspector_tab: crate::tui::dashboard::InspectorTab,
    pub(super) last_terminal_width: u16,
    // File queue (main content)
    cached_visible_rows: Vec<visible::TuiRow>,
    cached_visible_rows_key: Option<VisibleRowsCacheKey>,
    visible_rows_revision: u64,
    dashboard_revision: u64,
    dashboard_snapshot_cache_key: Option<DashboardCacheKey>,
    dashboard_snapshot_cache: SharedDashboardSnapshot,
    pub(super) overlay_files: IndexMap<FileId, TransientRow>,
    /// URL submissions removed by the user; late resolver events must not
    /// recreate their transient rows.
    pub(super) deleted_url_tombstones: FxHashSet<String>,
    /// URLs explicitly submitted in staged (Link Grabber) mode.
    pub(super) staged_urls: FxHashSet<String>,
    pub(super) file_ui: FileUiMap,
    pub(super) queued_file_effects: IndexMap<String, Vec<FileId>>,
    pub(super) pending_url_submissions: rustc_hash::FxHashSet<String>,
    pub(super) pending_url_batches: Vec<Vec<String>>,
    pub(super) file_list_state: ListState,
    expansion_overrides: PackageExpansionOverrides,
    pub(super) sort: SortState,
    // Aggregate stats
    pub(super) current_speed: u64,
    aggregate_rate: RateEstimator,
    // Status
    pub(super) status: StatusBanner,
    pub(super) paused: bool,
    // Config
    pub(super) config: ConfigState,
    pub(super) watch_config: crate::config::WatchConfig,
    pub(super) archive_config: crate::config::ArchiveConfig,
    pub(super) archive_passwords: std::sync::Arc<Vec<String>>,
    // Post-download HTTP webhook notifications
    pub(super) webhook_runner: Option<std::sync::Arc<crate::webhooks::WebhookRunner>>,
    pub(super) notified_package_outcomes: FxHashMap<PackageId, crate::core::PackageStatus>,
    pub(super) package_extraction_status: FxHashMap<PackageId, String>,
    // Bandwidth & disk space runtime controls
    pub(super) bandwidth_limiter: std::sync::Arc<crate::download::BandwidthLimiter>,
    pub(super) disk_available_bytes: Option<u64>,
    pub(super) low_disk_paused: bool,
    // Channels
    pub(super) event_tx: super::event::DownloadEventSender,
    /// Always valid — URLs buffer in the channel until the download task starts.
    pub(super) url_tx: mpsc::Sender<DownloadRequest>,
    /// Broadcasts pause state changes to the background download task.
    pub(super) pause_tx: watch::Sender<bool>,
    /// Always valid — tokens arrive once the download task is running.
    pub(super) token_rx: mpsc::Receiver<TokenMessage>,
    pub(super) download_task: runtime::DownloadTaskLifecycle,
    // Cancellation tokens for active downloads (maps file path to token)
    // Per-file lifecycle, cancellation and verification state.
    pub(super) file_runtime: FileIdMap<FileRuntimeState>,
    pub(super) next_verification_operation_id: u64,
    // Session
    session_active: bool,
    pub(super) session_persistence: SessionPersistence,
    pub(super) core_state: DownloadState,
    // API port configuration and live listener binding
    pub(super) api: ApiMode,
    // API key for authentication
    pub(super) api_key: Option<ApiKey>,
    pub(super) persist_config_path: Option<PathBuf>,
    // Resource usage
    pub(super) cpu_usage: f32,
    pub(super) memory_rss: u64,
    // Speed tracking
    pub(super) last_tick: Instant,
    pub(super) batch: BatchState,
    #[cfg(test)]
    pub(super) visible_sync_count: usize,
    #[cfg(test)]
    pub(super) session_persist_count: usize,
}

impl App {
    #[cfg(test)]
    pub(crate) fn take_pending_url_receiver(&mut self) -> mpsc::Receiver<DownloadRequest> {
        let channels = self
            .download_task
            .take_pending_channels()
            .expect("download channels should still be pending");
        let (_url_tx, url_rx) = mpsc::channel(1);
        let test_channels = runtime::PendingDownloadChannels {
            url_rx,
            pause_rx: channels.pause_rx,
            token_tx: channels.token_tx,
        };
        self.download_task = runtime::DownloadTaskLifecycle::new(test_channels);
        channels.url_rx
    }

    #[cfg(test)]
    pub(crate) fn pending_token_sender(&self) -> mpsc::Sender<TokenMessage> {
        self.download_task
            .pending_token_sender()
            .expect("download token sender should still be pending")
    }

    pub(crate) fn has_tracked_url(&self, url: &str) -> bool {
        self.core_state.urls().contains_key(url) && self.core_state.url_has_remaining_work(url)
    }

    #[cfg(test)]
    pub(crate) fn tracked_urls(&self) -> Vec<String> {
        self.core_state
            .urls()
            .keys()
            .filter(|url| self.core_state.url_has_remaining_work(url))
            .cloned()
            .collect()
    }

    pub(super) const fn invalidate_visible_rows_cache(&mut self) {
        self.visible_rows_revision = self.visible_rows_revision.wrapping_add(1);
    }

    pub(crate) fn status(&self) -> &str {
        self.status.as_str()
    }

    pub(crate) fn set_status(&mut self, message: impl Into<String>) {
        self.status = StatusBanner::Persistent(message.into());
    }

    pub(crate) const fn is_authenticated(&self) -> bool {
        self.auth.is_authenticated()
    }

    pub(crate) const fn is_logging_in(&self) -> bool {
        self.auth.is_logging_in()
    }

    pub(crate) const fn active_api_port(&self) -> Option<u16> {
        self.api.active_port()
    }

    pub(crate) const fn set_active_api_port(&mut self, active_port: Option<u16>) {
        self.api.set_active_port(active_port);
    }

    #[cfg(test)]
    pub(crate) fn set_authenticated_for_test(&mut self) {
        self.auth = AuthState::Authenticated {
            pending_client_rx: None,
        };
    }

    pub(crate) const fn expansion_overrides(&self) -> &PackageExpansionOverrides {
        &self.expansion_overrides
    }

    pub(crate) fn is_package_expanded(&self, package_id: &PackageId, is_failed: bool) -> bool {
        visible::is_package_expanded(&self.expansion_overrides, package_id, is_failed)
    }

    #[cfg(test)]
    pub(crate) fn expand_package(&mut self, package_id: PackageId) -> bool {
        let changed = self
            .expansion_overrides
            .insert(package_id, ExpansionOverride::Expanded)
            != Some(ExpansionOverride::Expanded);
        if changed {
            self.invalidate_visible_rows_cache();
        }
        changed
    }

    pub(crate) fn toggle_package_expanded(&mut self, package_id: PackageId) -> bool {
        let is_failed = self
            .core_state
            .packages()
            .get(&package_id)
            .is_some_and(|package| package.status().is_failed());
        let expanded = !self.is_package_expanded(&package_id, is_failed);
        self.expansion_overrides.insert(
            package_id,
            if expanded {
                ExpansionOverride::Expanded
            } else {
                ExpansionOverride::Collapsed
            },
        );
        self.invalidate_visible_rows_cache();
        expanded
    }

    const fn visible_rows_cache_key(&self) -> VisibleRowsCacheKey {
        VisibleRowsCacheKey {
            revision: self.visible_rows_revision,
            sort_key: self.sort.key,
            sort_direction: self.sort.direction,
            filter_revision: self.filter.revision,
        }
    }

    pub(crate) fn unfiltered_visible_rows_snapshot(
        &self,
    ) -> std::borrow::Cow<'_, [visible::TuiRow]> {
        if !self.filter.is_active()
            && self.cached_visible_rows_key == Some(self.visible_rows_cache_key())
        {
            std::borrow::Cow::Borrowed(&self.cached_visible_rows)
        } else {
            std::borrow::Cow::Owned(visible::unfiltered_visible_rows(self))
        }
    }

    pub(crate) fn filter_counts(&self) -> crate::tui::dashboard::FilterCounts {
        visible::filter_counts(self)
    }

    #[cfg(test)]
    pub(crate) fn visible_rows(&self) -> Vec<visible::TuiRow> {
        self.visible_rows_snapshot().into_owned()
    }

    pub(crate) fn visible_row_count(&self) -> usize {
        self.visible_rows_snapshot().len()
    }

    pub(crate) fn cached_visible_rows(&self) -> &[visible::TuiRow] {
        &self.cached_visible_rows
    }

    pub(crate) fn visible_rows_snapshot(&self) -> std::borrow::Cow<'_, [visible::TuiRow]> {
        if self.cached_visible_rows_key == Some(self.visible_rows_cache_key()) {
            std::borrow::Cow::Borrowed(&self.cached_visible_rows)
        } else {
            std::borrow::Cow::Owned(visible::visible_rows(self))
        }
    }

    pub(crate) fn ensure_visible_rows_cache(&mut self) {
        if self.cached_visible_rows_key != Some(self.visible_rows_cache_key()) {
            let visible_rows = visible::visible_rows(self);
            self.cached_visible_rows_key = Some(self.visible_rows_cache_key());
            self.cached_visible_rows = visible_rows;
        }
    }

    pub fn selected_row(&self) -> Option<visible::TuiRow> {
        let selected = self.file_list_state.selected()?;
        if self.cached_visible_rows_key == Some(self.visible_rows_cache_key()) {
            return self.cached_visible_rows.get(selected).cloned();
        }
        visible::visible_rows(self).into_iter().nth(selected)
    }

    fn selected_row_from_last_sync(&self) -> Option<visible::TuiRow> {
        let selected = self.file_list_state.selected()?;
        self.cached_visible_rows.get(selected).cloned()
    }

    pub(crate) fn sync_visible_files(&mut self) {
        if self.batch.depth > 0 {
            self.batch.visible_sync_pending = true;
            self.invalidate_visible_rows_cache();
            return;
        }
        let selected_row_identity = self.selected_row();
        self.sync_visible_files_preserving_now(selected_row_identity);
    }

    pub(crate) fn sync_visible_files_preserving(
        &mut self,
        selected_row_identity: Option<visible::TuiRow>,
    ) {
        if self.batch.depth > 0 {
            self.batch.visible_sync_pending = true;
            self.invalidate_visible_rows_cache();
            return;
        }
        self.sync_visible_files_preserving_now(selected_row_identity);
    }

    fn enter_batch(&mut self) {
        if self.batch.depth == 0 {
            self.batch.pending_visible_selection = self.selected_row_from_last_sync();
        }
        self.batch.depth += 1;
    }

    fn exit_batch(&mut self, panicked: bool) {
        debug_assert!(self.batch.depth > 0);
        self.batch.depth = self.batch.depth.saturating_sub(1);
        if self.batch.depth != 0 {
            return;
        }

        let visible_sync = std::mem::take(&mut self.batch.visible_sync_pending);
        let selection = self.batch.pending_visible_selection.take();
        let persist_session = std::mem::take(&mut self.batch.session_persist_pending);
        let sync_scheduler = std::mem::take(&mut self.batch.scheduler_pending_order_sync);
        let pending_enqueued_urls = std::mem::take(&mut self.batch.pending_enqueued_urls);
        if panicked {
            return;
        }

        if !pending_enqueued_urls.is_empty() {
            self.dispatch_enqueued_urls(pending_enqueued_urls);
        }
        if visible_sync {
            self.sync_visible_files_preserving_now(selection);
        }
        if sync_scheduler {
            self.flush_scheduler_pending_order();
        }
        if persist_session {
            self.persist_core_state_session();
        }
    }

    pub(crate) fn with_deferred_batch_updates<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.enter_batch();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))) {
            Ok(result) => {
                self.exit_batch(false);
                result
            }
            Err(payload) => {
                self.exit_batch(true);
                std::panic::resume_unwind(payload);
            }
        }
    }

    fn sync_visible_files_preserving_now(
        &mut self,
        selected_row_identity: Option<visible::TuiRow>,
    ) {
        let visible_rows = visible::sync_visible_files(
            &mut self.overlay_files,
            &mut self.file_ui,
            &mut self.file_list_state,
            &self.core_state,
            &self.expansion_overrides,
            &self.sort,
            &self.filter,
            selected_row_identity,
        );
        #[cfg(test)]
        {
            self.visible_sync_count += 1;
        }
        self.cached_visible_rows_key = Some(self.visible_rows_cache_key());
        self.cached_visible_rows = visible_rows;
    }

    #[cfg(test)]
    pub(crate) fn insert_test_file(&mut self, file: FileEntry) {
        let source_url = file.id.to_string();
        let file_id = file.id.clone();
        self.overlay_files
            .insert(file_id, TransientRow::PendingUrl { file, source_url });
        self.invalidate_visible_rows_cache();
    }

    #[cfg(test)]
    pub(crate) fn replace_test_files(&mut self, files: Vec<FileEntry>) {
        self.overlay_files.clear();
        for file in files {
            self.insert_test_file(file);
        }
        self.invalidate_visible_rows_cache();
    }

    #[cfg(test)]
    pub fn dashboard_json(&self, ui_mode: DashboardUiMode) -> String {
        serde_json::to_string(&self.dashboard_state(ui_mode))
            .expect("dashboard state should serialize")
    }

    pub(crate) const fn mark_dashboard_dirty(&mut self) {
        self.dashboard_revision = self.dashboard_revision.wrapping_add(1);
    }

    pub(crate) fn cached_dashboard_snapshot(
        &mut self,
        ui_mode: DashboardUiMode,
    ) -> Result<SharedDashboardSnapshot, postcard::Error> {
        let key = DashboardCacheKey {
            revision: self.dashboard_revision,
            ui_mode,
        };
        if self.dashboard_snapshot_cache_key != Some(key) {
            self.dashboard_snapshot_cache = SharedDashboardSnapshot {
                binary: Bytes::from(self.dashboard_postcard(ui_mode)?),
                targets: std::sync::Arc::new(self.target_index()),
            };
            self.dashboard_snapshot_cache_key = Some(key);
        }
        Ok(self.dashboard_snapshot_cache.clone())
    }
}
