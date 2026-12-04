use std::path::PathBuf;
use std::sync::mpsc;
#[cfg(test)]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::SessionSnapshot;

// Keep session saves responsive while collapsing bursts of same-path writes that
// would otherwise serialize the full snapshot over and over during add-file storms.
#[cfg(not(test))]
pub const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(100);
#[cfg(test)]
pub const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(10);

#[cfg(not(test))]
pub const SESSION_SAVE_MAX_DELAY: Duration = Duration::from_millis(500);
#[cfg(test)]
pub const SESSION_SAVE_MAX_DELAY: Duration = Duration::from_millis(50);

#[cfg(test)]
type SaveCallCount = Arc<AtomicUsize>;
#[cfg(not(test))]
type SaveCallCount = ();
#[cfg(test)]
type SaveEventRx = Arc<Mutex<mpsc::Receiver<PathBuf>>>;
#[cfg(test)]
type SaveEventTx = mpsc::Sender<PathBuf>;
#[cfg(not(test))]
type SaveEventTx = ();

struct SaveWorkerContext<'a> {
    request_rx: &'a mpsc::Receiver<SessionPersistenceRequest>,
    error_tx: &'a mpsc::Sender<SessionPersistenceError>,
    save_call_count: &'a SaveCallCount,
    save_event_tx: &'a SaveEventTx,
    last_save_result: &'a mut Option<Result<DurableSaveAck, SessionFlushError>>,
}

enum FlushReply {
    #[cfg(test)]
    Sync(mpsc::Sender<Result<Option<DurableSaveAck>, SessionFlushError>>),
    Async(tokio::sync::oneshot::Sender<Result<Option<DurableSaveAck>, SessionFlushError>>),
}

impl FlushReply {
    fn send(self, result: Result<Option<DurableSaveAck>, SessionFlushError>) {
        match self {
            #[cfg(test)]
            Self::Sync(tx) => {
                let _ = tx.send(result);
            }
            Self::Async(tx) => {
                let _ = tx.send(result);
            }
        }
    }
}

enum SessionPersistenceRequest {
    Save {
        session: Box<SessionSnapshot>,
        path: PathBuf,
    },
    Remove(PathBuf),
    Flush(FlushReply),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DurableSaveAck {
    pub(super) session_id: crate::core::SessionId,
    pub(super) path: PathBuf,
}

#[derive(Debug)]
pub(super) struct SessionFlushError {
    id: String,
    path: PathBuf,
    message: String,
    source: Option<std::io::Error>,
}

impl std::fmt::Display for SessionFlushError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to durably save session {} to {}: ",
            self.id,
            self.path.display()
        )?;
        if let Some(source) = &self.source {
            write!(formatter, "{source}")
        } else {
            formatter.write_str(&self.message)
        }
    }
}

impl std::error::Error for SessionFlushError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

pub enum SessionPersistenceError {
    WorkerStart(std::io::Error),
    Save {
        id: String,
        error: std::io::Error,
    },
    Remove {
        path: PathBuf,
        error: std::io::Error,
    },
}

pub struct SessionPersistence {
    request_tx: std::sync::Mutex<Option<mpsc::Sender<SessionPersistenceRequest>>>,
    worker: std::sync::Mutex<Option<thread::JoinHandle<()>>>,
    error_rx: std::sync::Mutex<mpsc::Receiver<SessionPersistenceError>>,
    #[cfg(test)]
    save_call_count: SaveCallCount,
    #[cfg(test)]
    save_event_rx: SaveEventRx,
}

impl SessionPersistence {
    pub(crate) fn new() -> Self {
        let (request_tx, request_rx) = mpsc::channel();
        let (error_tx, error_rx) = mpsc::channel();
        #[cfg(test)]
        let save_call_count = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let worker_save_call_count = save_call_count.clone();
        #[cfg(test)]
        let (save_event_tx, save_event_rx) = mpsc::channel();
        #[cfg(test)]
        let save_event_rx = Arc::new(Mutex::new(save_event_rx));

        let startup_error_tx = error_tx.clone();
        let worker = match thread::Builder::new()
            .name("octo-session-persistence".to_string())
            .spawn(move || {
                session_persistence_worker(
                    request_rx,
                    error_tx,
                    #[cfg(test)]
                    worker_save_call_count,
                    #[cfg(test)]
                    save_event_tx,
                    #[cfg(not(test))]
                    (),
                    #[cfg(not(test))]
                    (),
                );
            }) {
            Ok(handle) => Some(handle),
            Err(error) => {
                let _ = startup_error_tx.send(SessionPersistenceError::WorkerStart(error));
                None
            }
        };

        Self {
            request_tx: std::sync::Mutex::new(Some(request_tx)),
            worker: std::sync::Mutex::new(worker),
            error_rx: std::sync::Mutex::new(error_rx),
            #[cfg(test)]
            save_call_count,
            #[cfg(test)]
            save_event_rx,
        }
    }

    fn send_request(&self, request: SessionPersistenceRequest) -> bool {
        let tx = self
            .request_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        tx.is_some_and(|tx| tx.send(request).is_ok())
    }

    pub(crate) fn save(&self, session: SessionSnapshot, path: PathBuf) {
        let _ = self.send_request(SessionPersistenceRequest::Save {
            session: Box::new(session),
            path,
        });
    }

    pub(crate) fn remove(&self, path: PathBuf) {
        let _ = self.send_request(SessionPersistenceRequest::Remove(path));
    }

    fn unavailable_flush_error(message: &str) -> SessionFlushError {
        SessionFlushError {
            id: "unknown".to_string(),
            path: PathBuf::new(),
            message: message.to_string(),
            source: None,
        }
    }

    pub(super) async fn flush_async(&self) -> Result<Option<DurableSaveAck>, SessionFlushError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if !self.send_request(SessionPersistenceRequest::Flush(FlushReply::Async(tx))) {
            return Err(Self::unavailable_flush_error(
                "session persistence worker is unavailable",
            ));
        }
        rx.await.unwrap_or_else(|_| {
            Err(Self::unavailable_flush_error(
                "session persistence worker stopped before acknowledging flush",
            ))
        })
    }

    #[cfg(test)]
    pub(super) fn flush(&self) -> Result<Option<DurableSaveAck>, SessionFlushError> {
        let (tx, rx) = mpsc::channel();
        if self.send_request(SessionPersistenceRequest::Flush(FlushReply::Sync(tx))) {
            rx.recv().unwrap_or_else(|_| {
                Err(Self::unavailable_flush_error(
                    "session persistence worker stopped before acknowledging flush",
                ))
            })
        } else {
            Err(Self::unavailable_flush_error(
                "session persistence worker is unavailable",
            ))
        }
    }

    pub(crate) fn drain_errors(&self) -> Vec<SessionPersistenceError> {
        let error_rx = self
            .error_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut errors = Vec::new();
        while let Ok(error) = error_rx.try_recv() {
            errors.push(error);
        }
        errors
    }

    #[cfg(test)]
    fn reset_save_call_count(&self) {
        self.save_call_count.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    fn save_call_count(&self) -> usize {
        self.save_call_count.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn save_event_listener(&self) -> SaveEventRx {
        self.save_event_rx.clone()
    }
}

impl Drop for SessionPersistence {
    fn drop(&mut self) {
        self.request_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            && worker.thread().id() != thread::current().id()
            && let Err(error) = worker.join()
        {
            log::error!("Session persistence worker panicked: {error:?}");
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "The worker thread owns its channels for its entire receive loop"
)]
fn session_persistence_worker(
    request_rx: mpsc::Receiver<SessionPersistenceRequest>,
    error_tx: mpsc::Sender<SessionPersistenceError>,
    save_call_count: SaveCallCount,
    save_event_tx: SaveEventTx,
) {
    let mut next_request = None;
    let mut last_save_result = None;
    loop {
        let request = if let Some(request) = next_request.take() {
            request
        } else {
            let Ok(request) = request_rx.recv() else {
                break;
            };
            request
        };
        match request {
            SessionPersistenceRequest::Save { session, path } => {
                let mut context = SaveWorkerContext {
                    request_rx: &request_rx,
                    error_tx: &error_tx,
                    save_call_count: &save_call_count,
                    save_event_tx: &save_event_tx,
                    last_save_result: &mut last_save_result,
                };
                next_request = persist_latest_save(*session, path, &mut context);
            }
            SessionPersistenceRequest::Remove(path) => {
                remove_snapshot(&path, &error_tx);
                if last_save_result
                    .as_ref()
                    .is_some_and(|result| match result {
                        Ok(ack) => ack.path == path,
                        Err(error) => error.path == path,
                    })
                {
                    last_save_result = None;
                }
            }
            SessionPersistenceRequest::Flush(done_tx) => {
                let result = last_save_result
                    .take()
                    .map_or(Ok(None), |result| result.map(Some));
                done_tx.send(result);
            }
        }
    }
}

fn persist_latest_save(
    session: SessionSnapshot,
    path: PathBuf,
    context: &mut SaveWorkerContext<'_>,
) -> Option<SessionPersistenceRequest> {
    persist_latest_save_from(session, path, context, Instant::now())
}

fn persist_latest_save_from(
    mut session: SessionSnapshot,
    path: PathBuf,
    context: &mut SaveWorkerContext<'_>,
    first_queued_at: Instant,
) -> Option<SessionPersistenceRequest> {
    loop {
        let max_remaining = SESSION_SAVE_MAX_DELAY.saturating_sub(first_queued_at.elapsed());
        let wait_for = SESSION_SAVE_DEBOUNCE.min(max_remaining);
        if wait_for.is_zero() {
            *context.last_save_result = Some(save_snapshot(
                &session,
                path,
                context.error_tx,
                context.save_call_count,
                context.save_event_tx,
            ));
            return None;
        }

        match context.request_rx.recv_timeout(wait_for) {
            Ok(SessionPersistenceRequest::Save {
                session: next_session,
                path: next_path,
            }) if next_path == path => {
                session = *next_session;
            }
            Ok(SessionPersistenceRequest::Remove(remove_path)) if remove_path == path => {
                return Some(SessionPersistenceRequest::Remove(remove_path));
            }
            Ok(SessionPersistenceRequest::Flush(done_tx)) => {
                *context.last_save_result = Some(save_snapshot(
                    &session,
                    path,
                    context.error_tx,
                    context.save_call_count,
                    context.save_event_tx,
                ));
                let result = context
                    .last_save_result
                    .take()
                    .map_or(Ok(None), |result| result.map(Some));
                done_tx.send(result);
                return None;
            }
            Ok(request) => {
                *context.last_save_result = Some(save_snapshot(
                    &session,
                    path,
                    context.error_tx,
                    context.save_call_count,
                    context.save_event_tx,
                ));
                return Some(request);
            }
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                *context.last_save_result = Some(save_snapshot(
                    &session,
                    path,
                    context.error_tx,
                    context.save_call_count,
                    context.save_event_tx,
                ));
                return None;
            }
        }
    }
}

fn remove_snapshot(path: &std::path::Path, error_tx: &mpsc::Sender<SessionPersistenceError>) {
    for candidate in [Some(path.to_path_buf()), alternate_session_path(path)] {
        let Some(candidate) = candidate else {
            continue;
        };
        if let Err(error) = std::fs::remove_file(&candidate)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            let _ = error_tx.send(SessionPersistenceError::Remove {
                path: candidate,
                error,
            });
            return;
        }
    }
}

fn alternate_session_path(path: &std::path::Path) -> Option<PathBuf> {
    let extension = path.extension().and_then(|extension| extension.to_str())?;
    let sibling_extension = match extension {
        "postcard" => "toml",
        "toml" => "postcard",
        _ => return None,
    };
    Some(path.with_extension(sibling_extension))
}

#[cfg_attr(
    not(test),
    expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "Test instrumentation aliases these references to unit in production builds"
    )
)]
fn save_snapshot(
    session: &SessionSnapshot,
    path: PathBuf,
    error_tx: &mpsc::Sender<SessionPersistenceError>,
    save_call_count: &SaveCallCount,
    save_event_tx: &SaveEventTx,
) -> Result<DurableSaveAck, SessionFlushError> {
    #[cfg(not(test))]
    let _ = (save_call_count, save_event_tx);
    #[cfg(test)]
    save_call_count.fetch_add(1, Ordering::Relaxed);
    let id = session.id.clone();
    match session.save_to_path(&path) {
        Ok(()) => {
            #[cfg(test)]
            let _ = save_event_tx.send(path.clone());
            Ok(DurableSaveAck {
                session_id: id,
                path,
            })
        }
        Err(error) => {
            let reported_error = std::io::Error::other(error.to_string());
            let failure = SessionFlushError {
                id: id.to_string(),
                path: path.clone(),
                message: String::new(),
                source: Some(error),
            };
            let _ = error_tx.send(SessionPersistenceError::Save {
                id: id.to_string(),
                error: reported_error,
            });
            Err(failure)
        }
    }
}

#[cfg(test)]
fn wait_for_save_event(events: &SaveEventRx) -> Option<PathBuf> {
    let timeout = SESSION_SAVE_MAX_DELAY + SESSION_SAVE_DEBOUNCE + Duration::from_millis(50);
    events
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .recv_timeout(timeout)
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SessionSnapshot;
    use crate::test_support::{FileFixtureStatus, UrlFixtureStatus, push_file, session_snapshot};

    #[test]
    fn save_and_flush_persists_session_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let persistence = SessionPersistence::new();
        persistence.reset_save_call_count();
        let mut session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        push_file(
            &mut session,
            0,
            "episode-1.mkv",
            128,
            FileFixtureStatus::Pending,
        );

        persistence.save(session.clone(), path.clone());
        let ack = persistence.flush().unwrap().unwrap();
        assert_eq!(ack.session_id, session.id);
        assert_eq!(ack.path, path);

        let loaded = SessionSnapshot::load(&path).unwrap();
        assert_eq!(loaded.id, session.id);
        let loaded_paths = loaded
            .iter_files()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(loaded_paths, vec!["episode-1.mkv".to_string()]);
        assert!(persistence.drain_errors().is_empty());
        assert_eq!(persistence.save_call_count(), 1);
    }

    #[test]
    fn flush_returns_pending_save_failure() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, b"blocker").unwrap();
        let path = blocker.join("session.postcard");
        let persistence = SessionPersistence::new();
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);

        persistence.save(session, path);

        let error = persistence
            .flush()
            .expect_err("flush must report save failure");
        assert!(error.to_string().contains("not-a-directory"));
        let mut source = std::error::Error::source(&error);
        let mut found_io_error = false;
        while let Some(current) = source {
            if current.downcast_ref::<std::io::Error>().is_some() {
                found_io_error = true;
                break;
            }
            source = current.source();
        }
        assert!(found_io_error, "flush must preserve the filesystem cause");
    }

    #[test]
    fn remove_and_flush_deletes_session_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let legacy_path = dir.path().join("session.toml");
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        session.save_to_path(&path).unwrap();
        session.save_to_path(&legacy_path).unwrap();
        let persistence = SessionPersistence::new();

        persistence.remove(path.clone());
        assert!(persistence.flush().unwrap().is_none());

        assert!(!path.exists());
        assert!(!legacy_path.exists());
        assert!(persistence.drain_errors().is_empty());
    }

    #[test]
    fn save_burst_persists_latest_snapshot_before_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let persistence = SessionPersistence::new();
        persistence.reset_save_call_count();
        let mut first = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        push_file(
            &mut first,
            0,
            "episode-1.mkv",
            128,
            FileFixtureStatus::Pending,
        );
        let mut latest = first.clone();
        let file = latest.find_file_mut("episode-1.mkv").unwrap();
        file.path = "episode-2.mkv".to_string();
        file.id = "episode-2.mkv".into();

        persistence.save(first, path.clone());
        persistence.save(latest, path.clone());
        let _ = persistence.flush().unwrap();

        let loaded = SessionSnapshot::load(&path).unwrap();
        assert_eq!(
            loaded
                .iter_files()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["episode-2.mkv"]
        );
        assert!(persistence.drain_errors().is_empty());
        assert_eq!(persistence.save_call_count(), 1);
    }

    #[test]
    fn remove_cancels_debounced_save_for_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let persistence = SessionPersistence::new();
        persistence.reset_save_call_count();
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);

        persistence.save(session, path.clone());
        persistence.remove(path.clone());
        assert!(persistence.flush().unwrap().is_none());

        assert!(!path.exists());
        assert_eq!(persistence.save_call_count(), 0);
        assert!(persistence.drain_errors().is_empty());
    }

    #[test]
    fn remove_clears_previous_durable_save_acknowledgement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        let persistence = SessionPersistence::new();

        persistence.save(session, path.clone());
        let ack = persistence.flush().unwrap().unwrap();
        assert_eq!(ack.path, path);
        assert!(path.exists());

        persistence.remove(path.clone());
        assert!(persistence.flush().unwrap().is_none());

        assert!(!path.exists());
    }

    #[test]
    fn remove_other_path_does_not_cancel_debounced_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let other_path = dir.path().join("other-session.postcard");
        let persistence = SessionPersistence::new();
        persistence.reset_save_call_count();
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);

        persistence.save(session.clone(), path.clone());
        persistence.remove(other_path);
        let _ = persistence.flush().unwrap();

        let loaded = SessionSnapshot::load(&path).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(persistence.save_call_count(), 1);
        assert!(persistence.drain_errors().is_empty());
    }

    #[test]
    fn drop_flushes_pending_save_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let session = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        let save_events;

        {
            let persistence = SessionPersistence::new();
            save_events = persistence.save_event_listener();
            persistence.reset_save_call_count();
            persistence.save(session.clone(), path.clone());
        }

        assert_eq!(wait_for_save_event(&save_events), Some(path.clone()));
        let loaded = SessionSnapshot::load(&path).unwrap();
        assert_eq!(loaded.id, session.id);
    }

    #[test]
    fn steady_same_path_save_stream_flushes_within_max_delay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.postcard");
        let base = session_snapshot(vec![(
            "https://mega.nz/file/root",
            UrlFixtureStatus::Fetched,
        )]);
        let (request_tx, request_rx) = mpsc::channel();
        let (error_tx, error_rx) = mpsc::channel();
        let save_call_count = Arc::new(AtomicUsize::new(0));
        let (save_event_tx, save_event_rx) = mpsc::channel();
        let mut last_save_result = None;

        let mut first = base.clone();
        first.id = crate::core::SessionId::new("session-0").unwrap();

        for index in 1..10 {
            let mut session = base.clone();
            session.id = crate::core::SessionId::new(format!("session-{index}")).unwrap();
            request_tx
                .send(SessionPersistenceRequest::Save {
                    session: Box::new(session),
                    path: path.clone(),
                })
                .unwrap();
        }

        let first_queued_at = Instant::now()
            .checked_sub(
                SESSION_SAVE_MAX_DELAY
                    .checked_sub(SESSION_SAVE_DEBOUNCE / 2)
                    .unwrap(),
            )
            .unwrap();
        let mut context = SaveWorkerContext {
            request_rx: &request_rx,
            error_tx: &error_tx,
            save_call_count: &save_call_count,
            save_event_tx: &save_event_tx,
            last_save_result: &mut last_save_result,
        };
        let next = persist_latest_save_from(first, path.clone(), &mut context, first_queued_at);

        assert!(next.is_none());
        assert_eq!(
            save_event_rx.recv_timeout(Duration::from_millis(20)).ok(),
            Some(path.clone())
        );
        let loaded = SessionSnapshot::load(&path).unwrap();
        assert_eq!(loaded.id, "session-9");
        assert!(error_rx.try_recv().is_err());
        assert!(save_event_rx.try_recv().is_err());
        assert_eq!(save_call_count.load(Ordering::Relaxed), 1);
    }
}
