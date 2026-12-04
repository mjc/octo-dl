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

pub(in crate::tui) enum DownloadTaskState {
    NotStarted(PendingDownloadChannels),
    Running,
    Stopping,
    Stopped,
    Failed(String),
}

pub(in crate::tui) struct PendingDownloadChannels {
    pub url_rx: mpsc::Receiver<DownloadRequest>,
    pub pause_rx: watch::Receiver<bool>,
    pub token_tx: mpsc::Sender<TokenMessage>,
}

struct OwnedDownloadTask {
    cancellation: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

pub(in crate::tui) struct DownloadTaskLifecycle {
    state: DownloadTaskState,
    task: Option<OwnedDownloadTask>,
}

impl DownloadTaskLifecycle {
    pub(super) const fn new(channels: PendingDownloadChannels) -> Self {
        Self {
            state: DownloadTaskState::NotStarted(channels),
            task: None,
        }
    }

    pub(super) fn take_pending_channels(
        &mut self,
    ) -> Result<PendingDownloadChannels, &'static str> {
        let state = std::mem::replace(&mut self.state, DownloadTaskState::Stopped);
        match state {
            DownloadTaskState::NotStarted(channels) => Ok(channels),
            state => {
                self.state = state;
                Err("download task channels are unavailable")
            }
        }
    }

    #[cfg(test)]
    pub(super) fn pending_token_sender(&self) -> Option<mpsc::Sender<TokenMessage>> {
        match &self.state {
            DownloadTaskState::NotStarted(channels) => Some(channels.token_tx.clone()),
            _ => None,
        }
    }

    pub(super) const fn running(
        cancellation: CancellationToken,
        join: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self {
            state: DownloadTaskState::Running,
            task: Some(OwnedDownloadTask { cancellation, join }),
        }
    }

    #[cfg(test)]
    pub(super) fn set_running_for_test(&mut self) {
        if matches!(self.state, DownloadTaskState::NotStarted(_)) {
            self.state = DownloadTaskState::Running;
        }
    }

    pub(super) const fn has_started(&self) -> bool {
        match &self.state {
            DownloadTaskState::NotStarted(_) => false,
            DownloadTaskState::Running
            | DownloadTaskState::Stopping
            | DownloadTaskState::Stopped
            | DownloadTaskState::Failed(_) => true,
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.task
            .as_ref()
            .is_some_and(|task| task.join.is_finished())
    }

    pub(super) fn request_stop(&mut self) {
        match &self.state {
            DownloadTaskState::Running => {
                if let Some(task) = &self.task {
                    task.cancellation.cancel();
                }
                self.state = DownloadTaskState::Stopping;
            }
            DownloadTaskState::NotStarted(_)
            | DownloadTaskState::Stopping
            | DownloadTaskState::Stopped
            | DownloadTaskState::Failed(_) => {}
        }
    }

    pub(super) async fn await_stop(&mut self) -> Result<(), String> {
        let Some(task) = self.task.as_mut() else {
            return if let DownloadTaskState::NotStarted(_) = &self.state {
                self.state = DownloadTaskState::Stopped;
                Ok(())
            } else {
                match &self.state {
                    DownloadTaskState::Stopped => Ok(()),
                    DownloadTaskState::Failed(error) => Err(error.clone()),
                    _ => Err("download task has no join handle".to_string()),
                }
            };
        };
        let result = (&mut task.join).await;
        self.task = None;
        match result {
            Ok(()) => {
                self.state = DownloadTaskState::Stopped;
                Ok(())
            }
            Err(error) => {
                let error = format!("download task failed: {error}");
                self.state = DownloadTaskState::Failed(error.clone());
                Err(error)
            }
        }
    }

    pub(super) async fn abort_and_reap(&mut self) -> Result<(), String> {
        if let Some(task) = self.task.take() {
            task.cancellation.cancel();
            task.join.abort();
            match task.join.await {
                Ok(()) => {
                    self.state = DownloadTaskState::Stopped;
                    Ok(())
                }
                Err(error) if error.is_cancelled() => {
                    let error = "download task did not acknowledge shutdown before deadline";
                    self.state = DownloadTaskState::Failed(error.to_string());
                    Err(error.to_string())
                }
                Err(error) => {
                    let error = format!("download task failed while being stopped: {error}");
                    self.state = DownloadTaskState::Failed(error.clone());
                    Err(error)
                }
            }
        } else {
            self.await_stop().await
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
    fn active_shutdown_file_ids(&self) -> Vec<FileId> {
        let mut pending = FileIdSet::default();
        pending.extend(
            self.iter_visible_files()
                .filter(super::state::VisibleFileRef::is_downloading)
                .map(|file| file.id().clone()),
        );
        pending.extend(
            self.file_runtime
                .iter()
                .filter(|(_, run)| run.verification_inflight && run.blocks_shutdown)
                .map(|(id, _)| id.clone()),
        );
        pending.extend(
            self.cancellation_tokens_snapshot()
                .into_iter()
                .map(|(id, _)| id),
        );
        pending.into_iter().collect()
    }

    fn skip_nonblocking_shutdown_verifications(&mut self) {
        let file_ids = self
            .file_runtime
            .iter()
            .filter(|(_, run)| run.verification_inflight && !run.blocks_shutdown)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in file_ids {
            let completed = self
                .verification_run(&id)
                .is_some_and(|run| run.target == Some(super::VerificationTarget::Completed));
            self.handle_verification_skipped_event(id, completed);
        }
    }

    pub(crate) fn skip_all_shutdown_verifications(&mut self) {
        let file_ids = self
            .file_runtime
            .iter()
            .filter(|(_, run)| run.verification_inflight)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in file_ids {
            let completed = self
                .verification_run(&id)
                .is_some_and(|run| run.target == Some(super::VerificationTarget::Completed));
            self.handle_verification_skipped_event(id, completed);
        }
    }

    pub(crate) fn begin_shutdown(&mut self) -> bool {
        self.drain_token_messages();
        self.skip_nonblocking_shutdown_verifications();
        self.clear_shutdown_pending();
        for id in self.active_shutdown_file_ids() {
            self.track_shutdown_pending_file(&id);
        }
        self.pause_downloads();
        for (id, token) in self.cancellation_tokens_snapshot() {
            token.cancel();
            self.track_shutdown_pending_file(&id);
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
            self.status = format!("Download task error: {error}");
            let _ = self.event_tx.send(DownloadEvent::ScopeError {
                scope: super::super::event::ErrorScope::DownloadTask,
                error,
            });
        }
    }

    fn flush_pending_progress_events(
        &mut self,
        pending_progress: &mut Vec<(
            FileId,
            crate::core::ProgressDelta,
            super::super::event::DownloadAttemptId,
        )>,
    ) -> bool {
        if pending_progress.is_empty() {
            return false;
        }

        for (id, delta, attempt_id) in pending_progress.drain(..) {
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
        let (success, error, saved_session, clear_saved_session) = match outcome {
            LoginOutcome::Success {
                saved_session,
                clear_saved_session,
            } => (true, None, saved_session, clear_saved_session),
            LoginOutcome::Failure {
                error,
                clear_saved_session,
            } => (false, Some(error), None, clear_saved_session),
        };
        self.login.logging_in = false;
        if !success {
            self.client_rx = None;
        }
        if clear_saved_session {
            self.saved_mega_session = None;
        }
        if success {
            self.authenticated = true;
            self.popup = super::Popup::None;
            if let Some(saved_session) = saved_session {
                self.saved_mega_session = Some(saved_session);
            }
            self.status = "Login successful".to_string();
            if let Err(error) = self.persist_login_credentials_to_config() {
                log::error!("Failed to persist login credentials: {error}");
                self.status = format!("Login successful (config save failed: {error})");
            }
            if let Err(error) = self.start_download_task() {
                log::error!("Login succeeded but the download task could not start: {error}");
                self.status = format!("Login succeeded but downloads could not start: {error}");
            }
        } else {
            if clear_saved_session
                && let Err(persist_error) = self.persist_login_credentials_to_config()
            {
                log::error!("Failed to clear saved MEGA session: {persist_error}");
            }
            let status = error.as_deref().map_or_else(
                || "Login failed".to_string(),
                |error| format!("Login failed: {error}"),
            );
            self.login.error = error;
            self.status = status;
            self.popup = super::Popup::Login;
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

        self.ensure_download_session(&config);
        let task_cancellation = CancellationToken::new();

        let channels = super::super::event::DownloadChannels {
            client_rx: self.client_rx.take(),
            event_tx: tx,
            url_rx,
            token_tx,
            pause_rx,
            task_cancellation: task_cancellation.clone(),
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
            let _ = self.mutate_session_and_save(|session| {
                session.credentials = credentials;
            });
            return;
        }
        if self.core_state.urls.is_empty()
            && self.overlay_files.is_empty()
            && self.core_state.files.is_empty()
        {
            return;
        }

        let mut session = SessionSnapshot::new(config.clone(), credentials);
        session.urls = self
            .core_state
            .urls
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
        self.status = format!(
            "Found {total} files ({skipped} skipped, {partial} partial, {})",
            format_bytes(total_bytes)
        );
    }

    pub(crate) fn set_resume_reuse_status(&mut self, id: &FileId, chunks: usize, bytes: u64) {
        self.status = format!(
            "Reusing {chunks} verified chunk(s) for {id} ({})",
            format_bytes(bytes)
        );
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
        self.recompute_totals();
    }

    pub(crate) fn set_status_message(&mut self, message: String) {
        self.status = message;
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
                self.handle_verification_progress_event_with_operation(
                    id,
                    operation_id,
                    bytes_delta,
                );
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
                self.handle_resume_reverified_event_with_operation(id, operation_id, chunks, bytes);
            }
            DownloadEvent::CompletedFileVerified {
                id,
                operation_id,
                bytes,
            } => {
                self.handle_completed_file_verified_event_with_operation(id, operation_id, bytes);
            }
            DownloadEvent::VerificationSkipped { id, completed } => {
                self.handle_verification_skipped_event(id, completed);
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
                    log::info!("Ignoring queued URL for deleted submission: {url}");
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
                log::info!("Status: {message}");
                self.set_status_message(message);
            }
            DownloadEvent::UrlsReceived { urls } => {
                self.handle_ui_action(UiAction::AddUrls(urls));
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
        log::error!("{message}");
        self.status = message;
        true
    }

    pub(crate) fn drain_download_events(
        &mut self,
        download_rx: &mut mpsc::Receiver<DownloadEvent>,
    ) -> bool {
        self.event_tx.flush_lifecycle_events();
        let dashboard_dirty = self.with_deferred_batch_updates(|app| {
            let mut handled = false;
            let mut pending_progress: Vec<(
                FileId,
                crate::core::ProgressDelta,
                super::super::event::DownloadAttemptId,
            )> = Vec::new();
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
                        if let Some((_, pending_delta, _)) = pending_progress.iter_mut().find(
                            |(pending_id, _, pending_attempt_id)| {
                                pending_id == &id && *pending_attempt_id == attempt_id
                            },
                        ) {
                            pending_delta.total_bytes_delta = pending_delta
                                .total_bytes_delta
                                .saturating_add(delta.total_bytes_delta);
                            pending_delta.network_bytes_delta = pending_delta
                                .network_bytes_delta
                                .saturating_add(delta.network_bytes_delta);
                        } else {
                            pending_progress.push((id, delta, attempt_id));
                        }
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
        let current_attempt = self.current_attempt_id(&file_id) == msg.attempt_id;
        let lifecycle_accepts_update = self
            .core_state
            .files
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

    pub(crate) fn log_progress_summary(&mut self) {
        self.update_speeds();
        let Some(pct) = progress_summary_pct(
            self.files_total,
            self.total_downloaded,
            self.total_size,
            self.total_network_downloaded,
        ) else {
            return;
        };
        if pct > 0 && pct < 100 {
            log::info!(
                "[progress] {}/{} files, {} / {} ({}%), {}/s",
                self.files_completed,
                self.files_total,
                format_bytes(self.total_downloaded),
                format_bytes(self.total_size),
                pct,
                format_bytes(self.current_speed),
            );
        }
    }

    pub(crate) fn refresh_resource_usage(&mut self, sys: &mut System, pid: Option<sysinfo::Pid>) {
        if let Some(pid) = pid {
            sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), false);
            if let Some(proc) = sys.process(pid) {
                self.cpu_usage = proc.cpu_usage();
                self.memory_rss = proc.memory();
            }
        }
    }

    pub(crate) fn publish_snapshot_if_observed(
        &mut self,
        state_tx: &watch::Sender<SharedDashboardSnapshot>,
    ) -> Result<bool, postcard::Error> {
        self.publish_dashboard_snapshot_if_observed(state_tx, DashboardUiMode::Tui, false)
    }

    pub(crate) fn publish_dashboard_snapshot_if_observed(
        &mut self,
        state_tx: &watch::Sender<SharedDashboardSnapshot>,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> Result<bool, postcard::Error> {
        let observed = match ui_mode {
            DashboardUiMode::Tui => state_tx.receiver_count() > 1,
            DashboardUiMode::Headless | DashboardUiMode::Attached => state_tx.receiver_count() > 0,
        };
        if observed {
            state_tx.send_replace(self.cached_dashboard_snapshot(ui_mode, read_only)?);
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn has_active_dashboard_transfer(&self) -> bool {
        self.iter_visible_files().any(|file| file.is_downloading())
            || self
                .file_runtime
                .values()
                .any(|run| run.verification_inflight && run.target.is_some())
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

    #[expect(
        clippy::too_many_lines,
        reason = "The loop coordinates timeout, cancellation, actions, and download events"
    )]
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
                    for (_, token) in self.cancellation_tokens_snapshot() {
                        token.cancel();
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
                        if let Some(state_tx) = state_tx {
                            self.mark_dashboard_dirty();
                            if let Err(error) = self.publish_dashboard_snapshot_if_observed(
                                state_tx,
                                DashboardUiMode::Headless,
                                false,
                            ) {
                                log::error!("Failed to serialize dashboard snapshot: {error}");
                            }
                        }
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
                    self.log_progress_summary();
                }
                _ = speed_interval.tick() => {
                    if self.refresh_headless_speeds()
                        && let Some(state_tx) = state_tx
                        && let Err(error) = self.publish_dashboard_snapshot_if_observed(
                            state_tx,
                            DashboardUiMode::Headless,
                            false,
                        )
                    {
                        log::error!("Failed to serialize dashboard snapshot: {error}");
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
            if dashboard_dirty && let Some(state_tx) = state_tx {
                self.mark_dashboard_dirty();
                if let Err(error) = self.publish_dashboard_snapshot_if_observed(
                    state_tx,
                    DashboardUiMode::Headless,
                    false,
                ) {
                    log::error!("Failed to serialize dashboard snapshot: {error}");
                }
            }
        }
        self.flush_session_persistence();
        self.download_task.request_stop();
        self.await_download_task_stop(shutdown_timeout).await;
        while let Ok(event) = download_rx.try_recv() {
            self.handle_download_event(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::dashboard::DownloadDashboardState;
    use crate::{
        core::{CoreEvent, PackageKey, ResolvedFile, ResolvedPackage},
        test_support::{StateDirectoryGuard, package_id},
        tui::event::TokenMessage,
    };
    use tempfile::tempdir;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn reset_attempt_token_is_accepted_before_file_start() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");
        let source_url = "https://mega.nz/folder/root";
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", source_url),
                source_url: source_url.to_string(),
                key: PackageKey::new(source_url),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        let attempt_id = crate::tui::event::DownloadAttemptId::new(1);
        app.set_attempt_id(file_id.clone(), attempt_id);
        app.set_reset_pending(file_id.clone(), true);

        let token = CancellationToken::new();
        app.handle_token_message(TokenMessage {
            file_id: file_id.clone(),
            attempt_id,
            token: token.clone(),
        });

        assert!(!token.is_cancelled());
        assert!(app.has_cancellation_token(&file_id));
    }

    #[tokio::test]
    async fn initial_attempt_token_is_accepted_without_explicit_attempt_id() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");
        let source_url = "https://mega.nz/folder/root";
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", source_url),
                source_url: source_url.to_string(),
                key: PackageKey::new(source_url),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        assert!(!app.file_runtime.contains_key(&file_id));

        let token = CancellationToken::new();
        app.handle_token_message(TokenMessage {
            file_id: file_id.clone(),
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            token: token.clone(),
        });

        assert!(!token.is_cancelled());
        assert!(app.has_cancellation_token(&file_id));
    }

    #[tokio::test]
    async fn download_task_stop_waits_for_cleanup_acknowledgement() {
        let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
        let (finish_cleanup_tx, finish_cleanup_rx) = oneshot::channel();
        let cancellation = tokio_util::sync::CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let join = tokio::spawn(async move {
            task_cancellation.cancelled().await;
            cleanup_started_tx.send(()).unwrap();
            finish_cleanup_rx.await.unwrap();
        });
        let mut task = DownloadTaskLifecycle::running(cancellation, join);

        task.request_stop();
        cleanup_started_rx.await.unwrap();
        assert!(matches!(task.state, DownloadTaskState::Stopping));

        finish_cleanup_tx.send(()).unwrap();
        task.await_stop().await.unwrap();

        assert!(matches!(task.state, DownloadTaskState::Stopped));
    }

    #[tokio::test]
    async fn download_task_stop_failure_is_retained_and_reportable() {
        let cancellation = tokio_util::sync::CancellationToken::new();
        let join = tokio::spawn(async { panic!("cleanup failed") });
        let mut task = DownloadTaskLifecycle::running(cancellation, join);

        task.request_stop();
        let error = task.await_stop().await.unwrap_err();

        assert!(error.contains("cleanup failed"));
        assert!(matches!(task.state, DownloadTaskState::Failed(_)));
    }

    #[tokio::test]
    async fn timed_out_download_task_stop_is_aborted_and_reaped() {
        let cancellation = tokio_util::sync::CancellationToken::new();
        let join = tokio::spawn(std::future::pending::<()>());
        let mut task = DownloadTaskLifecycle::running(cancellation, join);

        task.request_stop();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), task.await_stop())
                .await
                .is_err()
        );
        let error = task.abort_and_reap().await.unwrap_err();

        assert!(error.contains("did not acknowledge shutdown"));
        assert!(matches!(task.state, DownloadTaskState::Failed(_)));
    }

    #[tokio::test]
    async fn failed_download_task_stop_is_visible_to_the_app() {
        let (event_tx, mut event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let join = tokio::spawn(async { panic!("cleanup failed") });
        app.download_task =
            DownloadTaskLifecycle::running(tokio_util::sync::CancellationToken::new(), join);

        app.download_task.request_stop();
        app.await_download_task_stop(Duration::from_secs(1)).await;

        assert!(app.status.contains("cleanup failed"));
        let event = event_rx.recv().await.expect("shutdown failure is emitted");
        assert!(matches!(
            event,
            DownloadEvent::ScopeError {
                scope: super::super::super::event::ErrorScope::DownloadTask,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn completed_download_task_failure_is_reported_before_shutdown() {
        let (event_tx, mut event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let join = tokio::spawn(async { panic!("download supervisor failed") });
        app.download_task =
            DownloadTaskLifecycle::running(tokio_util::sync::CancellationToken::new(), join);

        while !app.download_task.is_finished() {
            tokio::task::yield_now().await;
        }
        app.poll_download_task().await;

        assert!(app.status.contains("download supervisor failed"));
        assert!(app.download_task.has_started());
        let event = event_rx.recv().await.expect("task failure is emitted");
        assert!(matches!(
            event,
            DownloadEvent::ScopeError {
                scope: super::super::super::event::ErrorScope::DownloadTask,
                ..
            }
        ));
    }

    fn shared_snapshot(shared_state: &crate::tui::app::SharedAppState) -> DownloadDashboardState {
        crate::tui::dashboard::dashboard_state_from_postcard(
            shared_state.state_rx.borrow().binary.as_ref(),
        )
        .expect("shared state should contain valid postcard")
    }

    async fn assert_task_stays_pending<T>(handle: &tokio::task::JoinHandle<T>) {
        for _ in 0..8 {
            tokio::task::yield_now().await;
            assert!(
                !handle.is_finished(),
                "task finished before the gated event was released"
            );
        }
    }

    #[test]
    fn ensure_download_session_refreshes_existing_session_credentials_without_mfa() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let config_path = dir.path().join("config.toml");
        let config =
            crate::ServiceConfig::load_or_create(&config_path).expect("config should exist");
        let key = config.credential_key.expect("config key should load");
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        app.persist_config_path = Some(config_path);
        let mut session = SessionSnapshot::new(
            DownloadConfig::default(),
            SavedCredentials::encrypt_with_key(
                "stale@example.com",
                "stale-pass",
                Some("654321"),
                &key,
            ),
        );
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/root".to_string(),
            error: None,
        });
        app.install_session(&session);
        assert!(app.login.set_credentials(
            "fresh@example.com".to_string(),
            "fresh-pass".to_string(),
            "123456".to_string()
        ));

        app.ensure_download_session(&DownloadConfig::default());

        let (email, password, mfa) = app
            .session_snapshot()
            .expect("session should remain installed")
            .credentials
            .decrypt_with_key(&app.persisted_credential_key().unwrap())
            .expect("saved credentials should decrypt");
        assert_eq!(email, "fresh@example.com");
        assert_eq!(password, "fresh-pass");
        assert!(mfa.is_none());
    }

    #[test]
    fn progress_summary_pct_waits_for_network_bytes() {
        assert_eq!(progress_summary_pct(2, 6_360, 54_790, 0), None);
        assert_eq!(progress_summary_pct(2, 6_360, 54_790, 128), Some(11));
    }

    #[test]
    fn begin_shutdown_cancels_active_tokens() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let token = tokio_util::sync::CancellationToken::new();
        app.set_cancellation_token(crate::core::FileId::from("episode.bin"), token.clone());

        let waiting = app.begin_shutdown();

        assert!(waiting);
        assert!(app.paused);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn headless_shutdown_waits_for_file_cancellation_events() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, download_rx) = DownloadEventSender::channel();
        let (_action_tx, action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx.clone(), true);
        let file_id = crate::core::FileId::from("episode.bin");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: "episode.bin".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 128,
        });
        let token = tokio_util::sync::CancellationToken::new();
        app.set_cancellation_token(file_id.clone(), token.clone());
        let cancelled_id = file_id.clone();
        let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = release_cancel_rx.await;
            let _ = event_tx.send(DownloadEvent::FileCancelled {
                id: cancelled_id,
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            });
        });

        let handle = tokio::spawn(async move {
            let mut download_rx = download_rx;
            let mut action_rx = action_rx;
            app.run_headless_until_shutdown(
                &mut download_rx,
                &mut action_rx,
                None,
                std::future::ready(()),
            )
            .await;
            app
        });

        while !token.is_cancelled() {
            tokio::task::yield_now().await;
        }
        assert_task_stays_pending(&handle).await;
        release_cancel_tx.send(()).unwrap();

        let app = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("headless shutdown should complete after cancellation drains")
            .expect("headless task should join");

        assert!(token.is_cancelled());
        assert!(!app.has_cancellation_tokens());
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(app.paused);
    }

    #[tokio::test]
    async fn headless_shutdown_waits_for_download_task_cleanup_acknowledgement() {
        let (event_tx, mut download_rx) = DownloadEventSender::channel();
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx, true);
        let cancellation = tokio_util::sync::CancellationToken::new();
        let task_cancellation = cancellation.clone();
        let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
        let (finish_cleanup_tx, finish_cleanup_rx) = oneshot::channel();
        let join = tokio::spawn(async move {
            task_cancellation.cancelled().await;
            cleanup_started_tx.send(()).unwrap();
            finish_cleanup_rx.await.unwrap();
        });
        app.download_task = DownloadTaskLifecycle::running(cancellation, join);

        let handle = tokio::spawn(async move {
            app.run_headless_until_shutdown(
                &mut download_rx,
                &mut action_rx,
                None,
                std::future::ready(()),
            )
            .await;
            app
        });

        cleanup_started_rx.await.unwrap();
        assert_task_stays_pending(&handle).await;
        finish_cleanup_tx.send(()).unwrap();
        let app = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("shutdown waits for task cleanup, then completes")
            .expect("headless runtime joins");

        assert!(matches!(
            app.download_task.state,
            DownloadTaskState::Stopped
        ));
    }

    #[tokio::test]
    async fn headless_shutdown_forces_completion_after_workers_miss_deadline() {
        let (event_tx, mut download_rx) = DownloadEventSender::channel();
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx, true);
        let token = tokio_util::sync::CancellationToken::new();
        app.set_cancellation_token(crate::core::FileId::from("episode.bin"), token.clone());

        tokio::time::timeout(
            Duration::from_secs(1),
            app.run_headless_until_shutdown_with_timeout(
                &mut download_rx,
                &mut action_rx,
                None,
                std::future::ready(()),
                Duration::from_millis(10),
            ),
        )
        .await
        .expect("shutdown should be bounded");

        assert!(token.is_cancelled());
        assert_eq!(app.shutdown_pending_count(), 0);
    }

    #[tokio::test]
    async fn headless_shutdown_waits_for_late_download_token_registration() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, download_rx) = DownloadEventSender::channel();
        let (_action_tx, action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx.clone(), true);
        let token_tx = app.pending_token_sender();
        let file_id = crate::core::FileId::from("episode.bin");

        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: "episode.bin".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 128,
        });

        let token = tokio_util::sync::CancellationToken::new();
        let sent_token = token.clone();
        let sent_id = file_id.clone();
        let send_tx = event_tx.clone();
        let (release_token_tx, release_token_rx) = oneshot::channel();
        let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = release_token_rx.await;
            let _ = token_tx
                .send(TokenMessage {
                    file_id: sent_id.clone(),
                    attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                    token: sent_token,
                })
                .await;
            let _ = release_cancel_rx.await;
            let _ = send_tx.send(DownloadEvent::FileCancelled {
                id: sent_id,
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            });
        });

        let handle = tokio::spawn(async move {
            let mut download_rx = download_rx;
            let mut action_rx = action_rx;
            app.run_headless_until_shutdown(
                &mut download_rx,
                &mut action_rx,
                None,
                std::future::ready(()),
            )
            .await;
            app
        });

        assert_task_stays_pending(&handle).await;
        release_token_tx.send(()).unwrap();
        while !token.is_cancelled() {
            tokio::task::yield_now().await;
        }
        assert_task_stays_pending(&handle).await;
        release_cancel_tx.send(()).unwrap();

        let app = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("headless shutdown should finish after late cancellation")
            .expect("headless task should join");

        assert!(token.is_cancelled());
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.has_cancellation_tokens());
        assert!(app.paused);
    }

    #[tokio::test]
    async fn delayed_token_and_result_from_deleted_attempt_cannot_affect_readded_file() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");
        let source_url = "https://mega.nz/folder/root";
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", source_url),
                source_url: source_url.to_string(),
                key: PackageKey::new(source_url),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        app.handle_file_start_event(
            file_id.clone(),
            128,
            crate::tui::event::DownloadAttemptId::new(0),
        );
        let old_token = tokio_util::sync::CancellationToken::new();

        app.perform_delete_file_action(&file_id);
        app.ensure_core_file(
            &file_id,
            source_url,
            file_id.as_str(),
            128,
            crate::core::FileAccounting::CurrentRun,
        );
        app.handle_file_start_event(
            file_id.clone(),
            128,
            crate::tui::event::DownloadAttemptId::new(1),
        );

        let current_token = tokio_util::sync::CancellationToken::new();
        app.handle_token_message(TokenMessage {
            file_id: file_id.clone(),
            attempt_id: crate::tui::event::DownloadAttemptId::new(1),
            token: current_token.clone(),
        });
        app.handle_token_message(TokenMessage {
            file_id: file_id.clone(),
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            token: old_token.clone(),
        });

        assert!(old_token.is_cancelled());
        assert!(!current_token.is_cancelled());
        assert!(app.has_cancellation_token(&file_id));

        app.handle_file_complete_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
        );
        let file = app
            .core_state
            .files
            .get(&file_id)
            .expect("file should remain tracked");
        assert_eq!(file.lifecycle, crate::core::FileLifecycle::Downloading);
    }

    #[tokio::test]
    async fn headless_shutdown_waits_for_late_resume_validation_token_registration() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, download_rx) = DownloadEventSender::channel();
        let (_action_tx, action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx.clone(), true);
        let token_tx = app.pending_token_sender();
        let file_id = crate::core::FileId::from("episode.bin");

        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: "episode.bin".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        });
        app.handle_resume_validation_started_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
        );

        let token = tokio_util::sync::CancellationToken::new();
        let sent_token = token.clone();
        let sent_id = file_id.clone();
        let send_tx = event_tx.clone();
        let (release_token_tx, release_token_rx) = oneshot::channel();
        let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _ = release_token_rx.await;
            let _ = token_tx
                .send(TokenMessage {
                    file_id: sent_id.clone(),
                    attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                    token: sent_token,
                })
                .await;
            let _ = release_cancel_rx.await;
            let _ = send_tx.send(DownloadEvent::FileCancelled {
                id: sent_id,
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            });
        });

        let handle = tokio::spawn(async move {
            let mut download_rx = download_rx;
            let mut action_rx = action_rx;
            app.run_headless_until_shutdown(
                &mut download_rx,
                &mut action_rx,
                None,
                std::future::ready(()),
            )
            .await;
            app
        });

        assert_task_stays_pending(&handle).await;
        release_token_tx.send(()).unwrap();
        while !token.is_cancelled() {
            tokio::task::yield_now().await;
        }
        assert_task_stays_pending(&handle).await;
        release_cancel_tx.send(()).unwrap();

        let app = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("headless shutdown should finish after late verification cancellation")
            .expect("headless task should join");

        assert!(token.is_cancelled());
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.has_cancellation_tokens());
        assert!(app.paused);
    }

    #[test]
    fn ensure_download_session_does_not_create_empty_session() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        assert!(app.login.set_credentials(
            "fresh@example.com".to_string(),
            "fresh-pass".to_string(),
            String::new()
        ));

        app.ensure_download_session(&DownloadConfig::default());

        assert!(!app.has_active_session());
        assert!(SessionSnapshot::latest().is_none());
    }

    #[test]
    fn publish_dashboard_snapshot_updates_single_shared_receiver() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let crate::tui::app::SharedStateChannels {
            state_tx,
            shared_state,
            ..
        } = app
            .shared_state_channels(true, DashboardUiMode::Headless)
            .unwrap();
        let shared_state = shared_state.expect("shared state should be enabled");

        app.status = "updated from runtime".to_string();

        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());

        let snapshot = shared_snapshot(&shared_state);
        assert_eq!(snapshot.status, "updated from runtime");
    }

    #[test]
    fn tui_dashboard_snapshot_skips_single_internal_receiver() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let crate::tui::app::SharedStateChannels {
            state_tx,
            shared_state,
            ..
        } = app
            .shared_state_channels(true, DashboardUiMode::Tui)
            .unwrap();
        let shared_state = shared_state.expect("shared state should be enabled");
        let initial = shared_state.state_rx.borrow().binary.clone();

        app.status = "should not publish".to_string();

        assert!(
            !app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Tui, false,)
                .unwrap()
        );
        assert_eq!(
            shared_state.state_rx.borrow().binary.as_ref(),
            initial.as_ref()
        );

        let _remote_rx = shared_state.state_rx.clone();

        assert!(
            app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Tui, false,)
                .unwrap()
        );
        assert_eq!(shared_snapshot(&shared_state).status, "should not publish");
    }

    #[test]
    fn dashboard_snapshot_reuses_cache_until_revision_changes() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let crate::tui::app::SharedStateChannels {
            state_tx,
            shared_state,
            ..
        } = app
            .shared_state_channels(true, DashboardUiMode::Headless)
            .unwrap();
        let shared_state = shared_state.expect("shared state should be enabled");

        app.status = "first".to_string();
        app.mark_dashboard_dirty();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        assert_eq!(shared_snapshot(&shared_state).status, "first");

        app.status = "second".to_string();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        assert_eq!(shared_snapshot(&shared_state).status, "first");

        app.mark_dashboard_dirty();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        assert_eq!(shared_snapshot(&shared_state).status, "second");
    }

    #[test]
    fn dashboard_snapshot_reuses_binary_cache_until_revision_changes() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let crate::tui::app::SharedStateChannels {
            state_tx,
            shared_state,
            ..
        } = app
            .shared_state_channels(true, DashboardUiMode::Headless)
            .unwrap();
        let shared_state = shared_state.expect("shared state should be enabled");

        app.status = "first".to_string();
        app.mark_dashboard_dirty();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        let first = shared_state.state_rx.borrow().binary.clone();
        let first_ptr = first.as_ptr();

        app.status = "second".to_string();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        assert_eq!(shared_state.state_rx.borrow().binary.as_ptr(), first_ptr);
        assert_eq!(shared_snapshot(&shared_state).status, "first");

        app.mark_dashboard_dirty();
        assert!(app.publish_dashboard_snapshot_if_observed(
            &state_tx,
            DashboardUiMode::Headless,
            false,
        ).unwrap());
        assert_eq!(shared_snapshot(&shared_state).status, "second");
    }

    #[test]
    fn terminal_tick_bounds_download_event_drain_to_keep_input_responsive() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (download_tx, mut download_rx) =
            DownloadEventSender::channel_with_capacity(MAX_DOWNLOAD_EVENTS_PER_TICK + 10);
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut sys = System::new();

        for index in 0..MAX_DOWNLOAD_EVENTS_PER_TICK + 10 {
            download_tx
                .send(DownloadEvent::StatusMessage(format!("status {index}")))
                .expect("download event should send");
        }

        assert!(app.handle_terminal_tick(
            &mut download_rx,
            &mut action_rx,
            1,
            &mut sys,
            None,
            false,
        ));

        assert_eq!(download_rx.len(), 10);
        assert_eq!(
            app.status,
            format!("status {}", MAX_DOWNLOAD_EVENTS_PER_TICK - 1)
        );
    }

    #[test]
    fn drain_download_events_flushes_retained_lifecycle_events_on_later_ticks() {
        let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(1);
        let mut app = App::new(9723, event_tx.clone(), true);
        let first = DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::Setup,
            error: "one".to_string(),
        };
        let second = DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::DownloadTask,
            error: "two".to_string(),
        };

        event_tx
            .send(first)
            .expect("first lifecycle event should enter the channel");
        event_tx
            .send(second)
            .expect("second lifecycle event should enter the sender backlog");

        assert!(app.drain_download_events(&mut download_rx));
        assert!(app.overlay_files.contains_key("setup"));
        assert!(app.drain_download_events(&mut download_rx));
        assert!(app.overlay_files.contains_key("download task"));
    }

    #[test]
    fn drain_download_events_preserves_all_lifecycle_events() {
        let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(1);
        let mut app = App::new(9723, event_tx.clone(), true);

        event_tx
            .send(DownloadEvent::ScopeError {
                scope: super::super::super::event::ErrorScope::Setup,
                error: "one".to_string(),
            })
            .expect("first lifecycle event should enter the channel");
        event_tx
            .send(DownloadEvent::ScopeError {
                scope: super::super::super::event::ErrorScope::DownloadTask,
                error: "two".to_string(),
            })
            .expect("second lifecycle event should enter the backlog");
        event_tx
            .send(DownloadEvent::ScopeError {
                scope: super::super::super::event::ErrorScope::File(FileId::from("verify")),
                error: "three".to_string(),
            })
            .expect("third lifecycle event should enter the durable backlog");

        assert!(app.drain_download_events(&mut download_rx));
        assert!(app.overlay_files.contains_key("setup"));
        assert!(app.drain_download_events(&mut download_rx));
        assert!(app.overlay_files.contains_key("download task"));
        assert!(app.drain_download_events(&mut download_rx));
        assert!(!event_tx.has_pending_lifecycle_events());
    }

    #[test]
    fn terminal_tick_does_not_dirty_dashboard_when_idle() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (_download_tx, mut download_rx) = mpsc::channel(64);
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut sys = System::new();

        assert!(!app.handle_terminal_tick(
            &mut download_rx,
            &mut action_rx,
            1,
            &mut sys,
            None,
            false,
        ));
    }

    #[test]
    fn terminal_tick_dirties_dashboard_for_active_transfer_speed_refresh() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (_download_tx, mut download_rx) = mpsc::channel(64);
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut sys = System::new();

        app.insert_test_file(FileEntry {
            id: "file.bin".into(),
            name: "file.bin".to_string(),
            size: 100,
            downloaded: 1,
            status: FileStatus::Downloading,
        });

        assert!(app.handle_terminal_tick(
            &mut download_rx,
            &mut action_rx,
            1,
            &mut sys,
            None,
            true,
        ));
    }

    #[test]
    fn terminal_tick_skips_active_transfer_dashboard_publish_without_remote_client() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (_download_tx, mut download_rx) = mpsc::channel(64);
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut sys = System::new();

        app.insert_test_file(FileEntry {
            id: "file.bin".into(),
            name: "file.bin".to_string(),
            size: 100,
            downloaded: 1,
            status: FileStatus::Downloading,
        });

        assert!(!app.handle_terminal_tick(
            &mut download_rx,
            &mut action_rx,
            1,
            &mut sys,
            None,
            false,
        ));
    }

    #[test]
    fn drain_download_events_coalesces_progress_for_same_file_within_tick() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (download_tx, mut download_rx) = mpsc::channel(64);

        app.apply_core_event(crate::core::CoreEvent::PackageResolved {
            package: crate::core::ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![crate::core::ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.apply_core_event(crate::core::CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        });

        for _ in 0..3 {
            download_tx
                .try_send(DownloadEvent::Progress {
                    id: "file.bin".into(),
                    delta: crate::core::ProgressDelta {
                        total_bytes_delta: 10,
                        network_bytes_delta: 10,
                    },
                    attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                })
                .expect("progress event should send");
        }

        assert!(app.drain_download_events(&mut download_rx));

        let file = app
            .core_state
            .files
            .get("file.bin")
            .expect("file should exist");
        assert_eq!(file.progress.visible_completed_bytes, 30);
        assert_eq!(file.progress.downloaded_network_bytes, 30);
    }

    #[test]
    fn drain_download_events_applies_verification_progress_without_attempt_id() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (download_tx, mut download_rx) = mpsc::channel(64);

        app.apply_core_event(crate::core::CoreEvent::PackageResolved {
            package: crate::core::ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![crate::core::ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.set_verifying(crate::core::FileId::from("file.bin"), true);
        app.mark_verification_inflight("file.bin".to_string().into());
        app.set_verification_target(
            &"file.bin".to_string().into(),
            crate::tui::app::VerificationTarget::Resume,
        );
        app.apply_core_event(crate::core::CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        });

        download_tx
            .try_send(DownloadEvent::VerificationProgress {
                id: "file.bin".into(),
                operation_id: None,
                bytes_delta: 25,
            })
            .expect("verification progress event should send");

        assert!(app.drain_download_events(&mut download_rx));

        let file = app
            .core_state
            .files
            .get("file.bin")
            .expect("file should exist");
        assert_eq!(file.progress.visible_completed_bytes, 25);
        assert_eq!(file.progress.downloaded_network_bytes, 0);
    }

    #[test]
    fn drain_download_events_starts_resume_validation_from_download_event() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (download_tx, mut download_rx) = mpsc::channel(64);

        app.apply_core_event(crate::core::CoreEvent::PackageResolved {
            package: crate::core::ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![crate::core::ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });

        download_tx
            .try_send(DownloadEvent::ResumeValidationStarted {
                id: "file.bin".into(),
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            })
            .expect("resume validation start should send");

        assert!(app.drain_download_events(&mut download_rx));

        assert!(app.is_verifying("file.bin"));
        assert!(app.verification_is_inflight("file.bin"));
        assert_eq!(
            app.verification_run("file.bin")
                .and_then(|run| run.target.as_ref()),
            Some(&crate::tui::app::VerificationTarget::Resume)
        );
        let file = app
            .core_state
            .files
            .get("file.bin")
            .expect("file should exist");
        assert_eq!(file.progress.visible_completed_bytes, 0);
    }

    #[test]
    fn drain_download_events_applies_verification_skip() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let (download_tx, mut download_rx) = mpsc::channel(64);

        app.apply_core_event(crate::core::CoreEvent::PackageResolved {
            package: crate::core::ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![crate::core::ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.set_verifying(crate::core::FileId::from("file.bin"), true);
        app.mark_verification_inflight("file.bin".to_string().into());
        app.set_verification_target(
            &"file.bin".to_string().into(),
            crate::tui::app::VerificationTarget::Resume,
        );
        app.apply_core_event(crate::core::CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        });

        download_tx
            .try_send(DownloadEvent::VerificationSkipped {
                id: "file.bin".into(),
                completed: false,
            })
            .expect("verification skip should send");

        assert!(app.drain_download_events(&mut download_rx));
        assert!(!app.is_verifying("file.bin"));
        assert!(!app.verification_is_inflight("file.bin"));
    }

    #[test]
    fn progress_wakeup_does_not_move_later_progress_before_file_start() {
        for capacity in [256, 1] {
            let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(capacity);
            let mut app = App::new(9723, event_tx.clone(), true);
            let file_id = FileId::from("file-b.bin");
            app.apply_core_event(CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                    source_url: "https://mega.nz/file/root".to_string(),
                    key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                    display_name: "Package".to_string(),
                    files: vec![ResolvedFile {
                        file_id: file_id.clone(),
                        path: file_id.to_string(),
                        size: 100,
                    }],
                    collision: None,
                },
            });
            let attempt_id = crate::tui::event::DownloadAttemptId::new(0);

            event_tx
                .send(DownloadEvent::Progress {
                    id: "file-a.bin".into(),
                    delta: crate::core::ProgressDelta {
                        total_bytes_delta: 1,
                        network_bytes_delta: 1,
                    },
                    attempt_id,
                })
                .expect("first transfer should enqueue a progress wakeup");
            event_tx
                .send(DownloadEvent::FileStart {
                    id: file_id.clone(),
                    size: 100,
                    attempt_id,
                })
                .expect("file start should remain ordered after the wakeup");
            event_tx
                .send(DownloadEvent::Progress {
                    id: file_id.clone(),
                    delta: crate::core::ProgressDelta {
                        total_bytes_delta: 10,
                        network_bytes_delta: 10,
                    },
                    attempt_id,
                })
                .expect("second transfer progress should be retained");

            for _ in 0..8 {
                if !app.drain_download_events(&mut download_rx) {
                    break;
                }
            }

            let file = app
                .core_state
                .files
                .get(&file_id)
                .expect("file should remain tracked");
            assert_eq!(file.progress.downloaded_network_bytes, 10);
            assert_eq!(file.progress.visible_completed_bytes, 10);
        }
    }

    #[test]
    fn token_for_completed_file_does_not_create_shutdown_work() {
        let (event_tx, _event_rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("already-complete.bin");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.handle_file_start_event(
            file_id.clone(),
            100,
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.handle_file_complete_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
        );

        app.handle_token_message(super::super::TokenMessage {
            file_id: file_id.clone(),
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            token: tokio_util::sync::CancellationToken::new(),
        });

        assert!(!app.has_cancellation_token(&file_id));
        assert!(!app.begin_shutdown());
    }

    fn check_sender_progress_before_terminal(terminal: &str) {
        for capacity in [256, 1] {
            let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(capacity);
            let mut app = App::new(9723, event_tx.clone(), true);
            let file_id = FileId::from("ordered.bin");
            app.apply_core_event(CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                    source_url: "https://mega.nz/file/root".to_string(),
                    key: crate::core::PackageKey::new("https://mega.nz/file/root"),
                    display_name: "Package".to_string(),
                    files: vec![ResolvedFile {
                        file_id: file_id.clone(),
                        path: file_id.to_string(),
                        size: 100,
                    }],
                    collision: None,
                },
            });
            let attempt_id = crate::tui::event::DownloadAttemptId::new(0);
            event_tx
                .send(DownloadEvent::FileStart {
                    id: file_id.clone(),
                    size: 100,
                    attempt_id,
                })
                .unwrap();
            // A full channel still retains this delta in the real sender.
            let _ = event_tx.send(DownloadEvent::Progress {
                id: file_id.clone(),
                delta: crate::core::ProgressDelta {
                    total_bytes_delta: 25,
                    network_bytes_delta: 25,
                },
                attempt_id,
            });
            event_tx
                .send(match terminal {
                    "complete" => DownloadEvent::FileComplete {
                        id: file_id.clone(),
                        attempt_id,
                    },
                    "cancel" => DownloadEvent::FileCancelled {
                        id: file_id.clone(),
                        attempt_id,
                    },
                    "error" => DownloadEvent::FileError {
                        id: file_id.clone(),
                        attempt_id,
                        error: "failed".to_string(),
                    },
                    _ => unreachable!(),
                })
                .unwrap();
            for _ in 0..8 {
                if !app.drain_download_events(&mut download_rx) {
                    break;
                }
            }
            let file = &app.core_state.files[&file_id];
            assert_eq!(
                file.progress.downloaded_network_bytes, 25,
                "{terminal}, channel capacity {capacity}"
            );
            let expected = match terminal {
                "complete" => crate::core::FileLifecycle::Complete,
                "cancel" => crate::core::FileLifecycle::Queued,
                "error" => crate::core::FileLifecycle::Failed {
                    message: "failed".to_string(),
                },
                _ => unreachable!(),
            };
            assert_eq!(file.lifecycle, expected, "channel capacity {capacity}");
            let snapshot = crate::core::snapshot_from_state(&app.core_state);
            assert_eq!(
                snapshot.packages[0].files[0]
                    .progress
                    .downloaded_network_bytes,
                25
            );
        }
    }

    #[test]
    fn sender_progress_precedes_completion() {
        check_sender_progress_before_terminal("complete");
    }

    #[test]
    fn sender_progress_precedes_cancellation() {
        check_sender_progress_before_terminal("cancel");
    }

    #[test]
    fn sender_progress_precedes_failure() {
        check_sender_progress_before_terminal("error");
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "Exercises the complete 250 ms refresh and live snapshot flow"
    )]
    async fn headless_250ms_tick_updates_speeds_and_publishes_live_snapshot() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, mut download_rx) = DownloadEventSender::channel();
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx.clone(), true);
        let crate::tui::app::SharedStateChannels {
            state_tx,
            shared_state,
            ..
        } = app
            .shared_state_channels(true, DashboardUiMode::Headless)
            .unwrap();
        let mut shared_state = shared_state.expect("shared state should be enabled");

        let file_id = FileId::from("episode.bin");
        let source_url = "https://mega.nz/folder/root";
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", source_url),
                source_url: source_url.to_string(),
                key: PackageKey::new(source_url),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 10_000_000,
                }],
                collision: None,
            },
        });
        app.handle_file_start_event(
            file_id.clone(),
            10_000_000,
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.handle_file_progress_event(
            file_id.clone(),
            crate::core::ProgressDelta {
                total_bytes_delta: 1_200_000,
                network_bytes_delta: 1_200_000,
            },
            crate::tui::event::DownloadAttemptId::new(0),
        );

        let seeded_start = std::time::Instant::now()
            .checked_sub(Duration::from_millis(1_200))
            .expect("seeded start should precede now");
        app.aggregate_rate.reset(0, seeded_start);
        app.file_ui
            .entry(file_id.clone())
            .or_default()
            .rate
            .reset(0, seeded_start);
        app.file_ui
            .entry(file_id.clone())
            .or_default()
            .rate
            .record(1_200_000, std::time::Instant::now());
        app.current_speed = 0;

        let initial_revision = app.dashboard_revision;
        let shutdown = std::sync::Arc::new(tokio::sync::Notify::new());
        let shutdown_waiter = std::sync::Arc::clone(&shutdown);
        let handle = tokio::spawn(async move {
            app.run_headless_until_shutdown(
                &mut download_rx,
                &mut action_rx,
                Some(&state_tx),
                async move { shutdown_waiter.notified().await },
            )
            .await;
            app
        });

        let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                shared_state
                    .state_rx
                    .changed()
                    .await
                    .expect("shared state sender should remain open");
                let snapshot = shared_snapshot(&shared_state);
                if snapshot.totals.current_speed > 0 {
                    return snapshot;
                }
            }
        })
        .await
        .expect("250ms headless tick should publish live non-zero speed");

        assert!(snapshot.totals.current_speed > 0);
        assert!(
            snapshot
                .files
                .iter()
                .find(|file| file.name == "episode.bin")
                .is_some_and(|file| file.speed > 0)
        );

        let _ = event_tx.send(DownloadEvent::FileCancelled {
            id: file_id,
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });
        shutdown.notify_one();
        let app = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("headless loop should shut down")
            .expect("headless task should join");
        assert!(app.dashboard_revision > initial_revision);
    }

    #[tokio::test]
    async fn headless_250ms_tick_updates_speeds_without_state_tx() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, mut download_rx) = DownloadEventSender::channel();
        let (_action_tx, mut action_rx) = mpsc::channel(64);
        let mut app = App::new(9723, event_tx.clone(), true);

        let file_id = FileId::from("episode.bin");
        let source_url = "https://mega.nz/folder/root";
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", source_url),
                source_url: source_url.to_string(),
                key: PackageKey::new(source_url),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 10_000_000,
                }],
                collision: None,
            },
        });
        app.handle_file_start_event(
            file_id.clone(),
            10_000_000,
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.handle_file_progress_event(
            file_id.clone(),
            crate::core::ProgressDelta {
                total_bytes_delta: 1_200_000,
                network_bytes_delta: 1_200_000,
            },
            crate::tui::event::DownloadAttemptId::new(0),
        );
        let seeded_start = std::time::Instant::now()
            .checked_sub(Duration::from_millis(1_200))
            .expect("seeded start should precede now");
        app.aggregate_rate.reset(0, seeded_start);
        app.file_ui
            .entry(file_id.clone())
            .or_default()
            .rate
            .reset(0, seeded_start);
        app.file_ui
            .entry(file_id.clone())
            .or_default()
            .rate
            .record(1_200_000, std::time::Instant::now());
        app.current_speed = 0;
        let initial_revision = app.dashboard_revision;
        let initial_last_tick = app.last_tick;

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            app.run_headless_until_shutdown_with_timeout(
                &mut download_rx,
                &mut action_rx,
                None,
                async move {
                    let _ = shutdown_rx.await;
                },
                Duration::from_millis(20),
            )
            .await;
            app
        });

        tokio::time::sleep(Duration::from_millis(350)).await;
        let _ = shutdown_tx.send(());

        let app = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("headless loop should shut down")
            .expect("headless task should join");
        assert!(app.last_tick > initial_last_tick);
        assert!(app.dashboard_revision > initial_revision);
    }
}
