use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::fs::FileFingerprint;

const DEFAULT_SIDECAR_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);

use super::sidecar::{
    CURRENT_RESUME_SIDECAR_VERSION, ResumeSidecar, VerifiedChunks, save_sidecar_atomic_sync,
};
#[cfg(test)]
use super::sidecar::{SidecarFailureInjection, SidecarFailurePoint};

pub(super) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug)]
pub(super) struct ResumeTracker {
    file_size: u64,
    expected_condensed_mac: [u8; 8],
    chunk_count: usize,
    verified: BTreeMap<u32, [u8; 16]>,
    next_generation: u64,
}

impl ResumeTracker {
    pub(super) fn new(
        file_size: u64,
        expected_condensed_mac: [u8; 8],
        chunk_macs: &[Option<[u8; 16]>],
    ) -> Self {
        let chunk_count = chunk_macs.len();
        let verified = chunk_macs
            .iter()
            .enumerate()
            .filter_map(|(position, mac)| {
                let mac = (*mac)?;
                let index = u32::try_from(position).expect("verified chunk index fits in u32");
                Some((index, mac))
            })
            .collect();
        Self {
            file_size,
            expected_condensed_mac,
            chunk_count,
            verified,
            next_generation: 0,
        }
    }

    pub(super) fn mark_verified(&mut self, index: u32, mac: [u8; 16]) -> bool {
        if (index as usize) >= self.chunk_count {
            return false;
        }
        self.verified.insert(index, mac) != Some(mac)
    }

    pub(super) const fn next_generation(&mut self) -> SidecarGeneration {
        self.next_generation = self.next_generation.saturating_add(1);
        SidecarGeneration::new(self.next_generation)
    }

    pub(super) const fn current_generation(&self) -> SidecarGeneration {
        SidecarGeneration::new(self.next_generation)
    }

    pub(super) fn snapshot(&self) -> ResumeSidecar {
        ResumeSidecar {
            version: CURRENT_RESUME_SIDECAR_VERSION,
            file_size: self.file_size,
            expected_condensed_mac: self.expected_condensed_mac,
            verified_chunks: VerifiedChunks::from_map(&self.verified),
            part_fingerprint: None,
        }
    }

    pub(super) fn verified_chunks_map(&self) -> BTreeMap<u32, [u8; 16]> {
        self.verified.clone()
    }
}

fn record_first_failure(slot: &Mutex<Option<io::Error>>, make_error: impl FnOnce() -> io::Error) {
    let mut failure = lock_unpoisoned(slot);
    if failure.is_none() {
        *failure = Some(make_error());
    }
}

fn fingerprint_part_sync(path: &Path) -> Option<FileFingerprint> {
    let file = std::fs::OpenOptions::new().read(true).open(path).ok()?;
    let metadata = file.metadata().ok()?;
    Some(FileFingerprint::from_metadata(&metadata))
}

#[cfg(test)]
type PersistEventRx = Arc<Mutex<mpsc::Receiver<()>>>;
#[cfg(test)]
type PersistEventTx = mpsc::Sender<()>;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct SidecarGeneration(u64);

impl SidecarGeneration {
    pub(super) const fn new(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SnapshotKind {
    Incremental,
    Final,
}

impl SnapshotKind {
    const fn allows_equal_generation(self) -> bool {
        match self {
            Self::Incremental => false,
            Self::Final => true,
        }
    }
}

struct SidecarWriteRequest {
    generation: SidecarGeneration,
    snapshot: ResumeSidecar,
    kind: SnapshotKind,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum QueueState {
    #[default]
    Open,
    Finishing,
    Aborted,
}

#[derive(Default)]
struct CoalescingQueue {
    pending: Option<SidecarWriteRequest>,
    state: QueueState,
}

impl CoalescingQueue {
    fn push(&mut self, request: SidecarWriteRequest) {
        if self.state != QueueState::Open {
            return;
        }
        let replace = match &self.pending {
            None => true,
            Some(existing) => {
                request.generation > existing.generation
                    || (request.kind.allows_equal_generation()
                        && request.generation == existing.generation)
            }
        };
        if replace {
            self.pending = Some(request);
        }
    }
}

struct SidecarWriterWorker {
    path: PathBuf,
    part_path: PathBuf,
    checkpoint_interval: Duration,
    last_checkpoint_at: Option<Instant>,
    last_persisted_generation: Option<SidecarGeneration>,
    #[cfg(test)]
    persist_event_tx: PersistEventTx,
    #[cfg(test)]
    failure_injection: Option<SidecarFailureInjection>,
    queue: Arc<(Mutex<CoalescingQueue>, Condvar)>,
    failure: Arc<Mutex<Option<io::Error>>>,
}

impl SidecarWriterWorker {
    fn new(
        path: PathBuf,
        part_path: PathBuf,
        checkpoint_interval: Duration,
        #[cfg(test)] persist_event_tx: PersistEventTx,
        #[cfg(test)] failure_injection: Option<SidecarFailureInjection>,
        queue: Arc<(Mutex<CoalescingQueue>, Condvar)>,
        failure: Arc<Mutex<Option<io::Error>>>,
    ) -> Self {
        let last_checkpoint_at = (!checkpoint_interval.is_zero()).then(Instant::now);
        Self {
            path,
            part_path,
            checkpoint_interval,
            last_checkpoint_at,
            last_persisted_generation: None,
            #[cfg(test)]
            persist_event_tx,
            #[cfg(test)]
            failure_injection,
            queue,
            failure,
        }
    }

    fn persist_snapshot(
        &mut self,
        generation: SidecarGeneration,
        mut snapshot: ResumeSidecar,
        kind: SnapshotKind,
        capture_fingerprint: bool,
    ) -> bool {
        let stale = if kind.allows_equal_generation() {
            self.last_persisted_generation
                .is_some_and(|last| generation < last)
        } else {
            self.last_persisted_generation
                .is_some_and(|last| generation <= last)
        };
        if stale {
            return true;
        }
        snapshot.part_fingerprint = capture_fingerprint
            .then(|| fingerprint_part_sync(&self.part_path))
            .flatten();
        if let Err(err) = save_sidecar_atomic_sync(
            &self.path,
            &snapshot,
            #[cfg(test)]
            self.failure_injection.as_ref(),
        ) {
            log::warn!(
                "Failed to persist resume sidecar {} after verified chunk sync: {err}",
                self.path.display()
            );
            record_first_failure(&self.failure, || {
                crate::fs::contextualize_io_error("persist resume sidecar", &self.path, err)
            });
            return false;
        }
        self.last_persisted_generation = Some(generation);
        if !self.checkpoint_interval.is_zero() {
            self.last_checkpoint_at = Some(Instant::now());
        }
        #[cfg(test)]
        let _ = self.persist_event_tx.send(());
        true
    }

    fn remaining_debounce(&self) -> Duration {
        if self.checkpoint_interval.is_zero() {
            return Duration::ZERO;
        }
        let Some(last) = self.last_checkpoint_at else {
            return Duration::ZERO;
        };
        self.checkpoint_interval
            .saturating_sub(Instant::now().saturating_duration_since(last))
    }

    fn take_next_request(&self) -> Option<(SidecarWriteRequest, bool)> {
        let (lock, condvar) = &*self.queue;
        let mut guard = lock_unpoisoned(lock);
        loop {
            if guard.state == QueueState::Aborted {
                return None;
            }
            if guard.state == QueueState::Finishing {
                return guard.pending.take().map(|request| (request, true));
            }
            if let Some(pending) = guard.pending.as_ref() {
                if pending.kind == SnapshotKind::Final {
                    return guard.pending.take().map(|request| (request, true));
                }
                let remaining = self.remaining_debounce();
                if remaining.is_zero() {
                    return guard.pending.take().map(|request| (request, false));
                }
                let (next_guard, _) = condvar
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                continue;
            }
            guard = condvar
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn run(mut self) {
        while let Some((request, capture_fingerprint)) = self.take_next_request() {
            #[cfg(test)]
            if let Err(error) = super::sidecar::inject_failure(
                self.failure_injection.as_ref(),
                SidecarFailurePoint::WorkerDisconnect,
            ) {
                record_first_failure(&self.failure, || error);
                lock_unpoisoned(&self.queue.0).state = QueueState::Aborted;
                return;
            }
            if !self.persist_snapshot(
                request.generation,
                request.snapshot,
                request.kind,
                capture_fingerprint,
            ) {
                lock_unpoisoned(&self.queue.0).state = QueueState::Aborted;
                break;
            }
        }
    }
}

pub(super) struct LazySidecarWriter {
    checkpoint_interval: Duration,
    queue: Arc<(Mutex<CoalescingQueue>, Condvar)>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    failure: Arc<Mutex<Option<io::Error>>>,
    #[cfg(test)]
    persist_event_rx: PersistEventRx,
}

impl LazySidecarWriter {
    pub(super) fn new(path: PathBuf, part_path: PathBuf) -> io::Result<Self> {
        #[cfg(test)]
        {
            Self::new_with_options(path, part_path, DEFAULT_SIDECAR_CHECKPOINT_INTERVAL, None)
        }
        #[cfg(not(test))]
        {
            Self::new_with_options(path, part_path, DEFAULT_SIDECAR_CHECKPOINT_INTERVAL)
        }
    }

    #[cfg(test)]
    pub(super) fn new_with_checkpoint_interval(
        path: PathBuf,
        part_path: PathBuf,
        checkpoint_interval: Duration,
    ) -> io::Result<Self> {
        Self::new_with_options(path, part_path, checkpoint_interval, None)
    }

    #[cfg(test)]
    pub(super) fn new_with_failpoint(
        path: PathBuf,
        part_path: PathBuf,
        failpoint: SidecarFailurePoint,
    ) -> io::Result<Self> {
        Self::new_with_options(
            path,
            part_path,
            DEFAULT_SIDECAR_CHECKPOINT_INTERVAL,
            Some(Arc::new(Mutex::new(Some(failpoint)))),
        )
    }

    pub(super) const fn checkpoint_interval(&self) -> Duration {
        self.checkpoint_interval
    }

    fn new_with_options(
        path: PathBuf,
        part_path: PathBuf,
        checkpoint_interval: Duration,
        #[cfg(test)] failure_injection: Option<SidecarFailureInjection>,
    ) -> io::Result<Self> {
        let queue = Arc::new((Mutex::new(CoalescingQueue::default()), Condvar::new()));
        let failure = Arc::new(Mutex::new(None));
        #[cfg(test)]
        let (persist_event_tx, persist_event_rx) = mpsc::channel();
        #[cfg(test)]
        let persist_event_rx = Arc::new(Mutex::new(persist_event_rx));
        let worker_queue = Arc::clone(&queue);
        let worker_failure = Arc::clone(&failure);
        let worker = std::thread::Builder::new()
            // Keep user-controlled paths out of the OS thread name. In
            // particular, `Builder::name` panics on interior NUL bytes.
            .name("octo-sidecar-writer".to_string())
            .spawn(move || {
                SidecarWriterWorker::new(
                    path,
                    part_path,
                    checkpoint_interval,
                    #[cfg(test)]
                    persist_event_tx,
                    #[cfg(test)]
                    failure_injection,
                    worker_queue,
                    worker_failure,
                )
                .run();
            })?;
        Ok(Self {
            checkpoint_interval,
            queue,
            worker: Mutex::new(Some(worker)),
            failure,
            #[cfg(test)]
            persist_event_rx,
        })
    }

    #[cfg(test)]
    pub(in crate::download) fn persist_event_listener(&self) -> PersistEventRx {
        self.persist_event_rx.clone()
    }

    fn persist_snapshot(
        &self,
        generation: SidecarGeneration,
        snapshot: ResumeSidecar,
        kind: SnapshotKind,
    ) {
        lock_unpoisoned(&self.queue.0).push(SidecarWriteRequest {
            generation,
            snapshot,
            kind,
        });
        self.queue.1.notify_one();
    }

    pub(super) fn persist_verified_snapshot(
        &self,
        generation: SidecarGeneration,
        snapshot: ResumeSidecar,
    ) {
        self.persist_snapshot(generation, snapshot, SnapshotKind::Incremental);
    }

    pub(super) fn persist_final_snapshot(
        &self,
        generation: SidecarGeneration,
        snapshot: ResumeSidecar,
    ) {
        self.persist_snapshot(generation, snapshot, SnapshotKind::Final);
    }

    pub(super) async fn finish(&self, shutdown: SidecarWriterShutdown) -> io::Result<()> {
        let abort = shutdown == SidecarWriterShutdown::Abort;
        let exited_early = {
            let mut queue = lock_unpoisoned(&self.queue.0);
            let already_aborted = queue.state == QueueState::Aborted;
            if abort {
                queue.state = QueueState::Aborted;
                queue.pending = None;
            } else if !already_aborted {
                queue.state = QueueState::Finishing;
            }
            drop(queue);
            self.queue.1.notify_all();
            !abort && already_aborted
        };
        if exited_early {
            record_first_failure(&self.failure, || {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "sidecar writer worker exited before flush",
                )
            });
        }
        let worker = lock_unpoisoned(&self.worker).take();
        if let Some(worker) = worker {
            let joined = tokio::task::spawn_blocking(move || worker.join()).await;
            if !joined.is_ok_and(|result| result.is_ok()) {
                record_first_failure(&self.failure, || {
                    io::Error::other("sidecar writer worker panicked")
                });
            }
        }
        lock_unpoisoned(&self.failure).take().map_or(Ok(()), Err)
    }
}

impl Drop for LazySidecarWriter {
    fn drop(&mut self) {
        let mut queue = lock_unpoisoned(&self.queue.0);
        queue.state = QueueState::Aborted;
        queue.pending = None;
        self.queue.1.notify_all();
        drop(queue);
        let worker = lock_unpoisoned(&self.worker).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
pub(in crate::download) async fn wait_for_persist_event(events: PersistEventRx) -> bool {
    tokio::task::spawn_blocking(move || {
        events
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok()
    })
    .await
    .expect("sidecar persist wait should not panic")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidecarWriterShutdown {
    Flush,
    Abort,
}

#[cfg(test)]
mod tests;
