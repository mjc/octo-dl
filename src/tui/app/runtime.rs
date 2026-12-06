#[cfg(test)]
use crate::tui::event::DownloadEventSender;
use std::future::Future;
use std::io;
use std::time::Duration;

use sysinfo::{ProcessesToUpdate, System};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::tui::event::LoginOutcome;
use crate::{
    DownloadConfig,
    core::{FileId, SavedCredentials, SessionSnapshot, SessionUrlSnapshot},
    format_bytes,
    tui::dashboard::{DashboardUiMode, SharedDashboardSnapshot},
};

use super::{
    App, DownloadEvent, DownloadRequest, FileEntry, FileIdSet, FileStatus, TokenMessage, UiAction,
};

const MAX_DOWNLOAD_EVENTS_PER_TICK: usize = 256;
const MAX_TOKEN_MESSAGES_PER_TICK: usize = 256;
const HEADLESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::tui) struct PendingDownloadChannels {
    pub url_rx: mpsc::Receiver<DownloadRequest>,
    pub pause_rx: watch::Receiver<bool>,
    pub token_tx: mpsc::Sender<TokenMessage>,
}

pub(in crate::tui) struct OwnedDownloadTask {
    cancellation: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

pub(in crate::tui) enum DownloadTaskLifecycle {
    NotStarted(PendingDownloadChannels),
    Running(OwnedDownloadTask),
    #[cfg(test)]
    RunningDetachedForTest,
    Stopping(OwnedDownloadTask),
    Stopped,
    Failed(String),
}

impl DownloadTaskLifecycle {
    pub(super) const fn new(channels: PendingDownloadChannels) -> Self {
        Self::NotStarted(channels)
    }

    pub(super) fn take_pending_channels(
        &mut self,
    ) -> Result<PendingDownloadChannels, &'static str> {
        let state = std::mem::replace(self, Self::Stopped);
        match state {
            Self::NotStarted(channels) => Ok(channels),
            state => {
                *self = state;
                Err("download task channels are unavailable")
            }
        }
    }

    #[cfg(test)]
    pub(super) fn pending_token_sender(&self) -> Option<mpsc::Sender<TokenMessage>> {
        match self {
            Self::NotStarted(channels) => Some(channels.token_tx.clone()),
            _ => None,
        }
    }

    pub(super) const fn running(
        cancellation: CancellationToken,
        join: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self::Running(OwnedDownloadTask { cancellation, join })
    }

    #[cfg(test)]
    pub(super) fn set_running_for_test(&mut self) {
        if matches!(self, Self::NotStarted(_)) {
            *self = Self::RunningDetachedForTest;
        }
    }

    pub(super) const fn has_started(&self) -> bool {
        match self {
            Self::NotStarted(_) => false,
            Self::Running(_) | Self::Stopping(_) | Self::Stopped | Self::Failed(_) => true,
            #[cfg(test)]
            Self::RunningDetachedForTest => true,
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        match self {
            Self::Running(task) | Self::Stopping(task) => task.join.is_finished(),
            Self::NotStarted(_) | Self::Stopped | Self::Failed(_) => false,
            #[cfg(test)]
            Self::RunningDetachedForTest => false,
        }
    }

    pub(super) fn request_stop(&mut self) {
        let state = std::mem::replace(self, Self::Stopped);
        *self = match state {
            Self::Running(task) => {
                task.cancellation.cancel();
                Self::Stopping(task)
            }
            other => other,
        };
    }

    pub(super) async fn await_stop(&mut self) -> Result<(), String> {
        let result = match self {
            Self::NotStarted(_) => {
                *self = Self::Stopped;
                return Ok(());
            }
            Self::Stopped => return Ok(()),
            Self::Failed(error) => return Err(error.clone()),
            #[cfg(test)]
            Self::RunningDetachedForTest => {
                return Err("download task has no join handle".to_string());
            }
            Self::Running(task) | Self::Stopping(task) => (&mut task.join).await,
        };
        match result {
            Ok(()) => {
                *self = Self::Stopped;
                Ok(())
            }
            Err(error) => {
                let error = format!("download task failed: {error}");
                *self = Self::Failed(error.clone());
                Err(error)
            }
        }
    }

    pub(super) async fn abort_and_reap(&mut self) -> Result<(), String> {
        let state = std::mem::replace(self, Self::Stopped);
        match state {
            Self::Running(task) | Self::Stopping(task) => {
                task.cancellation.cancel();
                task.join.abort();
                match task.join.await {
                    Ok(()) => Ok(()),
                    Err(error) if error.is_cancelled() => {
                        let error = "download task did not acknowledge shutdown before deadline";
                        *self = Self::Failed(error.to_string());
                        Err(error.to_string())
                    }
                    Err(error) => {
                        let error = format!("download task failed while being stopped: {error}");
                        *self = Self::Failed(error.clone());
                        Err(error)
                    }
                }
            }
            other => {
                *self = other;
                self.await_stop().await
            }
        }
    }
}

fn progress_summary_pct(
    files_total: usize,
    total_downloaded: u64,
    total_size: u64,
    total_network_downloaded: u64,
) -> Option<u64> {
    if files_total == 0 || total_size == 0 || total_network_downloaded == 0 {
        return None;
    }
    let pct = total_downloaded * 100 / total_size;
    (pct > 0 && pct < 100).then_some(pct)
}

impl App {
    fn active_shutdown_file_ids(&self) -> FileIdSet {
        let mut pending = FileIdSet::default();
        pending.extend(
            self.iter_visible_files()
                .filter(super::state::VisibleFileRef::is_downloading)
                .map(|file| file.id().clone()),
        );
        pending.extend(
            self.file_runtime
                .iter()
                .filter(|(_, run)| {
                    run.verification.blocks_shutdown() || run.cancellation_token.is_some()
                })
                .map(|(id, _)| id.clone()),
        );
        pending
    }

    fn skip_shutdown_verifications(&mut self, include_blocking: bool) {
        let file_ids = self
            .file_runtime
            .iter()
            .filter(|(_, run)| {
                run.verification.is_inflight()
                    && (include_blocking || !run.verification.blocks_shutdown())
            })
            .map(|(id, run)| {
                (
                    id.clone(),
                    run.verification.target() == Some(super::VerificationTarget::Completed),
                )
            })
            .collect::<Vec<_>>();
        for (id, completed) in file_ids {
            self.handle_verification_skipped_event(id, completed);
        }
    }

    pub(crate) fn skip_all_shutdown_verifications(&mut self) {
        self.skip_shutdown_verifications(true);
    }

    pub(crate) fn begin_shutdown(&mut self) -> bool {
        self.drain_token_messages();
        self.skip_shutdown_verifications(false);
        self.clear_shutdown_pending();
        for id in self.active_shutdown_file_ids() {
            self.set_shutdown_pending(&id, true);
        }
        self.pause_downloads_for_shutdown();
        for run in self.file_runtime.values_mut() {
            if let Some(token) = run.cancellation_token.as_ref() {
                token.cancel();
                run.shutdown_pending = true;
            }
        }
        self.download_task.request_stop();
        self.shutdown_pending_count() != 0
    }

    pub(crate) async fn await_download_task_stop(&mut self, timeout: Duration) {
        let result = match tokio::time::timeout(timeout, self.download_task.await_stop()).await {
            Ok(result) => result,
            Err(_) => self.download_task.abort_and_reap().await,
        };
        self.report_download_task_failure(result);
    }

    pub(crate) async fn poll_download_task(&mut self) {
        if self.download_task.is_finished() {
            let result = self.download_task.await_stop().await;
            self.report_download_task_failure(result);
        }
    }

    fn report_download_task_failure(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            log::error!("{error}");
            self.set_status(format!("Download task error: {error}"));
            let _ = self.event_tx.send(DownloadEvent::ScopeError {
                scope: super::super::event::ErrorScope::DownloadTask,
                error,
            });
        }
    }

    fn flush_pending_progress_events(
        &mut self,
        pending_progress: &mut indexmap::IndexMap<
            (FileId, super::super::event::DownloadAttemptId),
            crate::core::ProgressDelta,
        >,
    ) -> bool {
        if pending_progress.is_empty() {
            return false;
        }

        for ((id, attempt_id), delta) in pending_progress.drain(..) {
            self.handle_file_progress_event(id, delta, attempt_id);
        }

        true
    }

    fn saved_login_credentials(&self) -> io::Result<SavedCredentials> {
        let key = self.persisted_credential_key()?;
        Ok(SavedCredentials::encrypt_with_key(
            self.login.email(),
            self.login.password(),
            None,
            &key,
        ))
    }

    pub(crate) fn complete_login(&mut self, outcome: LoginOutcome) {
        match outcome {
            LoginOutcome::Success {
                saved_session,
                clear_saved_session,
            } => {
                if clear_saved_session {
                    self.saved_mega_session = None;
                }
                let pending_client_rx = self.auth.take_client_rx();
                self.auth = super::AuthState::Authenticated { pending_client_rx };
                self.popup = super::Popup::None;
                if let Some(saved_session) = saved_session {
                    self.saved_mega_session = Some(saved_session);
                }
                self.set_status("Login successful");
                if let Err(error) = self.persist_login_credentials_to_config() {
                    log::error!("Failed to persist login credentials: {error}");
                    self.set_status(format!("Login successful (config save failed: {error})"));
                }
                if let Err(error) = self.start_download_task() {
                    log::error!("Login succeeded but the download task could not start: {error}");
                    self.set_status(format!(
                        "Login succeeded but downloads could not start: {error}"
                    ));
                }
            }
            LoginOutcome::Failure {
                error,
                clear_saved_session,
            } => {
                if clear_saved_session {
                    self.saved_mega_session = None;
                }
                self.auth = super::AuthState::Unauthenticated;
                if clear_saved_session
                    && let Err(persist_error) = self.persist_login_credentials_to_config()
                {
                    log::error!("Failed to clear saved MEGA session: {persist_error}");
                }
                self.set_status(format!("Login failed: {error}"));
                self.login.error = Some(error);
                self.popup = super::Popup::Login;
            }
        }
    }

    pub(crate) fn start_download_task(&mut self) -> Result<(), &'static str> {
        let tx = self.event_tx.clone();
        let config = self.config.config.clone();

        let super::runtime::PendingDownloadChannels {
            url_rx,
            pause_rx,
            token_tx,
        } = self.download_task.take_pending_channels()?;

        self.sync_effective_rate_limit();
        self.ensure_download_session(&config);
        let task_cancellation = CancellationToken::new();

        let channels = super::super::event::DownloadChannels {
            client_rx: self.auth.take_client_rx(),
            event_tx: tx,
            url_rx,
            token_tx,
            pause_rx,
            task_cancellation: task_cancellation.clone(),
            bandwidth_limiter: std::sync::Arc::clone(&self.bandwidth_limiter),
        };

        let join = tokio::spawn(async move {
            super::super::download::run_download(channels, config).await;
        });
        self.download_task = DownloadTaskLifecycle::running(task_cancellation, join);
        Ok(())
    }

    fn ensure_download_session(&mut self, config: &DownloadConfig) {
        let credentials = match self.saved_login_credentials() {
            Ok(credentials) => credentials,
            Err(error) => {
                log::error!("Cannot persist session credentials: {error}");
                return;
            }
        };
        if self.has_active_session() {
            self.core_state.session_meta.credentials = credentials;
            self.persist_core_state_session();
            return;
        }
        if self.core_state.urls().is_empty()
            && self.overlay_files.is_empty()
            && self.core_state.files().is_empty()
        {
            return;
        }

        let mut session = SessionSnapshot::new(config.clone(), credentials);
        session.paused = self.core_state.session_meta.paused;
        session.urls = self
            .core_state
            .urls()
            .iter()
            .map(|(url, state)| SessionUrlSnapshot {
                url: url.clone(),
                error: state.error.clone(),
            })
            .collect();
        self.save_session(session);
    }

    pub(crate) fn set_collection_status(
        &mut self,
        total: usize,
        skipped: usize,
        partial: usize,
        total_bytes: u64,
    ) {
        self.set_status(format!(
            "Found {total} files ({skipped} skipped, {partial} partial, {})",
            format_bytes(total_bytes)
        ));
    }

    pub(crate) fn set_resume_reuse_status(&mut self, id: &FileId, chunks: usize, bytes: u64) {
        self.set_status(format!(
            "Reusing {chunks} verified chunk(s) for {id} ({})",
            format_bytes(bytes)
        ));
    }

    pub(crate) fn queue_url_placeholder(&mut self, url: String) {
        if let Some(row) = self.overlay_files.get_mut(url.as_str()) {
            if row.source_url().is_some() {
                let file = row.file_mut();
                file.name.clone_from(&url);
                file.status = FileStatus::Queued;
                file.downloaded = 0;
                file.size = 0;
            }
        } else {
            self.upsert_overlay_file(
                FileEntry {
                    id: url.clone().into(),
                    name: url.clone(),
                    size: 0,
                    downloaded: 0,
                    status: FileStatus::Queued,
                },
                Some(url),
            );
        }
        self.sync_visible_files();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The event dispatcher keeps lifecycle updates ordered by event variant"
    )]
    pub(crate) fn handle_download_event(&mut self, event: DownloadEvent) {
        match event {
            DownloadEvent::LoginResult(outcome) => {
                match &outcome {
                    LoginOutcome::Success { .. } => log::info!("Login successful"),
                    LoginOutcome::Failure { error, .. } => {
                        log::error!("Login failed: {error}");
                    }
                }
                self.complete_login(outcome);
            }
            DownloadEvent::FilesCollected {
                total,
                skipped,
                partial,
                total_bytes,
            } => {
                log::info!(
                    "Files collected: {total} total, {skipped} skipped, {partial} partial, {}",
                    format_bytes(total_bytes)
                );
                self.set_collection_status(total, skipped, partial, total_bytes);
            }
            DownloadEvent::FileStart {
                id,
                size,
                attempt_id,
            } => {
                self.handle_file_start_event(id, size, attempt_id);
            }
            DownloadEvent::ResumeValidationStarted { id, attempt_id } => {
                self.handle_resume_validation_started_event(id, attempt_id);
            }
            DownloadEvent::ResumeValidationChunk {
                id,
                attempt_id,
                bytes_delta,
            } => {
                self.handle_resume_validation_chunk_event(id, attempt_id, bytes_delta);
            }
            DownloadEvent::Progress {
                id,
                delta,
                attempt_id,
            } => {
                self.handle_file_progress_event(id, delta, attempt_id);
            }
            DownloadEvent::VerificationProgress {
                id,
                operation_id,
                bytes_delta,
            } => {
                self.handle_verification_progress_event(id, operation_id, bytes_delta);
            }
            DownloadEvent::ResumeReused {
                id,
                chunks,
                bytes,
                attempt_id,
            } => {
                self.handle_resume_reused_event(id, chunks, bytes, attempt_id);
            }
            DownloadEvent::ResumeReverified {
                id,
                operation_id,
                chunks,
                bytes,
            } => {
                self.handle_resume_reverified_event(id, operation_id, chunks, bytes);
            }
            DownloadEvent::CompletedFileVerified {
                id,
                operation_id,
                bytes,
            } => {
                self.handle_completed_file_verified_event(id, operation_id, bytes);
            }
            DownloadEvent::VerificationFailed {
                id,
                operation_id,
                error,
            } => {
                self.handle_verification_failed_event(id, operation_id, error);
            }
            DownloadEvent::FileComplete { id, attempt_id } => {
                self.handle_file_complete_event(id, attempt_id);
            }
            DownloadEvent::FileCancelled { id, attempt_id } => {
                self.handle_file_cancelled_event(id, attempt_id);
            }
            DownloadEvent::FileError {
                id,
                error,
                attempt_id,
            } => {
                self.handle_file_error_event(id, error, attempt_id);
            }
            DownloadEvent::ScopeError { scope, error } => {
                self.handle_scope_error_event(scope, error);
            }
            DownloadEvent::UrlQueued { url } => {
                if self.deleted_url_tombstones.contains(&url) {
                    log::info!(
                        "Ignoring queued URL for deleted submission: {}",
                        crate::url::redact_mega_url_keys(&url)
                    );
                } else {
                    self.queue_url_placeholder(url);
                }
            }
            DownloadEvent::FileQueued(file) => {
                self.handle_file_queued_event(file);
            }
            DownloadEvent::UrlResolved { url } => {
                self.handle_url_resolved_event(url);
            }
            DownloadEvent::StatusMessage(message) => {
                log::info!("Status: {}", crate::url::redact_mega_url_keys(&message));
                self.set_status(message);
            }
            #[cfg(feature = "archives")]
            DownloadEvent::PackageExtractOutcome {
                package_id,
                summary,
            } => {
                log::info!("Extraction ({package_id}): {summary}");
                self.package_extraction_status
                    .insert(package_id, summary.clone());
                self.set_alert_status(summary);
                self.invalidate_visible_rows_cache();
            }
            DownloadEvent::ProgressWakeup => {
                // The wakeup shares the channel with lifecycle events. Drain
                // coalesced deltas only after the receiver has processed all
                // events that were queued behind this wakeup.
            }
        }
    }

    fn handle_event_delivery_failure(&mut self) -> bool {
        let Some(failure) = self.event_tx.take_delivery_failure() else {
            return false;
        };
        let message = format!("Download event delivery failed: {failure}");
        log::error!("{}", crate::url::redact_mega_url_keys(&message));
        self.set_status(message);
        true
    }

    pub(crate) fn drain_download_events(
        &mut self,
        download_rx: &mut mpsc::Receiver<DownloadEvent>,
    ) -> bool {
        self.event_tx.flush_lifecycle_events();
        let dashboard_dirty = self.with_deferred_batch_updates(|app| {
            let mut handled = false;
            let mut pending_progress: indexmap::IndexMap<
                (FileId, super::super::event::DownloadAttemptId),
                crate::core::ProgressDelta,
            > = indexmap::IndexMap::new();
            for _ in 0..MAX_DOWNLOAD_EVENTS_PER_TICK {
                let Ok(event) = download_rx.try_recv() else {
                    break;
                };
                match event {
                    DownloadEvent::Progress {
                        id,
                        delta,
                        attempt_id,
                    } => {
                        pending_progress
                            .entry((id, attempt_id))
                            .and_modify(|pending| *pending = pending.saturating_add(delta))
                            .or_insert(delta);
                        handled = true;
                    }
                    other => {
                        let _ = app.flush_pending_progress_events(&mut pending_progress);
                        app.handle_download_event(other);
                        handled = true;
                    }
                }
            }
            handled |= app.flush_pending_progress_events(&mut pending_progress);
            app.event_tx.flush_lifecycle_events();
            for (id, delta, attempt_id) in app.event_tx.take_pending_progress(download_rx) {
                app.handle_file_progress_event(id, delta, attempt_id);
                handled = true;
            }
            handled |= app.handle_event_delivery_failure();
            handled
        });
        self.retry_pending_requests();
        dashboard_dirty
    }

    pub(crate) fn drain_token_messages(&mut self) {
        for _ in 0..MAX_TOKEN_MESSAGES_PER_TICK {
            let Ok(msg) = self.token_rx.try_recv() else {
                break;
            };
            self.handle_token_message(msg);
        }
    }

    pub(in crate::tui) fn handle_token_message(&mut self, msg: super::TokenMessage) {
        let file_id = msg.file_id;
        let token = msg.token;
        let current_attempt = self.attempt_id(&file_id) == msg.attempt_id;
        let lifecycle_accepts_update = self
            .core_state
            .files()
            .get(&file_id)
            .is_some_and(|file| file.lifecycle.accepts_download_attempt_update());
        if !current_attempt || !lifecycle_accepts_update {
            token.cancel();
            return;
        }
        if self.paused {
            token.cancel();
            if !self.is_shutdown_pending(&file_id) {
                return;
            }
        }
        self.set_cancellation_token(file_id, token);
    }

    pub(crate) fn log_progress_summary(&self) {
        let files_total = self.files_total();
        let total_downloaded = self.total_downloaded();
        let total_size = self.total_size();
        let Some(pct) = progress_summary_pct(
            files_total,
            total_downloaded,
            total_size,
            self.total_network_downloaded(),
        ) else {
            return;
        };
        log::info!(
            "[progress] {}/{} files, {} / {} ({}%), {}/s",
            self.files_completed(),
            files_total,
            format_bytes(total_downloaded),
            format_bytes(total_size),
            pct,
            format_bytes(self.current_speed),
        );
    }

    pub(crate) fn sync_effective_rate_limit(&self) {
        let now = chrono::Local::now();
        let effective = crate::download::effective_rate_at(
            self.config.config.max_download_bytes_per_sec,
            &self.config.config.speed_schedule,
            &now,
        );
        self.bandwidth_limiter.set_rate(effective);
    }

    pub(crate) fn refresh_disk_and_rate_policy(&mut self) -> bool {
        self.sync_effective_rate_limit();
        let dir = self.config.config.path.as_deref().unwrap_or(".");
        let available = crate::download::available_disk_bytes(std::path::Path::new(dir));
        let changed = self.disk_available_bytes != available;
        self.disk_available_bytes = available;

        let min_free = self.config.config.min_free_bytes;
        if min_free > 0
            && let Some(free_bytes) = available
            && free_bytes < min_free
            && !self.paused
            && (self.has_active_dashboard_transfer()
                || !self.core_state.pending_file_ids().is_empty())
        {
            self.pause_downloads_for_shutdown();
            self.low_disk_paused = true;
            let message = format!(
                "Paused: low disk space ({} free < {} min)",
                format_bytes(free_bytes),
                format_bytes(min_free)
            );
            log::warn!("{message}");
            self.set_alert_status(message);
            return true;
        }
        changed
    }

    pub(crate) fn refresh_resource_usage(&mut self, sys: &mut System, pid: Option<sysinfo::Pid>) {
        if let Some(pid) = pid {
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), false);
            if let Some(proc) = sys.process(pid) {
                self.cpu_usage = proc.cpu_usage();
                self.memory_rss = proc.memory();
            }
        }
        let _ = self.refresh_disk_and_rate_policy();
    }

    pub(crate) fn publish_snapshot_if_observed(
        &mut self,
        state_tx: &watch::Sender<SharedDashboardSnapshot>,
    ) -> Result<bool, postcard::Error> {
        self.publish_dashboard_snapshot_if_observed(state_tx, DashboardUiMode::Tui)
    }

    pub(crate) fn publish_dashboard_snapshot_if_observed(
        &mut self,
        state_tx: &watch::Sender<SharedDashboardSnapshot>,
        ui_mode: DashboardUiMode,
    ) -> Result<bool, postcard::Error> {
        let observed = match ui_mode {
            DashboardUiMode::Tui => state_tx.receiver_count() > 1,
            DashboardUiMode::Headless | DashboardUiMode::Attached => state_tx.receiver_count() > 0,
        };
        if observed {
            state_tx.send_replace(self.cached_dashboard_snapshot(ui_mode)?);
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn has_active_dashboard_transfer(&self) -> bool {
        self.core_state.totals().run_file_downloading > 0
            || self.overlay_files.iter().any(|(id, row)| {
                !self.core_state.files().contains_key(id) && row.file().status.is_downloading()
            })
            || self
                .file_runtime
                .values()
                .any(|run| run.verification.is_inflight())
    }

    pub(crate) fn handle_terminal_tick(
        &mut self,
        download_rx: &mut mpsc::Receiver<DownloadEvent>,
        action_rx: &mut mpsc::Receiver<UiAction>,
        tick_count: u32,
        sys: &mut System,
        pid: Option<sysinfo::Pid>,
        publish_active_transfer_ticks: bool,
    ) -> bool {
        let mut dashboard_dirty = if tick_count.is_multiple_of(50) {
            self.refresh_resource_usage(sys, pid);
            true
        } else {
            false
        };

        dashboard_dirty |= self.drain_download_events(download_rx);
        dashboard_dirty |= publish_active_transfer_ticks && self.has_active_dashboard_transfer();
        self.update_speeds();
        if tick_count.is_multiple_of(50) {
            self.log_progress_summary();
        }
        self.drain_token_messages();
        dashboard_dirty |= self.drain_ui_actions(action_rx);
        self.retry_pending_requests();
        self.poll_session_persistence();
        dashboard_dirty |= self.poll_deferred_auto_login();

        dashboard_dirty
    }

    pub(crate) fn refresh_headless_speeds(&mut self) -> bool {
        let had_active_transfer = self.has_active_dashboard_transfer();
        let previous_speed = self.current_speed;
        self.update_speeds();
        let updated = had_active_transfer
            || self.has_active_dashboard_transfer()
            || self.current_speed != previous_speed;
        if updated {
            self.mark_dashboard_dirty();
        }
        updated
    }

    fn publish_headless_snapshot(
        &mut self,
        state_tx: Option<&watch::Sender<SharedDashboardSnapshot>>,
        mark_dirty: bool,
    ) {
        let Some(state_tx) = state_tx else {
            return;
        };
        if mark_dirty {
            self.mark_dashboard_dirty();
        }
        if let Err(error) =
            self.publish_dashboard_snapshot_if_observed(state_tx, DashboardUiMode::Headless)
        {
            log::error!("Failed to serialize dashboard snapshot: {error}");
        }
    }

    pub(crate) async fn run_headless_until_shutdown<F>(
        &mut self,
        download_rx: &mut mpsc::Receiver<DownloadEvent>,
        action_rx: &mut mpsc::Receiver<UiAction>,
        state_tx: Option<&watch::Sender<SharedDashboardSnapshot>>,
        shutdown: F,
    ) where
        F: Future<Output = ()>,
    {
        self.run_headless_until_shutdown_with_timeout(
            download_rx,
            action_rx,
            state_tx,
            shutdown,
            HEADLESS_SHUTDOWN_TIMEOUT,
        )
        .await;
    }

    async fn run_headless_until_shutdown_with_timeout<F>(
        &mut self,
        download_rx: &mut mpsc::Receiver<DownloadEvent>,
        action_rx: &mut mpsc::Receiver<UiAction>,
        state_tx: Option<&watch::Sender<SharedDashboardSnapshot>>,
        shutdown: F,
        shutdown_timeout: Duration,
    ) where
        F: Future<Output = ()>,
    {
        let mut progress_interval = tokio::time::interval(Duration::from_secs(30));
        let mut speed_interval = tokio::time::interval(Duration::from_millis(250));
        progress_interval.tick().await;
        speed_interval.tick().await;

        tokio::pin!(shutdown);
        let mut shutdown_deadline = Box::pin(tokio::time::sleep(Duration::from_hours(24)));
        let mut shutting_down = false;
        let mut shutdown_deadline_armed = false;

        loop {
            let mut handled_action = false;
            tokio::select! {
                () = &mut shutdown, if !shutting_down => {
                    shutting_down = true;
                    log::info!("Shutdown requested; cancelling active downloads");
                    if !self.begin_shutdown() {
                        break;
                    }
                    shutdown_deadline
                        .as_mut()
                        .reset(tokio::time::Instant::now() + shutdown_timeout);
                    shutdown_deadline_armed = true;
                },
                () = &mut shutdown_deadline, if shutdown_deadline_armed => {
                    log::error!(
                        "Shutdown deadline elapsed with {} file(s) still pending; forcing shutdown",
                        self.shutdown_pending_count(),
                    );
                    self.drain_token_messages();
                    for run in self.file_runtime.values() {
                        if let Some(token) = run.cancellation_token.as_ref() {
                            token.cancel();
                        }
                    }
                    self.clear_cancellation_tokens();
                    self.clear_shutdown_pending();
                    break;
                },
                Some(message) = self.token_rx.recv(), if shutting_down => {
                    self.handle_token_message(message);
                    self.drain_token_messages();
                },
                event = download_rx.recv() => {
                    if let Some(evt) = event {
                        self.handle_download_event(evt);
                        self.publish_headless_snapshot(state_tx, true);
                    } else {
                        log::warn!("Event channel closed");
                        break;
                    }
                }
                Some(action) = action_rx.recv(), if !shutting_down => {
                    self.handle_ui_action(action);
                    self.mark_dashboard_dirty();
                    handled_action = true;
                }
                _ = progress_interval.tick() => {
                    self.update_speeds();
                    if self.refresh_disk_and_rate_policy() {
                        self.publish_headless_snapshot(state_tx, true);
                    }
                    self.log_progress_summary();
                }
                _ = speed_interval.tick() => {
                    if self.refresh_headless_speeds() {
                        self.publish_headless_snapshot(state_tx, false);
                    }
                }
            }

            let dashboard_dirty = handled_action
                | self.drain_download_events(download_rx)
                | self.drain_ui_actions(action_rx);
            self.drain_token_messages();
            self.poll_session_persistence();
            self.poll_download_task().await;
            if shutting_down && self.shutdown_pending_count() == 0 {
                break;
            }
            if dashboard_dirty {
                self.publish_headless_snapshot(state_tx, true);
            }
        }
        self.download_task.request_stop();
        self.await_download_task_stop(shutdown_timeout).await;
        while let Ok(event) = download_rx.try_recv() {
            self.handle_download_event(event);
        }
        self.sync_session_for_shutdown_async().await;
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
