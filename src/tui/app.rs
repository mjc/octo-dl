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

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::PathBuf;
use std::time::Instant;

use bytes::Bytes;
use indexmap::IndexMap;
use ratatui::widgets::ListState;
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::config::ApiKey;
use crate::core::{
    DownloadState, FileId, PackageId, ProgressDelta, RateEstimator, SavedMegaSession,
    SessionSnapshot,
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
    ConfigField, ConfigState, ConfirmAction, ExpansionOverride, FileEntry, FileStatus, LoginField,
    LoginState, NoCredentialsFallback, Popup, QuitPolicy, SharedAppState, SortDirection, SortField,
    SortKey, SortState, StatusBanner, UiAction,
};

use super::event::DownloadRequest;
pub use super::event::VerificationTarget;
use super::event::{
    DownloadAttemptId, DownloadEvent, QueuedFile, TokenMessage, VerificationOperationId,
};
use super::session::SessionAdapter;
use super::visible;

pub type FileUiMap = FxHashMap<FileId, FileUiState>;
pub type FileIdSet = FxHashSet<FileId>;
pub type PackageExpansionOverrides = FxHashMap<PackageId, ExpansionOverride>;
pub type FileIdMap<V> = FxHashMap<FileId, V>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VerificationOwner {
    Explicit(VerificationOperationId),
    TransferAttempt(DownloadAttemptId),
}

impl VerificationOwner {
    pub(super) const fn blocks_shutdown(self) -> bool {
        match self {
            Self::Explicit(_) => false,
            Self::TransferAttempt(_) => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum VerificationState {
    #[default]
    Idle,
    Inflight {
        target: VerificationTarget,
        owner: VerificationOwner,
    },
}

impl VerificationState {
    pub(super) const fn target(self) -> Option<VerificationTarget> {
        match self {
            Self::Idle => None,
            Self::Inflight { target, .. } => Some(target),
        }
    }

    pub(super) const fn owner(self) -> Option<VerificationOwner> {
        match self {
            Self::Idle => None,
            Self::Inflight { owner, .. } => Some(owner),
        }
    }

    pub(super) const fn is_inflight(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Inflight { .. } => true,
        }
    }

    pub(super) const fn blocks_shutdown(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Inflight { owner, .. } => owner.blocks_shutdown(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PendingStartMode {
    #[default]
    None,
    StartupResume,
    Reverify,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FileRuntimeState {
    pub(super) attempt_id: DownloadAttemptId,
    pub(super) cancellation_token: Option<CancellationToken>,
    pub(super) shutdown_pending: bool,
    pub(super) reset_pending: bool,
    pub(super) pending_start: PendingStartMode,
    pub(super) verification: VerificationState,
}

impl FileRuntimeState {
    pub(super) const fn is_verifying(&self) -> bool {
        self.verification.is_inflight() || matches_pending_reverify(self.pending_start)
    }
}

const fn matches_pending_reverify(mode: PendingStartMode) -> bool {
    match mode {
        PendingStartMode::Reverify => true,
        PendingStartMode::None | PendingStartMode::StartupResume => false,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct VisibleRowsCacheKey {
    revision: u64,
    sort_key: u8,
    sort_direction: u8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DashboardCacheKey {
    revision: u64,
    ui_mode: DashboardUiMode,
    read_only: bool,
}

pub(super) enum PendingSessionPersistence {
    SaveCurrent {
        queued_at: Instant,
        snapshot: Option<Box<SessionSnapshot>>,
    },
    Remove(PathBuf),
}

enum PendingVisibleSelection {
    NotPending,
    Pending(Option<visible::TuiRow>),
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
    // URL input (top bar)
    pub(super) url_input: tui_input::Input,
    pub(super) url_input_active: bool,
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
    pub(super) file_ui: FileUiMap,
    pub(super) queued_file_effects: IndexMap<String, Vec<FileId>>,
    pub(super) pending_url_submissions: rustc_hash::FxHashSet<String>,
    pub(super) file_list_state: ListState,
    expansion_overrides: PackageExpansionOverrides,
    pub(super) sort: SortState,
    // Aggregate stats
    pub(super) total_downloaded: u64,
    pub(super) total_size: u64,
    pub(super) files_completed: usize,
    pub(super) files_total: usize,
    pub(super) current_speed: u64,
    total_network_downloaded: u64,
    overlay_total_downloaded: u64,
    overlay_total_size: u64,
    overlay_files_completed: usize,
    overlay_files_total: usize,
    overlay_total_network_downloaded: u64,
    aggregate_rate: RateEstimator,
    // Status
    pub(super) status: StatusBanner,
    pub(super) paused: bool,
    // Config
    pub(super) config: ConfigState,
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
    pub(super) visible_sync_defer_depth: usize,
    pub(super) visible_sync_pending: bool,
    pending_visible_selection: PendingVisibleSelection,
    session_persist_defer_depth: usize,
    scheduler_pending_sync_defer_depth: usize,
    pending_core_state_session_persistence: bool,
    pending_scheduler_pending_order_sync: bool,
    pending_session_persistence: Option<PendingSessionPersistence>,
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

    pub(crate) const fn allocate_verification_operation_id(&mut self) -> VerificationOperationId {
        let id = VerificationOperationId::new(self.next_verification_operation_id);
        self.next_verification_operation_id = self.next_verification_operation_id.saturating_add(1);
        id
    }

    pub(crate) fn track_verification_run(
        &mut self,
        id: &FileId,
        target: VerificationTarget,
        owner: VerificationOwner,
    ) {
        let state = self.file_runtime.entry(id.clone()).or_default();
        state.verification = VerificationState::Inflight { target, owner };
    }

    #[cfg(test)]
    pub(crate) fn mark_verification_inflight(
        &mut self,
        id: FileId,
        target: VerificationTarget,
        owner: VerificationOwner,
    ) {
        self.file_runtime.entry(id).or_default().verification =
            VerificationState::Inflight { target, owner };
    }

    pub(crate) fn clear_verification_run<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(state) = self.file_runtime.get_mut(id) {
            state.verification = VerificationState::Idle;
        }
    }

    pub(crate) fn verification_run<Q>(&self, id: &Q) -> Option<&FileRuntimeState>
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime.get(id)
    }

    pub(crate) fn attempt_id<Q>(&self, id: &Q) -> DownloadAttemptId
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .map_or(DownloadAttemptId::new(0), |state| state.attempt_id)
    }

    pub(crate) fn set_attempt_id(&mut self, id: FileId, attempt_id: DownloadAttemptId) {
        self.file_runtime.entry(id).or_default().attempt_id = attempt_id;
    }

    pub(crate) fn set_cancellation_token(
        &mut self,
        id: impl Borrow<FileId>,
        token: CancellationToken,
    ) {
        self.file_runtime
            .entry(id.borrow().clone())
            .or_default()
            .cancellation_token = Some(token);
    }

    pub(crate) fn take_cancellation_token<Q>(&mut self, id: &Q) -> Option<CancellationToken>
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get_mut(id)
            .and_then(|state| state.cancellation_token.take())
    }

    pub(crate) fn cancellation_tokens_snapshot(&self) -> Vec<(FileId, CancellationToken)> {
        self.file_runtime
            .iter()
            .filter_map(|(id, state)| {
                state
                    .cancellation_token
                    .as_ref()
                    .map(|token| (id.clone(), token.clone()))
            })
            .collect()
    }

    pub(crate) fn clear_cancellation_tokens(&mut self) {
        for state in self.file_runtime.values_mut() {
            state.cancellation_token = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn has_cancellation_tokens(&self) -> bool {
        self.file_runtime
            .values()
            .any(|state| state.cancellation_token.is_some())
    }

    pub(crate) fn is_verifying<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(FileRuntimeState::is_verifying)
    }

    #[cfg(test)]
    pub(crate) fn has_verifying_files(&self) -> bool {
        self.file_runtime
            .values()
            .any(FileRuntimeState::is_verifying)
    }

    #[cfg(test)]
    pub(crate) fn has_cancellation_token<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.cancellation_token.is_some())
    }

    pub(crate) fn set_reset_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .reset_pending = true;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow()) {
            state.reset_pending = false;
        }
    }

    pub(crate) fn is_reset_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.reset_pending)
    }

    pub(crate) fn set_startup_resume_pending(&mut self, id: FileId, pending: bool) {
        if pending {
            self.file_runtime.entry(id).or_default().pending_start =
                PendingStartMode::StartupResume;
        } else if let Some(state) = self.file_runtime.get_mut(&id)
            && state.pending_start == PendingStartMode::StartupResume
        {
            state.pending_start = PendingStartMode::None;
        }
    }

    pub(crate) fn replace_startup_resume_pending(&mut self, file_ids: &[FileId]) {
        for state in self.file_runtime.values_mut() {
            if state.pending_start == PendingStartMode::StartupResume {
                state.pending_start = PendingStartMode::None;
            }
        }
        for id in file_ids {
            self.set_startup_resume_pending(id.clone(), true);
        }
    }

    pub(crate) fn take_startup_resume_pending<Q>(&mut self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let Some(state) = self.file_runtime.get_mut(id) else {
            return false;
        };
        if state.pending_start == PendingStartMode::StartupResume {
            state.pending_start = PendingStartMode::None;
            true
        } else {
            false
        }
    }

    pub(crate) fn set_reverify_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .pending_start = PendingStartMode::Reverify;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow())
            && state.pending_start == PendingStartMode::Reverify
        {
            state.pending_start = PendingStartMode::None;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_reverify_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| matches_pending_reverify(state.pending_start))
    }

    pub(crate) fn take_reverify_pending<Q>(&mut self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let Some(state) = self.file_runtime.get_mut(id) else {
            return false;
        };
        if state.pending_start == PendingStartMode::Reverify {
            state.pending_start = PendingStartMode::None;
            true
        } else {
            false
        }
    }

    pub(crate) fn clear_pending_start<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(state) = self.file_runtime.get_mut(id) {
            state.pending_start = PendingStartMode::None;
        }
    }

    pub(crate) fn set_shutdown_pending(&mut self, id: impl Borrow<FileId>, pending: bool) {
        if pending {
            self.file_runtime
                .entry(id.borrow().clone())
                .or_default()
                .shutdown_pending = true;
        } else if let Some(state) = self.file_runtime.get_mut(id.borrow()) {
            state.shutdown_pending = false;
        }
    }

    pub(crate) fn is_shutdown_pending<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.shutdown_pending)
    }

    pub(crate) fn clear_shutdown_pending(&mut self) {
        for state in self.file_runtime.values_mut() {
            state.shutdown_pending = false;
        }
    }

    pub(crate) fn shutdown_pending_count(&self) -> usize {
        self.file_runtime
            .values()
            .filter(|state| state.shutdown_pending)
            .count()
    }

    pub(crate) fn attempt_ids_snapshot(&self) -> HashMap<FileId, DownloadAttemptId> {
        self.file_runtime
            .iter()
            .filter(|(_, state)| state.attempt_id.raw() > 0)
            .map(|(id, state)| (id.clone(), state.attempt_id))
            .collect()
    }

    pub(crate) fn verification_is_inflight<Q>(&self, id: &Q) -> bool
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.file_runtime
            .get(id)
            .is_some_and(|state| state.verification.is_inflight())
    }

    #[cfg(test)]
    pub(crate) fn has_inflight_verifications(&self) -> bool {
        self.file_runtime
            .values()
            .any(|state| state.verification.is_inflight())
    }

    fn url_has_remaining_work(&self, url: &str) -> bool {
        self.core_state.url_has_remaining_work(url)
    }

    pub(crate) fn has_tracked_url(&self, url: &str) -> bool {
        self.core_state
            .urls()
            .keys()
            .any(|existing| existing == url)
            && self.url_has_remaining_work(url)
    }

    #[cfg(test)]
    pub(crate) fn tracked_urls(&self) -> Vec<String> {
        self.core_state
            .urls()
            .keys()
            .filter(|url| self.url_has_remaining_work(url))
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
        match self.expansion_overrides.get(package_id) {
            Some(ExpansionOverride::Expanded) => true,
            Some(ExpansionOverride::Collapsed) => false,
            None => is_failed,
        }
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
            sort_key: match self.sort.key {
                SortKey::Queue => 0,
                SortKey::Status => 1,
                SortKey::Name => 2,
                SortKey::Percent => 3,
            },
            sort_direction: match self.sort.direction {
                SortDirection::Asc => 0,
                SortDirection::Desc => 1,
            },
        }
    }

    fn current_visible_rows(&self) -> Vec<visible::TuiRow> {
        if self.cached_visible_rows_key != Some(self.visible_rows_cache_key()) {
            return visible::visible_rows(self);
        }
        self.cached_visible_rows.clone()
    }

    pub fn visible_rows(&self) -> Vec<visible::TuiRow> {
        self.current_visible_rows()
    }

    pub(crate) fn cached_visible_rows(&self) -> &[visible::TuiRow] {
        &self.cached_visible_rows
    }

    pub(crate) fn visible_rows_snapshot(&self) -> VisibleRowsSnapshot<'_> {
        if self.cached_visible_rows_key == Some(self.visible_rows_cache_key()) {
            VisibleRowsSnapshot::Borrowed(&self.cached_visible_rows)
        } else {
            VisibleRowsSnapshot::Owned(visible::visible_rows(self))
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
        visible::visible_rows(self).get(selected).cloned()
    }

    fn selected_row_from_last_sync(&self) -> Option<visible::TuiRow> {
        let selected = self.file_list_state.selected()?;
        self.cached_visible_rows.get(selected).cloned()
    }

    pub(crate) fn sync_visible_files(&mut self) {
        if self.visible_sync_defer_depth > 0 {
            self.visible_sync_pending = true;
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
        if self.visible_sync_defer_depth > 0 {
            self.visible_sync_pending = true;
            self.invalidate_visible_rows_cache();
            return;
        }
        self.sync_visible_files_preserving_now(selected_row_identity);
    }

    fn with_deferral<R>(
        &mut self,
        enter: fn(&mut Self),
        exit: fn(&mut Self, bool),
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        enter(self);
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self))) {
            Ok(result) => {
                exit(self, false);
                result
            }
            Err(payload) => {
                exit(self, true);
                std::panic::resume_unwind(payload);
            }
        }
    }

    fn enter_visible_sync_deferral(&mut self) {
        if self.visible_sync_defer_depth == 0 {
            self.pending_visible_selection =
                PendingVisibleSelection::Pending(self.selected_row_from_last_sync());
        }
        self.visible_sync_defer_depth += 1;
    }

    fn exit_visible_sync_deferral(&mut self, panicked: bool) {
        debug_assert!(self.visible_sync_defer_depth > 0);
        self.visible_sync_defer_depth = self.visible_sync_defer_depth.saturating_sub(1);
        if self.visible_sync_defer_depth != 0 {
            return;
        }

        let should_flush = self.visible_sync_pending;
        self.visible_sync_pending = false;
        if should_flush && !panicked {
            let selected_row_identity = match std::mem::replace(
                &mut self.pending_visible_selection,
                PendingVisibleSelection::NotPending,
            ) {
                PendingVisibleSelection::Pending(selection) => selection,
                PendingVisibleSelection::NotPending => None,
            };
            self.sync_visible_files_preserving_now(selected_row_identity);
        } else {
            self.pending_visible_selection = PendingVisibleSelection::NotPending;
        }
    }

    const fn enter_session_persist_deferral(&mut self) {
        self.session_persist_defer_depth += 1;
    }

    fn exit_session_persist_deferral(&mut self, panicked: bool) {
        debug_assert!(self.session_persist_defer_depth > 0);
        self.session_persist_defer_depth = self.session_persist_defer_depth.saturating_sub(1);
        if self.session_persist_defer_depth != 0 {
            return;
        }

        if panicked {
            self.pending_core_state_session_persistence = false;
            self.pending_session_persistence = None;
            return;
        }

        if self.pending_core_state_session_persistence {
            self.pending_core_state_session_persistence = false;
            let snapshot = crate::core::snapshot_from_state(&self.core_state);
            let _ = self.persist_session_deferred(snapshot);
        }

        self.maybe_flush_pending_session_persistence(false);
    }

    const fn enter_scheduler_pending_sync_deferral(&mut self) {
        self.scheduler_pending_sync_defer_depth += 1;
    }

    fn exit_scheduler_pending_sync_deferral(&mut self, panicked: bool) {
        debug_assert!(self.scheduler_pending_sync_defer_depth > 0);
        self.scheduler_pending_sync_defer_depth =
            self.scheduler_pending_sync_defer_depth.saturating_sub(1);
        if self.scheduler_pending_sync_defer_depth != 0 {
            return;
        }

        if panicked {
            self.pending_scheduler_pending_order_sync = false;
            return;
        }

        if self.pending_scheduler_pending_order_sync {
            self.pending_scheduler_pending_order_sync = false;
            self.flush_scheduler_pending_order();
        }
    }

    pub(crate) fn with_deferred_visible_sync<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.with_deferral(
            Self::enter_visible_sync_deferral,
            Self::exit_visible_sync_deferral,
            f,
        )
    }

    pub(crate) fn with_deferred_scheduler_pending_sync<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_deferral(
            Self::enter_scheduler_pending_sync_deferral,
            Self::exit_scheduler_pending_sync_deferral,
            f,
        )
    }

    pub(crate) fn with_deferred_session_persistence<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.with_deferral(
            Self::enter_session_persist_deferral,
            Self::exit_session_persist_deferral,
            f,
        )
    }

    pub(crate) fn with_deferred_batch_updates<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.with_deferred_session_persistence(|app| {
            app.with_deferred_scheduler_pending_sync(|app| app.with_deferred_visible_sync(f))
        })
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
    pub fn dashboard_json(&self, ui_mode: DashboardUiMode, read_only: bool) -> String {
        self.borrowed_dashboard_json(ui_mode, read_only)
    }

    pub(crate) const fn mark_dashboard_dirty(&mut self) {
        self.dashboard_revision = self.dashboard_revision.wrapping_add(1);
    }

    pub(crate) fn cached_dashboard_snapshot(
        &mut self,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> Result<SharedDashboardSnapshot, postcard::Error> {
        let key = DashboardCacheKey {
            revision: self.dashboard_revision,
            ui_mode,
            read_only,
        };
        if self.dashboard_snapshot_cache_key != Some(key) {
            self.dashboard_snapshot_cache = SharedDashboardSnapshot {
                binary: Bytes::from(self.borrowed_dashboard_postcard(ui_mode, read_only)?),
                targets: std::sync::Arc::new(self.target_index()),
            };
            self.dashboard_snapshot_cache_key = Some(key);
        }
        Ok(self.dashboard_snapshot_cache.clone())
    }

    pub(crate) fn is_verification_active(&self, id: &FileId) -> bool {
        self.file_runtime
            .get(id)
            .is_some_and(|run| run.verification.is_inflight())
    }
}

pub enum VisibleRowsSnapshot<'a> {
    Borrowed(&'a [visible::TuiRow]),
    Owned(Vec<visible::TuiRow>),
}

impl VisibleRowsSnapshot<'_> {
    pub(crate) fn as_slice(&self) -> &[visible::TuiRow] {
        match self {
            Self::Borrowed(rows) => rows,
            Self::Owned(rows) => rows,
        }
    }
}
