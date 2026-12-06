use std::borrow::Borrow;
use std::fmt::Write as _;
use std::hash::Hash;
use std::time::Instant;

use crate::{
    core::{CoreEvent, FileId, FileLifecycle, PackageId},
    format_bytes,
    url::redact_mega_url_keys,
};

use super::{
    App, ConfigActivation, ConfigPersistence, ConfigUpdateOutcome, ConfigUpdateRejection,
    ProgressDelta, QueuedFile, UiAction, VerificationOwner, VerificationTarget, VisibleFileContext,
};
use crate::tui::event::{DownloadAttemptId, VerificationOperationId, VerifyFileRequest};

const MAX_UI_ACTIONS_PER_TICK: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryTarget {
    Url(String),
    File(FileId),
}

fn reverify_target_for_core_file(file: &crate::core::FileState) -> Option<VerificationTarget> {
    match &file.lifecycle {
        FileLifecycle::Complete => Some(VerificationTarget::Completed),
        FileLifecycle::Verifying(_) => None,
        FileLifecycle::Downloading => Some(VerificationTarget::Resume),
        FileLifecycle::Planned
        | FileLifecycle::Queued
        | FileLifecycle::Staged
        | FileLifecycle::Failed { .. } => (file.progress.visible_completed_bytes > 0
            || file.progress.verified_existing_bytes > 0
            || file.progress.downloaded_network_bytes > 0)
            .then_some(VerificationTarget::Resume),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Handlers take ownership of payloads already removed from the event queue"
)]
impl App {
    fn begin_explicit_reverification(
        &mut self,
        id: &FileId,
        target: VerificationTarget,
        operation_id: VerificationOperationId,
        was_downloading: bool,
    ) {
        self.cancel_file_token(id);
        self.take_startup_resume_pending(id);
        let _ = self.bump_file_attempt_id(id);
        self.track_verification_run(id, target, VerificationOwner::Explicit(operation_id));
        if was_downloading {
            self.apply_core_event(CoreEvent::FileCancelled {
                file_id: id.clone(),
            });
            self.reset_file_ui_rate(id);
            self.set_reverify_pending(id, true);
        }
        self.apply_core_event(CoreEvent::FileVerificationStarted {
            file_id: id.clone(),
        });
        self.refresh_visible_core_file(id);
        self.set_reset_pending(id, false);
    }

    pub(crate) fn retry_target(&self, id: &FileId) -> Option<RetryTarget> {
        if let Some(row) = self.overlay_files.get(id)
            && row.file().status.is_error()
            && let Some(source_url) = row.source_url()
        {
            return Some(RetryTarget::Url(source_url.to_string()));
        }
        self.visible_file_ref(id)
            .filter(super::state::VisibleFileRef::is_error)
            .map(|_| RetryTarget::File(id.clone()))
    }

    fn clear_verification_state<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.clear_verification_run(id);
        self.clear_pending_start(id);
    }

    fn cancel_and_reset_file_runtime(&mut self, id: &FileId) {
        self.cancel_file_token(id);
        self.cancel_pending_request(id);
        self.set_shutdown_pending(id, false);
        let _ = self.bump_file_attempt_id(id);
        self.set_reset_pending(id, false);
        self.clear_verification_state(id);
    }

    fn verification_operation_matches(
        &self,
        id: &FileId,
        operation_id: VerificationOperationId,
    ) -> bool {
        self.verification_run(id)
            .is_some_and(|run| match run.verification.owner() {
                Some(VerificationOwner::Explicit(active)) => active == operation_id,
                Some(VerificationOwner::TransferAttempt(_)) | None => false,
            })
    }

    fn verification_attempt_matches(&self, id: &FileId, attempt_id: DownloadAttemptId) -> bool {
        self.verification_run(id)
            .is_some_and(|run| match run.verification.owner() {
                Some(VerificationOwner::TransferAttempt(active)) => active == attempt_id,
                Some(VerificationOwner::Explicit(_)) | None => false,
            })
    }

    pub(crate) fn forget_visible_file<Q>(&mut self, id: &Q)
    where
        FileId: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.overlay_files.shift_remove(id);
        self.file_ui.remove(id);
        self.invalidate_visible_rows_cache();
    }

    pub(crate) fn submit_url(&mut self, url: String) {
        self.deleted_url_tombstones.remove(&url);
        if self.has_tracked_url(&url) {
            return;
        }
        self.ensure_session_for_pending_urls();
        self.queue_url_placeholder(url.clone());
        self.apply_core_event(CoreEvent::UrlSubmitted { url });
    }

    fn retry_source_url(&mut self, url: String) {
        self.deleted_url_tombstones.remove(&url);
        self.ensure_session_for_pending_urls();
        let existing_id = self
            .overlay_files
            .iter()
            .find(|(_, row)| row.source_url() == Some(url.as_str()))
            .map(|(id, _)| id.clone());
        if let Some(id) = existing_id {
            let mut file = self
                .overlay_files
                .shift_remove(&id)
                .expect("overlay row should still exist")
                .into_file();
            file.name.clone_from(&url);
            file.status = super::FileStatus::Queued;
            file.downloaded = 0;
            file.size = 0;
            self.upsert_overlay_file(file, Some(url.clone()));
        } else {
            self.queue_url_placeholder(url.clone());
        }
        self.apply_core_event(CoreEvent::UrlSubmitted { url });
    }

    pub(crate) fn drain_ui_actions(
        &mut self,
        action_rx: &mut tokio::sync::mpsc::Receiver<UiAction>,
    ) -> bool {
        let mut handled = false;
        for _ in 0..MAX_UI_ACTIONS_PER_TICK {
            let Ok(action) = action_rx.try_recv() else {
                break;
            };
            self.handle_ui_action(action);
            handled = true;
        }
        handled
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        let _ = self.pause_tx.send(paused);
    }

    pub fn pause_downloads(&mut self) {
        self.pause_downloads_internal(true);
    }

    pub(crate) fn pause_downloads_for_shutdown(&mut self) {
        self.pause_downloads_internal(false);
    }

    fn pause_downloads_internal(&mut self, persist_pause_state: bool) {
        let already_paused = self.paused;
        let pause_meta_changed = persist_pause_state && !self.core_state.session_meta.paused;
        if persist_pause_state {
            self.core_state.session_meta.paused = true;
        }
        if already_paused {
            if pause_meta_changed {
                self.persist_core_state_session();
            }
            return;
        }
        let downloading_ids: Vec<_> = self
            .iter_visible_files()
            .filter(super::state::VisibleFileRef::is_downloading)
            .map(|file| file.id().clone())
            .collect();
        self.set_paused(true);
        for file_id in downloading_ids {
            self.cancel_file_token(&file_id);
            if self.core_state.files().contains_key(&file_id) {
                self.apply_core_event(CoreEvent::FileCancelled {
                    file_id: file_id.clone(),
                });
            } else if let Some(file) = self.overlay_file_mut(&file_id) {
                file.status = super::FileStatus::Queued;
                self.sync_visible_files();
            }
            self.reset_file_ui_rate(&file_id);
        }
        self.reset_aggregate_rate();
        self.set_status("Paused");
        if persist_pause_state {
            self.persist_core_state_session();
        }
    }

    pub fn resume_downloads(&mut self) {
        if !self.paused {
            return;
        }
        self.low_disk_paused = false;
        self.set_paused(false);
        self.core_state.session_meta.paused = false;
        self.persist_core_state_session();
        self.set_status("Resuming downloads...");
    }

    fn ensure_core_file_from_context(&mut self, context: &VisibleFileContext) -> Option<String> {
        let source_url = context.source_url.clone();
        if let Some(source_url) = source_url.as_ref()
            && !self.core_state.files().contains_key(&context.id)
        {
            self.ensure_core_file(
                &context.id,
                source_url,
                &context.artifact_path,
                context.size,
                crate::core::FileAccounting::CurrentRun,
            );
        }
        source_url
    }

    fn cancel_file_token(&mut self, id: &FileId) {
        if let Some(token) = self.take_cancellation_token(id) {
            token.cancel();
        }
    }

    fn cancel_pending_request(&mut self, id: &FileId) {
        self.pending_url_submissions.remove(id.as_str());
        for batch in &mut self.pending_url_batches {
            batch.retain(|url| url != id.as_str());
        }
        self.pending_url_batches.retain(|batch| !batch.is_empty());
        self.queued_file_effects.shift_remove(id.as_str());
        for file_ids in self.queued_file_effects.values_mut() {
            file_ids.retain(|file_id| file_id != id);
        }
        self.queued_file_effects
            .retain(|_, file_ids| !file_ids.is_empty());
    }

    fn bump_file_attempt_id(&mut self, id: &FileId) -> DownloadAttemptId {
        let next = DownloadAttemptId::new(self.attempt_id(id).raw().saturating_add(1));
        self.set_attempt_id(id.clone(), next);
        next
    }

    fn event_matches_current_attempt(&self, id: &FileId, attempt_id: DownloadAttemptId) -> bool {
        self.attempt_id(id) == attempt_id
    }

    pub(crate) fn accepts_current_attempt_update(
        &self,
        id: &FileId,
        attempt_id: DownloadAttemptId,
    ) -> bool {
        self.event_matches_current_attempt(id, attempt_id)
            && !self.is_reset_pending(id)
            && self
                .core_state
                .files()
                .get(id)
                .is_some_and(|file| file.lifecycle.accepts_download_attempt_update())
    }

    fn is_session_url(&self, url: &str) -> bool {
        self.core_state.urls().contains_key(url)
    }

    fn handle_session_url_error(&mut self, url: &str, error: &str) {
        if self.deleted_url_tombstones.contains(url) {
            log::info!(
                "Ignoring URL error for deleted submission: {}",
                redact_mega_url_keys(url)
            );
            return;
        }
        self.apply_core_event(CoreEvent::UrlFailed {
            url: url.to_string(),
            message: error.to_string(),
        });
        let _ = self.overlay_files.shift_remove(url);
        self.sync_visible_files();
        self.show_url_error(url, error);
    }

    pub(crate) fn handle_file_error_event(
        &mut self,
        id: FileId,
        error: String,
        attempt_id: DownloadAttemptId,
    ) {
        log::error!(
            "Download error: {}: {}",
            redact_mega_url_keys(id.as_str()),
            redact_mega_url_keys(&error)
        );
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!(
                "Ignoring stale download error after retry/reset: {}",
                redact_mega_url_keys(id.as_str())
            );
            return;
        }
        self.clear_verification_state(&id);
        self.take_cancellation_token(&id);
        self.set_shutdown_pending(&id, false);
        let package_id = self.core_state.files().get(&id).map(|file| file.package_id);
        self.apply_core_event(CoreEvent::FileFailed {
            file_id: id,
            message: error,
        });
        if let Some(package_id) = package_id {
            self.maybe_dispatch_package_webhook(package_id);
        }
        self.update_download_status_message();
    }

    pub(crate) fn handle_scope_error_event(
        &mut self,
        scope: super::super::event::ErrorScope,
        error: String,
    ) {
        use super::super::event::ErrorScope;

        log::error!(
            "Download error: {}: {}",
            redact_mega_url_keys(&scope.to_string()),
            redact_mega_url_keys(&error)
        );
        match scope {
            ErrorScope::Setup => {
                self.show_ui_error_only("setup", &error);
            }
            ErrorScope::DownloadTask => {
                self.show_ui_error_only("download task", &error);
            }
            ErrorScope::SourceUrl(url) => {
                self.clear_verification_state(url.as_str());
                if self.is_session_url(&url)
                    || url.starts_with("http://")
                    || url.starts_with("https://")
                {
                    self.handle_session_url_error(&url, &error);
                } else if self.overlay_files.contains_key(url.as_str()) {
                    self.show_ui_error_only(&url, &error);
                } else {
                    log::info!(
                        "Ignoring error for untracked scope: {}",
                        redact_mega_url_keys(&url)
                    );
                }
            }
        }
    }

    fn register_queued_file(&mut self, file: &QueuedFile) -> bool {
        if self
            .core_state
            .files()
            .get(&file.id)
            .is_some_and(|existing| existing.lifecycle.is_terminal())
        {
            return false;
        }
        let package_display_name = file
            .origin
            .package_display_name
            .as_deref()
            .unwrap_or(file.origin.source_url.as_str());
        let package_key = crate::core::PackageKey::new(package_display_name);
        let existing_package = self.core_state.package_for_key(&package_key);
        let package_id = file
            .origin
            .package_id
            .or_else(|| existing_package.map(|package| package.id))
            .unwrap_or_else(|| PackageId::for_package_key(&package_key));
        if file.origin.submitted_url != file.origin.source_url {
            self.core_state.remove_url(&file.origin.submitted_url);
            self.forget_visible_file(file.origin.submitted_url.as_str());
        }
        let staged = file.accounting == crate::core::FileAccounting::CurrentRun
            && (self.config.config.start_staged
                || self.staged_urls.contains(&file.origin.source_url)
                || self.staged_urls.contains(&file.origin.submitted_url));
        self.ensure_core_file_in_package_with_stage(
            &file.id,
            package_id,
            package_display_name,
            &file.origin.source_url,
            &file.path,
            file.size,
            file.accounting,
            staged,
        );
        true
    }

    pub(crate) fn handle_file_queued_event(&mut self, file: QueuedFile) {
        if !self.event_matches_current_attempt(&file.id, file.attempt_id) {
            log::info!(
                "Ignoring stale queued event after retry/reset/delete: {}",
                file.id
            );
            return;
        }
        if !self.core_state.urls().contains_key(&file.origin.source_url)
            && !self
                .core_state
                .urls()
                .contains_key(&file.origin.submitted_url)
        {
            return;
        }
        if !self.register_queued_file(&file) {
            return;
        }
        self.update_download_status_message();
    }

    pub(crate) fn handle_url_resolved_event(&mut self, url: String) {
        if self.deleted_url_tombstones.contains(&url) {
            log::info!(
                "Ignoring URL resolution for deleted submission: {}",
                redact_mega_url_keys(&url)
            );
            return;
        }
        self.staged_urls.remove(&url);
        self.forget_visible_file(url.as_str());
        self.sync_visible_files();
        self.apply_core_event(CoreEvent::UrlResolved { url });
    }

    pub(crate) fn handle_file_start_event(
        &mut self,
        id: FileId,
        size: u64,
        attempt_id: DownloadAttemptId,
    ) {
        // A reset keeps ordinary updates out until the restarted attempt
        // begins. Its matching FileStart is the event that clears that gate.
        if !self.event_matches_current_attempt(&id, attempt_id)
            || !self
                .core_state
                .files()
                .get(&id)
                .is_some_and(|file| file.lifecycle.accepts_download_attempt_update())
        {
            log::info!("Ignoring stale or terminal download start: {id}");
            return;
        }
        log::info!("Download started: {id} ({})", format_bytes(size));
        self.clear_verification_run(&id);
        self.set_reset_pending(&id, false);
        let preserve_resume_progress =
            self.take_reverify_pending(&id) || self.take_startup_resume_pending(&id);
        if preserve_resume_progress {
            self.apply_core_event(CoreEvent::FileResumeStarted {
                file_id: id.clone(),
                size,
            });
        } else {
            self.apply_core_event(CoreEvent::FileStarted {
                file_id: id.clone(),
                size,
            });
        }
        self.reset_file_ui_rate(&id);
        self.update_download_status_message();
    }

    pub(crate) fn handle_resume_validation_started_event(
        &mut self,
        id: FileId,
        attempt_id: DownloadAttemptId,
    ) {
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale or terminal resume validation start: {id}");
            return;
        }
        self.track_verification_run(
            &id,
            VerificationTarget::Resume,
            VerificationOwner::TransferAttempt(attempt_id),
        );
        self.apply_core_event(CoreEvent::FileVerificationStarted {
            file_id: id.clone(),
        });
        self.refresh_visible_core_file(&id);
    }

    pub(crate) fn handle_resume_validation_chunk_event(
        &mut self,
        id: FileId,
        attempt_id: DownloadAttemptId,
        bytes_delta: u64,
    ) {
        if !self.verification_attempt_matches(&id, attempt_id) {
            log::info!("Ignoring stale resume validation progress for {id}");
            return;
        }
        self.apply_verification_progress(&id, bytes_delta);
    }

    pub(crate) fn handle_file_progress_event(
        &mut self,
        id: FileId,
        delta: ProgressDelta,
        attempt_id: DownloadAttemptId,
    ) {
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale download progress after retry/reset: {id}");
            return;
        }
        let selected_row = (self.sort.key == crate::tui::app::SortKey::Percent)
            .then(|| self.selected_row())
            .flatten();
        self.set_reset_pending(&id, false);
        if delta.network_bytes_delta > 0 {
            self.clear_pending_start(&id);
            self.clear_verification_run(&id);
        }
        self.apply_core_progress_event(CoreEvent::FileProgress {
            file_id: id.clone(),
            total_bytes_delta: delta.total_bytes_delta(),
            network_bytes_delta: delta.network_bytes_delta,
        });
        self.refresh_visible_progress_file(&id, Instant::now(), selected_row);
    }

    fn apply_verification_progress(&mut self, id: &FileId, bytes_delta: u64) {
        if !self.verification_is_inflight(id) {
            log::info!("Ignoring verification progress for skipped file: {id}");
            return;
        }
        if !self.core_state.files().contains_key(id) {
            log::info!("Ignoring verification progress for untracked file: {id}");
            return;
        }
        let selected_row = (self.sort.key == crate::tui::app::SortKey::Percent)
            .then(|| self.selected_row())
            .flatten();
        self.apply_core_progress_event(CoreEvent::FileVerificationProgress {
            file_id: id.clone(),
            bytes_delta,
        });
        self.refresh_visible_progress_file(id, Instant::now(), selected_row);
    }

    pub(crate) fn handle_verification_progress_event(
        &mut self,
        id: FileId,
        operation_id: VerificationOperationId,
        bytes_delta: u64,
    ) {
        if !self.verification_operation_matches(&id, operation_id) {
            log::info!("Ignoring stale verification progress operation for {id}");
            return;
        }
        self.apply_verification_progress(&id, bytes_delta);
    }

    pub(crate) fn handle_resume_reused_event(
        &mut self,
        id: FileId,
        chunks: usize,
        bytes: u64,
        attempt_id: DownloadAttemptId,
    ) {
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale resume reuse event after retry/reset: {id}");
            return;
        }
        self.set_reset_pending(&id, false);
        self.apply_core_event(CoreEvent::FileReuseDetected {
            file_id: id.clone(),
            reused_bytes: bytes,
        });
        self.refresh_visible_core_file(&id);
        log::info!(
            "Reusing {chunks} verified chunk(s) for {id} ({})",
            format_bytes(bytes)
        );
        self.set_resume_reuse_status(&id, chunks, bytes);
    }

    pub(crate) fn handle_resume_reverified_event(
        &mut self,
        id: FileId,
        operation_id: VerificationOperationId,
        chunks: usize,
        bytes: u64,
    ) {
        if !self.verification_operation_matches(&id, operation_id) {
            log::info!("Ignoring stale resume reverify operation for {id}");
            return;
        }
        if self.is_reset_pending(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale resume reverify for {id}");
            return;
        }
        if !self.core_state.files().contains_key(&id) {
            log::info!("Ignoring resume reverify for untracked file: {id}");
            return;
        }
        self.set_shutdown_pending(&id, false);
        self.set_reset_pending(&id, false);
        self.apply_core_event(CoreEvent::FileResumeReverified {
            file_id: id.clone(),
            verified_bytes: bytes,
        });
        self.clear_verification_run(&id);
        self.refresh_visible_core_file(&id);
        log::info!(
            "Reverified {chunks} chunk(s) for {id} ({})",
            format_bytes(bytes)
        );
        self.set_resume_reuse_status(&id, chunks, bytes);
    }

    pub(crate) fn handle_completed_file_verified_event(
        &mut self,
        id: FileId,
        operation_id: VerificationOperationId,
        bytes: u64,
    ) {
        if !self.verification_operation_matches(&id, operation_id) {
            log::info!("Ignoring stale completed-file verification operation for {id}");
            return;
        }
        if self.is_reset_pending(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale completed-file verification for {id}");
            return;
        }
        self.clear_verification_state(&id);
        self.set_shutdown_pending(&id, false);
        let Some(was_complete) = self
            .core_state
            .files()
            .get(&id)
            .map(|file| file.lifecycle.is_complete())
        else {
            log::info!("Ignoring completed-file verification for untracked file: {id}");
            return;
        };
        self.apply_core_event(CoreEvent::FileResumeReverified {
            file_id: id.clone(),
            verified_bytes: bytes,
        });
        if was_complete {
            self.apply_core_event(CoreEvent::FileVerificationCompleted {
                file_id: id.clone(),
            });
        } else {
            self.apply_core_event(CoreEvent::FileCompleted {
                file_id: id.clone(),
            });
        }
        self.refresh_visible_core_file(&id);
        let mut status = String::with_capacity(id.as_str().len().saturating_add(24));
        let _ = write!(status, "Verified {id}: ");
        crate::format::push_formatted_bytes(&mut status, bytes);
        self.set_alert_status(status);
    }

    pub(crate) fn handle_verification_skipped_event(&mut self, id: FileId, completed: bool) {
        if self.is_reset_pending(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale verification skip for {id}");
            return;
        }
        self.set_shutdown_pending(&id, false);
        self.clear_verification_state(&id);
        if !self.core_state.files().contains_key(&id) {
            log::info!("Ignoring verification skip for untracked file: {id}");
            return;
        }
        if completed {
            self.apply_core_event(CoreEvent::FileVerificationCompleted {
                file_id: id.clone(),
            });
        } else {
            self.apply_core_event(CoreEvent::FileCancelled {
                file_id: id.clone(),
            });
        }
        self.refresh_visible_core_file(&id);
        self.set_alert_status(format!("Verification skipped for {id}"));
    }

    pub(crate) fn handle_verification_failed_event(
        &mut self,
        id: FileId,
        operation_id: VerificationOperationId,
        error: String,
    ) {
        if !self.verification_operation_matches(&id, operation_id) {
            log::info!("Ignoring stale verification failure operation for {id}");
            return;
        }
        self.clear_verification_state(&id);
        let Some(display_name) = self
            .core_state
            .files()
            .get(&id)
            .map(|file| file.path.clone())
        else {
            return;
        };
        self.apply_core_event(CoreEvent::FileFailed {
            file_id: id.clone(),
            message: error.clone(),
        });
        self.refresh_visible_core_file(&id);
        self.set_alert_status(format!("Verification failed for {display_name}: {error}"));
    }

    pub(crate) fn handle_file_complete_event(&mut self, id: FileId, attempt_id: DownloadAttemptId) {
        log::info!("Download complete: {id}");
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale download completion after retry/reset: {id}");
            return;
        }
        self.clear_verification_state(&id);
        self.take_cancellation_token(&id);
        self.set_shutdown_pending(&id, false);
        let package_id = self.core_state.files().get(&id).map(|file| file.package_id);
        self.apply_core_event(CoreEvent::FileCompleted {
            file_id: id.clone(),
        });
        self.reset_file_ui_rate(&id);
        if let Some(package_id) = package_id {
            self.maybe_dispatch_package_webhook(package_id);
        }
        self.update_download_status_message();
    }

    pub(crate) fn handle_file_cancelled_event(
        &mut self,
        id: FileId,
        attempt_id: DownloadAttemptId,
    ) {
        log::info!("Download cancelled: {id}");
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale download cancellation after retry/reset: {id}");
            return;
        }
        self.take_cancellation_token(&id);
        self.set_shutdown_pending(&id, false);
        self.clear_verification_state(&id);
        self.apply_core_event(CoreEvent::FileCancelled {
            file_id: id.clone(),
        });
        self.reset_file_ui_rate(&id);
        self.update_download_status_message();
    }

    pub(crate) fn perform_delete_file_action(&mut self, id: &FileId) {
        let is_core_backed = self.core_state.files().contains_key(id);
        let is_url_overlay = self
            .overlay_files
            .get(id)
            .is_some_and(|row| row.source_url().is_some());
        let overlay_artifact_path = (!is_core_backed && !self.is_session_url(id.as_str()))
            .then(|| {
                self.visible_file_ref(id)
                    .map(|file| file.name().to_string())
            })
            .flatten();
        self.cancel_and_reset_file_runtime(id);

        if !is_core_backed && self.is_session_url(id.as_str()) {
            self.deleted_url_tombstones.insert(id.to_string());
            self.core_state.remove_url(id.as_str());
            self.persist_core_state_session();
        } else if !is_core_backed && is_url_overlay {
            self.deleted_url_tombstones.insert(id.to_string());
        }
        if is_core_backed {
            self.apply_core_event(CoreEvent::FileDeleted {
                file_id: id.clone(),
            });
        } else {
            self.forget_visible_file(id);
            self.sync_visible_files();
            if let Some(path) = overlay_artifact_path
                && let Some(path) = self.rooted_download_path(&path)
            {
                super::super::download::schedule_output_artifact_delete(&path);
                super::super::download::schedule_resume_artifact_delete(&path);
            }
        }
    }

    pub(crate) fn perform_delete_package_action(&mut self, package_id: PackageId) {
        let mut file_ids = Vec::new();
        let mut source_urls = std::collections::HashSet::new();
        for file in self.core_state.package_files(&package_id) {
            file_ids.push(file.id.clone());
            if !source_urls.contains(&file.source_url) {
                source_urls.insert(file.source_url.clone());
            }
        }

        for file_id in &file_ids {
            self.cancel_and_reset_file_runtime(file_id);
        }
        self.notified_package_outcomes.remove(&package_id);
        self.package_extraction_status.remove(&package_id);
        self.apply_core_event(CoreEvent::PackageDeleted { package_id });
        for source_url in source_urls {
            self.forget_visible_file(source_url.as_str());
            if !self.core_state.urls().contains_key(&source_url) {
                self.deleted_url_tombstones.insert(source_url);
            }
        }
    }

    pub(crate) fn perform_retry_file_action(&mut self, id: &FileId) {
        if let Some(RetryTarget::Url(url)) = self.retry_target(id) {
            self.retry_source_url(url);
            return;
        }
        let had_core_file = self.core_state.files().contains_key(id);
        let context = self.visible_file_context(id);
        let has_source_url = context
            .as_ref()
            .and_then(|context| self.ensure_core_file_from_context(context))
            .is_some();
        if !had_core_file
            && let Some(super::FileStatus::Error(message)) =
                context.as_ref().map(|context| &context.status)
        {
            self.apply_core_event(CoreEvent::FileFailed {
                file_id: id.clone(),
                message: message.clone(),
            });
        }
        self.bump_file_attempt_id(id);
        self.set_reset_pending(id, false);
        self.clear_verification_state(id);
        if let Some(package_id) = self.core_state.files().get(id).map(|file| file.package_id) {
            self.notified_package_outcomes.remove(&package_id);
        }
        self.apply_core_event(CoreEvent::FileRetryRequested {
            file_id: id.clone(),
        });
        if has_source_url {
            self.reset_file_ui_rate(id);
        } else {
            self.set_status(format!("Retry unavailable for {id}"));
            if !self.core_state.files().contains_key(id) {
                self.show_overlay_error(id, id.as_str(), "Retry unavailable for this file");
            }
        }
    }

    pub(crate) fn perform_retry_package_action(&mut self, package_id: PackageId) {
        let Some(package) = self.core_state.packages().get(&package_id) else {
            return;
        };
        let package_key = package.key.clone();
        let package_failed = package.error.is_some() || package.status().is_failed();
        let package_files: Vec<_> = self
            .core_state
            .package_files(&package_id)
            .map(|file| {
                (
                    file.id.clone(),
                    file.source_url.clone(),
                    file.lifecycle.is_failed(),
                )
            })
            .collect();
        let mut source_urls = std::collections::BTreeSet::new();
        let mut retried_file = false;

        for (file_id, source_url, core_failed) in package_files {
            source_urls.insert(source_url);
            if core_failed {
                self.perform_retry_file_action(&file_id);
                retried_file = true;
            }
        }

        if !retried_file && package_failed {
            if source_urls.is_empty() && self.core_state.urls().contains_key(package_key.as_str()) {
                source_urls.insert(package_key.to_string());
            }
            self.apply_core_event(CoreEvent::PackageDeleted { package_id });
            for source_url in source_urls {
                self.retry_source_url(source_url);
            }
            self.sync_visible_files();
        }
    }

    pub(crate) fn perform_reverify_file_action(&mut self, id: &FileId) {
        let Some(context) = self.visible_file_context(id) else {
            return;
        };
        let Some(source_url) = self.ensure_core_file_from_context(&context) else {
            self.set_status("Reverify unavailable for selected file");
            if !self.core_state.files().contains_key(id) {
                self.show_overlay_error(id, id.as_str(), "Reverify unavailable for this file");
            }
            return;
        };
        let Some(target) = self
            .core_state
            .files()
            .get(id)
            .and_then(reverify_target_for_core_file)
        else {
            self.clear_verification_state(id);
            self.refresh_visible_core_file(id);
            self.set_status("Reverify unavailable for selected file");
            return;
        };

        let next_attempt_id = DownloadAttemptId::new(self.attempt_id(id).raw().saturating_add(1));
        let operation_id = self.allocate_verification_operation_id();
        let known_path = self
            .core_state
            .files()
            .get(id)
            .map(|file| file.path.clone());
        let request = crate::tui::event::DownloadRequest::VerifyFiles {
            source_url,
            target,
            files: vec![VerifyFileRequest {
                file: id.clone(),
                operation: operation_id,
                resume_attempt: (target == VerificationTarget::Resume).then_some(next_attempt_id),
                known_path,
            }],
        };
        let outcome = self.try_dispatch_request(request);
        if !outcome.is_accepted() {
            self.report_request_dispatch_failure(&outcome, "Verification");
            return;
        }

        self.begin_explicit_reverification(
            id,
            target,
            operation_id,
            context.status.is_downloading(),
        );
        self.set_alert_status(if target == VerificationTarget::Completed {
            format!("Verifying completed file {id}...")
        } else {
            format!("Reverifying resume data for {id}...")
        });
    }

    pub(crate) fn perform_reverify_package_action(&mut self, package_id: PackageId) {
        type VerificationGroup = (
            Vec<VerifyFileRequest>,
            Vec<(FileId, VerificationOperationId, bool)>,
        );
        let mut skipped_stale_files = Vec::new();
        let files = self
            .core_state
            .package_files(&package_id)
            .filter_map(|file| {
                reverify_target_for_core_file(file).map_or_else(
                    || {
                        skipped_stale_files.push(file.id.clone());
                        None
                    },
                    |target| {
                        Some((
                            file.id.clone(),
                            file.source_url.clone(),
                            file.path.clone(),
                            file.lifecycle.is_downloading(),
                            target,
                        ))
                    },
                )
            })
            .collect::<Vec<_>>();

        let distinct_request_count = files
            .iter()
            .map(|(_, source_url, _, _, target)| (source_url.as_str(), *target))
            .collect::<rustc_hash::FxHashSet<_>>()
            .len();
        let cancellation_sync_count = files
            .iter()
            .filter(|(_, _, _, is_downloading, _)| *is_downloading)
            .count();
        let required_queue_slots = distinct_request_count.saturating_add(cancellation_sync_count);
        if self.url_tx.is_closed() || self.url_tx.capacity() < required_queue_slots {
            self.set_status(if self.url_tx.is_closed() {
                "Verification unavailable: download worker is stopped"
            } else {
                "Verification is waiting: request queue is full"
            });
            return;
        }

        for file_id in skipped_stale_files {
            self.clear_verification_state(&file_id);
            self.refresh_visible_core_file(&file_id);
        }

        if files.is_empty() {
            self.set_status("No package file(s) have resume data to verify");
            return;
        }

        let file_count = files.len();
        let mut grouped: indexmap::IndexMap<(String, VerificationTarget), VerificationGroup> =
            indexmap::IndexMap::with_capacity(distinct_request_count);
        for (file_id, source_url, file_path, is_downloading, target) in files {
            let next_attempt_id =
                DownloadAttemptId::new(self.attempt_id(&file_id).raw().saturating_add(1));
            let operation_id = self.allocate_verification_operation_id();
            let entry = VerifyFileRequest {
                file: file_id.clone(),
                operation: operation_id,
                resume_attempt: (target == VerificationTarget::Resume).then_some(next_attempt_id),
                known_path: Some(file_path),
            };
            let group = grouped.entry((source_url, target)).or_default();
            group.0.push(entry);
            group.1.push((file_id, operation_id, is_downloading));
        }

        for ((source_url, target), (files, members)) in grouped {
            let outcome =
                self.try_dispatch_request(crate::tui::event::DownloadRequest::VerifyFiles {
                    source_url,
                    target,
                    files,
                });
            if !outcome.is_accepted() {
                self.report_request_dispatch_failure(&outcome, "Verification");
                return;
            }
            for (file_id, operation_id, is_downloading) in members {
                self.begin_explicit_reverification(&file_id, target, operation_id, is_downloading);
            }
        }
        self.set_status(format!(
            "Verifying {file_count} package file(s), 4 at a time..."
        ));
    }

    pub(crate) fn perform_reset_file_action(&mut self, id: &FileId) {
        let Some(context) = self.visible_file_context(id) else {
            return;
        };
        if self.ensure_core_file_from_context(&context).is_none() {
            if !self.core_state.files().contains_key(id) {
                self.show_overlay_error(id, id.as_str(), "Reset unavailable for this file");
            }
            self.set_status("Reset unavailable for selected file");
            return;
        }

        self.cancel_file_token(id);
        self.bump_file_attempt_id(id);
        self.set_reset_pending(id, true);
        self.clear_verification_state(id);
        if let Some(package_id) = self.core_state.files().get(id).map(|file| file.package_id) {
            self.notified_package_outcomes.remove(&package_id);
        }

        self.apply_core_event(CoreEvent::FileResetRequested {
            file_id: id.clone(),
        });
        self.reset_file_ui_rate(id);
    }

    pub(crate) fn perform_reset_package_action(&mut self, package_id: PackageId) {
        let file_ids: Vec<_> = self
            .core_state
            .package_files(&package_id)
            .map(|file| file.id.clone())
            .collect();
        for file_id in file_ids {
            self.perform_reset_file_action(&file_id);
        }
    }

    pub(crate) fn perform_start_file_action(&mut self, id: &FileId) {
        let Some(file_path) = self
            .core_state
            .files()
            .get(id)
            .filter(|file| file.lifecycle.is_staged())
            .map(|file| file.path.clone())
        else {
            self.set_alert_status("Selection is not staged".to_string());
            return;
        };
        self.apply_core_event(CoreEvent::FileUnstaged {
            file_id: id.clone(),
        });
        self.set_alert_status(format!("Started staged file {file_path}"));
    }

    pub(crate) fn perform_start_package_action(&mut self, package_id: PackageId) {
        let staged_count = self
            .core_state
            .package_files(&package_id)
            .filter(|file| file.lifecycle.is_staged())
            .count();
        if staged_count == 0 {
            self.set_alert_status("Selection is not staged".to_string());
            return;
        }
        self.apply_core_event(CoreEvent::PackageUnstaged { package_id });
        self.set_alert_status(format!("Started {staged_count} staged file(s)"));
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Configuration updates carry optional per-setting overrides from UI and HTTP API"
    )]
    pub(crate) fn apply_config_update(
        &mut self,
        chunks_per_file: Option<std::num::NonZeroUsize>,
        mega_chunks_per_request: Option<std::num::NonZeroUsize>,
        concurrent_files: Option<std::num::NonZeroUsize>,
        force_overwrite: Option<bool>,
        cleanup_on_error: Option<bool>,
        duplicate_policy: Option<crate::config::DuplicatePolicy>,
        min_free_bytes: Option<u64>,
        max_download_bytes_per_sec: Option<crate::download::RateLimitOverride>,
        start_staged: Option<bool>,
        auto_extract: Option<bool>,
        delete_after_extract: Option<bool>,
    ) -> ConfigUpdateOutcome {
        let has_next_run_change = chunks_per_file.is_some()
            || mega_chunks_per_request.is_some()
            || concurrent_files.is_some();
        if let Some(value) = chunks_per_file {
            self.config.config.chunks_per_file = value;
        }
        if let Some(value) = mega_chunks_per_request {
            self.config.config.mega_chunks_per_request = value;
        }
        if let Some(value) = concurrent_files {
            self.config.config.concurrent_files = value;
        }
        if let Some(value) = duplicate_policy {
            self.config.config.duplicate_policy = value;
            self.config.config.force_overwrite = match value {
                crate::config::DuplicatePolicy::Overwrite => true,
                crate::config::DuplicatePolicy::Skip | crate::config::DuplicatePolicy::Rename => {
                    false
                }
            };
        }
        if let Some(value) = force_overwrite {
            self.config.config.force_overwrite = value;
            if value {
                self.config.config.duplicate_policy = crate::config::DuplicatePolicy::Overwrite;
            }
        }
        if let Some(value) = cleanup_on_error {
            self.config.config.cleanup_on_error = value;
        }
        if let Some(value) = min_free_bytes {
            self.config.config.min_free_bytes = value;
        }
        if let Some(value) = max_download_bytes_per_sec {
            self.config.config.max_download_bytes_per_sec = value.into_option();
        }
        if let Some(value) = start_staged {
            self.config.config.start_staged = value;
        }
        if let Some(value) = auto_extract {
            self.archive_config.auto_extract = value;
        }
        if let Some(value) = delete_after_extract {
            self.archive_config.delete_after_extract = value;
        }
        self.sync_effective_rate_limit();

        self.core_state
            .session_meta
            .config
            .clone_from(&self.config.config);
        self.persist_core_state_session();

        let persistence = if self.persist_config_path.is_some() {
            match self.persist_login_credentials_to_config() {
                Ok(()) => ConfigPersistence::SessionAndConfigFile,
                Err(error) => {
                    self.set_alert_status(format!(
                        "Configuration changed in memory but could not be saved: {error}"
                    ));
                    return ConfigUpdateOutcome::Rejected(ConfigUpdateRejection::ConfigFile(
                        error.to_string(),
                    ));
                }
            }
        } else {
            ConfigPersistence::SessionOnly
        };

        self.set_alert_status(if has_next_run_change {
            "Configuration saved; concurrency changes apply to the next download task".to_string()
        } else {
            "Configuration saved".to_string()
        });
        ConfigUpdateOutcome::Accepted {
            activation: ConfigActivation::NextRun,
            persistence,
        }
    }

    pub(crate) fn handle_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::AddUrls(urls) => {
                self.add_urls_and_report(urls, "API", false);
            }
            UiAction::AddLocalUrls(urls) => {
                self.add_urls_and_report(urls, "input", false);
            }
            UiAction::AddStagedUrls(urls) => {
                self.add_urls_and_report(urls, "staging", true);
            }
            UiAction::Login {
                email,
                password,
                mfa,
            } => {
                if self.login.set_credentials(email, password, mfa) {
                    self.begin_login();
                }
            }
            UiAction::TogglePause => {
                if self.paused {
                    self.resume_downloads();
                } else {
                    self.pause_downloads();
                }
            }
            UiAction::Start(super::QueueTarget::File(id)) => self.perform_start_file_action(&id),
            UiAction::Start(super::QueueTarget::Package(id)) => {
                self.perform_start_package_action(id);
            }
            UiAction::Delete(super::QueueTarget::File(id)) => self.perform_delete_file_action(&id),
            UiAction::Delete(super::QueueTarget::Package(id)) => {
                self.perform_delete_package_action(id);
            }
            UiAction::Retry(super::QueueTarget::File(id)) => self.perform_retry_file_action(&id),
            UiAction::Retry(super::QueueTarget::Package(id)) => {
                self.perform_retry_package_action(id);
            }
            UiAction::RetryUrl(url) => self.retry_source_url(url),
            UiAction::Reverify(super::QueueTarget::File(id)) => {
                self.perform_reverify_file_action(&id);
            }
            UiAction::Reverify(super::QueueTarget::Package(id)) => {
                self.perform_reverify_package_action(id);
            }
            UiAction::Reset(super::QueueTarget::File(id)) => self.perform_reset_file_action(&id),
            UiAction::Reset(super::QueueTarget::Package(id)) => {
                self.perform_reset_package_action(id);
            }
            UiAction::Move {
                target: super::QueueTarget::File(file_id),
                delta,
            } => {
                self.apply_core_event(CoreEvent::FileMoveRequested { file_id, delta });
            }
            UiAction::Move {
                target: super::QueueTarget::Package(package_id),
                delta,
            } => {
                self.apply_core_event(CoreEvent::PackageMoveRequested { package_id, delta });
            }
            UiAction::SetPackagePriority {
                package_id,
                priority,
            } => {
                self.apply_core_event(CoreEvent::PackagePriorityUpdated {
                    package_id,
                    priority,
                });
                self.set_alert_status(format!("Package priority set to {}", priority.label()));
            }
            UiAction::UpdateConfig {
                chunks_per_file,
                mega_chunks_per_request,
                concurrent_files,
                force_overwrite,
                cleanup_on_error,
                duplicate_policy,
                min_free_bytes,
                max_download_bytes_per_sec,
                start_staged,
                auto_extract,
                delete_after_extract,
            } => {
                let _ = self.apply_config_update(
                    chunks_per_file,
                    mega_chunks_per_request,
                    concurrent_files,
                    force_overwrite,
                    cleanup_on_error,
                    duplicate_policy,
                    min_free_bytes,
                    max_download_bytes_per_sec,
                    start_staged,
                    auto_extract,
                    delete_after_extract,
                );
            }
        }
    }

    fn add_urls_and_report(&mut self, urls: Vec<String>, source: &str, staged: bool) {
        let requested = urls.len();
        let mut added = 0;
        self.with_deferred_batch_updates(|app| {
            for url in urls {
                if !app.has_tracked_url(&url) {
                    added += 1;
                    if staged {
                        app.staged_urls.insert(url.clone());
                    }
                }
                app.submit_url(url);
            }
        });
        let duplicates = requested.saturating_sub(added);
        self.set_alert_status(format!(
            "Added {added} URL(s) from {source} ({duplicates} duplicate)"
        ));
    }

    pub(crate) fn maybe_dispatch_package_webhook(&mut self, package_id: PackageId) {
        let Some(package) = self.core_state.packages().get(&package_id) else {
            return;
        };
        let status = package.status();
        let (event_kind, status_label) = match status {
            crate::core::PackageStatus::Complete => {
                (crate::config::WebhookEventKind::PackageComplete, "complete")
            }
            crate::core::PackageStatus::Failed => {
                (crate::config::WebhookEventKind::PackageFailed, "failed")
            }
            crate::core::PackageStatus::Pending
            | crate::core::PackageStatus::Queued
            | crate::core::PackageStatus::Staged
            | crate::core::PackageStatus::Downloading
            | crate::core::PackageStatus::Partial => return,
        };
        if self.notified_package_outcomes.get(&package_id) == Some(&status) {
            return;
        }
        let should_auto_extract = {
            #[cfg(feature = "archives")]
            {
                status == crate::core::PackageStatus::Complete && self.archive_config.auto_extract
            }
            #[cfg(not(feature = "archives"))]
            {
                false
            }
        };
        let runner = self.webhook_runner.clone();
        if runner.is_none() && !should_auto_extract {
            return;
        }
        self.notified_package_outcomes.insert(package_id, status);

        let mut file_count = 0usize;
        let mut total_bytes = 0u64;
        let mut first_error = package.error.clone();
        let mut completed_paths = Vec::new();
        for file in self.core_state.package_files(&package_id) {
            file_count = file_count.saturating_add(1);
            total_bytes = total_bytes.saturating_add(file.size);
            if first_error.is_none()
                && let Some(msg) = file.lifecycle.failure_message()
            {
                first_error = Some(msg.to_string());
            }
            if should_auto_extract && let Some(rooted) = self.rooted_download_path(&file.path) {
                completed_paths.push(std::path::PathBuf::from(rooted));
            }
        }
        let output_dir = self
            .config
            .config
            .path
            .as_deref()
            .unwrap_or(".")
            .to_string();
        let package_name = package.display_name.clone();
        let webhook_event = runner
            .as_ref()
            .map(|_| crate::webhooks::PackageWebhookEvent {
                event: event_kind,
                package_id: package_id.to_string(),
                package_name: package_name.clone(),
                source_kind: "mega",
                output_dir: output_dir.clone(),
                status: status_label,
                file_count,
                total_bytes,
                error: first_error,
            });

        #[cfg(feature = "archives")]
        if should_auto_extract
            && !completed_paths.is_empty()
            && self.spawn_package_auto_extract(
                package_id,
                completed_paths,
                std::path::PathBuf::from(&output_dir),
                package_name,
                runner.clone(),
                webhook_event.clone(),
            )
        {
            return;
        }

        if let (Some(runner), Some(event)) = (runner, webhook_event) {
            runner.dispatch(event);
        }
    }

    #[cfg(feature = "archives")]
    fn spawn_package_auto_extract(
        &self,
        package_id: PackageId,
        completed_paths: Vec<std::path::PathBuf>,
        dest_root: std::path::PathBuf,
        package_name: String,
        runner: Option<std::sync::Arc<crate::webhooks::WebhookRunner>>,
        webhook_event: Option<crate::webhooks::PackageWebhookEvent>,
    ) -> bool {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        let archive_config = self.archive_config.clone();
        let passwords = std::sync::Arc::clone(&self.archive_passwords);
        let event_tx = self.event_tx.clone();
        handle.spawn(async move {
            let results = tokio::task::spawn_blocking(move || {
                crate::archive::extract_package_archives(
                    &completed_paths,
                    &dest_root,
                    &archive_config,
                    &passwords,
                )
            })
            .await;
            match results {
                Ok(outcomes) if !outcomes.is_empty() => {
                    let mut extracted = 0usize;
                    let mut failed = 0usize;
                    let mut first_error = None;
                    for (path, outcome) in outcomes {
                        match outcome {
                            Ok(summary) => {
                                extracted += 1;
                                log::info!(
                                    "Extracted {} ({}) -> {} ({} file(s), {} deleted)",
                                    path.display(),
                                    summary.format.as_str(),
                                    summary.destination.display(),
                                    summary.files_extracted,
                                    summary.volumes_deleted
                                );
                            }
                            Err(err) => {
                                failed += 1;
                                if first_error.is_none() {
                                    first_error = Some(err.to_string());
                                }
                                log::warn!("Auto-extract failed for {}: {err}", path.display());
                            }
                        }
                    }
                    let summary = if failed == 0 {
                        format!("extracted {extracted} archive(s) in {package_name}")
                    } else if let Some(err) = first_error {
                        format!(
                            "failed ({failed}/{total}): {err}",
                            total = extracted + failed
                        )
                    } else {
                        format!(
                            "extracted {extracted} archive(s), {failed} failed in {package_name}"
                        )
                    };
                    let _ = event_tx.send(super::DownloadEvent::PackageExtractOutcome {
                        package_id,
                        summary,
                    });
                }
                Ok(_) => {}
                Err(join_err) => {
                    log::warn!("Archive extraction task failed: {join_err}");
                }
            }
            if let (Some(runner), Some(event)) = (runner, webhook_event) {
                runner.dispatch(event);
            }
        });
        true
    }
}
