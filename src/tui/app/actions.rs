use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Instant;

use crate::{
    core::{CoreCommand, CoreEvent, FileId, FileLifecycle, PackageId},
    format_bytes,
};

use super::{
    App, ConfigActivation, ConfigPersistence, ConfigUpdateOutcome, ConfigUpdateRejection,
    ProgressDelta, QueuedFile, SessionAdapter, UiAction, VerificationTarget, VisibleFileContext,
};
use crate::tui::event::{DownloadAttemptId, VerificationOperationId};

const MAX_UI_ACTIONS_PER_TICK: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryTarget {
    Url(String),
    File(FileId),
}

fn reverify_target_for_core_file(file: &crate::core::FileState) -> Option<VerificationTarget> {
    match &file.lifecycle {
        FileLifecycle::Complete => Some(VerificationTarget::Completed),
        FileLifecycle::Verifying { .. } => None,
        FileLifecycle::Downloading => Some(VerificationTarget::Resume),
        FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Failed { .. } => {
            (file.progress.visible_completed_bytes > 0
                || file.progress.verified_existing_bytes > 0
                || file.progress.downloaded_network_bytes > 0)
                .then_some(VerificationTarget::Resume)
        }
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
        let attempt_id = self.bump_file_attempt_id(id);
        debug_assert_eq!(attempt_id.raw(), operation_id.raw());
        self.set_verifying(id.clone(), true);
        self.track_verification_run(id, Some(operation_id), Some(target), false);
        if was_downloading {
            self.apply_core_event(CoreEvent::FileCancelled {
                file_id: id.clone(),
            });
            self.reset_file_ui_rate(id);
            self.set_reverify_pending(id.clone(), true);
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
        self.visible_file_context(id)
            .filter(|context| context.status.is_error())
            .map(|_| RetryTarget::File(id.clone()))
    }

    pub(crate) fn track_shutdown_pending_file(&mut self, id: &FileId) {
        self.set_shutdown_pending(id.clone(), true);
    }

    pub(crate) fn resolve_shutdown_pending_file(&mut self, id: &FileId) {
        self.set_shutdown_pending(id, false);
    }

    fn clear_verification_state(&mut self, id: &FileId) {
        self.set_verifying(id, false);
        self.retire_inflight_verification(id);
        self.take_startup_resume_pending(id);
        self.take_reverify_pending(id);
    }

    fn retire_inflight_verification(&mut self, id: &FileId) {
        self.clear_verification_run(id);
    }

    fn verification_operation_matches(
        &self,
        id: &FileId,
        operation_id: VerificationOperationId,
    ) -> bool {
        self.verification_run(id)
            .is_some_and(|run| run.verification_inflight && run.operation_id == Some(operation_id))
    }

    pub(crate) fn forget_visible_file(&mut self, id: &FileId) {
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
        self.apply_core_command(CoreCommand::SubmitUrl { url });
    }

    fn retry_source_url(&mut self, url: &str) {
        self.deleted_url_tombstones.remove(url);
        self.ensure_session_for_pending_urls();
        let existing_id = self
            .overlay_files
            .iter()
            .find(|(_, row)| row.source_url() == Some(url))
            .map(|(id, _)| id.clone());
        if let Some(id) = existing_id {
            let mut file = self
                .overlay_files
                .shift_remove(&id)
                .expect("overlay row should still exist")
                .file()
                .clone();
            file.name = url.to_string();
            file.status = super::FileStatus::Queued;
            file.downloaded = 0;
            file.size = 0;
            self.upsert_overlay_file(file, Some(url.to_string()));
        } else {
            self.queue_url_placeholder(url.to_string());
        }
        self.apply_core_command(CoreCommand::SubmitUrl {
            url: url.to_string(),
        });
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
        if self.paused {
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
        self.status = "Paused".to_string();
    }

    pub fn resume_downloads(&mut self) {
        if !self.paused {
            return;
        }
        self.set_paused(false);
        self.status = "Resuming downloads...".to_string();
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
        self.queued_file_effects.shift_remove(id.as_str());
        for file_ids in self.queued_file_effects.values_mut() {
            file_ids.retain(|file_id| file_id != id);
        }
        self.queued_file_effects
            .retain(|_, file_ids| !file_ids.is_empty());
    }

    fn reset_is_waiting_for_new_attempt(&self, id: &FileId) -> bool {
        self.is_reset_pending(id)
    }

    pub(super) fn current_attempt_id(&self, id: &FileId) -> DownloadAttemptId {
        self.attempt_id(id)
            .copied()
            .unwrap_or(DownloadAttemptId::new(0))
    }

    fn bump_file_attempt_id(&mut self, id: &FileId) -> DownloadAttemptId {
        let next = DownloadAttemptId::new(self.current_attempt_id(id).raw().saturating_add(1));
        self.set_attempt_id(id.clone(), next);
        next
    }

    fn event_matches_current_attempt(&self, id: &FileId, attempt_id: DownloadAttemptId) -> bool {
        self.current_attempt_id(id) == attempt_id
    }

    pub(crate) fn accepts_current_attempt_update(
        &self,
        id: &FileId,
        attempt_id: DownloadAttemptId,
    ) -> bool {
        self.event_matches_current_attempt(id, attempt_id)
            && !self.reset_is_waiting_for_new_attempt(id)
            && self
                .core_state
                .files()
                .get(id)
                .is_some_and(|file| file.lifecycle.accepts_download_attempt_update())
    }

    fn is_session_url(&self, url: &str) -> bool {
        self.core_state
            .urls()
            .keys()
            .any(|tracked_url| tracked_url == url)
    }

    fn handle_session_url_error(&mut self, url: &str, error: &str) {
        if self.deleted_url_tombstones.contains(url) {
            log::info!("Ignoring URL error for deleted submission: {url}");
            return;
        }
        self.apply_core_event(CoreEvent::UrlFailed {
            url: url.to_string(),
            message: error.to_string(),
        });
        let _ = self
            .overlay_files
            .shift_remove(&FileId::from(url))
            .map(|row| row.file().clone());
        self.sync_visible_files();
        self.show_url_error(url, error);
    }

    pub(crate) fn handle_file_error_event(
        &mut self,
        id: FileId,
        error: String,
        attempt_id: DownloadAttemptId,
    ) {
        log::error!("Download error: {id}: {error}");
        if !self.accepts_current_attempt_update(&id, attempt_id) {
            log::info!("Ignoring stale download error after retry/reset: {id}");
            return;
        }
        self.set_verifying(&id, false);
        self.retire_inflight_verification(&id);
        self.take_cancellation_token(&id);
        self.resolve_shutdown_pending_file(&id);
        self.apply_core_event(CoreEvent::FileFailed {
            file_id: id.clone(),
            message: error,
        });
        self.update_download_status_message();
    }

    pub(crate) fn handle_scope_error_event(
        &mut self,
        scope: super::super::event::ErrorScope,
        error: String,
    ) {
        use super::super::event::ErrorScope;

        log::error!("Download error: {scope}: {error}");
        match scope {
            ErrorScope::Setup => {
                self.show_ui_error_only("setup", &error);
            }
            ErrorScope::DownloadTask => {
                self.show_ui_error_only("download task", &error);
            }
            ErrorScope::SourceUrl(url) => {
                let scope_id = FileId::from(url.as_str());
                self.clear_verification_state(&scope_id);
                if self.is_session_url(&url)
                    || url.starts_with("http://")
                    || url.starts_with("https://")
                {
                    self.handle_session_url_error(&url, &error);
                } else if self.overlay_files.contains_key(url.as_str()) {
                    self.show_ui_error_only(&url, &error);
                } else {
                    log::info!("Ignoring error for untracked scope: {url}");
                }
            }
            ErrorScope::File(file_id) => {
                if self.core_state.files().contains_key(&file_id)
                    && self.verification_is_inflight(&file_id)
                {
                    self.clear_verification_state(&file_id);
                    self.apply_core_event(CoreEvent::FileFailed {
                        file_id: file_id.clone(),
                        message: error,
                    });
                    self.refresh_visible_core_file(&file_id);
                    self.recompute_totals();
                    return;
                }
                self.clear_verification_state(&file_id);
                if self.overlay_files.contains_key(&file_id) {
                    self.show_ui_error_only(file_id.as_str(), &error);
                } else {
                    log::info!("Ignoring error for untracked scope: {file_id}");
                }
            }
        }
        self.recompute_totals();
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
            .clone()
            .unwrap_or_else(|| file.origin.source_url.clone());
        let package_key = crate::core::PackageKey::new(package_display_name.clone());
        let existing_package = self.core_state.package_for_key(&package_key);
        let package_id = file
            .origin
            .package_id
            .or_else(|| existing_package.map(|package| package.id))
            .unwrap_or_else(|| PackageId::for_package_key(&package_key));
        if file.origin.submitted_url != file.origin.source_url {
            self.core_state.remove_url(&file.origin.submitted_url);
            let submitted_id = FileId::from(file.origin.submitted_url.as_str());
            self.forget_visible_file(&submitted_id);
        }
        self.ensure_core_file_in_package(
            &file.id,
            &package_id.to_string(),
            &package_display_name,
            &file.origin.source_url,
            &file.path,
            file.size,
            file.accounting,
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
        if !self
            .core_state
            .urls()
            .keys()
            .any(|url| url == &file.origin.source_url || url == &file.origin.submitted_url)
        {
            return;
        }
        if !self.register_queued_file(&file) {
            return;
        }
        self.update_download_status_message();
    }

    fn handle_session_url_fetched(&mut self, url: &str) {
        if self.deleted_url_tombstones.contains(url) {
            log::info!("Ignoring URL resolution for deleted submission: {url}");
            return;
        }
        let url_id = FileId::from(url);
        self.forget_visible_file(&url_id);
        self.sync_visible_files();
        self.apply_core_event(CoreEvent::UrlResolved {
            url: url.to_string(),
        });
        self.recompute_totals();
    }

    pub(crate) fn handle_url_resolved_event(&mut self, url: String) {
        self.handle_session_url_fetched(&url);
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
        self.set_verifying(&id, false);
        self.retire_inflight_verification(&id);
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
        self.set_verifying(id.clone(), true);
        self.track_verification_run(
            &id,
            Some(VerificationOperationId::new(attempt_id.raw())),
            Some(VerificationTarget::Resume),
            true,
        );
        self.apply_core_event(CoreEvent::FileVerificationStarted {
            file_id: id.clone(),
        });
        self.refresh_visible_core_file(&id);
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
            self.set_verifying(&id, false);
            self.retire_inflight_verification(&id);
        }
        self.apply_core_progress_event(CoreEvent::FileProgress {
            file_id: id.clone(),
            total_bytes_delta: delta.total_bytes_delta(),
            network_bytes_delta: delta.network_bytes_delta,
        });
        self.refresh_visible_progress_file(&id, Instant::now(), selected_row);
    }

    pub(crate) fn handle_verification_progress_event_with_operation(
        &mut self,
        id: FileId,
        operation_id: Option<VerificationOperationId>,
        bytes_delta: u64,
    ) {
        if operation_id
            .is_some_and(|operation_id| !self.verification_operation_matches(&id, operation_id))
        {
            log::info!("Ignoring stale verification progress operation for {id}");
            return;
        }
        if !self.is_verifying(&id) {
            log::info!("Ignoring verification progress for non-verifying file: {id}");
            return;
        }
        if !self.verification_is_inflight(&id) {
            log::info!("Ignoring verification progress for skipped file: {id}");
            return;
        }
        if self
            .verification_run(&id)
            .is_none_or(|run| run.target.is_none())
        {
            log::info!("Ignoring verification progress without target: {id}");
            return;
        }
        if !self.core_state.files().contains_key(&id) {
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
        self.refresh_visible_progress_file(&id, Instant::now(), selected_row);
    }

    #[cfg(test)]
    pub(crate) fn handle_verification_progress_event(&mut self, id: FileId, bytes_delta: u64) {
        self.handle_verification_progress_event_with_operation(id, None, bytes_delta);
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
            reused_chunks: chunks,
        });
        self.refresh_visible_core_file(&id);
        log::info!(
            "Reusing {chunks} verified chunk(s) for {id} ({})",
            format_bytes(bytes)
        );
        self.set_resume_reuse_status(&id, chunks, bytes);
    }

    pub(crate) fn handle_resume_reverified_event_with_operation(
        &mut self,
        id: FileId,
        operation_id: Option<VerificationOperationId>,
        chunks: usize,
        bytes: u64,
    ) {
        if operation_id
            .is_some_and(|operation_id| !self.verification_operation_matches(&id, operation_id))
        {
            log::info!("Ignoring stale resume reverify operation for {id}");
            return;
        }
        if self.reset_is_waiting_for_new_attempt(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale resume reverify for {id}");
            return;
        }
        if !self.core_state.files().contains_key(&id) {
            log::info!("Ignoring resume reverify for untracked file: {id}");
            return;
        }
        self.resolve_shutdown_pending_file(&id);
        self.set_reset_pending(&id, false);
        self.apply_core_event(CoreEvent::FileResumeReverified {
            file_id: id.clone(),
            verified_bytes: bytes,
            verified_chunks: chunks,
        });
        self.retire_inflight_verification(&id);
        if !self.is_reverify_pending(&id) {
            self.set_verifying(&id, false);
        }
        self.refresh_visible_core_file(&id);
        log::info!(
            "Reverified {chunks} chunk(s) for {id} ({})",
            format_bytes(bytes)
        );
        self.set_resume_reuse_status(&id, chunks, bytes);
    }

    #[cfg(test)]
    pub(crate) fn handle_resume_reverified_event(&mut self, id: FileId, chunks: usize, bytes: u64) {
        self.handle_resume_reverified_event_with_operation(id, None, chunks, bytes);
    }

    pub(crate) fn handle_completed_file_verified_event_with_operation(
        &mut self,
        id: FileId,
        operation_id: Option<VerificationOperationId>,
        bytes: u64,
    ) {
        if operation_id
            .is_some_and(|operation_id| !self.verification_operation_matches(&id, operation_id))
        {
            log::info!("Ignoring stale completed-file verification operation for {id}");
            return;
        }
        if self.reset_is_waiting_for_new_attempt(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale completed-file verification for {id}");
            return;
        }
        self.set_verifying(&id, false);
        self.retire_inflight_verification(&id);
        self.resolve_shutdown_pending_file(&id);
        if !self.core_state.files().contains_key(&id) {
            log::info!("Ignoring completed-file verification for untracked file: {id}");
            return;
        }
        let was_complete = self
            .core_state
            .files()
            .get(&id)
            .is_some_and(|file| file.lifecycle.is_complete());
        self.apply_core_event(CoreEvent::FileResumeReverified {
            file_id: id.clone(),
            verified_bytes: bytes,
            verified_chunks: 0,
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

    #[cfg(test)]
    pub(crate) fn handle_completed_file_verified_event(&mut self, id: FileId, bytes: u64) {
        self.handle_completed_file_verified_event_with_operation(id, None, bytes);
    }

    pub(crate) fn handle_verification_skipped_event(&mut self, id: FileId, completed: bool) {
        if self.reset_is_waiting_for_new_attempt(&id) || !self.verification_is_inflight(&id) {
            log::info!("Ignoring stale verification skip for {id}");
            return;
        }
        self.resolve_shutdown_pending_file(&id);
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
        if !self.core_state.files().contains_key(&id) {
            return;
        }
        let display_name = self
            .core_state
            .files()
            .get(&id)
            .map_or_else(|| id.to_string(), |file| file.path.clone());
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
        self.set_verifying(&id, false);
        self.retire_inflight_verification(&id);
        self.take_cancellation_token(&id);
        self.resolve_shutdown_pending_file(&id);
        self.apply_core_event(CoreEvent::FileCompleted {
            file_id: id.clone(),
        });
        self.reset_file_ui_rate(&id);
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
        self.resolve_shutdown_pending_file(&id);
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
                self.visible_file_context(id)
                    .map(|context| context.artifact_path)
            })
            .flatten();
        self.cancel_file_token(id);
        self.cancel_pending_request(id);
        self.resolve_shutdown_pending_file(id);
        let _ = self.bump_file_attempt_id(id);
        self.set_reset_pending(id, false);
        self.clear_verification_state(id);

        if !is_core_backed && self.is_session_url(id.as_str()) {
            self.deleted_url_tombstones.insert(id.to_string());
            let mutation = self.mutate_session_and_save(|session| {
                SessionAdapter::remove_url(session, id.as_str())
            });
            if let Some(Err(error)) = mutation {
                self.set_alert_status(format!("Cannot update session after removing URL: {error}"));
            }
            self.core_state.remove_url(id.as_str());
        } else if !is_core_backed && is_url_overlay {
            self.deleted_url_tombstones.insert(id.to_string());
        }
        if is_core_backed {
            self.apply_core_command(CoreCommand::DeleteFile {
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
            let mutation = self.mutate_session_and_save(|session| {
                SessionAdapter::remove_file(session, id.as_str())
            });
            if let Some(Err(error)) = mutation {
                self.set_alert_status(format!(
                    "Cannot update session after removing file: {error}"
                ));
            }
            self.recompute_totals();
        }
    }

    pub(crate) fn perform_delete_package_action(&mut self, package_id: PackageId) {
        let file_contexts: Vec<_> = self
            .core_state
            .package_files(&package_id)
            .map(|file| {
                let file_id = file.id.clone();
                let source_url = file.source_url.clone();
                (file_id, source_url)
            })
            .collect();

        let source_urls: std::collections::HashSet<_> = file_contexts
            .iter()
            .map(|(_, source_url)| source_url.clone())
            .collect();

        for (file_id, _) in &file_contexts {
            self.cancel_file_token(file_id);
            self.cancel_pending_request(file_id);
            self.resolve_shutdown_pending_file(file_id);
            let _ = self.bump_file_attempt_id(file_id);
            self.set_reset_pending(file_id, false);
            self.clear_verification_state(file_id);
        }
        self.apply_core_command(CoreCommand::DeletePackage { package_id });
        for source_url in source_urls {
            if !self.core_state.urls().contains_key(&source_url) {
                self.deleted_url_tombstones.insert(source_url.clone());
            }
            let source_id = FileId::from(source_url.as_str());
            self.forget_visible_file(&source_id);
        }
    }

    pub(crate) fn perform_retry_file_action(&mut self, id: &FileId) {
        if let Some(RetryTarget::Url(url)) = self.retry_target(id) {
            self.retry_source_url(&url);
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
        self.apply_core_command(CoreCommand::RetryFile {
            file_id: id.clone(),
        });
        if has_source_url {
            self.reset_file_ui_rate(id);
        } else {
            self.status = format!("Retry unavailable for {id}");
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
            let retryable = core_failed
                || self
                    .visible_file_context(&file_id)
                    .is_some_and(|context| context.status.is_error());
            if retryable {
                self.perform_retry_file_action(&file_id);
                retried_file = true;
            }
        }

        if !retried_file && package_failed {
            if source_urls.is_empty()
                && self
                    .core_state
                    .urls()
                    .keys()
                    .any(|url| url == package_key.as_str())
            {
                source_urls.insert(package_key.to_string());
            }
            let _ = self.mutate_session_and_save(|session| {
                session.packages.retain(|package| package.id != package_id);
            });
            self.apply_core_command(CoreCommand::DeletePackage { package_id });
            for source_url in source_urls {
                self.retry_source_url(&source_url);
            }
            self.sync_visible_files();
            self.recompute_totals();
        }
    }

    pub(crate) fn perform_reverify_file_action(&mut self, id: &FileId) {
        let Some(context) = self.visible_file_context(id) else {
            return;
        };
        let Some(source_url) = self.ensure_core_file_from_context(&context) else {
            self.status = "Reverify unavailable for selected file".to_string();
            if !self.core_state.files().contains_key(id) {
                self.show_overlay_error(id, id.as_str(), "Reverify unavailable for this file");
            }
            self.recompute_totals();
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
            self.status = "Reverify unavailable for selected file".to_string();
            self.recompute_totals();
            return;
        };

        let next_attempt_id =
            DownloadAttemptId::new(self.current_attempt_id(id).raw().saturating_add(1));
        let operation_id = VerificationOperationId::new(next_attempt_id.raw());
        let request = if target == VerificationTarget::Completed {
            crate::tui::event::DownloadRequest::VerifyCompletedFileIdsWithOperations {
                source_url,
                file_ids: vec![id.clone()],
                operation_ids: std::iter::once((id.clone(), operation_id)).collect(),
            }
        } else {
            crate::tui::event::DownloadRequest::ReverifyFileIdsWithOperations {
                source_url,
                file_ids: vec![id.clone()],
                operation_ids: std::iter::once((id.clone(), operation_id)).collect(),
            }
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

    #[expect(
        clippy::option_if_let_else,
        clippy::too_many_lines,
        reason = "Keeps the package verification decision and dispatch in one action"
    )]
    pub(crate) fn perform_reverify_package_action(&mut self, package_id: PackageId) {
        type VerificationGroup = (
            String,
            Vec<FileId>,
            HashMap<FileId, VerificationOperationId>,
            Vec<(FileId, VerificationTarget, VerificationOperationId, bool)>,
        );
        let mut skipped_stale_files = Vec::new();
        let files = self
            .core_state
            .package_files(&package_id)
            .filter_map(|file| {
                if let Some(target) = reverify_target_for_core_file(file) {
                    Some((
                        file.id.clone(),
                        file.source_url.clone(),
                        file.lifecycle.clone(),
                        target,
                    ))
                } else {
                    skipped_stale_files.push(file.id.clone());
                    None
                }
            })
            .collect::<Vec<_>>();

        let mut request_keys: Vec<(&str, VerificationTarget)> = Vec::new();
        for (_, source_url, _, target) in &files {
            if !request_keys.iter().any(|(queued_url, queued_target)| {
                *queued_url == source_url && *queued_target == *target
            }) {
                request_keys.push((source_url.as_str(), *target));
            }
        }
        let verification_request_count = request_keys.len();
        let cancellation_sync_count = files
            .iter()
            .filter(|(_, _, lifecycle, _)| lifecycle.is_downloading())
            .count();
        let required_queue_slots =
            verification_request_count.saturating_add(cancellation_sync_count);
        if self.url_tx.is_closed() || self.url_tx.capacity() < required_queue_slots {
            self.status = if self.url_tx.is_closed() {
                "Verification unavailable: download worker is stopped".to_string()
            } else {
                "Verification is waiting: request queue is full".to_string()
            };
            return;
        }

        for file_id in skipped_stale_files {
            self.clear_verification_state(&file_id);
            self.refresh_visible_core_file(&file_id);
        }

        let mut grouped_resume: Vec<VerificationGroup> = Vec::new();
        let mut grouped_completed: Vec<VerificationGroup> = Vec::new();

        for (file_id, source_url, lifecycle, target) in files {
            let operation_id = VerificationOperationId::new(
                self.current_attempt_id(&file_id).raw().saturating_add(1),
            );
            let is_downloading = lifecycle.is_downloading();

            let grouped = if target == VerificationTarget::Completed {
                &mut grouped_completed
            } else {
                &mut grouped_resume
            };
            if let Some((_, file_ids, operation_ids, members)) = grouped
                .iter_mut()
                .find(|(group_source_url, _, _, _)| group_source_url == &source_url)
            {
                file_ids.push(file_id.clone());
                operation_ids.insert(file_id.clone(), operation_id);
                members.push((file_id, target, operation_id, is_downloading));
            } else {
                grouped.push((
                    source_url,
                    vec![file_id.clone()],
                    std::iter::once((file_id.clone(), operation_id)).collect(),
                    vec![(file_id, target, operation_id, is_downloading)],
                ));
            }
        }

        let file_count = grouped_resume
            .iter()
            .chain(grouped_completed.iter())
            .map(|(_, file_ids, _, _)| file_ids.len())
            .sum::<usize>();
        if file_count == 0 {
            self.status = "No package file(s) have resume data to verify".to_string();
            return;
        }
        for (source_url, file_ids, operation_ids, members) in grouped_resume {
            let outcome = self.try_dispatch_request(
                crate::tui::event::DownloadRequest::ReverifyFileIdsWithOperations {
                    source_url,
                    file_ids,
                    operation_ids,
                },
            );
            if !outcome.is_accepted() {
                self.report_request_dispatch_failure(&outcome, "Verification");
                return;
            }
            for (file_id, target, operation_id, is_downloading) in members {
                self.begin_explicit_reverification(&file_id, target, operation_id, is_downloading);
            }
        }
        for (source_url, file_ids, operation_ids, members) in grouped_completed {
            let outcome = self.try_dispatch_request(
                crate::tui::event::DownloadRequest::VerifyCompletedFileIdsWithOperations {
                    source_url,
                    file_ids,
                    operation_ids,
                },
            );
            if !outcome.is_accepted() {
                self.report_request_dispatch_failure(&outcome, "Verification");
                return;
            }
            for (file_id, target, operation_id, is_downloading) in members {
                self.begin_explicit_reverification(&file_id, target, operation_id, is_downloading);
            }
        }
        self.status = format!("Verifying {file_count} package file(s), 4 at a time...");
    }

    pub(crate) fn perform_reset_file_action(&mut self, id: &FileId) {
        let Some(context) = self.visible_file_context(id) else {
            return;
        };
        if self.ensure_core_file_from_context(&context).is_none() {
            if !self.core_state.files().contains_key(id) {
                self.show_overlay_error(id, id.as_str(), "Reset unavailable for this file");
            }
            self.status = "Reset unavailable for selected file".to_string();
            self.recompute_totals();
            return;
        }

        self.cancel_file_token(id);
        self.bump_file_attempt_id(id);
        self.set_reset_pending(id.clone(), true);
        self.clear_verification_state(id);

        self.apply_core_command(CoreCommand::ResetFile {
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

    pub(crate) fn perform_move_package_action(&mut self, package_id: PackageId, delta: isize) {
        self.apply_core_command(CoreCommand::MovePackage { package_id, delta });
    }

    pub(crate) fn perform_move_file_action(&mut self, file_id: FileId, delta: isize) {
        self.apply_core_command(CoreCommand::MoveFile { file_id, delta });
    }

    pub(crate) fn apply_config_update(
        &mut self,
        chunks_per_file: Option<usize>,
        mega_chunks_per_request: Option<usize>,
        concurrent_files: Option<usize>,
        force_overwrite: Option<bool>,
        cleanup_on_error: Option<bool>,
    ) -> ConfigUpdateOutcome {
        if let Some(value) = chunks_per_file {
            self.config.config.chunks_per_file = std::num::NonZeroUsize::new(value.max(1))
                .expect("configuration limits are clamped to positive values");
        }
        if let Some(value) = mega_chunks_per_request {
            self.config.config.mega_chunks_per_request = std::num::NonZeroUsize::new(value.max(1))
                .expect("configuration limits are clamped to positive values");
        }
        if let Some(value) = concurrent_files {
            self.config.config.concurrent_files = std::num::NonZeroUsize::new(value.max(1))
                .expect("configuration limits are clamped to positive values");
        }
        if let Some(value) = force_overwrite {
            self.config.config.force_overwrite = value;
        }
        if let Some(value) = cleanup_on_error {
            self.config.config.cleanup_on_error = value;
        }

        let config = self.config.config.clone();
        self.core_state.session_meta.config = config.clone();
        if self.has_active_session() {
            let _ = self.mutate_session_and_save(|session| session.config = config.clone());
        }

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

        self.set_alert_status(
            "Configuration saved; applies to the next download task (current downloads unchanged)"
                .to_string(),
        );
        ConfigUpdateOutcome::Accepted {
            activation: ConfigActivation::NextRun,
            persistence,
        }
    }

    pub(crate) fn handle_ui_action(&mut self, action: UiAction) {
        match action {
            UiAction::AddUrls(urls) => {
                self.add_urls_and_report(urls, "API");
            }
            UiAction::AddLocalUrls(urls) => {
                self.add_urls_and_report(urls, "input");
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
            UiAction::DeleteFile(id) => self.perform_delete_file_action(&id),
            UiAction::DeletePackage(id) => self.perform_delete_package_action(id),
            UiAction::RetryFile(id) => self.perform_retry_file_action(&id),
            UiAction::RetryUrl(url) => self.retry_source_url(&url),
            UiAction::RetryPackage(id) => self.perform_retry_package_action(id),
            UiAction::ReverifyFile(id) => self.perform_reverify_file_action(&id),
            UiAction::ReverifyPackage(id) => self.perform_reverify_package_action(id),
            UiAction::ResetFile(id) => self.perform_reset_file_action(&id),
            UiAction::ResetPackage(id) => self.perform_reset_package_action(id),
            UiAction::MoveFile { file_id, delta } => self.perform_move_file_action(file_id, delta),
            UiAction::MovePackage { package_id, delta } => {
                self.perform_move_package_action(package_id, delta);
            }
            UiAction::UpdateConfig {
                chunks_per_file,
                mega_chunks_per_request,
                concurrent_files,
                force_overwrite,
                cleanup_on_error,
            } => {
                let _ = self.apply_config_update(
                    chunks_per_file,
                    mega_chunks_per_request,
                    concurrent_files,
                    force_overwrite,
                    cleanup_on_error,
                );
            }
        }
    }

    fn add_urls_and_report(&mut self, urls: Vec<String>, source: &str) {
        let requested = urls.len();
        let mut added = 0;
        self.with_deferred_batch_updates(|app| {
            for url in urls {
                if !app.has_tracked_url(&url) {
                    added += 1;
                }
                app.submit_url(url);
            }
        });
        let duplicates = requested.saturating_sub(added);
        self.set_alert_status(format!(
            "Added {added} URL(s) from {source} ({duplicates} duplicate)"
        ));
    }
}
