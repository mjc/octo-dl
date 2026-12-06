use std::path::Path;
use std::time::Instant;

use indexmap::IndexMap;

use crate::core::reducer::{reduce_without_session_persist, should_persist_session};
use crate::core::{
    CoreEffect, CoreEffects, CoreEvent, FileAccounting, FileId, FileLifecycle, FileState,
    PackageId, ResolvedFile, ResolvedPackage, RestartSnapshot, SavedCredentials,
    SessionCompletionFacts, SessionRunStatus, SessionSnapshot, build_restart_snapshot, reduce,
    snapshot_from_state, validate_snapshot, visible_completed_bytes_for_display,
};

const fn session_is_empty(session: &SessionSnapshot) -> bool {
    session.urls.is_empty() && session.packages.is_empty()
}

fn sync_snapshot_for_shutdown(session: &mut SessionSnapshot) -> Result<(), String> {
    session.prune_empty_packages();
    if !session_is_empty(session) {
        validate_snapshot(session).map_err(|error| error.to_string())?;
    }

    let has_pending_urls = session.urls.iter().any(|tracked_url| {
        tracked_url.error.is_some() || session.url_has_remaining_work(&tracked_url.url)
    });
    let has_files = session.iter_files().next().is_some();
    if !has_files && !has_pending_urls {
        session.status = SessionRunStatus::InProgress;
    } else if SessionCompletionFacts::from_parts(
        session
            .iter_files()
            .map(|file| (file.source_url.as_str(), file.lifecycle.is_complete())),
        session
            .urls
            .iter()
            .map(|tracked_url| (tracked_url.url.as_str(), tracked_url.error.is_some())),
    )
    .is_complete()
        && !has_pending_urls
    {
        session.status = SessionRunStatus::Completed;
    } else {
        log::info!("Marking session as paused for later resume");
        session.status = SessionRunStatus::Paused;
    }
    Ok(())
}
use crate::tui::visible;

#[cfg(test)]
use super::FileEntry;
use super::persistence::SessionPersistenceError;
use super::{App, FileStatus, TransientRow};
#[cfg(test)]
use crate::core::state_from_snapshot;
use crate::tui::event::DownloadRequest;

#[derive(Clone, Copy)]
pub enum VisibleFileStatusRef<'a> {
    Queued,
    Staged,
    Downloading,
    Complete,
    Error(&'a str),
}

#[derive(Clone, Copy)]
pub enum VisibleFileRef<'a> {
    Core(&'a FileState),
    Overlay(&'a TransientRow),
}

impl<'a> VisibleFileRef<'a> {
    pub(crate) const fn id(&self) -> &'a FileId {
        match self {
            Self::Core(file) => &file.id,
            Self::Overlay(row) => &row.file().id,
        }
    }

    pub(crate) fn name(&self) -> &'a str {
        match self {
            Self::Core(file) => &file.path,
            Self::Overlay(row) => &row.file().name,
        }
    }

    pub(crate) const fn size(&self) -> u64 {
        match self {
            Self::Core(file) => file.size,
            Self::Overlay(row) => row.file().size,
        }
    }

    pub(crate) fn downloaded(&self) -> u64 {
        match self {
            Self::Core(file) => match &file.lifecycle {
                FileLifecycle::Complete => file.size,
                _ => visible_completed_bytes_for_display(file),
            },
            Self::Overlay(row) => row.file().downloaded,
        }
    }

    pub(crate) fn network_downloaded(&self) -> u64 {
        match self {
            Self::Core(file) => App::core_file_network_downloaded(file),
            Self::Overlay(row) => row.file().downloaded,
        }
    }

    pub(crate) fn status_ref(&self) -> VisibleFileStatusRef<'a> {
        match self {
            Self::Core(file) => match &file.lifecycle {
                FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Verifying(_) => {
                    VisibleFileStatusRef::Queued
                }
                FileLifecycle::Staged => VisibleFileStatusRef::Staged,
                FileLifecycle::Downloading => VisibleFileStatusRef::Downloading,
                FileLifecycle::Complete => VisibleFileStatusRef::Complete,
                FileLifecycle::Failed { message } => VisibleFileStatusRef::Error(message),
            },
            Self::Overlay(row) => match &row.file().status {
                FileStatus::Queued => VisibleFileStatusRef::Queued,
                FileStatus::Downloading => VisibleFileStatusRef::Downloading,
                FileStatus::Complete => VisibleFileStatusRef::Complete,
                FileStatus::Error(message) => VisibleFileStatusRef::Error(message),
            },
        }
    }

    pub(crate) const fn is_downloading(&self) -> bool {
        match self {
            Self::Core(file) => file.lifecycle.is_downloading(),
            Self::Overlay(row) => row.file().status.is_downloading(),
        }
    }

    pub(crate) const fn is_queued(&self) -> bool {
        match self {
            Self::Core(file) => match file.lifecycle {
                FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Verifying(_) => {
                    true
                }
                FileLifecycle::Staged
                | FileLifecycle::Downloading
                | FileLifecycle::Complete
                | FileLifecycle::Failed { .. } => false,
            },
            Self::Overlay(row) => match row.file().status {
                FileStatus::Queued => true,
                FileStatus::Downloading | FileStatus::Complete | FileStatus::Error(_) => false,
            },
        }
    }

    pub(crate) const fn is_staged(&self) -> bool {
        match self {
            Self::Core(file) => file.lifecycle.is_staged(),
            Self::Overlay(_) => false,
        }
    }

    pub(crate) const fn is_error(&self) -> bool {
        match self {
            Self::Core(file) => match file.lifecycle {
                FileLifecycle::Failed { .. } => true,
                FileLifecycle::Planned
                | FileLifecycle::Queued
                | FileLifecycle::Staged
                | FileLifecycle::Downloading
                | FileLifecycle::Verifying(_)
                | FileLifecycle::Complete => false,
            },
            Self::Overlay(row) => row.file().status.is_error(),
        }
    }

    pub(crate) fn error_message(&self) -> Option<&'a str> {
        match self {
            Self::Core(file) => file.lifecycle.failure_message(),
            Self::Overlay(row) => match &row.file().status {
                FileStatus::Error(message) => Some(message.as_str()),
                FileStatus::Queued | FileStatus::Downloading | FileStatus::Complete => None,
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> FileStatus {
        match self {
            Self::Core(file) => match &file.lifecycle {
                FileLifecycle::Planned
                | FileLifecycle::Queued
                | FileLifecycle::Staged
                | FileLifecycle::Verifying(_) => FileStatus::Queued,
                FileLifecycle::Downloading => FileStatus::Downloading,
                FileLifecycle::Complete => FileStatus::Complete,
                FileLifecycle::Failed { message } => FileStatus::Error(message.clone()),
            },
            Self::Overlay(row) => row.file().status.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn to_entry(self) -> FileEntry {
        match self {
            Self::Core(file) => FileEntry {
                id: file.id.clone(),
                name: file.path.clone(),
                size: file.size,
                downloaded: self.downloaded(),
                status: self.status(),
            },
            Self::Overlay(row) => row.file().clone(),
        }
    }
}

const fn core_event_requires_visible_sync(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::FileProgress { .. } | CoreEvent::FileReuseDetected { .. } => false,
        CoreEvent::UrlSubmitted { .. }
        | CoreEvent::UrlResolved { .. }
        | CoreEvent::UrlFailed { .. }
        | CoreEvent::PackageResolved { .. }
        | CoreEvent::FileQueued { .. }
        | CoreEvent::FileStaged { .. }
        | CoreEvent::FileUnstaged { .. }
        | CoreEvent::PackageUnstaged { .. }
        | CoreEvent::FileStarted { .. }
        | CoreEvent::FileResumeStarted { .. }
        | CoreEvent::FileVerificationStarted { .. }
        | CoreEvent::FileVerificationProgress { .. }
        | CoreEvent::FileVerificationCompleted { .. }
        | CoreEvent::FileResumeReverified { .. }
        | CoreEvent::FileCompleted { .. }
        | CoreEvent::FileFailed { .. }
        | CoreEvent::FileCancelled { .. }
        | CoreEvent::FileDeleted { .. }
        | CoreEvent::PackageDeleted { .. }
        | CoreEvent::FileRetryRequested { .. }
        | CoreEvent::FileResetRequested { .. }
        | CoreEvent::PackageMoveRequested { .. }
        | CoreEvent::PackagePriorityUpdated { .. }
        | CoreEvent::FileMoveRequested { .. }
        | CoreEvent::RestartReconciled { .. } => true,
    }
}

const fn core_event_requires_pending_sync(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::PackageResolved { .. }
        | CoreEvent::FileQueued { .. }
        | CoreEvent::FileStaged { .. }
        | CoreEvent::FileUnstaged { .. }
        | CoreEvent::PackageUnstaged { .. }
        | CoreEvent::FileCancelled { .. }
        | CoreEvent::FileDeleted { .. }
        | CoreEvent::PackageDeleted { .. }
        | CoreEvent::FileRetryRequested { .. }
        | CoreEvent::FileResetRequested { .. }
        | CoreEvent::PackageMoveRequested { .. }
        | CoreEvent::PackagePriorityUpdated { .. }
        | CoreEvent::FileMoveRequested { .. }
        | CoreEvent::RestartReconciled { .. } => true,
        CoreEvent::UrlSubmitted { .. }
        | CoreEvent::UrlResolved { .. }
        | CoreEvent::UrlFailed { .. }
        | CoreEvent::FileStarted { .. }
        | CoreEvent::FileResumeStarted { .. }
        | CoreEvent::FileProgress { .. }
        | CoreEvent::FileVerificationStarted { .. }
        | CoreEvent::FileVerificationProgress { .. }
        | CoreEvent::FileVerificationCompleted { .. }
        | CoreEvent::FileReuseDetected { .. }
        | CoreEvent::FileResumeReverified { .. }
        | CoreEvent::FileCompleted { .. }
        | CoreEvent::FileFailed { .. } => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestDispatchOutcome {
    Accepted,
    Backpressured(DownloadRequest),
    Closed(DownloadRequest),
}

impl RequestDispatchOutcome {
    pub(crate) const fn is_accepted(&self) -> bool {
        match self {
            Self::Accepted => true,
            Self::Backpressured(_) | Self::Closed(_) => false,
        }
    }
}

#[derive(Clone, Copy)]
struct CoreApplyPolicy {
    sync_visible: bool,
    sync_pending: bool,
}

impl CoreApplyPolicy {
    const fn for_event(event: &CoreEvent) -> Self {
        Self {
            sync_visible: core_event_requires_visible_sync(event),
            sync_pending: core_event_requires_pending_sync(event),
        }
    }

    const fn for_progress() -> Self {
        Self {
            sync_visible: false,
            sync_pending: false,
        }
    }
}

impl App {
    pub(crate) fn rooted_download_path(&self, path: &str) -> Option<String> {
        let Some(root) = self.config.config.path.as_deref() else {
            return Some(path.to_string());
        };
        if Path::new(path).is_absolute() {
            return Some(path.to_string());
        }
        match crate::download::resolve_output_path_under_root(Path::new(root), path) {
            Ok(path) => Some(path.to_string_lossy().into_owned()),
            Err(error) => {
                log::warn!("Skipping unsafe download-root path {path}: {error}");
                None
            }
        }
    }

    pub(crate) fn try_dispatch_request(&self, request: DownloadRequest) -> RequestDispatchOutcome {
        match self.url_tx.try_send(request) {
            Ok(()) => RequestDispatchOutcome::Accepted,
            Err(tokio::sync::mpsc::error::TrySendError::Full(request)) => {
                RequestDispatchOutcome::Backpressured(request)
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(request)) => {
                RequestDispatchOutcome::Closed(request)
            }
        }
    }

    pub(crate) fn report_request_dispatch_failure(
        &mut self,
        outcome: &RequestDispatchOutcome,
        action: &str,
    ) {
        let message = match outcome {
            RequestDispatchOutcome::Accepted => return,
            RequestDispatchOutcome::Backpressured(_) => {
                format!("{action} is waiting: request queue is full")
            }
            RequestDispatchOutcome::Closed(_) => {
                format!("{action} unavailable: download worker is stopped")
            }
        };
        self.set_alert_status(message);
    }

    pub(crate) const fn has_active_session(&self) -> bool {
        self.session_active
    }

    #[cfg(test)]
    pub(crate) fn session_snapshot(&self) -> Option<SessionSnapshot> {
        self.session_active
            .then(|| snapshot_from_state(&self.core_state))
    }

    pub(crate) fn visible_file_ref(&self, file_id: &FileId) -> Option<VisibleFileRef<'_>> {
        if let Some(core_file) = self.core_state.files().get(file_id) {
            return Some(VisibleFileRef::Core(core_file));
        }
        self.overlay_files.get(file_id).map(VisibleFileRef::Overlay)
    }

    #[cfg(test)]
    pub(crate) fn visible_file(&self, file_id: &FileId) -> Option<FileEntry> {
        self.visible_file_ref(file_id).map(VisibleFileRef::to_entry)
    }

    pub(crate) fn iter_visible_files(&self) -> impl Iterator<Item = VisibleFileRef<'_>> {
        self.core_state
            .files()
            .values()
            .map(VisibleFileRef::Core)
            .chain(
                self.overlay_files
                    .iter()
                    .filter(|(id, _)| !self.core_state.files().contains_key(*id))
                    .map(|(_, row)| VisibleFileRef::Overlay(row)),
            )
    }

    pub(crate) fn visible_file_count(&self) -> usize {
        let overlay_only = self
            .overlay_files
            .keys()
            .filter(|id| !self.core_state.files().contains_key(*id))
            .count();
        self.core_state.files().len().saturating_add(overlay_only)
    }

    #[cfg(test)]
    pub(crate) fn has_visible_files(&self) -> bool {
        !self.core_state.files().is_empty()
            || self
                .overlay_files
                .keys()
                .any(|id| !self.core_state.files().contains_key(id))
    }

    pub(crate) fn seed_core_session_from_session(&mut self) {
        self.core_state
            .session_meta
            .config
            .clone_from(&self.config.config);
    }

    pub(crate) fn apply_core_event(&mut self, event: CoreEvent) {
        let policy = CoreApplyPolicy::for_event(&event);
        self.apply_core_event_with_policy(event, policy);
    }

    pub(crate) fn apply_core_progress_event(&mut self, event: CoreEvent) {
        self.apply_core_event_with_policy(event, CoreApplyPolicy::for_progress());
    }

    pub(crate) fn refresh_visible_core_file(&mut self, file_id: &FileId) {
        let Some(core_file) = self.core_state.files().get(file_id) else {
            return;
        };
        if !core_file.lifecycle.is_downloading()
            && let Some(state) = self.file_ui.get_mut(file_id)
        {
            state.speed = 0;
        }
        self.invalidate_visible_rows_cache();
    }

    pub(crate) fn refresh_visible_progress_file(
        &mut self,
        file_id: &FileId,
        now: Instant,
        selected_row: Option<visible::TuiRow>,
    ) {
        let Some(core_file) = self.core_state.files().get(file_id) else {
            return;
        };
        let network_downloaded = Self::core_file_network_downloaded(core_file);
        let downloading = core_file.lifecycle.is_downloading();
        let state = if let Some(state) = self.file_ui.get_mut(file_id) {
            state
        } else {
            self.file_ui.entry(file_id.clone()).or_default()
        };
        if downloading {
            state.rate.record(network_downloaded, now);
            state.speed = state.rate.bytes_per_sec(now);
        } else {
            state.speed = 0;
        }
        if self.sort.key == super::SortKey::Percent {
            self.invalidate_visible_rows_cache();
            self.ensure_visible_rows_cache();
            if let Some(selected_row) = selected_row
                && let Some(index) = self
                    .cached_visible_rows
                    .iter()
                    .position(|row| *row == selected_row)
            {
                self.file_list_state.select(Some(index));
            }
        }
    }

    fn apply_core_event_with_policy(&mut self, event: CoreEvent, policy: CoreApplyPolicy) {
        if let CoreEvent::RestartReconciled { snapshot } = &event {
            self.replace_startup_resume_pending(&snapshot.resume_file_ids);
        }
        let selected_row_identity = if policy.sync_visible && self.batch.depth == 0 {
            self.selected_row()
        } else {
            None
        };
        let defer_core_session_persistence = self.batch.depth > 0 && should_persist_session(&event);
        self.seed_core_session_from_session();
        let effects = if defer_core_session_persistence {
            reduce_without_session_persist(&mut self.core_state, event)
        } else {
            reduce(&mut self.core_state, event)
        };
        self.batch.session_persist_pending |= defer_core_session_persistence;
        self.session_active |= defer_core_session_persistence;
        self.apply_core_effects(effects, policy.sync_pending);
        if policy.sync_visible {
            self.sync_visible_files_preserving(selected_row_identity);
        } else {
            self.invalidate_visible_rows_cache();
        }
    }

    fn has_pending_url_submission(&self, source_url: &str) -> bool {
        self.pending_url_submissions.contains(source_url)
            || self
                .pending_url_batches
                .iter()
                .any(|batch| batch.iter().any(|url| url == source_url))
    }

    fn dispatch_single_url_submission(&mut self, url: String) -> bool {
        let outcome = self.try_dispatch_request(DownloadRequest::SubmitUrl {
            url,
            attempt_ids: self.attempt_ids_snapshot(),
        });
        if outcome.is_accepted() {
            return true;
        }
        self.report_request_dispatch_failure(&outcome, "URL submission");
        if let RequestDispatchOutcome::Backpressured(DownloadRequest::SubmitUrl { url, .. })
        | RequestDispatchOutcome::Closed(DownloadRequest::SubmitUrl { url, .. }) = outcome
        {
            self.pending_url_submissions.insert(url);
        }
        false
    }

    pub(super) fn dispatch_enqueued_urls(&mut self, urls: Vec<String>) {
        self.flush_pending_url_submissions();
        if urls.is_empty() {
            return;
        }
        if urls.len() == 1 {
            if let Some(url) = urls.into_iter().next() {
                let _ = self.dispatch_single_url_submission(url);
            }
            return;
        }
        let outcome = self.try_dispatch_request(DownloadRequest::SubmitBatch {
            urls,
            attempt_ids: self.attempt_ids_snapshot(),
        });
        if !outcome.is_accepted() {
            self.report_request_dispatch_failure(&outcome, "URL submission");
            if let RequestDispatchOutcome::Backpressured(DownloadRequest::SubmitBatch {
                urls,
                ..
            })
            | RequestDispatchOutcome::Closed(DownloadRequest::SubmitBatch { urls, .. }) = outcome
            {
                self.pending_url_batches.push(urls);
            }
        }
    }

    fn apply_core_effects(&mut self, effects: CoreEffects, should_sync_pending: bool) {
        self.flush_pending_url_submissions();
        let mut queued_file_map = std::mem::take(&mut self.queued_file_effects);
        for effect in effects {
            match effect {
                CoreEffect::PersistSession(snapshot) => {
                    let _ = self.persist_session(snapshot);
                }
                CoreEffect::EnqueueUrlResolution { url } => {
                    if self.batch.depth > 0 {
                        if !self.batch.pending_enqueued_urls.contains(&url) {
                            self.batch.pending_enqueued_urls.push(url);
                        }
                    } else {
                        let _ = self.dispatch_single_url_submission(url);
                    }
                }
                CoreEffect::DeleteOutputArtifacts { path } => {
                    if let Some(path) = self.rooted_download_path(&path) {
                        super::super::download::schedule_output_artifact_delete(&path);
                    }
                }
                CoreEffect::DeleteResumeArtifacts { path } => {
                    if let Some(path) = self.rooted_download_path(&path) {
                        super::super::download::schedule_resume_artifact_delete(&path);
                    }
                }
                CoreEffect::EnqueueFileDownload { file_id } => {
                    let Some(source_url) = self
                        .core_state
                        .files()
                        .get(&file_id)
                        .map(|file| file.source_url.clone())
                    else {
                        continue;
                    };
                    let entry = queued_file_map.entry(source_url).or_default();
                    if !entry.contains(&file_id) {
                        entry.push(file_id);
                    }
                }
            }
        }

        self.enqueue_batched_file_downloads(&mut queued_file_map);
        self.queued_file_effects = queued_file_map;
        self.sync_scheduler_pending_order(should_sync_pending);
    }

    fn flush_pending_url_submissions(&mut self) {
        if self.pending_url_submissions.is_empty() && self.pending_url_batches.is_empty() {
            return;
        }
        let mut attempt_ids = Some(self.attempt_ids_snapshot());

        if !self.pending_url_batches.is_empty() {
            let batches = std::mem::take(&mut self.pending_url_batches);
            let mut batch_iter = batches.into_iter().peekable();
            while let Some(urls) = batch_iter.next() {
                if urls.is_empty() {
                    continue;
                }
                let is_last =
                    batch_iter.peek().is_none() && self.pending_url_submissions.is_empty();
                let request_attempts = if is_last {
                    attempt_ids
                        .take()
                        .expect("final pending URL batch takes attempt snapshot")
                } else {
                    attempt_ids
                        .as_ref()
                        .expect("attempt snapshot remains until final pending batch")
                        .clone()
                };
                let request = if urls.len() == 1 {
                    DownloadRequest::SubmitUrl {
                        url: urls.into_iter().next().unwrap_or_default(),
                        attempt_ids: request_attempts,
                    }
                } else {
                    DownloadRequest::SubmitBatch {
                        urls,
                        attempt_ids: request_attempts,
                    }
                };
                let outcome = self.try_dispatch_request(request);
                if !outcome.is_accepted() {
                    self.report_request_dispatch_failure(&outcome, "URL submission");
                    match outcome {
                        RequestDispatchOutcome::Backpressured(DownloadRequest::SubmitBatch {
                            urls,
                            ..
                        })
                        | RequestDispatchOutcome::Closed(DownloadRequest::SubmitBatch {
                            urls,
                            ..
                        }) => {
                            self.pending_url_batches.push(urls);
                        }
                        RequestDispatchOutcome::Backpressured(DownloadRequest::SubmitUrl {
                            url,
                            ..
                        })
                        | RequestDispatchOutcome::Closed(DownloadRequest::SubmitUrl {
                            url, ..
                        }) => {
                            self.pending_url_submissions.insert(url);
                        }
                        _ => {}
                    }
                    self.pending_url_batches.extend(batch_iter);
                    return;
                }
            }
        }

        if self.pending_url_submissions.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_url_submissions);
        let mut iter = pending.into_iter().peekable();
        while let Some(url) = iter.next() {
            let request_attempts = if iter.peek().is_none() {
                attempt_ids
                    .take()
                    .expect("final pending URL submission takes attempt snapshot")
            } else {
                attempt_ids
                    .as_ref()
                    .expect("attempt snapshot remains until final pending URL")
                    .clone()
            };
            let outcome = self.try_dispatch_request(DownloadRequest::SubmitUrl {
                url,
                attempt_ids: request_attempts,
            });
            if !outcome.is_accepted() {
                self.report_request_dispatch_failure(&outcome, "URL submission");
                if let RequestDispatchOutcome::Backpressured(DownloadRequest::SubmitUrl {
                    url,
                    ..
                })
                | RequestDispatchOutcome::Closed(DownloadRequest::SubmitUrl { url, .. }) =
                    outcome
                {
                    self.pending_url_submissions.insert(url);
                }
                self.pending_url_submissions.extend(iter);
                break;
            }
        }
    }

    /// Retry requests retained after bounded-queue backpressure.
    pub(crate) fn retry_pending_requests(&mut self) {
        self.apply_core_effects(CoreEffects::new(), false);
    }

    fn enqueue_batched_file_downloads(
        &mut self,
        queued_file_map: &mut IndexMap<String, Vec<FileId>>,
    ) {
        if queued_file_map.is_empty() {
            return;
        }
        let mut retained = IndexMap::new();
        for (source_url, file_ids) in queued_file_map.drain(..) {
            if file_ids.is_empty() {
                continue;
            }
            if self.has_pending_url_submission(&source_url) {
                retained.insert(source_url, file_ids);
                continue;
            }
            let attempt_ids = file_ids
                .iter()
                .filter_map(|file_id| {
                    let attempt_id = self.attempt_id(file_id);
                    (attempt_id.raw() > 0).then(|| (file_id.clone(), attempt_id))
                })
                .collect();
            let known_targets = file_ids
                .iter()
                .filter_map(|file_id| {
                    let file = self.core_state.files().get(file_id)?;
                    let package = self.core_state.packages().get(&file.package_id)?;
                    Some((
                        file_id.clone(),
                        crate::tui::event::CommittedFileTarget {
                            package_id: package.id,
                            package_display_name: package.display_name.clone(),
                            path: file.path.clone(),
                        },
                    ))
                })
                .collect();
            let outcome = self.try_dispatch_request(DownloadRequest::ResumeFileIds {
                source_url,
                file_ids,
                attempt_ids,
                known_targets,
            });
            if !outcome.is_accepted() {
                self.report_request_dispatch_failure(&outcome, "File download");
                if let RequestDispatchOutcome::Backpressured(DownloadRequest::ResumeFileIds {
                    source_url,
                    file_ids,
                    ..
                })
                | RequestDispatchOutcome::Closed(DownloadRequest::ResumeFileIds {
                    source_url,
                    file_ids,
                    ..
                }) = outcome
                {
                    retained.insert(source_url, file_ids);
                }
            }
        }
        *queued_file_map = retained;
    }

    fn sync_scheduler_pending_order(&mut self, should_sync_pending: bool) {
        if !should_sync_pending && !self.batch.scheduler_pending_order_sync {
            return;
        }
        if self.batch.depth > 0 {
            self.batch.scheduler_pending_order_sync = true;
            return;
        }
        self.flush_scheduler_pending_order();
    }

    pub(super) fn flush_scheduler_pending_order(&mut self) {
        if self.download_task.has_started() {
            let outcome = self.try_dispatch_request(DownloadRequest::SyncPendingOrder {
                file_ids: self.core_state.pending_file_ids(),
            });
            match outcome {
                RequestDispatchOutcome::Accepted => {
                    self.batch.scheduler_pending_order_sync = false;
                }
                outcome => {
                    self.batch.scheduler_pending_order_sync = true;
                    self.report_request_dispatch_failure(&outcome, "Pending-order sync");
                }
            }
        }
    }

    pub(crate) fn ensure_session_for_pending_urls(&mut self) {
        if self.session_active {
            return;
        }

        let key = match self.persisted_credential_key() {
            Ok(key) => key,
            Err(error) => {
                log::error!(
                    "Cannot create a resumable session without its credential key: {error}"
                );
                return;
            }
        };
        let credentials = SavedCredentials::encrypt_with_key(
            self.login.email(),
            self.login.password(),
            None,
            &key,
        );
        self.core_state.session_meta.credentials = credentials;
        self.core_state
            .session_meta
            .config
            .clone_from(&self.config.config);
        self.session_active = true;
        let mut session = SessionSnapshot::new(
            self.core_state.session_meta.config.clone(),
            self.core_state.session_meta.credentials.clone(),
        );
        session.paused = self.core_state.session_meta.paused;
        self.core_state.session_meta = session.meta();
        self.save_session(session);
    }

    pub(crate) fn ensure_core_file(
        &mut self,
        file_id: &FileId,
        source_url: &str,
        path: &str,
        size: u64,
        accounting: FileAccounting,
    ) {
        let package_key = crate::core::PackageKey::new(source_url);
        let package_id = PackageId::for_package_key(&package_key);
        self.ensure_core_file_in_package(
            file_id, package_id, source_url, source_url, path, size, accounting,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The helper applies one complete file identity and accounting record atomically"
    )]
    pub(crate) fn ensure_core_file_in_package(
        &mut self,
        file_id: &FileId,
        package_id: PackageId,
        package_display_name: &str,
        source_url: &str,
        path: &str,
        size: u64,
        accounting: FileAccounting,
    ) {
        self.ensure_core_file_in_package_with_stage(
            file_id,
            package_id,
            package_display_name,
            source_url,
            path,
            size,
            accounting,
            false,
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The helper applies one complete file identity, staging flag, and accounting record atomically"
    )]
    pub(crate) fn ensure_core_file_in_package_with_stage(
        &mut self,
        file_id: &FileId,
        package_id: PackageId,
        package_display_name: &str,
        source_url: &str,
        path: &str,
        size: u64,
        accounting: FileAccounting,
        staged: bool,
    ) {
        if self.overlay_files.contains_key(file_id) {
            self.forget_visible_file(file_id);
        }
        let key = crate::core::PackageKey::new(package_display_name);
        self.with_deferred_batch_updates(|app| {
            app.apply_core_event(CoreEvent::PackageResolved {
                package: ResolvedPackage {
                    id: package_id,
                    key,
                    source_url: source_url.to_string(),
                    display_name: package_display_name.to_string(),
                    files: vec![ResolvedFile {
                        file_id: file_id.clone(),
                        path: path.to_string(),
                        size,
                    }],
                },
            });
            if staged {
                app.apply_core_event(CoreEvent::FileStaged {
                    file_id: file_id.clone(),
                    accounting,
                });
            } else {
                app.apply_core_event(CoreEvent::FileQueued {
                    file_id: file_id.clone(),
                    accounting,
                });
            }
        });
        self.invalidate_visible_rows_cache();
        self.refresh_visible_core_file(file_id);
    }

    pub(crate) fn persist_core_state_session(&mut self) {
        if !self.session_active {
            return;
        }
        if self.batch.depth > 0 {
            self.batch.session_persist_pending = true;
            return;
        }
        self.seed_core_session_from_session();
        let snapshot = snapshot_from_state(&self.core_state);
        let _ = self.persist_session(snapshot);
    }

    #[cfg(test)]
    pub(crate) fn install_session(&mut self, session: &SessionSnapshot) {
        self.core_state = state_from_snapshot(session);
        self.core_state
            .session_meta
            .config
            .clone_from(&self.config.config);
        self.session_active = true;
        self.invalidate_visible_rows_cache();
    }

    pub(crate) fn save_session(&mut self, session: SessionSnapshot) {
        let _ = self.persist_session(session);
    }

    pub(crate) fn restore_restart_snapshot(&mut self, snapshot: &RestartSnapshot) {
        self.apply_core_event(CoreEvent::RestartReconciled {
            snapshot: snapshot.clone(),
        });
    }

    pub(crate) fn resume_latest_session(&mut self) {
        let Some(mut session) = SessionSnapshot::latest() else {
            return;
        };
        log::info!("Resuming session {}", session.id);

        let key = match self.session_credential_key(&session.credentials) {
            Ok(key) => key,
            Err(error) => {
                log::error!("Cannot load session credentials without their key: {error}");
                return;
            }
        };
        if let Some((email, password, _mfa)) = session.credentials.decrypt_with_key(&key) {
            self.login.set_credentials_if_missing(&email, &password, "");
            session.credentials = SavedCredentials::encrypt_with_key(&email, &password, None, &key);
        } else {
            log::error!("Cannot resume session: failed to decrypt its credentials");
            return;
        }

        session.config.path.clone_from(&self.config.config.path);
        let restart = match build_restart_snapshot(&session) {
            Ok(restart) => restart,
            Err(error) => {
                self.set_alert_status(format!("Cannot resume session: {error}"));
                return;
            }
        };

        self.resume_from_restart(&restart);
    }

    pub(crate) fn resume_from_restart(&mut self, restart: &RestartSnapshot) {
        self.restore_restart_snapshot(restart);
        self.set_paused(restart.state.session_meta.paused);
        if restart.state.session_meta.paused {
            self.set_status("Paused");
        }

        let resumed_urls = restart.resumable_urls();
        for url in &resumed_urls {
            self.core_state.clear_url_error(url);
            let has_files_for_url = restart
                .state
                .files()
                .values()
                .any(|file| file.source_url == *url);
            if !has_files_for_url {
                self.queue_url_placeholder(url.clone());
                let outcome = self.try_dispatch_request(DownloadRequest::SubmitUrl {
                    url: url.clone(),
                    attempt_ids: self.attempt_ids_snapshot(),
                });
                if !outcome.is_accepted() {
                    self.pending_url_submissions.insert(url.clone());
                    self.report_request_dispatch_failure(&outcome, "URL resume");
                }
            }
        }
        self.session_active = true;
        self.persist_core_state_session();
    }

    fn prepare_session_sync_for_shutdown(&mut self) {
        if !self.session_active {
            return;
        }
        self.seed_core_session_from_session();
        let mut session = snapshot_from_state(&self.core_state);
        if let Err(error) = sync_snapshot_for_shutdown(&mut session) {
            self.set_alert_status(format!("Cannot update session for shutdown: {error}"));
            return;
        }
        self.core_state.session_meta.status = session.status;
        let _ = self.persist_session(session);
    }

    #[cfg(test)]
    pub(crate) fn sync_session_for_shutdown(&mut self) {
        self.prepare_session_sync_for_shutdown();
        self.flush_session_persistence();
    }

    pub(crate) async fn sync_session_for_shutdown_async(&mut self) {
        self.prepare_session_sync_for_shutdown();
        self.flush_session_persistence_async().await;
    }

    pub(crate) fn poll_session_persistence(&mut self) {
        for error in self.session_persistence.drain_errors() {
            match error {
                SessionPersistenceError::WorkerStart(error) => {
                    log::error!("Failed to start session persistence worker: {error}");
                    self.set_alert_status(format!("Session persistence is unavailable: {error}"));
                }
                SessionPersistenceError::Save { id, error } => {
                    log::error!("Failed to save session {id}: {error}");
                    self.set_alert_status(format!("Failed to save session: {error}"));
                }
                SessionPersistenceError::Remove { path, error } => {
                    log::error!("Failed to remove empty session {}: {error}", path.display());
                    self.set_alert_status(format!("Failed to remove empty session: {error}"));
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn flush_session_persistence(&mut self) {
        if let Err(error) = self.session_persistence.flush() {
            self.set_alert_status(format!("Failed to flush session save: {error}"));
        }
        self.poll_session_persistence();
    }

    pub(crate) async fn flush_session_persistence_async(&mut self) {
        if let Err(error) = self.session_persistence.flush_async().await {
            self.set_alert_status(format!("Failed to flush session save: {error}"));
        }
        self.poll_session_persistence();
    }

    pub(crate) fn update_download_status_message(&mut self) {
        if !self.status.expire_alert(std::time::Instant::now()) {
            return;
        }
        let files_total = self.files_total();
        let files_completed = self.files_completed();
        if self.paused {
            self.set_status("Paused");
        } else if files_completed == files_total && files_total > 0 {
            self.set_status("All downloads complete");
        } else if files_total > 0 {
            let activity = if self.core_state.totals().run_file_downloading > 0 {
                "Downloading"
            } else {
                "Queued"
            };
            self.set_status(format!("{activity} ({files_completed}/{files_total})"));
        }
    }

    pub(crate) fn set_alert_status(&mut self, message: String) {
        self.status = super::StatusBanner::alert(message);
    }

    pub(crate) fn cached_row_error_message(&self, index: usize) -> Option<&str> {
        match self.cached_visible_rows().get(index)? {
            visible::TuiRow::File { file_id, .. } => self
                .visible_file_ref(file_id)
                .and_then(|file| file.error_message()),
            visible::TuiRow::Package(package_id) => self
                .core_state
                .packages()
                .get(package_id)
                .and_then(|package| package.error.as_deref()),
        }
    }

    pub(crate) fn selected_error_detail(&mut self) -> Option<String> {
        self.ensure_visible_rows_cache();
        let selected = self.file_list_state.selected()?;
        self.cached_row_error_message(selected).map(str::to_owned)
    }

    fn activate_session_meta(&mut self, session: &SessionSnapshot) {
        self.core_state.session_meta = session.meta();
        self.session_active = true;
    }

    fn persist_session_now(&mut self, session: SessionSnapshot, path: std::path::PathBuf) {
        #[cfg(test)]
        {
            self.session_persist_count += 1;
        }
        self.activate_session_meta(&session);
        self.session_persistence.save(session, path);
    }

    fn prepare_session_persist(&mut self, session: &SessionSnapshot) -> Option<std::path::PathBuf> {
        if !session_is_empty(session)
            && let Err(error) = validate_snapshot(session)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        {
            log::error!("Failed to save session {}: {error}", session.id);
            self.set_alert_status(format!("Failed to save session: {error}"));
            return None;
        }
        Some(session.state_path())
    }

    pub(super) fn persist_session(&mut self, session: SessionSnapshot) -> bool {
        if self.batch.depth > 0 {
            self.activate_session_meta(&session);
            self.batch.session_persist_pending = true;
            return true;
        }

        let Some(path) = self.prepare_session_persist(&session) else {
            return false;
        };
        if session_is_empty(&session) {
            self.activate_session_meta(&session);
            #[cfg(test)]
            {
                self.session_persist_count += 1;
            }
            self.session_persistence.remove(path);
            return true;
        }

        self.persist_session_now(session, path);
        true
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use crate::core::{
        FileAccounting, FileLifecycle, FileProgressState, FileState, PackageId, PackageKey,
        PackageSnapshot, SessionUrlSnapshot,
    };
    use chrono::Utc;

    #[test]
    fn completed_session_with_pending_url_becomes_paused() {
        let mut session = SessionSnapshot {
            version: 6,
            id: crate::core::SessionId::new("session").unwrap(),
            created: Utc::now(),
            status: SessionRunStatus::Completed,
            config: crate::config::DownloadConfig::default(),
            credentials: crate::test_support::test_credentials(),
            urls: vec![SessionUrlSnapshot {
                url: "https://example.test/new".to_string(),
                error: None,
            }],
            packages: Vec::new(),
            paused: false,
        };

        sync_snapshot_for_shutdown(&mut session).unwrap();

        assert_eq!(session.status, SessionRunStatus::Paused);
    }

    #[test]
    fn shutdown_keeps_retained_completed_files_completed() {
        let package_key = PackageKey::new("pkg");
        let package_id = PackageId::for_package_key(&package_key);
        let mut session = SessionSnapshot {
            version: 6,
            id: crate::core::SessionId::new("session").unwrap(),
            created: Utc::now(),
            status: SessionRunStatus::InProgress,
            config: crate::config::DownloadConfig::default(),
            credentials: crate::test_support::test_credentials(),
            urls: vec![SessionUrlSnapshot {
                url: "https://example.test/done".to_string(),
                error: None,
            }],
            packages: vec![PackageSnapshot {
                id: package_id,
                key: package_key,
                display_name: "pkg".to_string(),
                files: vec![FileState {
                    id: "file.bin".into(),
                    package_id,
                    source_url: "https://example.test/done".to_string(),
                    path: "file.bin".to_string(),
                    size: 10,
                    lifecycle: FileLifecycle::Complete,
                    progress: FileProgressState {
                        visible_completed_bytes: 10,
                        ..FileProgressState::default()
                    },
                    accounting: FileAccounting::CurrentRun,
                }],
                error: None,
                priority: crate::core::PackagePriority::Normal,
            }],
            paused: false,
        };

        sync_snapshot_for_shutdown(&mut session).unwrap();

        assert_eq!(session.status, SessionRunStatus::Completed);
        assert_eq!(session.file_count(), 1);
    }

    #[test]
    fn shutdown_keeps_empty_session_in_progress() {
        let mut session = SessionSnapshot {
            version: 6,
            id: crate::core::SessionId::new("session").unwrap(),
            created: Utc::now(),
            status: SessionRunStatus::InProgress,
            config: crate::config::DownloadConfig::default(),
            credentials: crate::test_support::test_credentials(),
            urls: Vec::new(),
            packages: Vec::new(),
            paused: false,
        };

        sync_snapshot_for_shutdown(&mut session).unwrap();

        assert_eq!(session.status, SessionRunStatus::InProgress);
    }

    #[test]
    fn restart_preserves_paused_and_running_states_across_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let _state_guard = crate::core::session::set_state_directory_for_test(dir.path());
        let download_dir = dir.path().join("downloads");
        std::fs::create_dir_all(&download_dir).unwrap();
        let config = crate::config::DownloadConfig {
            path: Some(crate::NonEmptyPath::new(download_dir.to_string_lossy()).unwrap()),
            ..crate::config::DownloadConfig::default()
        };

        // 1. Paused session restarts paused (both App.paused and pause_rx).
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(0, event_tx, true);
        app.config.config = config.clone();
        app.login.set_credentials(
            "user@example.com".to_string(),
            "secret".to_string(),
            String::new(),
        );
        app.submit_url("https://mega.nz/file/paused-restart#key".to_string());
        app.pause_downloads();
        let _ = app.begin_shutdown();
        app.sync_session_for_shutdown();

        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut restarted = App::new(0, event_tx, true);
        restarted.config.config = config.clone();
        let pause_rx = restarted.pause_tx.subscribe();
        restarted.resume_latest_session();
        assert!(
            restarted.paused,
            "a session shut down while paused must restart paused"
        );
        assert!(
            *pause_rx.borrow(),
            "download worker pause_rx must start paused on restart"
        );
        assert_eq!(restarted.status(), "Paused");

        // 2. Resumed session restarts running (begin_shutdown must not persist paused=true).
        restarted.resume_downloads();
        let _ = restarted.begin_shutdown();
        restarted.sync_session_for_shutdown();

        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut resumed_again = App::new(0, event_tx, true);
        resumed_again.config.config = config;
        let resumed_pause_rx = resumed_again.pause_tx.subscribe();
        resumed_again.resume_latest_session();
        assert!(
            !resumed_again.paused,
            "a running session shut down cleanly must restart unpaused"
        );
        assert!(!*resumed_pause_rx.borrow());
    }
}
