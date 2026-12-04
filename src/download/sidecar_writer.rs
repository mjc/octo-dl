use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};

use crate::fs::FileFingerprint;

pub(in crate::download) use super::sidecar_store::sidecar_tmp_path;
use super::sidecar_store::{ResumeSidecar, save_sidecar_atomic_sync};
#[cfg(test)]
use super::sidecar_store::{SidecarFailureInjection, SidecarFailurePoint, SidecarWriteStep};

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

struct SidecarWriteRequest {
    generation: SidecarGeneration,
    snapshot: ResumeSidecar,
    allow_equal: bool,
}

#[derive(Default)]
struct CoalescingQueue {
    pending: Option<SidecarWriteRequest>,
    finish_requested: bool,
    abort_requested: bool,
}

impl CoalescingQueue {
    fn push(&mut self, request: SidecarWriteRequest) {
        if self.finish_requested || self.abort_requested {
            return;
        }
        let replace = match &self.pending {
            None => true,
            Some(existing) => {
                request.generation > existing.generation
                    || (request.allow_equal && request.generation == existing.generation)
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
    last_persisted_generation: Option<SidecarGeneration>,
    #[cfg(test)]
    persist_event_tx: PersistEventTx,
    #[cfg(test)]
    failure_injection: Option<SidecarFailureInjection>,
    queue: Arc<(Mutex<CoalescingQueue>, Condvar)>,
    failure: Arc<Mutex<Option<io::Error>>>,
}

impl SidecarWriterWorker {
    const fn new(
        path: PathBuf,
        part_path: PathBuf,
        #[cfg(test)] persist_event_tx: PersistEventTx,
        #[cfg(test)] failure_injection: Option<SidecarFailureInjection>,
        queue: Arc<(Mutex<CoalescingQueue>, Condvar)>,
        failure: Arc<Mutex<Option<io::Error>>>,
    ) -> Self {
        Self {
            path,
            part_path,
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
        allow_equal: bool,
    ) -> bool {
        let stale = if allow_equal {
            self.last_persisted_generation
                .is_some_and(|last| generation < last)
        } else {
            self.last_persisted_generation
                .is_some_and(|last| generation <= last)
        };
        if stale {
            return true;
        }
        snapshot.part_fingerprint = fingerprint_part_sync(&self.part_path);
        if let Err(err) = save_sidecar_atomic_sync(
            &self.path,
            &snapshot,
            #[cfg(test)]
            self.failure_injection.as_ref(),
            |step| {
                #[cfg(test)]
                {
                    let point = match step {
                        SidecarWriteStep::Write => SidecarFailurePoint::Write,
                        SidecarWriteStep::FileSync => SidecarFailurePoint::FileSync,
                        SidecarWriteStep::Rename => SidecarFailurePoint::Rename,
                        SidecarWriteStep::DirectorySync => SidecarFailurePoint::DirectorySync,
                    };
                    super::sidecar_store::inject_failure(self.failure_injection.as_ref(), point)
                }
                #[cfg(not(test))]
                {
                    let _ = step;
                    Ok(())
                }
            },
        ) {
            log::warn!(
                "Failed to persist resume sidecar {} after verified chunk sync: {err}",
                self.path.display()
            );
            let mut failure = self
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if failure.is_none() {
                *failure = Some(crate::fs::contextualize_io_error(
                    "persist resume sidecar",
                    &self.path,
                    err,
                ));
            }
            drop(failure);
            return false;
        }
        self.last_persisted_generation = Some(generation);
        #[cfg(test)]
        let _ = self.persist_event_tx.send(());
        true
    }

    fn run(mut self) {
        loop {
            let request = {
                let (lock, condvar) = &*self.queue;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut guard = condvar
                    .wait_while(guard, |queue| {
                        queue.pending.is_none() && !queue.finish_requested && !queue.abort_requested
                    })
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.abort_requested {
                    break;
                }
                if let Some(request) = guard.pending.take() {
                    request
                } else {
                    // `finish_requested` is set and `pending` is empty.
                    break;
                }
            };
            #[cfg(test)]
            if let Err(error) = super::sidecar_store::inject_failure(
                self.failure_injection.as_ref(),
                SidecarFailurePoint::WorkerDisconnect,
            ) {
                let mut failure = self
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if failure.is_none() {
                    *failure = Some(error);
                }
                drop(failure);
                let mut queue = self
                    .queue
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                queue.abort_requested = true;
                drop(queue);
                return;
            }
            if !self.persist_snapshot(request.generation, request.snapshot, request.allow_equal) {
                let mut queue = self
                    .queue
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                queue.abort_requested = true;
                drop(queue);
                break;
            }
        }
    }
}

pub(super) struct LazySidecarWriter {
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
            Self::new_with_failure_injection(path, part_path, None)
        }
        #[cfg(not(test))]
        {
            Self::new_with_failure_injection(path, part_path)
        }
    }

    #[cfg(test)]
    pub(super) fn new_with_failpoint(
        path: PathBuf,
        part_path: PathBuf,
        failpoint: SidecarFailurePoint,
    ) -> io::Result<Self> {
        Self::new_with_failure_injection(
            path,
            part_path,
            Some(Arc::new(Mutex::new(Some(failpoint)))),
        )
    }

    fn new_with_failure_injection(
        path: PathBuf,
        part_path: PathBuf,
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
        allow_equal: bool,
    ) {
        self.queue
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(SidecarWriteRequest {
                generation,
                snapshot,
                allow_equal,
            });
        self.queue.1.notify_one();
    }

    pub(super) fn persist_verified_snapshot(
        &self,
        generation: SidecarGeneration,
        snapshot: ResumeSidecar,
    ) {
        self.persist_snapshot(generation, snapshot, false);
    }

    pub(super) fn persist_final_snapshot(
        &self,
        generation: SidecarGeneration,
        snapshot: ResumeSidecar,
    ) {
        self.persist_snapshot(generation, snapshot, true);
    }

    pub(super) async fn finish(&self, shutdown: SidecarWriterShutdown) -> io::Result<()> {
        let abort = match &shutdown {
            SidecarWriterShutdown::Abort => true,
            SidecarWriterShutdown::Flush => false,
        };
        let exited_early = {
            let mut queue = self
                .queue
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let already_aborted = queue.abort_requested;
            if abort {
                queue.abort_requested = true;
                queue.pending = None;
            } else {
                queue.finish_requested = true;
            }
            drop(queue);
            self.queue.1.notify_all();
            !abort && already_aborted
        };
        if exited_early {
            let mut failure = self
                .failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if failure.is_none() {
                *failure = Some(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "sidecar writer worker exited before flush",
                ));
            }
        }
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            let joined = tokio::task::spawn_blocking(move || worker.join()).await;
            if joined.is_err() || joined.is_ok_and(|result| result.is_err()) {
                let mut failure = self
                    .failure
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if failure.is_none() {
                    *failure = Some(io::Error::other("sidecar writer worker panicked"));
                }
            }
        }
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map_or(Ok(()), Err)
    }
}

impl Drop for LazySidecarWriter {
    fn drop(&mut self) {
        let mut queue = self
            .queue
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.abort_requested = true;
        queue.pending = None;
        self.queue.1.notify_all();
        drop(queue);
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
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

pub(super) enum SidecarWriterShutdown {
    Flush,
    Abort,
}

#[cfg(test)]
mod tests;
