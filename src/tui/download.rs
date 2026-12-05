//! Download task management and transport-side event emission.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use indexmap::{IndexMap, IndexSet};
use rustc_hash::FxBuildHasher;
#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;

use futures_util::{FutureExt, StreamExt, stream};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::event::{
    CommittedFileTarget, DownloadAttemptId, DownloadChannels, DownloadEvent, DownloadEventSender,
    DownloadRequest, FileOrigin, QueuedFile, TokenMessage, TuiProgress, VerificationOperationId,
    VerificationTarget, VerifyFileRequest,
};
use crate::core::{FileAccounting, FileId, PackageId};
use crate::{
    DlcKeyCache, DownloadConfig, DownloadProgress, core::ProgressDelta, format_bytes, is_dlc_path,
};

const PACKAGE_REVERIFY_CONCURRENCY: usize = 4;
const VERIFICATION_PROGRESS_EVENT_BYTES: u64 = 8 * 1024 * 1024;

fn schedule_artifact_delete(
    path: &str,
    description: &'static str,
    delete: fn(&str) -> std::io::Result<()>,
) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let path = path.to_string();
        handle.spawn_blocking(move || {
            if let Err(error) = delete(&path) {
                log::warn!("Failed to delete {description} {path}: {error}");
            }
        });
    } else if let Err(error) = delete(path) {
        log::warn!("Failed to delete {description} {path}: {error}");
    }
}

pub fn schedule_resume_artifact_delete(path: &str) {
    schedule_artifact_delete(
        path,
        "resume artifacts for",
        crate::download::delete_resume_artifacts_sync,
    );
}

pub fn schedule_output_artifact_delete(path: &str) {
    schedule_artifact_delete(
        path,
        "output artifact",
        crate::download::delete_output_artifact_sync,
    );
}

fn describe_panic(panic: &(dyn std::any::Any + Send)) -> String {
    panic.downcast_ref::<&str>().map_or_else(
        || {
            panic.downcast_ref::<String>().map_or_else(
                || "unknown panic payload".to_string(),
                std::clone::Clone::clone,
            )
        },
        |msg| (*msg).to_string(),
    )
}

#[derive(Clone)]
struct ResolvedUrl {
    source_url: String,
    submitted_url: String,
    package_id: Option<PackageId>,
    package_display_name: Option<String>,
}

impl ResolvedUrl {
    fn direct(url: &str) -> Self {
        Self {
            source_url: url.to_string(),
            submitted_url: url.to_string(),
            package_id: None,
            package_display_name: None,
        }
    }

    fn from_source(source_url: String, submitted_url: &str) -> Self {
        Self {
            source_url,
            submitted_url: submitted_url.to_string(),
            package_id: None,
            package_display_name: None,
        }
    }

    fn file_origin(&self) -> FileOrigin {
        FileOrigin {
            package_id: self.package_id,
            package_display_name: self.package_display_name.clone(),
            source_url: self.source_url.clone(),
            submitted_url: self.submitted_url.clone(),
        }
    }
}

struct FetchedNodeSet {
    resolved: ResolvedUrl,
    nodes: Option<mega::Nodes>,
    requested_files: RequestedFiles,
    requested_attempt_ids: HashMap<FileId, DownloadAttemptId>,
    known_targets: HashMap<FileId, CommittedFileTarget>,
    submission_attempt_id: DownloadAttemptId,
    emit_url_resolved: bool,
    merge_group: Option<usize>,
}

#[derive(Clone)]
enum RequestedFiles {
    All,
    Only(IndexSet<FileId>),
}

#[derive(Clone)]
struct QueuedDownload {
    file_id: FileId,
    resolved: Arc<ResolvedUrl>,
    item: crate::OwnedDownloadItem,
    attempt_id: DownloadAttemptId,
}

impl QueuedDownload {
    fn queued_event(&self, accounting: FileAccounting) -> QueuedFile {
        QueuedFile {
            id: self.file_id.clone(),
            path: self.item.path.clone(),
            attempt_id: self.attempt_id,
            size: self.item.node.size(),
            accounting,
            origin: self.resolved.file_origin(),
        }
    }
}

struct CollectedBatch {
    queued_items: Vec<QueuedDownload>,
    completed_items: Vec<QueuedDownload>,
    skipped_count: usize,
    partial_count: usize,
    successful_submitted_urls: Vec<String>,
}

impl CollectedBatch {
    fn total_bytes(&self) -> u64 {
        self.queued_items
            .iter()
            .chain(self.completed_items.iter())
            .map(|item| item.item.node.size())
            .sum()
    }

    const fn file_total(&self) -> usize {
        self.queued_items.len() + self.completed_items.len()
    }

    fn emit_events(&mut self, event_tx: &DownloadEventSender) {
        let _ = event_tx.send(DownloadEvent::FilesCollected {
            total: self.file_total(),
            skipped: self.skipped_count,
            partial: self.partial_count,
            total_bytes: self.total_bytes(),
        });

        self.emit_file_queue_events(event_tx);
        self.emit_completed_file_events(event_tx);
        self.emit_url_resolved_events(event_tx);
    }

    fn emit_file_queue_events(&self, event_tx: &DownloadEventSender) {
        for item in &self.queued_items {
            let _ = event_tx.send(DownloadEvent::FileQueued(
                item.queued_event(FileAccounting::CurrentRun),
            ));
        }
    }

    fn emit_completed_file_events(&mut self, event_tx: &DownloadEventSender) {
        for item in self.completed_items.drain(..) {
            let _ = event_tx.send(DownloadEvent::FileQueued(
                item.queued_event(FileAccounting::Preexisting),
            ));
            let _ = event_tx.send(DownloadEvent::FileComplete {
                id: item.file_id,
                attempt_id: item.attempt_id,
            });
        }
    }

    fn emit_url_resolved_events(&mut self, event_tx: &DownloadEventSender) {
        for url in self.successful_submitted_urls.drain(..) {
            let _ = event_tx.send(DownloadEvent::UrlResolved { url });
        }
    }
}

struct DownloadRuntime {
    downloader: Arc<crate::Downloader>,
    http: Arc<reqwest::Client>,
    dlc_cache: Arc<DlcKeyCache>,
    concurrent_files: usize,
}

struct DownloadTaskResult {
    task_id: tokio::task::Id,
    id: FileId,
    attempt_id: DownloadAttemptId,
    result: crate::Result<crate::FileStats>,
}

#[derive(Default)]
struct SchedulerFileEntry {
    download: Option<QueuedDownload>,
    active: bool,
    resume_priority: bool,
}

impl SchedulerFileEntry {
    const fn is_empty(&self) -> bool {
        self.download.is_none() && !self.active && !self.resume_priority
    }
}

struct SchedulerState {
    desired_pending: IndexSet<FileId, FxBuildHasher>,
    entries: HashMap<FileId, SchedulerFileEntry, FxBuildHasher>,
    active_task_files: HashMap<tokio::task::Id, (FileId, DownloadAttemptId)>,
    join_set: tokio::task::JoinSet<DownloadTaskResult>,
}

impl SchedulerState {
    fn new() -> Self {
        Self {
            desired_pending: IndexSet::with_hasher(FxBuildHasher),
            entries: HashMap::with_hasher(FxBuildHasher),
            active_task_files: HashMap::new(),
            join_set: tokio::task::JoinSet::new(),
        }
    }

    fn prune_if_empty(&mut self, file_id: &FileId) {
        if self
            .entries
            .get(file_id)
            .is_some_and(SchedulerFileEntry::is_empty)
        {
            self.entries.remove(file_id);
        }
    }

    fn has_available_download(&self, file_id: &FileId) -> bool {
        self.entries
            .get(file_id)
            .is_some_and(|entry| entry.download.is_some())
    }

    fn available_download(&self, file_id: &FileId) -> Option<&QueuedDownload> {
        self.entries
            .get(file_id)
            .and_then(|entry| entry.download.as_ref())
    }

    fn has_active_download(&self, file_id: &FileId) -> bool {
        self.entries.get(file_id).is_some_and(|entry| entry.active)
    }

    fn active_download_count(&self) -> usize {
        self.entries.values().filter(|entry| entry.active).count()
    }

    fn has_any_active_downloads(&self) -> bool {
        self.entries.values().any(|entry| entry.active)
    }

    fn is_resume_priority(&self, file_id: &FileId) -> bool {
        self.entries
            .get(file_id)
            .is_some_and(|entry| entry.resume_priority)
    }

    #[cfg(test)]
    fn insert_active_for_test(&mut self, file_id: FileId) {
        self.entries.entry(file_id).or_default().active = true;
    }

    #[cfg(test)]
    fn insert_available_for_test(&mut self, download: QueuedDownload) {
        let file_id = download.file_id.clone();
        self.entries.entry(file_id).or_default().download = Some(download);
    }

    #[cfg(test)]
    fn insert_resume_priority_for_test(&mut self, file_id: FileId) {
        self.entries.entry(file_id).or_default().resume_priority = true;
    }

    /// Atomically moves a queued file into the active state.
    fn claim_download(&mut self, file_id: &FileId) -> bool {
        if self.has_active_download(file_id) {
            return false;
        }

        let entry = self.entries.entry(file_id.clone()).or_default();
        entry.resume_priority = false;
        entry.active = true;
        true
    }

    /// Releases a claim when task setup fails before a task is spawned.
    fn release_download_claim(&mut self, file_id: FileId) {
        if let Some(entry) = self.entries.get_mut(&file_id) {
            entry.active = false;
        }
        self.prune_if_empty(&file_id);
        self.desired_pending.insert(file_id);
    }

    fn sync_pending_order(&mut self, file_ids: Vec<FileId>) {
        if !self.desired_pending.iter().eq(file_ids.iter()) {
            self.desired_pending = file_ids.into_iter().collect();
        }
    }

    fn register_resolved_batch(&mut self, batch: CollectedBatch) {
        for item in batch.queued_items {
            let file_id = item.file_id.clone();
            self.entries.entry(file_id).or_default().download = Some(item);
        }
    }

    fn finish_download(
        &mut self,
        file_id: &FileId,
        attempt_id: DownloadAttemptId,
        result: &crate::Result<crate::FileStats>,
    ) {
        if let Some(entry) = self.entries.get_mut(file_id) {
            entry.active = false;
            if !result.as_ref().is_err_and(crate::Error::is_cancelled)
                && entry
                    .download
                    .as_ref()
                    .is_some_and(|available| available.attempt_id == attempt_id)
            {
                entry.download = None;
            }
        }
        self.prune_if_empty(file_id);
    }

    fn discard_download(&mut self, file_id: &FileId, attempt_id: DownloadAttemptId) {
        if let Some(entry) = self.entries.get_mut(file_id) {
            entry.active = false;
            if entry
                .download
                .as_ref()
                .is_some_and(|available| available.attempt_id == attempt_id)
            {
                entry.download = None;
                entry.resume_priority = false;
            }
        }
        self.prune_if_empty(file_id);
    }

    fn pause_file_ids(&mut self, file_ids: &[FileId]) -> Vec<QueuedDownload> {
        let mut paused = Vec::new();
        let removed_file_ids = file_ids
            .iter()
            .map(super::super::core::model::FileId::as_str)
            .collect::<HashSet<_, FxBuildHasher>>();
        for file_id in file_ids {
            if let Some(entry) = self.entries.get_mut(file_id) {
                if let Some(download) = entry.download.take() {
                    paused.push(download);
                }
                entry.resume_priority = false;
            }
            self.prune_if_empty(file_id);
        }
        let entries = &self.entries;
        self.desired_pending.retain(|file_id| {
            !removed_file_ids.contains(file_id.as_str())
                || entries.get(file_id).is_some_and(|entry| entry.active)
        });
        paused
    }

    fn unpause_downloads(&mut self, downloads: impl IntoIterator<Item = QueuedDownload>) {
        for download in downloads {
            let file_id = download.file_id.clone();
            let entry = self.entries.entry(file_id.clone()).or_default();
            entry.download = Some(download);
            entry.resume_priority = true;
            self.desired_pending.insert(file_id);
        }
    }

    fn mark_resume_priority_file_ids<'a>(
        &mut self,
        file_ids: impl IntoIterator<Item = &'a FileId>,
    ) {
        for file_id in file_ids {
            if let Some(entry) = self.entries.get_mut(file_id) {
                entry.resume_priority = true;
            } else {
                self.entries
                    .entry(file_id.clone())
                    .or_default()
                    .resume_priority = true;
            }
        }
    }

    fn clear_resume_priority_file_ids<'a>(
        &mut self,
        file_ids: impl IntoIterator<Item = &'a FileId>,
    ) {
        for file_id in file_ids {
            if let Some(entry) = self.entries.get_mut(file_id) {
                entry.resume_priority = false;
            }
            self.prune_if_empty(file_id);
        }
    }

    fn select_startable_file_ids(
        &self,
        capacity: usize,
        is_available: impl Fn(&FileId) -> bool,
    ) -> Vec<FileId> {
        if capacity == 0 {
            return Vec::new();
        }

        let resume_priority = self
            .desired_pending
            .iter()
            .filter(|file_id| {
                self.is_resume_priority(file_id)
                    && is_available(file_id)
                    && !self.has_active_download(file_id)
            })
            .take(capacity)
            .cloned()
            .collect::<Vec<_>>();
        if !resume_priority.is_empty() {
            return resume_priority;
        }
        if self
            .entries
            .values()
            .any(|entry| entry.resume_priority && !entry.active)
        {
            return Vec::new();
        }

        self.desired_pending
            .iter()
            .filter(|file_id| is_available(file_id) && !self.has_active_download(file_id))
            .take(capacity)
            .cloned()
            .collect()
    }
}

struct FileProgress {
    tx: DownloadEventSender,
    id: FileId,
    attempt_id: DownloadAttemptId,
}

impl DownloadProgress for FileProgress {
    fn on_file_start(&self, _name: &str, size: u64) {
        let _ = self.tx.send(DownloadEvent::FileStart {
            id: self.id.clone(),
            size,
            attempt_id: self.attempt_id,
        });
    }

    fn on_resume_validation_start(&self, _name: &str) {
        let _ = self.tx.send(DownloadEvent::ResumeValidationStarted {
            id: self.id.clone(),
            attempt_id: self.attempt_id,
        });
    }

    fn on_resume_validation_chunk(&self, _name: &str, bytes_delta: u64) {
        let _ = self.tx.send(DownloadEvent::ResumeValidationChunk {
            id: self.id.clone(),
            attempt_id: self.attempt_id,
            bytes_delta,
        });
    }

    fn on_progress(&self, _name: &str, delta: ProgressDelta) {
        let _ = self.tx.send(DownloadEvent::Progress {
            id: self.id.clone(),
            delta,
            attempt_id: self.attempt_id,
        });
    }

    fn on_resume_reused(&self, _name: &str, chunks: usize, bytes: u64) {
        let _ = self.tx.send(DownloadEvent::ResumeReused {
            id: self.id.clone(),
            chunks,
            bytes,
            attempt_id: self.attempt_id,
        });
    }

    fn on_file_complete(&self, _name: &str, _stats: &crate::FileStats) {
        let _ = self.tx.send(DownloadEvent::FileComplete {
            id: self.id.clone(),
            attempt_id: self.attempt_id,
        });
    }

    fn on_error(&self, _name: &str, error: &str) {
        let _ = self.tx.send(DownloadEvent::FileError {
            id: self.id.clone(),
            error: error.to_string(),
            attempt_id: self.attempt_id,
        });
    }
}

struct VerificationProgress {
    tx: DownloadEventSender,
    id: FileId,
    operation_id: VerificationOperationId,
    pending_bytes: AtomicU64,
}

impl VerificationProgress {
    const fn new(
        tx: DownloadEventSender,
        id: FileId,
        operation_id: VerificationOperationId,
    ) -> Self {
        Self {
            tx,
            id,
            operation_id,
            pending_bytes: AtomicU64::new(0),
        }
    }

    fn flush_pending(&self) {
        let bytes_delta = self.pending_bytes.swap(0, Ordering::AcqRel);
        self.send_progress(bytes_delta);
    }

    fn send_progress(&self, bytes_delta: u64) {
        if bytes_delta == 0 {
            return;
        }
        let event = DownloadEvent::VerificationProgress {
            id: self.id.clone(),
            operation_id: self.operation_id,
            bytes_delta,
        };
        let _ = self.tx.send(event);
    }
}

impl DownloadProgress for VerificationProgress {
    fn on_progress(&self, _name: &str, delta: ProgressDelta) {
        let delta_bytes = delta.total_bytes_delta();
        let previous = self.pending_bytes.fetch_add(delta_bytes, Ordering::AcqRel);
        if previous.saturating_add(delta_bytes) < VERIFICATION_PROGRESS_EVENT_BYTES {
            return;
        }
        let bytes_delta = self.pending_bytes.swap(0, Ordering::AcqRel);
        self.send_progress(bytes_delta);
    }
}

async fn for_each_verification_item<T, F, Fut>(
    items: Vec<T>,
    limit: usize,
    f: F,
) -> Vec<Fut::Output>
where
    T: Send + 'static,
    F: Fn(T) -> Fut + Clone,
    Fut: Future + Send,
    Fut::Output: Send,
{
    stream::iter(items)
        .map(move |item| {
            let f = f.clone();
            f(item)
        })
        .buffer_unordered(limit.max(1))
        .collect()
        .await
}

#[expect(
    clippy::too_many_lines,
    reason = "The download supervisor owns the coupled task, event, and cancellation lifecycle"
)]
pub(super) async fn run_download(channels: DownloadChannels, config: DownloadConfig) {
    let DownloadChannels {
        client_rx,
        event_tx: tx,
        mut url_rx,
        token_tx,
        pause_rx,
        task_cancellation,
        bandwidth_limiter,
    } = channels;

    // Receive the pre-authenticated client from the login task
    let Some(rx) = client_rx else {
        let _ = tx.send(DownloadEvent::ScopeError {
            scope: super::event::ErrorScope::Setup,
            error: "No client channel available".to_string(),
        });
        return;
    };
    let client_result = tokio::select! {
        () = task_cancellation.cancelled() => return,
        result = rx => result,
    };
    let Ok(authenticated_client) = client_result else {
        let _ = tx.send(DownloadEvent::ScopeError {
            scope: super::event::ErrorScope::Setup,
            error: "Login task dropped before sending client".to_string(),
        });
        return;
    };
    let (mega_client, http) = authenticated_client.into_parts();

    let dlc_cache = DlcKeyCache::new();

    let _ = tx.send(DownloadEvent::StatusMessage("Ready".to_string()));

    let runtime = DownloadRuntime {
        downloader: Arc::new(
            crate::Downloader::new(mega_client, config.clone()).with_limiter(bandwidth_limiter),
        ),
        http: Arc::new(http),
        dlc_cache: Arc::new(dlc_cache),
        concurrent_files: config.concurrent_files.get(),
    };
    let mut scheduler = SchedulerState::new();
    let mut pause_rx = pause_rx;

    loop {
        tokio::select! {
            () = task_cancellation.cancelled() => break,
            request_opt = url_rx.recv() => {
                let Some(request) = request_opt else { break };
                if !handle_download_request_batch(
                    request,
                    &mut url_rx,
                    &runtime,
                    &mut scheduler,
                    &tx,
                    &task_cancellation,
                )
                .await
                {
                    break;
                }
                if !start_pending_downloads(
                    &runtime,
                    &mut scheduler,
                    &tx,
                    &token_tx,
                    &pause_rx,
                    &task_cancellation,
                )
                .await
                {
                    break;
                }
            }
            Some(result) = scheduler.join_set.join_next(), if scheduler.has_any_active_downloads() => {
                handle_download_join_result(result, &mut scheduler, &tx);
                if !flush_and_start_pending_downloads(
                    &runtime,
                    &mut scheduler,
                    &tx,
                    &mut url_rx,
                    &token_tx,
                    &pause_rx,
                    &task_cancellation,
                )
                .await
                {
                    break;
                }
            }
            changed = pause_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                if !*pause_rx.borrow()
                    && !flush_and_start_pending_downloads(
                        &runtime,
                        &mut scheduler,
                        &tx,
                        &mut url_rx,
                        &token_tx,
                        &pause_rx,
                        &task_cancellation,
                    )
                    .await
                {
                    break;
                }
            }
        }
    }

    while let Some(result) = scheduler.join_set.join_next().await {
        handle_download_join_result(result, &mut scheduler, &tx);
    }
}

fn drain_ready_requests(
    pending: &mut VecDeque<DownloadRequest>,
    url_rx: &mut mpsc::Receiver<DownloadRequest>,
) {
    while let Ok(request) = url_rx.try_recv() {
        pending.push_back(request);
    }
}

async fn handle_download_request_batch(
    first_request: DownloadRequest,
    url_rx: &mut mpsc::Receiver<DownloadRequest>,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) -> bool {
    let mut pending = VecDeque::from([first_request]);
    loop {
        if task_cancellation.is_cancelled() {
            return false;
        }
        drain_ready_requests(&mut pending, url_rx);
        let Some(request) = pending.pop_front() else {
            return true;
        };
        if matches_resolution_request(&request) {
            let mut batch = vec![request];
            while pending.front().is_some_and(matches_resolution_request) {
                batch.push(
                    pending
                        .pop_front()
                        .expect("checked front request should exist"),
                );
            }
            if !handle_resolution_requests(batch, runtime, scheduler, tx, task_cancellation).await {
                return false;
            }
            continue;
        }
        if !handle_download_request(request, runtime, scheduler, tx, task_cancellation).await {
            return false;
        }
    }
}

const fn matches_resolution_request(request: &DownloadRequest) -> bool {
    match request {
        DownloadRequest::SubmitUrl { .. }
        | DownloadRequest::SubmitBatch { .. }
        | DownloadRequest::ResumeFileIds { .. } => true,
        DownloadRequest::VerifyFiles { .. } | DownloadRequest::SyncPendingOrder { .. } => false,
    }
}

async fn flush_and_start_pending_downloads(
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    url_rx: &mut mpsc::Receiver<DownloadRequest>,
    token_tx: &mpsc::Sender<TokenMessage>,
    pause_rx: &watch::Receiver<bool>,
    task_cancellation: &CancellationToken,
) -> bool {
    if !flush_ready_download_requests(runtime, scheduler, tx, url_rx, task_cancellation).await {
        return false;
    }
    start_pending_downloads(
        runtime,
        scheduler,
        tx,
        token_tx,
        pause_rx,
        task_cancellation,
    )
    .await
}

async fn flush_ready_download_requests(
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    url_rx: &mut mpsc::Receiver<DownloadRequest>,
    task_cancellation: &CancellationToken,
) -> bool {
    if let Ok(request) = url_rx.try_recv() {
        return handle_download_request_batch(
            request,
            url_rx,
            runtime,
            scheduler,
            tx,
            task_cancellation,
        )
        .await;
    }
    true
}

fn queue_download_request_events(request: &DownloadRequest, tx: &DownloadEventSender) {
    match request {
        DownloadRequest::SubmitUrl { url, .. } => {
            let _ = tx.send(DownloadEvent::UrlQueued { url: url.clone() });
            let _ = tx.send(DownloadEvent::StatusMessage(
                "Processing 1 URL(s)...".to_string(),
            ));
        }
        DownloadRequest::SubmitBatch { urls, .. } => {
            for url in urls {
                let _ = tx.send(DownloadEvent::UrlQueued { url: url.clone() });
            }
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "Processing {} URL(s)...",
                urls.len()
            )));
        }
        DownloadRequest::ResumeFileIds { file_ids, .. } => {
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "Refreshing {} queued file(s)...",
                file_ids.len()
            )));
        }
        DownloadRequest::VerifyFiles { .. } | DownloadRequest::SyncPendingOrder { .. } => {}
    }
}

async fn handle_resolution_requests(
    requests: Vec<DownloadRequest>,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) -> bool {
    handle_resolution_requests_with_fetcher(
        requests,
        runtime,
        scheduler,
        tx,
        task_cancellation,
        &LiveNodeFetcher(&runtime.http),
    )
    .await
}

async fn handle_resolution_requests_with_fetcher<F: NodeFetcher>(
    requests: Vec<DownloadRequest>,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
    fetcher: &F,
) -> bool {
    for request in &requests {
        queue_download_request_events(request, tx);
    }
    let resolved = resolve_download_requests_with_fetcher(
        requests,
        DownloadAttemptId::new(0),
        &runtime.http,
        &runtime.dlc_cache,
        tx,
        task_cancellation,
        fetcher,
    )
    .await;
    if task_cancellation.is_cancelled() {
        return false;
    }
    let mut collected = collect_batch(&resolved, &runtime.downloader, tx).await;
    collected.emit_events(tx);
    scheduler.register_resolved_batch(collected);
    true
}

async fn handle_download_request(
    request: DownloadRequest,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) -> bool {
    if task_cancellation.is_cancelled() {
        return false;
    }
    match request {
        DownloadRequest::SubmitUrl { .. }
        | DownloadRequest::SubmitBatch { .. }
        | DownloadRequest::ResumeFileIds { .. } => {
            handle_resolution_requests(vec![request], runtime, scheduler, tx, task_cancellation)
                .await
        }
        DownloadRequest::VerifyFiles {
            source_url,
            target: VerificationTarget::Resume,
            files,
        } => {
            handle_reverify_request(source_url, files, runtime, scheduler, tx, task_cancellation)
                .await;
            !task_cancellation.is_cancelled()
        }
        DownloadRequest::VerifyFiles {
            source_url,
            target: VerificationTarget::Completed,
            files,
        } => {
            let (file_ids, operation_ids, known_paths) = split_verify_requests(files);
            verify_completed_files(
                source_url,
                file_ids,
                operation_ids,
                known_paths,
                runtime,
                tx,
                task_cancellation,
            )
            .await;
            !task_cancellation.is_cancelled()
        }
        DownloadRequest::SyncPendingOrder { file_ids } => {
            scheduler.sync_pending_order(file_ids);
            true
        }
    }
}

fn split_verify_requests(
    files: Vec<VerifyFileRequest>,
) -> (
    Vec<FileId>,
    HashMap<FileId, VerificationOperationId>,
    HashMap<FileId, String>,
) {
    let mut file_ids = Vec::with_capacity(files.len());
    let mut operation_ids = HashMap::with_capacity(files.len());
    let mut known_paths = HashMap::new();
    for entry in files {
        operation_ids.insert(entry.file.clone(), entry.operation);
        if let Some(known_path) = entry.known_path {
            known_paths.insert(entry.file.clone(), known_path);
        }
        file_ids.push(entry.file);
    }
    (file_ids, operation_ids, known_paths)
}

async fn handle_reverify_request(
    source_url: String,
    files: Vec<VerifyFileRequest>,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) {
    let _ = tx.send(DownloadEvent::StatusMessage(format!(
        "Reverifying {} file(s)...",
        files.len()
    )));
    let resume_attempt_ids = files
        .iter()
        .filter_map(|entry| {
            entry
                .resume_attempt
                .map(|attempt_id| (entry.file.clone(), attempt_id))
        })
        .collect::<HashMap<_, _>>();
    let (file_ids, operation_ids, known_paths) = split_verify_requests(files);
    let mut paused = scheduler.pause_file_ids(&file_ids);
    for download in &mut paused {
        if let Some(attempt_id) = resume_attempt_ids.get(&download.file_id).copied() {
            download.attempt_id = attempt_id;
        }
    }
    for (id, attempt_id) in &resume_attempt_ids {
        if let Some(entry) = scheduler.entries.get_mut(id)
            && let Some(download) = entry.download.as_mut()
        {
            download.attempt_id = *attempt_id;
        }
    }
    scheduler.mark_resume_priority_file_ids(paused.iter().map(|download| &download.file_id));
    let reverified_ids = reverify_resume_files(
        source_url,
        file_ids.clone(),
        operation_ids,
        known_paths,
        runtime,
        tx,
        task_cancellation,
    )
    .await;
    scheduler.unpause_downloads(paused);
    scheduler.clear_resume_priority_file_ids(
        file_ids
            .iter()
            .filter(|file_id| !reverified_ids.contains(*file_id)),
    );
}

trait NodeFetcher: Sync {
    fn fetch(
        &self,
        source: &ResolvedUrl,
    ) -> impl Future<Output = Result<mega::Nodes, String>> + Send;
}

struct LiveNodeFetcher<'a>(&'a Arc<reqwest::Client>);

impl NodeFetcher for LiveNodeFetcher<'_> {
    async fn fetch(&self, source: &ResolvedUrl) -> Result<mega::Nodes, String> {
        fetch_node_set(source, self.0).await
    }
}

#[cfg(test)]
struct TestNodeFetcher<F>(F);

#[cfg(test)]
impl<F, Fut> NodeFetcher for TestNodeFetcher<F>
where
    F: Fn(&str) -> Fut + Sync,
    Fut: Future<Output = Result<mega::Nodes, String>> + Send,
{
    async fn fetch(&self, source: &ResolvedUrl) -> Result<mega::Nodes, String> {
        (self.0)(&source.source_url).await
    }
}

#[cfg(test)]
async fn resolve_download_requests_with_fetch<F, Fut>(
    requests: impl IntoIterator<Item = DownloadRequest>,
    submission_attempt_id: DownloadAttemptId,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
    fetch: F,
) -> Vec<FetchedNodeSet>
where
    F: Fn(&str) -> Fut + Sync,
    Fut: Future<Output = Result<mega::Nodes, String>> + Send,
{
    resolve_download_requests_with_fetcher(
        requests,
        submission_attempt_id,
        http,
        dlc_cache,
        tx,
        task_cancellation,
        &TestNodeFetcher(fetch),
    )
    .await
}

struct PendingSourceRequest {
    requested_files: RequestedFiles,
    attempt_ids: HashMap<FileId, DownloadAttemptId>,
    known_targets: HashMap<FileId, CommittedFileTarget>,
    emit_url_resolved: bool,
    merge_group: Option<usize>,
}

fn collect_pending_source_requests(
    requests: impl IntoIterator<Item = DownloadRequest>,
) -> IndexMap<String, PendingSourceRequest> {
    let mut by_source: IndexMap<String, PendingSourceRequest> = IndexMap::new();
    let mut next_merge_group = 0usize;

    for request in requests {
        match request {
            DownloadRequest::SubmitUrl { url, attempt_ids } => {
                let merge_group = Some(next_merge_group);
                next_merge_group = next_merge_group.saturating_add(1);
                by_source
                    .entry(url)
                    .and_modify(|entry| {
                        entry.requested_files = RequestedFiles::All;
                        entry.attempt_ids.clone_from(&attempt_ids);
                        entry.known_targets.clear();
                        entry.emit_url_resolved = true;
                        entry.merge_group = merge_group;
                    })
                    .or_insert_with(|| PendingSourceRequest {
                        requested_files: RequestedFiles::All,
                        attempt_ids,
                        known_targets: HashMap::new(),
                        emit_url_resolved: true,
                        merge_group,
                    });
            }
            DownloadRequest::SubmitBatch { urls, attempt_ids } => {
                let merge_group = Some(next_merge_group);
                next_merge_group = next_merge_group.saturating_add(1);
                for url in urls {
                    by_source
                        .entry(url)
                        .and_modify(|entry| {
                            entry.requested_files = RequestedFiles::All;
                            entry.attempt_ids.clone_from(&attempt_ids);
                            entry.known_targets.clear();
                            entry.emit_url_resolved = true;
                            entry.merge_group = merge_group;
                        })
                        .or_insert_with(|| PendingSourceRequest {
                            requested_files: RequestedFiles::All,
                            attempt_ids: attempt_ids.clone(),
                            known_targets: HashMap::new(),
                            emit_url_resolved: true,
                            merge_group,
                        });
                }
            }
            DownloadRequest::ResumeFileIds {
                source_url,
                file_ids,
                attempt_ids,
                known_targets,
            } => match by_source.entry(source_url) {
                indexmap::map::Entry::Vacant(slot) => {
                    slot.insert(PendingSourceRequest {
                        requested_files: RequestedFiles::Only(file_ids.into_iter().collect()),
                        attempt_ids,
                        known_targets,
                        emit_url_resolved: false,
                        merge_group: None,
                    });
                }
                indexmap::map::Entry::Occupied(mut slot) => {
                    let entry = slot.get_mut();
                    match &mut entry.requested_files {
                        RequestedFiles::Only(existing) => {
                            existing.extend(file_ids);
                        }
                        RequestedFiles::All => {
                            // A submit request for this URL takes precedence and should force all
                            // files to be resolved.
                        }
                    }
                    entry.attempt_ids.extend(attempt_ids);
                    entry.known_targets.extend(known_targets);
                }
            },
            DownloadRequest::VerifyFiles { .. } | DownloadRequest::SyncPendingOrder { .. } => {}
        }
    }

    by_source
}

async fn resolve_download_requests_with_fetcher<F: NodeFetcher>(
    requests: impl IntoIterator<Item = DownloadRequest>,
    submission_attempt_id: DownloadAttemptId,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
    fetcher: &F,
) -> Vec<FetchedNodeSet> {
    let by_source = collect_pending_source_requests(requests);

    let mut resolved = Vec::new();
    for (submitted_url, mut pending_req) in by_source {
        let sources = tokio::select! {
            () = task_cancellation.cancelled() => break,
            sources = resolve_submitted_url(&submitted_url, http, dlc_cache, tx) => sources,
        };
        let mut sources = sources.into_iter().peekable();
        while let Some(source) = sources.next() {
            let is_last = sources.peek().is_none();
            let (requested_files, requested_attempt_ids, known_targets) = if is_last {
                (
                    std::mem::replace(&mut pending_req.requested_files, RequestedFiles::All),
                    std::mem::take(&mut pending_req.attempt_ids),
                    std::mem::take(&mut pending_req.known_targets),
                )
            } else {
                (
                    pending_req.requested_files.clone(),
                    pending_req.attempt_ids.clone(),
                    pending_req.known_targets.clone(),
                )
            };
            let nodes = tokio::select! {
                () = task_cancellation.cancelled() => return resolved,
                result = fetcher.fetch(&source) => match result {
                    Ok(nodes) => Some(nodes),
                    Err(error) => {
                        let _ = tx.send(DownloadEvent::ScopeError {
                            scope: super::event::ErrorScope::SourceUrl(source.source_url.clone()),
                            error,
                        });
                        None
                    }
                },
            };
            resolved.push(FetchedNodeSet {
                resolved: source,
                nodes,
                requested_files,
                requested_attempt_ids,
                known_targets,
                submission_attempt_id,
                emit_url_resolved: pending_req.emit_url_resolved,
                merge_group: pending_req.merge_group,
            });
        }
    }

    resolved
}

async fn resolve_submitted_url(
    url: &str,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
) -> Vec<ResolvedUrl> {
    if is_dlc_path(url) {
        return resolve_dlc_urls(url, http, dlc_cache, tx).await;
    }

    vec![ResolvedUrl::direct(url)]
}

async fn resolve_dlc_urls(
    url: &str,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
) -> Vec<ResolvedUrl> {
    let _ = tx.send(DownloadEvent::StatusMessage(format!(
        "Processing DLC: {url}"
    )));

    match crate::parse_dlc_file(url, http, dlc_cache).await {
        Ok(dlc_urls) => {
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "DLC {url}: {} MEGA link(s)",
                dlc_urls.len()
            )));
            dlc_urls
                .into_iter()
                .map(|resolved_url| ResolvedUrl::from_source(resolved_url, url))
                .collect()
        }
        Err(e) => {
            let _ = tx.send(DownloadEvent::ScopeError {
                scope: super::event::ErrorScope::SourceUrl(url.to_string()),
                error: format!("DLC parse error: {e}"),
            });
            Vec::new()
        }
    }
}

async fn collect_verification_items(
    source_url: &str,
    file_ids: Vec<FileId>,
    known_paths: &HashMap<FileId, String>,
    target: VerificationTarget,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
) -> (
    HashSet<FileId>,
    usize,
    Vec<(FileId, crate::OwnedDownloadItem)>,
) {
    let mut requested = file_ids.into_iter().collect::<HashSet<_>>();
    let sources = resolve_submitted_url(source_url, &runtime.http, &runtime.dlc_cache, tx).await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(crate::NoProgress);
    let mut matched = 0usize;
    let mut items = Vec::new();

    for source in sources {
        let nodes = match fetch_node_set(&source, &runtime.http).await {
            Ok(nodes) => nodes,
            Err(error) => {
                let _ = tx.send(DownloadEvent::ScopeError {
                    scope: super::event::ErrorScope::SourceUrl(source.source_url),
                    error,
                });
                continue;
            }
        };
        let mut pure = crate::download::collect_pure_source(&nodes, |item, _, _| {
            resolve_requested_file_id_in_set(
                &requested,
                &source.source_url,
                item.node.handle(),
                &item.path,
            )
        });
        for candidate in &mut pure.candidates {
            if let Some(known_path) = known_paths.get(&candidate.meta) {
                candidate.item.path.clone_from(known_path);
            }
        }
        let renamed = if known_paths.is_empty() {
            crate::download::deduplicate_and_rename_sources(vec![pure])
                .into_iter()
                .next()
                .expect("single-source deduplication produces one source")
        } else {
            pure
        };
        let inspected = runtime
            .downloader
            .inspect_candidates(renamed.candidates, progress.as_ref())
            .await;
        let candidates = match target {
            VerificationTarget::Completed => inspected.completed,
            VerificationTarget::Resume => inspected
                .to_download
                .into_iter()
                .chain(inspected.completed)
                .collect(),
        };
        for candidate in candidates {
            let id = candidate.meta;
            requested.remove(&id);
            matched = matched.saturating_add(1);
            items.push((id, candidate.item.into_owned()));
        }
    }

    (requested, matched, items)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Verification batching coordinates target resolution, concurrency, progress, cancellation, and result emission"
)]
async fn run_verification_batch<T, F, Fut>(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    known_paths: HashMap<FileId, String>,
    target: VerificationTarget,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
    run_item: F,
) -> Vec<Option<T>>
where
    T: Send + 'static,
    F: Fn(
            Arc<crate::Downloader>,
            FileId,
            crate::OwnedDownloadItem,
            VerificationOperationId,
            DownloadEventSender,
            Arc<VerificationProgress>,
        ) -> Fut
        + Clone
        + Send
        + Sync
        + 'static,
    Fut: Future<Output = Result<Option<T>, (&'static str, crate::Error)>> + Send,
{
    let (requested, matched, items) = tokio::select! {
        () = task_cancellation.cancelled() => return Vec::new(),
        collected = collect_verification_items(&source_url, file_ids, &known_paths, target, runtime, tx) => collected,
    };

    let operation_ids = Arc::new(operation_ids);
    let operation_ids_for_items = Arc::clone(&operation_ids);
    let downloader = Arc::clone(&runtime.downloader);
    let tx_for_items = tx.clone();
    let item_cancellation = task_cancellation.clone();
    let results = tokio::select! {
        () = task_cancellation.cancelled() => return Vec::new(),
        results = for_each_verification_item(items, PACKAGE_REVERIFY_CONCURRENCY, move |(id, item)| {
            let downloader = Arc::clone(&downloader);
            let tx = tx_for_items.clone();
            let operation_ids = Arc::clone(&operation_ids_for_items);
            let run_item = run_item.clone();
            let item_cancellation = item_cancellation.clone();
            async move {
                if item_cancellation.is_cancelled() {
                    return None;
                }
                let operation_id = operation_ids.get(&id).copied()?;
                let progress = Arc::new(VerificationProgress::new(
                    tx.clone(),
                    id.clone(),
                    operation_id,
                ));
                let outcome = tokio::select! {
                    () = item_cancellation.cancelled() => {
                        progress.flush_pending();
                        return None;
                    }
                    outcome = run_item(
                        downloader,
                        id.clone(),
                        item,
                        operation_id,
                        tx.clone(),
                        Arc::clone(&progress),
                    ) => outcome,
                };
                progress.flush_pending();
                match outcome {
                    Ok(value) => value,
                    Err((error_prefix, error)) => {
                        let _ = tx.send(DownloadEvent::VerificationFailed {
                            id,
                            operation_id,
                            error: format!("{error_prefix}: {error}"),
                        });
                        None
                    }
                }
            }
        }) => results,
    };

    let (empty_prefix, missing_error) = match target {
        VerificationTarget::Completed => (
            "No completed file(s) found to verify for",
            "Completed file was not found during verification",
        ),
        VerificationTarget::Resume => (
            "No matching file(s) found to reverify for",
            "File was not found during reverify",
        ),
    };
    if matched == 0 {
        let _ = tx.send(DownloadEvent::StatusMessage(format!(
            "{empty_prefix} {source_url}"
        )));
    }
    for id in requested {
        if let Some(operation_id) = operation_ids.get(&id).copied() {
            let _ = tx.send(DownloadEvent::VerificationFailed {
                id,
                operation_id,
                error: missing_error.to_string(),
            });
        }
    }

    results
}

async fn verify_completed_files(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    known_paths: HashMap<FileId, String>,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) {
    let _ = run_verification_batch(
        source_url,
        file_ids,
        operation_ids,
        known_paths,
        VerificationTarget::Completed,
        runtime,
        tx,
        task_cancellation,
        |downloader, id, item, operation_id, tx, progress| async move {
            let result = downloader
                .verify_completed_file_with_progress(
                    &item.node,
                    &item.path,
                    Some(progress.as_ref()),
                )
                .await
                .map_err(|error| ("Final verification failed", error))?;
            let _ = tx.send(DownloadEvent::CompletedFileVerified {
                id,
                operation_id,
                bytes: result.bytes,
            });
            let mut message = String::with_capacity(item.path.len().saturating_add(40));
            let _ = write!(message, "Verified {}: ", item.path);
            crate::format::push_formatted_bytes(&mut message, result.bytes);
            message.push_str(" final file OK");
            let _ = tx.send(DownloadEvent::StatusMessage(message));
            Ok(Some(()))
        },
    )
    .await;
}

async fn reverify_resume_files(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    known_paths: HashMap<FileId, String>,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
    task_cancellation: &CancellationToken,
) -> HashSet<FileId> {
    run_verification_batch(
        source_url,
        file_ids,
        operation_ids,
        known_paths,
        VerificationTarget::Resume,
        runtime,
        tx,
        task_cancellation,
        |downloader, id, item, operation_id, tx, progress| async move {
            match downloader
                .reverify_resume_file_with_progress(&item.node, &item.path, Some(progress.as_ref()))
                .await
                .map_err(|error| ("Reverify failed", error))?
            {
                crate::ResumeReverify::Verified { chunks, bytes } => {
                    let _ = tx.send(DownloadEvent::ResumeReverified {
                        id: id.clone(),
                        operation_id,
                        chunks,
                        bytes,
                    });
                    let _ = tx.send(DownloadEvent::StatusMessage(format!(
                        "Reverified {}: {chunks} chunk(s), {} reusable",
                        item.path,
                        format_bytes(bytes)
                    )));
                }
                crate::ResumeReverify::NoSidecar => {
                    let _ = tx.send(DownloadEvent::ResumeReverified {
                        id: id.clone(),
                        operation_id,
                        chunks: 0,
                        bytes: 0,
                    });
                    let _ = tx.send(DownloadEvent::StatusMessage(format!(
                        "Reverified {}: no resume sidecar",
                        item.path
                    )));
                }
            }
            Ok(Some(id))
        },
    )
    .await
    .into_iter()
    .flatten()
    .collect()
}

fn handle_download_join_result(
    result: Result<DownloadTaskResult, tokio::task::JoinError>,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
) {
    match result {
        Ok(task) => {
            scheduler.active_task_files.remove(&task.task_id);
            scheduler.finish_download(&task.id, task.attempt_id, &task.result);
            if let Err(error) = task.result
                && !error.is_cancelled()
            {
                let _ = tx.send(DownloadEvent::FileError {
                    id: task.id,
                    error: format!("Download failed: {error}"),
                    attempt_id: task.attempt_id,
                });
            }
        }
        Err(error) => {
            if let Some((file_id, attempt_id)) = scheduler.active_task_files.remove(&error.id()) {
                scheduler.discard_download(&file_id, attempt_id);
                let _ = tx.send(DownloadEvent::FileError {
                    id: file_id,
                    error: format!("Download task failed: {error}"),
                    attempt_id,
                });
            }
            let _ = tx.send(DownloadEvent::ScopeError {
                scope: super::event::ErrorScope::DownloadTask,
                error: format!("Download task panicked: {error}"),
            });
        }
    }
}

async fn start_pending_downloads(
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    event_tx: &DownloadEventSender,
    token_tx: &mpsc::Sender<TokenMessage>,
    pause_rx: &watch::Receiver<bool>,
    task_cancellation: &CancellationToken,
) -> bool {
    if *pause_rx.borrow() || task_cancellation.is_cancelled() {
        return true;
    }

    let capacity = runtime
        .concurrent_files
        .saturating_sub(scheduler.active_download_count());
    let startable = scheduler.select_startable_file_ids(capacity, |file_id| {
        scheduler.has_available_download(file_id)
    });
    for file_id in startable {
        let Some(item) = scheduler.available_download(&file_id).cloned() else {
            continue;
        };
        if !scheduler.claim_download(&file_id) {
            continue;
        }
        let cancel_token = match register_download_token(
            file_id.clone(),
            item.attempt_id,
            token_tx,
            task_cancellation,
        )
        .await
        {
            Ok(cancel_token) => cancel_token,
            Err(error) => {
                scheduler.release_download_claim(file_id);
                log::warn!("Unable to register download cancellation token: {error}");
                return false;
            }
        };
        let attempt_id = item.attempt_id;
        let task_id = spawn_file_download(
            &mut scheduler.join_set,
            item,
            Arc::clone(&runtime.downloader),
            event_tx.clone(),
            pause_rx.clone(),
            cancel_token,
        );
        scheduler
            .active_task_files
            .insert(task_id, (file_id, attempt_id));
    }
    true
}

async fn register_download_token(
    file_id: FileId,
    attempt_id: DownloadAttemptId,
    token_tx: &mpsc::Sender<TokenMessage>,
    task_cancellation: &CancellationToken,
) -> Result<CancellationToken, mpsc::error::SendError<TokenMessage>> {
    let cancel_token = task_cancellation.child_token();
    token_tx
        .send(TokenMessage {
            file_id,
            attempt_id,
            token: cancel_token.clone(),
        })
        .await
        .map(|()| cancel_token)
}

fn spawn_file_download(
    join_set: &mut tokio::task::JoinSet<DownloadTaskResult>,
    item: QueuedDownload,
    downloader: Arc<crate::Downloader>,
    event_tx: DownloadEventSender,
    pause_rx: watch::Receiver<bool>,
    cancel_token: CancellationToken,
) -> tokio::task::Id {
    join_set
        .spawn(async move {
            let file_id = item.file_id;
            let attempt_id = item.attempt_id;
            let progress = file_progress(&file_id, attempt_id, &event_tx);
            let result = downloader
                .download_file(
                    &item.item.node,
                    &item.item.path,
                    &progress,
                    Some(cancel_token),
                )
                .await;
            emit_pause_cancellation_if_needed(&file_id, attempt_id, &result, &pause_rx, &event_tx);
            DownloadTaskResult {
                task_id: tokio::task::id(),
                id: file_id,
                attempt_id,
                result,
            }
        })
        .id()
}

fn file_progress(
    file_id: &FileId,
    attempt_id: DownloadAttemptId,
    event_tx: &DownloadEventSender,
) -> Arc<dyn DownloadProgress> {
    Arc::new(FileProgress {
        tx: event_tx.clone(),
        id: file_id.clone(),
        attempt_id,
    })
}

fn emit_pause_cancellation_if_needed(
    file_id: &FileId,
    attempt_id: DownloadAttemptId,
    result: &crate::Result<crate::FileStats>,
    pause_rx: &watch::Receiver<bool>,
    event_tx: &DownloadEventSender,
) {
    if result.as_ref().is_err_and(crate::Error::is_cancelled) && *pause_rx.borrow() {
        let _ = event_tx.send(DownloadEvent::FileCancelled {
            id: file_id.clone(),
            attempt_id,
        });
    }
}

async fn fetch_node_set(
    resolved: &ResolvedUrl,
    http: &Arc<reqwest::Client>,
) -> Result<mega::Nodes, String> {
    let fetch_result =
        std::panic::AssertUnwindSafe(crate::fetch_public_nodes(http, &resolved.source_url))
            .catch_unwind()
            .await;

    match fetch_result {
        Ok(Ok(nodes)) => Ok(nodes),
        Ok(Err(e)) => Err(format!("Fetch failed: {e}")),
        Err(panic) => Err(format!("Fetch panicked: {}", describe_panic(&*panic))),
    }
}

struct TuiCandidateMeta {
    resolved: Arc<ResolvedUrl>,
    file_id: FileId,
    attempt_id: DownloadAttemptId,
}

async fn collect_batch(
    node_sets: &[FetchedNodeSet],
    downloader: &Arc<crate::Downloader>,
    event_tx: &DownloadEventSender,
) -> CollectedBatch {
    let successful_submitted_urls = successful_submitted_urls(node_sets.iter());
    let resolved_sources = build_resolved_tui_sources(node_sets);
    let progress = collection_progress(event_tx, node_sets, &resolved_sources);

    let mut queued_items = Vec::new();
    let mut completed_items = Vec::new();
    let mut skipped_count = 0;
    let mut partial_count = 0;

    for source in resolved_sources {
        let inspected = downloader
            .inspect_candidates(source.candidates, progress.as_ref())
            .await;
        skipped_count += inspected.skipped;
        partial_count += inspected.partial;
        queued_items.extend(inspected.to_download.into_iter().map(into_queued_download));
        completed_items.extend(inspected.completed.into_iter().map(into_queued_download));
    }

    CollectedBatch {
        queued_items,
        completed_items,
        skipped_count,
        partial_count,
        successful_submitted_urls,
    }
}

struct PendingTuiCandidate {
    base_resolved: ResolvedUrl,
    file_id: FileId,
    attempt_id: DownloadAttemptId,
    known_target: Option<CommittedFileTarget>,
}

fn finalize_tui_source(
    source: crate::download::PureCollectedSource<'_, PendingTuiCandidate>,
) -> crate::download::PureCollectedSource<'_, TuiCandidateMeta> {
    let mut default_resolved: Option<Arc<ResolvedUrl>> = None;
    let mut overridden_resolved: HashMap<(PackageId, String), Arc<ResolvedUrl>> = HashMap::new();
    let default_package_id = source.package_id;
    let default_display_name = source.package_display_name.clone();

    let candidates = source
        .candidates
        .into_iter()
        .map(|mut candidate| {
            let meta = candidate.meta;
            let resolved = if let Some(target) = meta.known_target {
                candidate.item.path = target.path;
                let key = (target.package_id, target.package_display_name.clone());
                Arc::clone(overridden_resolved.entry(key).or_insert_with(|| {
                    let mut resolved = meta.base_resolved;
                    resolved.package_id = Some(target.package_id);
                    resolved.package_display_name = Some(target.package_display_name);
                    Arc::new(resolved)
                }))
            } else {
                Arc::clone(default_resolved.get_or_insert_with(|| {
                    let mut resolved = meta.base_resolved;
                    resolved.package_id = Some(default_package_id);
                    resolved.package_display_name = Some(default_display_name.clone());
                    Arc::new(resolved)
                }))
            };
            crate::download::CollectedCandidate {
                item: candidate.item,
                meta: TuiCandidateMeta {
                    resolved,
                    file_id: meta.file_id,
                    attempt_id: meta.attempt_id,
                },
            }
        })
        .collect();

    crate::download::PureCollectedSource {
        package_id: source.package_id,
        package_display_name: source.package_display_name,
        has_folder_root: source.has_folder_root,
        unfiltered_owners: source.unfiltered_owners,
        candidates,
        filtered_out: source.filtered_out,
    }
}

fn build_resolved_tui_sources(
    node_sets: &[FetchedNodeSet],
) -> Vec<crate::download::PureCollectedSource<'_, TuiCandidateMeta>> {
    let mut fresh_entries: Vec<(
        Option<usize>,
        Option<crate::download::PureCollectedSource<'_, PendingTuiCandidate>>,
    )> = Vec::new();
    let mut merge_groups: std::collections::BTreeMap<usize, Vec<usize>> =
        std::collections::BTreeMap::new();
    let mut resumed_sources = Vec::new();

    for node_set in node_sets {
        let Some(nodes) = node_set.nodes.as_ref() else {
            continue;
        };
        let mut pure = crate::download::collect_pure_source(nodes, |item, _, _| {
            let file_id = resolve_requested_file_id(
                &node_set.requested_files,
                &node_set.resolved.source_url,
                item.node.handle(),
                &item.path,
            )?;
            let attempt_id = node_set
                .requested_attempt_ids
                .get(&file_id)
                .or_else(|| node_set.requested_attempt_ids.get(item.path.as_str()))
                .copied()
                .unwrap_or(DownloadAttemptId::new(0));
            let known_target = node_set.known_targets.get(&file_id).cloned();
            Some(PendingTuiCandidate {
                base_resolved: node_set.resolved.clone(),
                file_id,
                attempt_id,
                known_target,
            })
        });
        pure.candidates =
            order_pending_candidates_by_request(pure.candidates, &node_set.requested_files);
        if node_set.emit_url_resolved && node_set.known_targets.is_empty() {
            let fresh_idx = fresh_entries.len();
            if let Some(group_id) = node_set.merge_group {
                merge_groups.entry(group_id).or_default().push(fresh_idx);
            }
            fresh_entries.push((node_set.merge_group, Some(pure)));
        } else {
            resumed_sources.push(finalize_tui_source(pure));
        }
    }

    for indices in merge_groups.into_values() {
        if indices.len() < 2 {
            continue;
        }
        let group_sources = indices
            .iter()
            .filter_map(|&idx| fresh_entries[idx].1.take())
            .collect();
        let merged = crate::download::merge_batch_sources(group_sources);
        for (idx, source) in indices.into_iter().zip(merged) {
            fresh_entries[idx].1 = Some(source);
        }
    }

    let merged_fresh = fresh_entries
        .into_iter()
        .filter_map(|(_, source)| source.map(finalize_tui_source))
        .collect();
    let mut resolved = crate::download::deduplicate_and_rename_sources(merged_fresh);
    resolved.extend(resumed_sources);
    resolved
}

fn order_pending_candidates_by_request<'a>(
    candidates: Vec<crate::download::CollectedCandidate<'a, PendingTuiCandidate>>,
    requested_files: &RequestedFiles,
) -> Vec<crate::download::CollectedCandidate<'a, PendingTuiCandidate>> {
    let RequestedFiles::Only(requested) = requested_files else {
        return candidates;
    };

    let mut by_id = candidates
        .into_iter()
        .map(|candidate| (candidate.meta.file_id.clone(), candidate))
        .collect::<HashMap<_, _>>();
    requested
        .iter()
        .filter_map(|file_id| by_id.remove(file_id))
        .collect()
}

fn collection_progress(
    event_tx: &DownloadEventSender,
    node_sets: &[FetchedNodeSet],
    resolved_sources: &[crate::download::PureCollectedSource<'_, TuiCandidateMeta>],
) -> Arc<dyn DownloadProgress> {
    let default_attempt_id = node_sets
        .first()
        .map_or(DownloadAttemptId::new(0), |node_set| {
            node_set.submission_attempt_id
        });
    let attempt_ids = node_sets
        .iter()
        .flat_map(|node_set| node_set.requested_attempt_ids.iter())
        .map(|(id, attempt_id)| (id.clone(), *attempt_id))
        .collect();
    let explicit_ids = resolved_sources
        .iter()
        .flat_map(|source| source.candidates.iter())
        .map(|candidate| (candidate.item.path.clone(), candidate.meta.file_id.clone()))
        .collect();
    Arc::new(TuiProgress::with_ids(
        event_tx.clone(),
        default_attempt_id,
        explicit_ids,
        attempt_ids,
    ))
}

fn into_queued_download(
    candidate: crate::download::CollectedCandidate<'_, TuiCandidateMeta>,
) -> QueuedDownload {
    let crate::download::CollectedCandidate { item, meta } = candidate;
    QueuedDownload {
        file_id: meta.file_id,
        resolved: meta.resolved,
        attempt_id: meta.attempt_id,
        item: item.into_owned(),
    }
}

fn successful_submitted_urls<'a>(
    resolved_urls: impl IntoIterator<Item = &'a FetchedNodeSet>,
) -> Vec<String> {
    let mut seen = HashSet::<&str>::new();
    let mut urls = Vec::new();

    for resolved in resolved_urls {
        if !resolved.emit_url_resolved || resolved.nodes.is_none() {
            continue;
        }
        if seen.insert(resolved.resolved.submitted_url.as_str()) {
            urls.push(resolved.resolved.submitted_url.clone());
        }
    }

    urls
}

fn resolve_matching_file_id(
    source_url: &str,
    remote_handle: &str,
    path: &str,
    contains_id: impl Fn(&FileId) -> bool,
    contains_path: impl Fn(&str) -> bool,
) -> Option<FileId> {
    let remote_id = FileId::for_remote_file(source_url, remote_handle);
    if contains_id(&remote_id) {
        Some(remote_id)
    } else if contains_path(path) {
        Some(FileId::from(path))
    } else {
        None
    }
}

fn resolve_requested_file_id_in_set(
    requested_ids: &HashSet<FileId>,
    source_url: &str,
    remote_handle: &str,
    path: &str,
) -> Option<FileId> {
    resolve_matching_file_id(
        source_url,
        remote_handle,
        path,
        |id| requested_ids.contains(id),
        |path| requested_ids.contains(path),
    )
}

fn resolve_requested_file_id(
    requested_files: &RequestedFiles,
    source_url: &str,
    remote_handle: &str,
    path: &str,
) -> Option<FileId> {
    match requested_files {
        RequestedFiles::All => Some(FileId::for_remote_file(source_url, remote_handle)),
        RequestedFiles::Only(ids) => resolve_matching_file_id(
            source_url,
            remote_handle,
            path,
            |id| ids.contains(id),
            |path| ids.contains(path),
        ),
    }
}

#[cfg(test)]
fn visible_downloads(
    items: Vec<crate::OwnedDownloadItem>,
    resolved: &Arc<ResolvedUrl>,
    requested_files: &RequestedFiles,
    requested_attempt_ids: &HashMap<FileId, DownloadAttemptId>,
    _submission_attempt_id: DownloadAttemptId,
) -> Vec<QueuedDownload> {
    items
        .into_iter()
        .map(|item| {
            let file_id = resolve_requested_file_id(
                requested_files,
                &resolved.source_url,
                item.node.handle(),
                &item.path,
            )
            .unwrap_or_else(|| FileId::for_remote_file(&resolved.source_url, item.node.handle()));
            let attempt_id = requested_attempt_ids
                .get(&file_id)
                .or_else(|| requested_attempt_ids.get(item.path.as_str()))
                .copied()
                .unwrap_or(DownloadAttemptId::new(0));
            QueuedDownload {
                file_id,
                resolved: Arc::clone(resolved),
                attempt_id,
                item,
            }
        })
        .collect()
}
