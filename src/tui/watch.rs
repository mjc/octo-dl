//! Watch folder daemon for auto-importing `.dlc` and `.urls`/`.txt` files.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::WatchConfig;
use crate::dlc::DlcKeyCache;
use crate::tui::app::UiAction;
use crate::url::DownloadSource;

const MAX_WATCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
const WATCH_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Running watch-folder background task handle.
pub(super) struct WatchHandle {
    shutdown: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl WatchHandle {
    pub(super) async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(WATCH_SHUTDOWN_TIMEOUT, &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchFileKind {
    Dlc,
    Urls,
}

fn watch_file_kind(path: &Path) -> Option<WatchFileKind> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("dlc") {
        Some(WatchFileKind::Dlc)
    } else if ext.eq_ignore_ascii_case("urls") || ext.eq_ignore_ascii_case("txt") {
        Some(WatchFileKind::Urls)
    } else {
        None
    }
}

/// Outcome of processing a single stabilized watch-folder file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchIngestOutcome {
    Enqueued { count: usize, staged: bool },
    Quarantined { reason: String },
}

/// Stateful watch-folder scanner with two-tick `(len, mtime)` stability debouncing.
struct WatchScanner {
    watch_dir: PathBuf,
    canonical_root: PathBuf,
    start_staged: bool,
    delete_processed: bool,
    http: reqwest::Client,
    dlc_cache: Arc<DlcKeyCache>,
    observed: HashMap<PathBuf, (u64, Option<SystemTime>)>,
}

impl WatchScanner {
    /// Creates a new scanner for `config`, creating the watch directory if needed.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `watch_dir` cannot be created or canonicalized.
    fn new(
        watch_dir: PathBuf,
        start_staged: bool,
        delete_processed: bool,
        http: reqwest::Client,
        dlc_cache: Arc<DlcKeyCache>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(&watch_dir)?;
        let canonical_root = std::fs::canonicalize(&watch_dir)?;
        Ok(Self {
            watch_dir,
            canonical_root,
            start_staged,
            delete_processed,
            http,
            dlc_cache,
            observed: HashMap::new(),
        })
    }

    /// Scans the watch directory once, ingesting files whose `(len, mtime)` remained stable
    /// since the previous scan.
    async fn scan_once(
        &mut self,
        action_tx: &mpsc::Sender<UiAction>,
    ) -> Vec<(PathBuf, WatchIngestOutcome)> {
        let mut results = Vec::new();
        let Ok(mut entries) = tokio::fs::read_dir(&self.watch_dir).await else {
            return results;
        };

        let mut seen = HashSet::new();
        let mut ready = Vec::new();

        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            let Some(kind) = watch_file_kind(&path) else {
                continue;
            };
            let Ok(sym_meta) = tokio::fs::symlink_metadata(&path).await else {
                continue;
            };
            if sym_meta.file_type().is_dir() {
                continue;
            }
            if sym_meta.file_type().is_symlink() {
                let target_inside = tokio::fs::canonicalize(&path)
                    .await
                    .is_ok_and(|target| target.starts_with(&self.canonical_root));
                if !target_inside {
                    let reason = "symlink escapes watch directory".to_string();
                    log::warn!("Quarantining watch symlink {}: {reason}", path.display());
                    let _ = self.move_to_subdir(&path, "failed").await;
                    results.push((path, WatchIngestOutcome::Quarantined { reason }));
                    continue;
                }
            }
            let Ok(meta) = tokio::fs::metadata(&path).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let signature = (meta.len(), meta.modified().ok());
            seen.insert(path.clone());
            if signature.0 == 0 {
                // Wait for non-empty content; still track so we notice when writes settle.
                self.observed.insert(path, signature);
                continue;
            }
            if self.observed.get(&path).copied() == Some(signature) {
                ready.push((path, kind, meta.len()));
            } else {
                self.observed.insert(path, signature);
            }
        }

        self.observed.retain(|path, _| seen.contains(path));

        for (path, kind, len) in ready {
            self.observed.remove(&path);
            let outcome = self.ingest_file(&path, kind, len, action_tx).await;
            results.push((path, outcome));
        }

        results
    }

    async fn ingest_file(
        &self,
        path: &Path,
        kind: WatchFileKind,
        len: u64,
        action_tx: &mpsc::Sender<UiAction>,
    ) -> WatchIngestOutcome {
        if len > MAX_WATCH_FILE_BYTES {
            let reason = format!("file exceeds maximum size ({len} > {MAX_WATCH_FILE_BYTES})");
            log::warn!("Quarantining watch file {}: {reason}", path.display());
            let _ = self.move_to_subdir(path, "failed").await;
            return WatchIngestOutcome::Quarantined { reason };
        }

        let content = match tokio::fs::read_to_string(path).await {
            Ok(content) => content,
            Err(error) => {
                let reason = format!("read error: {error}");
                log::warn!("Quarantining watch file {}: {reason}", path.display());
                let _ = self.move_to_subdir(path, "failed").await;
                return WatchIngestOutcome::Quarantined { reason };
            }
        };

        let urls_result = match kind {
            WatchFileKind::Dlc => crate::dlc::parse_dlc_data(&content, &self.http, &self.dlc_cache)
                .await
                .map_err(|error| error.to_string()),
            WatchFileKind::Urls => {
                let urls: Vec<String> = crate::extract_urls(&content)
                    .into_iter()
                    .filter_map(|candidate| match DownloadSource::parse(&candidate) {
                        Ok(DownloadSource::Mega(url)) => Some(url.into_string()),
                        Ok(DownloadSource::Dlc(_)) | Err(_) => None,
                    })
                    .collect();
                if urls.is_empty() {
                    Err("no valid download URLs found".to_string())
                } else {
                    Ok(urls)
                }
            }
        };

        let urls = match urls_result {
            Ok(urls) => urls,
            Err(reason) => {
                log::warn!("Quarantining watch file {}: {reason}", path.display());
                let _ = self.move_to_subdir(path, "failed").await;
                return WatchIngestOutcome::Quarantined { reason };
            }
        };

        let count = urls.len();
        let action = if self.start_staged {
            UiAction::AddStagedUrls(urls)
        } else {
            UiAction::AddUrls(urls)
        };
        if action_tx.send(action).await.is_err() {
            return WatchIngestOutcome::Quarantined {
                reason: "runtime action channel closed".to_string(),
            };
        }

        if self.delete_processed {
            if let Err(error) = tokio::fs::remove_file(path).await {
                log::warn!(
                    "Failed to delete processed watch file {}: {error}",
                    path.display()
                );
            }
        } else if let Err(error) = self.move_to_subdir(path, "processed").await {
            log::warn!(
                "Failed to archive processed watch file {}: {error}",
                path.display()
            );
        }

        WatchIngestOutcome::Enqueued {
            count,
            staged: self.start_staged,
        }
    }

    async fn move_to_subdir(&self, source: &Path, subdir: &str) -> io::Result<PathBuf> {
        let dest_dir = self.watch_dir.join(subdir);
        tokio::fs::create_dir_all(&dest_dir).await?;
        let file_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("watch-item");
        let mut target = dest_dir.join(file_name);
        if tokio::fs::symlink_metadata(&target).await.is_ok() {
            let stamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            target = dest_dir.join(format!("{stamp}-{file_name}"));
        }
        tokio::fs::rename(source, &target).await?;
        Ok(target)
    }
}

/// Starts the background watch folder task when `config.dir` is set.
///
/// # Errors
///
/// Returns an I/O error if the configured watch directory cannot be prepared or the HTTP client
/// cannot be built.
pub(super) fn start_watch_folder(
    config: &WatchConfig,
    action_tx: mpsc::Sender<UiAction>,
) -> io::Result<Option<WatchHandle>> {
    let Some(dir) = config.dir.as_ref() else {
        return Ok(None);
    };
    let http = crate::download::build_http_client().map_err(io::Error::other)?;
    let dlc_cache = Arc::new(DlcKeyCache::new());
    let mut scanner = WatchScanner::new(
        PathBuf::from(dir.as_str()),
        config.start_staged,
        config.delete_processed,
        http,
        dlc_cache,
    )?;
    let interval_secs = config.poll_interval_secs.max(1);
    let shutdown = CancellationToken::new();
    let task_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        loop {
            tokio::select! {
                () = task_shutdown.cancelled() => break,
                _ = ticker.tick() => {
                    for (path, outcome) in scanner.scan_once(&action_tx).await {
                        match outcome {
                            WatchIngestOutcome::Enqueued { count, staged } => {
                                log::info!(
                                    "Watch folder enqueued {count} URL(s) from {} (staged={staged})",
                                    path.display()
                                );
                            }
                            WatchIngestOutcome::Quarantined { reason } => {
                                log::warn!(
                                    "Watch folder quarantined {}: {reason}",
                                    path.display()
                                );
                            }
                        }
                    }
                }
            }
        }
    });
    log::info!(
        "Watch folder active on {} (poll={}s, staged={})",
        dir,
        interval_secs,
        config.start_staged
    );
    Ok(Some(WatchHandle {
        shutdown,
        task: Some(task),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scanner(dir: &Path, start_staged: bool, delete_processed: bool) -> WatchScanner {
        WatchScanner::new(
            dir.to_path_buf(),
            start_staged,
            delete_processed,
            crate::download::build_http_client().unwrap(),
            Arc::new(DlcKeyCache::new()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn watch_scanner_debounces_and_ingests_urls_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut scanner = test_scanner(dir.path(), true, false);
        let (tx, mut rx) = mpsc::channel(8);

        let urls_file = dir.path().join("batch.urls");
        std::fs::write(
            &urls_file,
            "https://mega.nz/file/abc123#key123\nhttps://mega.nz/folder/def456#key456\n",
        )
        .unwrap();

        // First scan observes the file for debounce; nothing enqueued yet.
        let first = scanner.scan_once(&tx).await;
        assert!(first.is_empty());
        assert!(rx.try_recv().is_err());

        // Second scan sees unchanged (len, mtime) and ingests staged URLs.
        let second = scanner.scan_once(&tx).await;
        assert_eq!(second.len(), 1);
        assert_eq!(
            second[0].1,
            WatchIngestOutcome::Enqueued {
                count: 2,
                staged: true,
            }
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            UiAction::AddStagedUrls(urls) if urls.len() == 2
        ));
        assert!(!urls_file.exists());
        assert!(dir.path().join("processed").join("batch.urls").exists());
    }

    #[tokio::test]
    async fn watch_scanner_quarantines_poison_files_to_failed_dir() {
        let dir = tempfile::tempdir().unwrap();
        let mut scanner = test_scanner(dir.path(), false, false);
        let (tx, mut rx) = mpsc::channel(8);

        let poison = dir.path().join("broken.dlc");
        std::fs::write(&poison, "not-a-valid-dlc").unwrap();

        assert!(scanner.scan_once(&tx).await.is_empty());
        let second = scanner.scan_once(&tx).await;
        assert_eq!(second.len(), 1);
        assert!(matches!(
            second[0].1,
            WatchIngestOutcome::Quarantined { .. }
        ));
        assert!(rx.try_recv().is_err());
        assert!(!poison.exists());
        assert!(dir.path().join("failed").join("broken.dlc").exists());

        // Third scan does not reprocess quarantined file.
        assert!(scanner.scan_once(&tx).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watch_scanner_rejects_symlinks_escaping_watch_dir() {
        let watch_dir = tempfile::tempdir().unwrap();
        let outside_dir = tempfile::tempdir().unwrap();
        let secret = outside_dir.path().join("secret.urls");
        std::fs::write(&secret, "https://mega.nz/file/secret#key").unwrap();

        let link = watch_dir.path().join("escape.urls");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        let mut scanner = test_scanner(watch_dir.path(), false, false);
        let (tx, mut rx) = mpsc::channel(8);

        let results = scanner.scan_once(&tx).await;
        assert_eq!(results.len(), 1);
        assert!(matches!(
            &results[0].1,
            WatchIngestOutcome::Quarantined { reason } if reason.contains("symlink")
        ));
        assert!(rx.try_recv().is_err());
        assert!(secret.exists());
        assert!(watch_dir.path().join("failed").join("escape.urls").exists());
    }
}
