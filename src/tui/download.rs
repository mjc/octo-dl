//! Download task management and transport-side event emission.

#![allow(
    clippy::needless_pass_by_value,
    clippy::significant_drop_tightening,
    clippy::too_many_lines,
    clippy::unused_self
)]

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

use crate::core::{FileAccounting, FileId, PackageId};
use crate::{
    DlcKeyCache, DownloadConfig, DownloadProgress, core::ProgressDelta, format_bytes, is_dlc_path,
};
use dirs;

use super::event::{
    DownloadAttemptId, DownloadChannels, DownloadEvent, DownloadEventSender, DownloadRequest,
    FileOrigin, QueuedFile, TokenMessage, TuiProgress, VerificationOperationId,
};

const PACKAGE_REVERIFY_CONCURRENCY: usize = 4;
const VERIFICATION_PROGRESS_EVENT_BYTES: u64 = 8 * 1024 * 1024;

pub fn schedule_resume_artifact_delete(path: String) {
    for artifact in resume_artifact_paths(&path) {
        if let Err(error) = std::fs::remove_file(&artifact)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "Failed to delete resume artifact {}: {error}",
                artifact.display()
            );
        }
    }
}

pub fn schedule_output_artifact_delete(path: String) {
    if let Err(error) = std::fs::remove_file(&path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("Failed to delete output artifact {path}: {error}");
    }
}

fn resume_artifact_paths(path: &str) -> [std::path::PathBuf; 4] {
    [
        crate::download::part_path(path),
        crate::download::sidecar_path(path),
        crate::download::legacy_binary_sidecar_path(path),
        crate::download::legacy_json_sidecar_path(path),
    ]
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
    submission_attempt_id: DownloadAttemptId,
    emit_url_resolved: bool,
}

#[derive(Clone)]
enum RequestedFiles {
    All,
    Only(IndexSet<FileId>),
}

#[derive(Clone)]
struct QueuedDownload {
    file_id: FileId,
    resolved: ResolvedUrl,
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

    fn complete_event(&self) -> DownloadEvent {
        DownloadEvent::FileComplete {
            id: self.file_id.clone(),
            attempt_id: self.attempt_id,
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

    fn emit_events(&self, event_tx: &DownloadEventSender) {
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

    fn emit_completed_file_events(&self, event_tx: &DownloadEventSender) {
        for item in &self.completed_items {
            let _ = event_tx.send(DownloadEvent::FileQueued(
                item.queued_event(FileAccounting::Preexisting),
            ));
            let _ = event_tx.send(item.complete_event());
        }
    }

    fn emit_url_resolved_events(&self, event_tx: &DownloadEventSender) {
        for url in &self.successful_submitted_urls {
            let _ = event_tx.send(DownloadEvent::UrlResolved { url: url.clone() });
        }
    }
}

struct CollectedNodeSet {
    queued_items: Vec<QueuedDownload>,
    completed_items: Vec<QueuedDownload>,
    skipped_count: usize,
    partial_count: usize,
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

struct SchedulerState {
    desired_pending_order: Vec<FileId>,
    desired_pending_set: HashSet<FileId, FxBuildHasher>,
    pending_queue: VecDeque<FileId>,
    resume_priority_set: HashSet<FileId, FxBuildHasher>,
    available_downloads: HashMap<FileId, QueuedDownload, FxBuildHasher>,
    active_downloads: HashSet<FileId, FxBuildHasher>,
    active_task_files: HashMap<tokio::task::Id, (FileId, DownloadAttemptId)>,
    join_set: tokio::task::JoinSet<DownloadTaskResult>,
}

impl SchedulerState {
    fn new() -> Self {
        Self {
            desired_pending_order: Vec::new(),
            desired_pending_set: HashSet::with_hasher(FxBuildHasher),
            pending_queue: VecDeque::new(),
            resume_priority_set: HashSet::with_hasher(FxBuildHasher),
            available_downloads: HashMap::with_hasher(FxBuildHasher),
            active_downloads: HashSet::with_hasher(FxBuildHasher),
            active_task_files: HashMap::new(),
            join_set: tokio::task::JoinSet::new(),
        }
    }

    fn has_available_download(&self, file_id: &FileId) -> bool {
        self.available_downloads.contains_key(file_id)
    }

    fn has_active_download(&self, file_id: &FileId) -> bool {
        self.active_downloads.contains(file_id)
    }

    /// Atomically moves a queued file into the active state.
    ///
    /// The scheduler still owns the queue and task map for now, but callers
    /// must use this transition so the value-keyed active state cannot diverge
    /// from the pending queue when a task is started.
    fn claim_download(&mut self, file_id: &FileId) -> bool {
        if self.has_active_download(file_id) {
            return false;
        }

        self.pending_queue.retain(|pending| pending != file_id);
        self.resume_priority_set.remove(file_id);
        self.active_downloads.insert(file_id.clone());
        true
    }

    /// Releases a claim when task setup fails before a task is spawned.
    fn release_download_claim(&mut self, file_id: FileId) {
        self.active_downloads.remove(&file_id);
        if !self.pending_queue.contains(&file_id) {
            self.pending_queue.push_front(file_id);
        }
    }

    fn sync_pending_order(&mut self, file_ids: Vec<FileId>) {
        if file_ids == self.desired_pending_order {
            return;
        }
        if file_ids.len() >= self.desired_pending_order.len()
            && file_ids[..self.desired_pending_order.len()] == self.desired_pending_order
        {
            for file_id in &file_ids[self.desired_pending_order.len()..] {
                if self.has_available_download(file_id) && !self.has_active_download(file_id) {
                    self.pending_queue.push_back(file_id.clone());
                }
            }
            self.desired_pending_order = file_ids;
            self.rebuild_desired_pending_set();
            return;
        }
        self.desired_pending_order = file_ids;
        self.rebuild_desired_pending_set();
        self.rebuild_pending_queue();
    }

    fn register_resolved_batch(&mut self, batch: CollectedBatch) -> CollectedBatch {
        for item in &batch.queued_items {
            self.available_downloads
                .insert(item.file_id.clone(), item.clone());
        }
        batch
    }

    fn finish_download(
        &mut self,
        file_id: &FileId,
        attempt_id: DownloadAttemptId,
        result: &crate::Result<crate::FileStats>,
    ) {
        self.active_downloads.remove(file_id);
        if result.as_ref().is_err_and(crate::Error::is_cancelled) {
            self.rebuild_pending_queue();
            return;
        }
        let finished_attempt_is_available = self
            .available_downloads
            .get(file_id)
            .is_some_and(|available| available.attempt_id == attempt_id);
        if finished_attempt_is_available {
            self.available_downloads.remove(file_id);
        }
        self.rebuild_pending_queue();
    }

    fn discard_download(&mut self, file_id: &FileId, attempt_id: DownloadAttemptId) {
        self.active_downloads.remove(file_id);
        let failed_attempt_is_available = self
            .available_downloads
            .get(file_id)
            .is_some_and(|available| available.attempt_id == attempt_id);
        if failed_attempt_is_available {
            self.available_downloads.remove(file_id);
            self.resume_priority_set.remove(file_id);
            self.pending_queue.retain(|pending| pending != file_id);
        }
        self.rebuild_pending_queue();
    }

    fn pause_file_ids(&mut self, file_ids: &[FileId]) -> Vec<QueuedDownload> {
        let mut paused = Vec::new();
        let removed_file_ids = file_ids
            .iter()
            .map(super::super::core::model::FileId::as_str)
            .collect::<HashSet<_, FxBuildHasher>>();
        for file_id in file_ids {
            let active = self.has_active_download(file_id);
            if let Some(download) = self.available_downloads.remove(file_id) {
                paused.push(download);
            }
            self.resume_priority_set.remove(file_id);
            if !active {
                self.desired_pending_set.remove(file_id);
            }
        }
        let active_file_ids = self.active_downloads.clone();
        self.desired_pending_order.retain(|file_id| {
            !removed_file_ids.contains(file_id.as_str()) || active_file_ids.contains(file_id)
        });
        self.pending_queue.retain(|file_id| {
            !removed_file_ids.contains(file_id.as_str()) || active_file_ids.contains(file_id)
        });
        paused
    }

    fn unpause_downloads(&mut self, downloads: impl IntoIterator<Item = QueuedDownload>) {
        for download in downloads {
            let file_id = download.file_id.clone();
            self.available_downloads.insert(file_id.clone(), download);
            if self.desired_pending_set.insert(file_id.clone()) {
                self.desired_pending_order.push(file_id.clone());
            }
            if !self.has_active_download(&file_id) {
                self.pending_queue.push_back(file_id.clone());
            }
            self.resume_priority_set.insert(file_id);
        }
    }

    fn mark_resume_priority_file_ids(&mut self, file_ids: &[FileId]) {
        self.resume_priority_set.extend(file_ids.iter().cloned());
    }

    fn clear_resume_priority_file_ids(&mut self, file_ids: impl IntoIterator<Item = FileId>) {
        for file_id in file_ids {
            self.resume_priority_set.remove(&file_id);
        }
    }

    fn rebuild_pending_queue(&mut self) {
        let desired_pending_order = &self.desired_pending_order;
        let available_downloads = &self.available_downloads;
        let active_downloads = &self.active_downloads;
        self.pending_queue.clear();
        for file_id in desired_pending_order {
            let is_available = available_downloads.contains_key(file_id);
            let is_active = active_downloads.contains(file_id);
            if is_available && !is_active {
                self.pending_queue.push_back(file_id.clone());
            }
        }
    }

    fn rebuild_desired_pending_set(&mut self) {
        self.desired_pending_set.clear();
        self.desired_pending_set
            .extend(self.desired_pending_order.iter().cloned());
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
            .pending_queue
            .iter()
            .filter(|file_id| {
                self.resume_priority_set.contains(*file_id)
                    && is_available(file_id)
                    && !self.active_downloads.contains(*file_id)
            })
            .take(capacity)
            .cloned()
            .collect::<Vec<_>>();
        if !resume_priority.is_empty() {
            return resume_priority;
        }
        if self
            .resume_priority_set
            .iter()
            .any(|file_id| !self.active_downloads.contains(file_id))
        {
            return Vec::new();
        }

        self.pending_queue
            .iter()
            .filter(|file_id| is_available(file_id) && !self.active_downloads.contains(*file_id))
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
        let _ = self
            .tx
            .send(DownloadEvent::VerificationProgressForOperation {
                id: self.id.clone(),
                operation_id: VerificationOperationId::new(self.attempt_id.raw()),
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
    operation_id: Option<VerificationOperationId>,
    pending_bytes: AtomicU64,
}

impl VerificationProgress {
    #[cfg(test)]
    fn new<E>(tx: E, id: FileId) -> Self
    where
        E: Into<DownloadEventSender>,
    {
        Self::with_operation(tx.into(), id, None)
    }

    const fn with_operation(
        tx: DownloadEventSender,
        id: FileId,
        operation_id: Option<VerificationOperationId>,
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
        let event = self.operation_id.map_or_else(
            || DownloadEvent::VerificationProgress {
                id: self.id.clone(),
                bytes_delta,
            },
            |operation_id| DownloadEvent::VerificationProgressForOperation {
                id: self.id.clone(),
                operation_id,
                bytes_delta,
            },
        );
        let _ = self.tx.send(event);
    }
}

impl DownloadProgress for VerificationProgress {
    fn on_progress(&self, _name: &str, delta: ProgressDelta) {
        let previous = self
            .pending_bytes
            .fetch_add(delta.total_bytes_delta, Ordering::AcqRel);
        if previous.saturating_add(delta.total_bytes_delta) < VERIFICATION_PROGRESS_EVENT_BYTES {
            return;
        }
        let bytes_delta = self.pending_bytes.swap(0, Ordering::AcqRel);
        self.send_progress(bytes_delta);
    }
}

async fn for_each_verification_item<T, F, Fut>(items: Vec<T>, limit: usize, f: F)
where
    T: Send + 'static,
    F: Fn(T) -> Fut + Clone,
    Fut: Future<Output = ()> + Send,
{
    stream::iter(items)
        .for_each_concurrent(limit.max(1), move |item| {
            let f = f.clone();
            async move { f(item).await }
        })
        .await;
}

#[allow(clippy::too_many_lines)]
pub(super) async fn run_download(channels: DownloadChannels, config: DownloadConfig) {
    let DownloadChannels {
        client_rx,
        event_tx: tx,
        mut url_rx,
        token_tx,
        pause_rx,
        task_cancellation,
    } = channels;

    // Receive the pre-authenticated client from the login task
    let Some(rx) = client_rx else {
        let _ = tx.send(DownloadEvent::ScopeError {
            scope: "setup".to_string(),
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
            scope: "setup".to_string(),
            error: "Login task dropped before sending client".to_string(),
        });
        return;
    };
    let (mega_client, http) = authenticated_client.into_parts();

    let dlc_cache = DlcKeyCache::new();

    let _ = tx.send(DownloadEvent::StatusMessage("Ready".to_string()));

    let runtime = DownloadRuntime {
        downloader: Arc::new(crate::Downloader::new(mega_client, config.clone())),
        http: Arc::new(http),
        dlc_cache: Arc::new(dlc_cache),
        concurrent_files: config.concurrent_files.max(1),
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
                    &token_tx,
                )
                .await
                {
                    break;
                }
                if !start_pending_downloads(&runtime, &mut scheduler, &tx, &token_tx, &pause_rx)
                    .await
                {
                    break;
                }
            }
            Some(result) = scheduler.join_set.join_next(), if !scheduler.active_downloads.is_empty() => {
                handle_download_join_result(result, &mut scheduler, &tx);
                if !flush_ready_download_requests(
                    &runtime,
                    &mut scheduler,
                    &tx,
                    &token_tx,
                    &mut url_rx,
                ).await {
                    break;
                }
                if !start_pending_downloads(&runtime, &mut scheduler, &tx, &token_tx, &pause_rx)
                    .await
                {
                    break;
                }
            }
            changed = pause_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                if !*pause_rx.borrow() {
                    if !flush_ready_download_requests(
                        &runtime,
                        &mut scheduler,
                        &tx,
                        &token_tx,
                        &mut url_rx,
                    ).await {
                        break;
                    }
                    if !start_pending_downloads(
                        &runtime,
                        &mut scheduler,
                        &tx,
                        &token_tx,
                        &pause_rx,
                    )
                    .await
                    {
                        break;
                    }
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
    token_tx: &mpsc::Sender<TokenMessage>,
) -> bool {
    let mut pending = VecDeque::from([first_request]);
    loop {
        drain_ready_requests(&mut pending, url_rx);
        let Some(request) = pending.pop_front() else {
            return true;
        };
        if !handle_download_request(request, runtime, scheduler, tx, token_tx).await {
            return false;
        }
    }
}

async fn flush_ready_download_requests(
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    token_tx: &mpsc::Sender<TokenMessage>,
    url_rx: &mut mpsc::Receiver<DownloadRequest>,
) -> bool {
    while let Ok(request) = url_rx.try_recv() {
        if !handle_download_request_batch(request, url_rx, runtime, scheduler, tx, token_tx).await {
            return false;
        }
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
        DownloadRequest::ResumeFileIds { file_ids, .. } => {
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "Refreshing {} queued file(s)...",
                file_ids.len()
            )));
        }
        DownloadRequest::ReverifyFileIds { file_ids, .. }
        | DownloadRequest::ReverifyFileIdsWithOperations { file_ids, .. } => {
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "Reverifying {} file(s)...",
                file_ids.len()
            )));
        }
        DownloadRequest::VerifyCompletedFileIdsWithOperations { file_ids, .. } => {
            let _ = tx.send(DownloadEvent::StatusMessage(format!(
                "Verifying {} completed file(s)...",
                file_ids.len()
            )));
        }
        DownloadRequest::SyncPendingOrder { .. } => {}
    }
}

async fn handle_download_request(
    request: DownloadRequest,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
    token_tx: &mpsc::Sender<TokenMessage>,
) -> bool {
    match request {
        DownloadRequest::SubmitUrl { .. } | DownloadRequest::ResumeFileIds { .. } => {
            queue_download_request_events(&request, tx);
            let batch = vec![request];
            let resolved = resolve_download_requests(
                &batch,
                DownloadAttemptId::new(0),
                &runtime.http,
                &runtime.dlc_cache,
                tx,
            )
            .await;
            let progress = collection_progress(tx, &resolved);
            let collected = collect_batch(&resolved, &runtime.downloader, &progress).await;
            let collected = scheduler.register_resolved_batch(collected);
            collected.emit_events(tx);
            let _ = token_tx;
            true
        }
        DownloadRequest::ReverifyFileIds {
            source_url,
            file_ids,
        } => {
            handle_reverify_request(source_url, file_ids, HashMap::new(), runtime, scheduler, tx)
                .await;
            true
        }
        DownloadRequest::ReverifyFileIdsWithOperations {
            source_url,
            file_ids,
            operation_ids,
        } => {
            handle_reverify_request(source_url, file_ids, operation_ids, runtime, scheduler, tx)
                .await;
            true
        }
        DownloadRequest::VerifyCompletedFileIdsWithOperations {
            source_url,
            file_ids,
            operation_ids,
        } => {
            verify_completed_files(source_url, file_ids, operation_ids, runtime, tx).await;
            true
        }
        DownloadRequest::SyncPendingOrder { file_ids } => {
            scheduler.sync_pending_order(file_ids);
            true
        }
    }
}

async fn handle_reverify_request(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    runtime: &DownloadRuntime,
    scheduler: &mut SchedulerState,
    tx: &DownloadEventSender,
) {
    let paused = scheduler.pause_file_ids(&file_ids);
    let mut paused = paused;
    for download in &mut paused {
        if let Some(operation_id) = operation_ids.get(&download.file_id) {
            download.attempt_id = DownloadAttemptId::new(operation_id.raw());
        }
    }
    for (id, operation_id) in &operation_ids {
        if let Some(download) = scheduler.available_downloads.get_mut(id) {
            download.attempt_id = DownloadAttemptId::new(operation_id.raw());
        }
    }
    let paused_ids = paused
        .iter()
        .map(|download| download.file_id.clone())
        .collect::<Vec<_>>();
    scheduler.mark_resume_priority_file_ids(&paused_ids);
    queue_download_request_events(
        &DownloadRequest::ReverifyFileIds {
            source_url: source_url.clone(),
            file_ids: file_ids.clone(),
        },
        tx,
    );
    let reverified =
        reverify_resume_files(source_url, file_ids.clone(), operation_ids, runtime, tx).await;
    let reverified_ids = reverified.keys().cloned().collect::<HashSet<_>>();
    scheduler.clear_resume_priority_file_ids(
        paused
            .iter()
            .map(|download| download.file_id.clone())
            .filter(|file_id| !reverified_ids.contains(file_id)),
    );
    scheduler.unpause_downloads(paused);
    scheduler.clear_resume_priority_file_ids(
        file_ids
            .iter()
            .filter(|file_id| !reverified_ids.contains(*file_id))
            .cloned(),
    );
}

/// Resolves download requests (including DLC files) into MEGA URLs.
async fn resolve_download_requests(
    requests: &[DownloadRequest],
    submission_attempt_id: DownloadAttemptId,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
) -> Vec<FetchedNodeSet> {
    resolve_download_requests_with_fetch(
        requests,
        submission_attempt_id,
        http,
        dlc_cache,
        tx,
        |source| async move { fetch_node_set(&source, http).await },
    )
    .await
}

async fn resolve_download_requests_with_fetch<F, Fut>(
    requests: &[DownloadRequest],
    submission_attempt_id: DownloadAttemptId,
    http: &Arc<reqwest::Client>,
    dlc_cache: &Arc<DlcKeyCache>,
    tx: &DownloadEventSender,
    fetch: F,
) -> Vec<FetchedNodeSet>
where
    F: Fn(ResolvedUrl) -> Fut,
    Fut: Future<Output = Result<mega::Nodes, String>>,
{
    let mut by_source: IndexMap<
        String,
        (RequestedFiles, HashMap<FileId, DownloadAttemptId>, bool),
    > = IndexMap::new();

    for request in requests {
        match request {
            DownloadRequest::SubmitUrl { url, attempt_ids } => {
                by_source
                    .entry(url.clone())
                    .and_modify(|entry| {
                        entry.0 = RequestedFiles::All;
                        entry.1.clone_from(attempt_ids);
                        entry.2 = true;
                    })
                    .or_insert_with(|| (RequestedFiles::All, attempt_ids.clone(), true));
            }
            DownloadRequest::ResumeFileIds {
                source_url,
                file_ids,
                attempt_ids,
            } => {
                let file_ids = file_ids.iter().cloned().collect::<IndexSet<_>>();
                let entry = by_source.entry(source_url.clone()).or_insert_with(|| {
                    (RequestedFiles::Only(IndexSet::new()), HashMap::new(), false)
                });
                match &mut entry.0 {
                    RequestedFiles::Only(existing) => {
                        existing.extend(file_ids);
                    }
                    RequestedFiles::All => {
                        // A submit request for this URL takes precedence and should force all
                        // files to be resolved.
                    }
                }
                entry.1.extend(attempt_ids.clone());
            }
            DownloadRequest::ReverifyFileIds { .. }
            | DownloadRequest::ReverifyFileIdsWithOperations { .. }
            | DownloadRequest::VerifyCompletedFileIdsWithOperations { .. }
            | DownloadRequest::SyncPendingOrder { .. } => {}
        }
    }

    let mut resolved = Vec::new();
    for (submitted_url, (file_ids, attempt_ids, emit_url_resolved)) in by_source {
        let sources = resolve_submitted_url(&submitted_url, http, dlc_cache, tx).await;
        for source in sources {
            let requested_files = file_ids.clone();
            let requested_attempt_ids = attempt_ids.clone();
            let nodes = match fetch(source.clone()).await {
                Ok(nodes) => Some(nodes),
                Err(error) => {
                    let _ = tx.send(DownloadEvent::ScopeError {
                        scope: source.source_url.clone(),
                        error,
                    });
                    None
                }
            };
            resolved.push(FetchedNodeSet {
                resolved: source,
                nodes,
                requested_files,
                requested_attempt_ids,
                submission_attempt_id,
                emit_url_resolved,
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

    let dlc_path = match expand_dlc_path(url) {
        Ok(path) => path,
        Err(error) => {
            let _ = tx.send(DownloadEvent::ScopeError {
                scope: url.to_string(),
                error,
            });
            return Vec::new();
        }
    };

    match crate::parse_dlc_file(&dlc_path, http, dlc_cache).await {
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
                scope: url.to_string(),
                error: format!("DLC parse error: {e}"),
            });
            Vec::new()
        }
    }
}

fn expand_dlc_path(url: &str) -> Result<String, String> {
    if !url.starts_with('~') {
        return Ok(url.to_string());
    }

    let Some(home) = dirs::home_dir() else {
        return Err("Could not determine home directory".to_string());
    };

    Ok(url.replacen('~', home.to_string_lossy().as_ref(), 1))
}

async fn verify_completed_files(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
) {
    let mut requested = file_ids.into_iter().collect::<HashSet<_>>();
    let sources = resolve_submitted_url(&source_url, &runtime.http, &runtime.dlc_cache, tx).await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(crate::NoProgress);
    let mut matched = 0usize;
    let mut items = Vec::new();

    for source in sources {
        let nodes = match fetch_node_set(&source, &runtime.http).await {
            Ok(nodes) => nodes,
            Err(error) => {
                let _ = tx.send(DownloadEvent::ScopeError {
                    scope: source.source_url,
                    error,
                });
                continue;
            }
        };
        let collected = runtime
            .downloader
            .collect_package_files(&nodes, &progress, |item| {
                resolve_requested_file_id_in_set(
                    &requested,
                    &source.source_url,
                    item.node.handle(),
                    &item.path,
                )
                .is_some()
            })
            .await
            .collected;
        for item in collected.completed {
            let Some(id) = resolve_requested_file_id_in_set(
                &requested,
                &source.source_url,
                item.node.handle(),
                &item.path,
            ) else {
                continue;
            };
            requested.remove(&id);
            matched = matched.saturating_add(1);
            items.push((
                id,
                crate::OwnedDownloadItem {
                    path: item.path,
                    node: item.node.clone(),
                    was_partial: item.was_partial,
                },
            ));
        }
    }

    let operation_ids = Arc::new(operation_ids);
    let operation_ids_for_items = Arc::clone(&operation_ids);
    let downloader = Arc::clone(&runtime.downloader);
    let tx_for_items = tx.clone();
    for_each_verification_item(items, PACKAGE_REVERIFY_CONCURRENCY, move |(id, item)| {
        let downloader = Arc::clone(&downloader);
        let tx = tx_for_items.clone();
        let operation_ids = Arc::clone(&operation_ids_for_items);
        async move {
            let operation_id = operation_ids.get(&id).copied();
            let progress =
                VerificationProgress::with_operation(tx.clone(), id.clone(), operation_id);
            match downloader
                .verify_completed_file_with_progress(&item.node, &item.path, Some(&progress))
                .await
            {
                Ok(result) => {
                    progress.flush_pending();
                    if let Some(operation_id) = operation_id {
                        let _ = tx.send(DownloadEvent::CompletedFileVerifiedForOperation {
                            id,
                            operation_id,
                            bytes: result.bytes,
                        });
                    } else {
                        let _ = tx.send(DownloadEvent::CompletedFileVerified {
                            id,
                            bytes: result.bytes,
                        });
                    }
                    let mut message = String::with_capacity(item.path.len().saturating_add(40));
                    let _ = write!(message, "Verified {}: ", item.path);
                    crate::format::push_formatted_bytes(&mut message, result.bytes);
                    message.push_str(" final file OK");
                    let _ = tx.send(DownloadEvent::StatusMessage(message));
                }
                Err(error) => {
                    progress.flush_pending();
                    if let Some(operation_id) = operation_id {
                        let _ = tx.send(DownloadEvent::VerificationFailed {
                            id,
                            operation_id,
                            error: format!("Final verification failed: {error}"),
                        });
                    } else {
                        let _ = tx.send(DownloadEvent::ScopeError {
                            scope: item.path,
                            error: format!("Final verification failed: {error}"),
                        });
                    }
                }
            }
        }
    })
    .await;

    if matched == 0 {
        let _ = tx.send(DownloadEvent::StatusMessage(format!(
            "No completed file(s) found to verify for {source_url}"
        )));
    }
    for id in requested {
        if let Some(operation_id) = operation_ids.get(&id).copied() {
            let _ = tx.send(DownloadEvent::VerificationFailed {
                id,
                operation_id,
                error: "Completed file was not found during verification".to_string(),
            });
        } else {
            let _ = tx.send(DownloadEvent::VerificationSkipped {
                id,
                completed: true,
            });
        }
    }
}

async fn reverify_resume_files(
    source_url: String,
    file_ids: Vec<FileId>,
    operation_ids: HashMap<FileId, VerificationOperationId>,
    runtime: &DownloadRuntime,
    tx: &DownloadEventSender,
) -> HashMap<FileId, crate::ResumeReverify> {
    let mut requested = file_ids.into_iter().collect::<HashSet<_>>();
    let reverified = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let sources = resolve_submitted_url(&source_url, &runtime.http, &runtime.dlc_cache, tx).await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(crate::NoProgress);
    let mut matched = 0usize;
    let mut items = Vec::new();

    for source in sources {
        let nodes = match fetch_node_set(&source, &runtime.http).await {
            Ok(nodes) => nodes,
            Err(error) => {
                let _ = tx.send(DownloadEvent::ScopeError {
                    scope: source.source_url,
                    error,
                });
                continue;
            }
        };
        let collected = runtime
            .downloader
            .collect_package_files(&nodes, &progress, |item| {
                resolve_requested_file_id_in_set(
                    &requested,
                    &source.source_url,
                    item.node.handle(),
                    &item.path,
                )
                .is_some()
            })
            .await
            .collected;
        for item in collected.to_download.into_iter().chain(collected.completed) {
            let Some(id) = resolve_requested_file_id_in_set(
                &requested,
                &source.source_url,
                item.node.handle(),
                &item.path,
            ) else {
                continue;
            };
            requested.remove(&id);
            matched = matched.saturating_add(1);
            items.push((
                id,
                crate::OwnedDownloadItem {
                    path: item.path,
                    node: item.node.clone(),
                    was_partial: item.was_partial,
                },
            ));
        }
    }

    let operation_ids = Arc::new(operation_ids);
    let operation_ids_for_items = Arc::clone(&operation_ids);
    let downloader = Arc::clone(&runtime.downloader);
    let tx_for_items = tx.clone();
    let reverified_for_items = Arc::clone(&reverified);
    for_each_verification_item(items, PACKAGE_REVERIFY_CONCURRENCY, move |(id, item)| {
        let downloader = Arc::clone(&downloader);
        let tx = tx_for_items.clone();
        let operation_ids = Arc::clone(&operation_ids_for_items);
        let reverified = Arc::clone(&reverified_for_items);
        async move {
            let operation_id = operation_ids.get(&id).copied();
            let progress =
                VerificationProgress::with_operation(tx.clone(), id.clone(), operation_id);
            match downloader
                .reverify_resume_file_with_progress(&item.node, &item.path, Some(&progress))
                .await
            {
                Ok(result) if result.sidecar_loaded => {
                    progress.flush_pending();
                    if let Some(operation_id) = operation_id {
                        let _ = tx.send(DownloadEvent::ResumeReverifiedForOperation {
                            id: id.clone(),
                            operation_id,
                            chunks: result.chunks,
                            bytes: result.bytes,
                        });
                    } else {
                        let _ = tx.send(DownloadEvent::ResumeReverified {
                            id: id.clone(),
                            chunks: result.chunks,
                            bytes: result.bytes,
                        });
                    }
                    reverified.lock().await.insert(id, result);
                    let _ = tx.send(DownloadEvent::StatusMessage(format!(
                        "Reverified {}: {} chunk(s), {} reusable",
                        item.path,
                        result.chunks,
                        format_bytes(result.bytes)
                    )));
                }
                Ok(result) => {
                    progress.flush_pending();
                    if let Some(operation_id) = operation_id {
                        let _ = tx.send(DownloadEvent::ResumeReverifiedForOperation {
                            id: id.clone(),
                            operation_id,
                            chunks: 0,
                            bytes: 0,
                        });
                    } else {
                        let _ = tx.send(DownloadEvent::ResumeReverified {
                            id: id.clone(),
                            chunks: 0,
                            bytes: 0,
                        });
                    }
                    reverified.lock().await.insert(id, result);
                    let _ = tx.send(DownloadEvent::StatusMessage(format!(
                        "Reverified {}: no resume sidecar",
                        item.path
                    )));
                }
                Err(error) => {
                    progress.flush_pending();
                    if let Some(operation_id) = operation_id {
                        let _ = tx.send(DownloadEvent::VerificationFailed {
                            id,
                            operation_id,
                            error: format!("Reverify failed: {error}"),
                        });
                    } else {
                        let _ = tx.send(DownloadEvent::ScopeError {
                            scope: item.path,
                            error: format!("Reverify failed: {error}"),
                        });
                    }
                }
            }
        }
    })
    .await;

    if matched == 0 {
        let _ = tx.send(DownloadEvent::StatusMessage(format!(
            "No matching file(s) found to reverify for {source_url}"
        )));
    }
    for id in requested {
        if let Some(operation_id) = operation_ids.get(&id).copied() {
            let _ = tx.send(DownloadEvent::VerificationFailed {
                id,
                operation_id,
                error: "File was not found during reverify".to_string(),
            });
        } else {
            let _ = tx.send(DownloadEvent::VerificationSkipped {
                id,
                completed: false,
            });
        }
    }

    match Arc::try_unwrap(reverified) {
        Ok(mutex) => mutex.into_inner(),
        Err(shared) => shared.lock().await.clone(),
    }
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
                scope: "download".to_string(),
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
) -> bool {
    if *pause_rx.borrow() {
        return true;
    }

    let capacity = runtime
        .concurrent_files
        .saturating_sub(scheduler.active_downloads.len());
    let startable = scheduler.select_startable_file_ids(capacity, |file_id| {
        scheduler.available_downloads.contains_key(file_id)
    });
    for file_id in startable {
        let Some(item) = scheduler.available_downloads.get(&file_id).cloned() else {
            continue;
        };
        if !scheduler.claim_download(&file_id) {
            continue;
        }
        let cancel_token =
            match register_download_token(item.item.path.clone().into(), item.attempt_id, token_tx)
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
) -> Result<CancellationToken, mpsc::error::SendError<TokenMessage>> {
    let cancel_token = CancellationToken::new();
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

async fn collect_batch(
    node_sets: &[FetchedNodeSet],
    downloader: &Arc<crate::Downloader>,
    progress: &Arc<dyn DownloadProgress>,
) -> CollectedBatch {
    let mut queued_items = Vec::new();
    let mut completed_items = Vec::new();
    let mut duplicate_resolver = BatchDuplicateResolver::default();
    let mut skipped_count = 0;
    let mut partial_count = 0;
    let successful_submitted_urls = successful_submitted_urls(node_sets.iter());

    for node_set in node_sets {
        let collected = collect_node_set(node_set, downloader, progress).await;
        skipped_count += collected.skipped_count;
        partial_count += collected.partial_count;
        duplicate_resolver.extend_queued(
            &mut queued_items,
            &mut completed_items,
            collected.queued_items,
        );
        duplicate_resolver.extend_completed(
            &mut queued_items,
            &mut completed_items,
            collected.completed_items,
        );
    }
    CollectedBatch {
        queued_items,
        completed_items,
        skipped_count,
        partial_count,
        successful_submitted_urls,
    }
}

fn collection_progress(
    event_tx: &DownloadEventSender,
    node_sets: &[FetchedNodeSet],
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
    let mut explicit_ids = HashMap::new();
    for node_set in node_sets {
        let Some(nodes) = node_set.nodes.as_ref() else {
            continue;
        };
        for item in crate::download::collect_download_items(nodes) {
            if let Some(file_id) = resolve_requested_file_id(
                &node_set.requested_files,
                &node_set.resolved.source_url,
                item.node.handle(),
                &item.path,
            ) {
                explicit_ids.entry(item.path).or_insert(file_id);
            }
        }
    }
    Arc::new(TuiProgress::with_ids(
        event_tx.clone(),
        default_attempt_id,
        explicit_ids,
        attempt_ids,
    ))
}

async fn collect_node_set(
    node_set: &FetchedNodeSet,
    downloader: &Arc<crate::Downloader>,
    progress: &Arc<dyn DownloadProgress>,
) -> CollectedNodeSet {
    let Some(nodes) = node_set.nodes.as_ref() else {
        return CollectedNodeSet {
            queued_items: Vec::new(),
            completed_items: Vec::new(),
            skipped_count: 0,
            partial_count: 0,
        };
    };

    let collected_package = downloader
        .collect_package_files(nodes, progress, |item| {
            resolve_requested_file_id(
                &node_set.requested_files,
                &node_set.resolved.source_url,
                item.node.handle(),
                &item.path,
            )
            .is_some()
        })
        .await;
    let mut resolved = node_set.resolved.clone();
    resolved.package_id = Some(collected_package.package_id);
    resolved.package_display_name = Some(collected_package.package_display_name);
    let collected = collected_package.collected;
    let skipped_count = collected.completed.len();
    let partial_count = collected.partial;

    let to_download = collected
        .to_download
        .into_iter()
        .map(|item| crate::OwnedDownloadItem {
            path: item.path,
            node: item.node.clone(),
            was_partial: item.was_partial,
        })
        .collect::<Vec<_>>();

    let completed = collected
        .completed
        .into_iter()
        .map(|item| crate::OwnedDownloadItem {
            path: item.path,
            node: item.node.clone(),
            was_partial: item.was_partial,
        })
        .collect::<Vec<_>>();

    let queued_items = order_downloads_by_request(
        visible_downloads(
            to_download,
            &resolved,
            &node_set.requested_files,
            &node_set.requested_attempt_ids,
            node_set.submission_attempt_id,
        ),
        &node_set.requested_files,
    );
    let completed_items = order_downloads_by_request(
        visible_downloads(
            completed,
            &resolved,
            &node_set.requested_files,
            &node_set.requested_attempt_ids,
            node_set.submission_attempt_id,
        ),
        &node_set.requested_files,
    );

    CollectedNodeSet {
        queued_items,
        completed_items,
        skipped_count,
        partial_count,
    }
}

#[derive(Clone, Debug)]
struct BatchItemSnapshot {
    size: u64,
    modified_at: Option<i64>,
    sparse_checksum: Option<[u8; 16]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BatchDestination {
    Queued,
    Completed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BatchItemRef {
    destination: BatchDestination,
    index: usize,
}

#[derive(Default)]
struct BatchDuplicateResolver {
    item_paths: HashMap<String, BatchItemRef>,
    used_paths: HashSet<String>,
}

impl BatchDuplicateResolver {
    fn extend_queued(
        &mut self,
        queued_items: &mut Vec<QueuedDownload>,
        completed_items: &mut Vec<QueuedDownload>,
        items: Vec<QueuedDownload>,
    ) {
        for item in items {
            self.insert(
                queued_items,
                completed_items,
                item,
                BatchDestination::Queued,
            );
        }
    }

    fn extend_completed(
        &mut self,
        queued_items: &mut Vec<QueuedDownload>,
        completed_items: &mut Vec<QueuedDownload>,
        items: Vec<QueuedDownload>,
    ) {
        for item in items {
            self.insert(
                queued_items,
                completed_items,
                item,
                BatchDestination::Completed,
            );
        }
    }

    fn insert(
        &mut self,
        queued_items: &mut Vec<QueuedDownload>,
        completed_items: &mut Vec<QueuedDownload>,
        mut item: QueuedDownload,
        destination: BatchDestination,
    ) {
        let original_path = item.item.path.clone();
        let snapshot = batch_item_snapshot(&item);

        if let Some(existing_ref) = self.item_paths.get(&original_path).copied() {
            let existing_snapshot = self.snapshot_for(queued_items, completed_items, existing_ref);
            if remote_files_match(&existing_snapshot, &snapshot) {
                return;
            }

            if snapshot.size > existing_snapshot.size {
                let renamed_existing =
                    next_available_duplicate_path(&original_path, &mut self.used_paths);
                self.rename_item(
                    queued_items,
                    completed_items,
                    existing_ref,
                    &original_path,
                    &renamed_existing,
                );
            } else {
                let renamed_incoming =
                    next_available_duplicate_path(&original_path, &mut self.used_paths);
                item.item.path = renamed_incoming;
            }
        }

        let final_path = item.item.path.clone();
        let item_ref = self.push_item(queued_items, completed_items, item, destination);
        self.used_paths.insert(final_path.clone());
        self.item_paths.insert(final_path, item_ref);
    }

    fn snapshot_for(
        &self,
        queued_items: &[QueuedDownload],
        completed_items: &[QueuedDownload],
        item_ref: BatchItemRef,
    ) -> BatchItemSnapshot {
        let item = match item_ref.destination {
            BatchDestination::Queued => &queued_items[item_ref.index],
            BatchDestination::Completed => &completed_items[item_ref.index],
        };
        batch_item_snapshot(item)
    }

    fn rename_item(
        &mut self,
        queued_items: &mut [QueuedDownload],
        completed_items: &mut [QueuedDownload],
        item_ref: BatchItemRef,
        old_path: &str,
        new_path: &str,
    ) {
        let item = match item_ref.destination {
            BatchDestination::Queued => &mut queued_items[item_ref.index],
            BatchDestination::Completed => &mut completed_items[item_ref.index],
        };
        item.item.path = new_path.to_string();
        self.item_paths.remove(old_path);
        self.item_paths.insert(new_path.to_string(), item_ref);
    }

    fn push_item(
        &self,
        queued_items: &mut Vec<QueuedDownload>,
        completed_items: &mut Vec<QueuedDownload>,
        item: QueuedDownload,
        destination: BatchDestination,
    ) -> BatchItemRef {
        match destination {
            BatchDestination::Queued => {
                queued_items.push(item);
                BatchItemRef {
                    destination,
                    index: queued_items.len() - 1,
                }
            }
            BatchDestination::Completed => {
                completed_items.push(item);
                BatchItemRef {
                    destination,
                    index: completed_items.len() - 1,
                }
            }
        }
    }
}

fn batch_item_snapshot(item: &QueuedDownload) -> BatchItemSnapshot {
    BatchItemSnapshot {
        size: item.item.node.size(),
        modified_at: item.item.node.modified_at().map(|date| date.timestamp()),
        sparse_checksum: item.item.node.sparse_checksum().copied(),
    }
}

fn remote_files_match(left: &BatchItemSnapshot, right: &BatchItemSnapshot) -> bool {
    if let (Some(left_checksum), Some(right_checksum)) =
        (left.sparse_checksum, right.sparse_checksum)
    {
        return left_checksum == right_checksum;
    }
    left.size == right.size && left.modified_at.is_some() && left.modified_at == right.modified_at
}

fn next_available_duplicate_path(path: &str, used_paths: &mut HashSet<String>) -> String {
    for ordinal in 2.. {
        let candidate = duplicate_path(path, ordinal);
        if used_paths.insert(candidate.clone()) {
            return candidate;
        }
    }
    unreachable!("unbounded duplicate suffix search should always find a path")
}

fn duplicate_path(path: &str, ordinal: usize) -> String {
    let (parent, file_name) = path
        .rsplit_once('/')
        .map_or(("", path), |(parent, file)| (parent, file));
    let (stem, extension) = file_name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or((file_name, ""), |(stem, extension)| (stem, extension));
    let renamed = if extension.is_empty() {
        format!("{stem} ({ordinal})")
    } else {
        format!("{stem} ({ordinal}).{extension}")
    };
    if parent.is_empty() {
        renamed
    } else {
        format!("{parent}/{renamed}")
    }
}

fn successful_submitted_urls<'a>(
    resolved_urls: impl IntoIterator<Item = &'a FetchedNodeSet>,
) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut urls = Vec::new();

    for resolved in resolved_urls {
        if !resolved.emit_url_resolved || resolved.nodes.is_none() {
            continue;
        }
        if seen.insert(resolved.resolved.submitted_url.clone()) {
            urls.push(resolved.resolved.submitted_url.clone());
        }
    }

    urls
}

fn resolve_requested_file_id_in_set(
    requested_ids: &HashSet<FileId>,
    source_url: &str,
    remote_handle: &str,
    path: &str,
) -> Option<FileId> {
    let remote_id = FileId::for_remote_file(source_url, remote_handle);
    if requested_ids.contains(&remote_id) {
        Some(remote_id)
    } else if requested_ids.contains(path) {
        Some(FileId::from(path))
    } else {
        None
    }
}

fn resolve_requested_file_id(
    requested_files: &RequestedFiles,
    source_url: &str,
    remote_handle: &str,
    path: &str,
) -> Option<FileId> {
    let remote_id = FileId::for_remote_file(source_url, remote_handle);
    match requested_files {
        RequestedFiles::All => Some(remote_id),
        RequestedFiles::Only(ids) => {
            if ids.contains(&remote_id) {
                Some(remote_id)
            } else if ids.contains(path) {
                Some(FileId::from(path))
            } else {
                None
            }
        }
    }
}

fn visible_downloads(
    items: Vec<crate::OwnedDownloadItem>,
    resolved: &ResolvedUrl,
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
                resolved: resolved.clone(),
                attempt_id,
                item,
            }
        })
        .collect()
}

fn order_downloads_by_request(
    downloads: Vec<QueuedDownload>,
    requested_files: &RequestedFiles,
) -> Vec<QueuedDownload> {
    let RequestedFiles::Only(requested) = requested_files else {
        return downloads;
    };

    let mut by_id = downloads
        .into_iter()
        .map(|download| (download.file_id.clone(), download))
        .collect::<HashMap<_, _>>();
    requested
        .iter()
        .filter_map(|file_id| by_id.remove(file_id))
        .collect()
}
