use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::config::{DownloadConfig, DuplicatePolicy};
use crate::error::{Error, Result};
use crate::fs::{FileSystem, TokioFileSystem};

#[cfg(any(feature = "cli", feature = "tui", test))]
use super::callbacks::DownloadProgress;
#[cfg(any(feature = "cli", feature = "tui", test))]
use super::collect::{CollectedCandidate, InspectedCandidates, inspect_candidates};
#[cfg(any(feature = "cli", feature = "tui", test))]
use super::inspect::{InspectedLocalFile, inspect_local_file as inspect_local_file_with_fs};
use super::path::{
    ResolvedOutputTarget, has_reserved_artifact_name, renamed_collision_candidate,
    resolve_output_path_under_root,
};
use super::throttle::BandwidthLimiter;

/// Fetches public-link metadata with a fresh anonymous MEGA client.
///
/// Public-link browsing should not depend on the caller's authenticated client
/// state. Using a fresh client avoids cross-talk between account session state
/// and public-link metadata fetches.
///
/// # Errors
///
/// Returns an error if the MEGA client cannot be created or the public link
/// metadata fetch fails.
pub async fn fetch_public_nodes(http: &reqwest::Client, url: &str) -> Result<mega::Nodes> {
    let client = mega::Client::builder().build(http.clone())?;
    client.fetch_public_nodes(url).await.map_err(Error::Mega)
}

#[derive(Debug, Clone)]
pub(super) struct PausedResumeEntry {
    pub(super) file_size: u64,
    pub(super) expected_condensed_mac: [u8; 8],
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) verified: BTreeMap<u32, [u8; 16]>,
}

/// Core downloader that handles MEGA file downloads.
pub struct Downloader<F: FileSystem = TokioFileSystem> {
    pub(super) client: mega::Client,
    pub(super) config: DownloadConfig,
    pub(super) fs: F,
    pub(super) limiter: Arc<BandwidthLimiter>,
    paused_resume_cache: Mutex<HashMap<PathBuf, PausedResumeEntry>>,
}

impl Downloader<TokioFileSystem> {
    /// Creates a new downloader with the default file system.
    #[must_use]
    pub fn new(client: mega::Client, config: DownloadConfig) -> Self {
        let limiter = Arc::new(BandwidthLimiter::new(config.max_download_bytes_per_sec));
        Self {
            client,
            fs: TokioFileSystem::new()
                .with_download_root(config.path.as_deref().map(std::path::PathBuf::from)),
            config,
            limiter,
            paused_resume_cache: Mutex::new(HashMap::new()),
        }
    }
}

impl<F: FileSystem> Downloader<F> {
    /// Validates an output path and resolves its direct filesystem target in a
    /// single pass without allowing it to escape the configured download root.
    pub(super) fn resolve_output_target<'a>(
        &self,
        path: &'a str,
    ) -> Result<ResolvedOutputTarget<'a>> {
        let output_path = Path::new(path);
        let direct_path = match self.config.path.as_deref() {
            None => {
                if has_reserved_artifact_name(output_path) {
                    return Err(Error::Download(
                        "output path uses a reserved download artifact name".into(),
                    ));
                }
                Cow::Borrowed(output_path)
            }
            Some(root) => {
                let resolved =
                    resolve_output_path_under_root(Path::new(root), path).map_err(|error| {
                        let message = if error.kind() == io::ErrorKind::PermissionDenied {
                            "output path resolves outside the configured download root".to_string()
                        } else {
                            error.to_string()
                        };
                        Error::Download(message)
                    })?;
                Cow::Owned(resolved)
            }
        };
        Ok(ResolvedOutputTarget::from_direct_path(path, direct_path))
    }

    /// Resolves an output target, disambiguating existing destination filenames when
    /// `DuplicatePolicy::Rename` is configured.
    pub(super) async fn resolve_output_target_for_download(
        &self,
        path: &str,
    ) -> Result<(String, ResolvedOutputTarget<'static>)> {
        let mut chosen = path.to_string();
        if self.config.effective_duplicate_policy() == DuplicatePolicy::Rename {
            let initial = self.resolve_output_target(&chosen)?;
            if self.fs.file_exists(initial.direct_path()).await {
                let mut found = None;
                for attempt in 1..=10_000_usize {
                    let candidate = renamed_collision_candidate(path, attempt);
                    let resolved = self.resolve_output_target(&candidate)?;
                    if !self.fs.file_exists(resolved.direct_path()).await {
                        found = Some(candidate);
                        break;
                    }
                }
                chosen = found.ok_or_else(|| {
                    Error::Download(format!(
                        "exhausted duplicate rename attempts for output path {path}"
                    ))
                })?;
            }
        }
        let target = self.resolve_output_target(&chosen)?.into_owned();
        Ok((chosen, target))
    }

    /// Creates a new downloader with a custom file system implementation.
    #[must_use]
    pub fn with_fs(client: mega::Client, config: DownloadConfig, fs: F) -> Self {
        let limiter = Arc::new(BandwidthLimiter::new(config.max_download_bytes_per_sec));
        Self {
            client,
            config,
            fs,
            limiter,
            paused_resume_cache: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn cache_paused_resume(&self, part_path: PathBuf, entry: PausedResumeEntry) {
        let mut cache = super::sidecar_writer::lock_unpoisoned(&self.paused_resume_cache);
        cache.insert(part_path, entry);
    }

    pub(super) fn take_paused_resume(&self, part_path: &Path) -> Option<PausedResumeEntry> {
        let mut cache = super::sidecar_writer::lock_unpoisoned(&self.paused_resume_cache);
        cache.remove(part_path)
    }

    pub(super) fn clear_paused_resume(&self, part_path: &Path) {
        let mut cache = super::sidecar_writer::lock_unpoisoned(&self.paused_resume_cache);
        cache.remove(part_path);
    }

    /// Attaches a shared bandwidth limiter across multiple downloads or tasks.
    #[must_use]
    pub fn with_limiter(mut self, limiter: Arc<BandwidthLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// Returns the shared bandwidth limiter used by this downloader.
    #[must_use]
    pub const fn limiter(&self) -> &Arc<BandwidthLimiter> {
        &self.limiter
    }

    /// Returns a reference to the underlying MEGA client.
    #[must_use]
    pub const fn client(&self) -> &mega::Client {
        &self.client
    }

    /// Returns a reference to the download configuration.
    #[must_use]
    pub const fn config(&self) -> &DownloadConfig {
        &self.config
    }

    /// Classifies a file's current status on disk for an already-resolved target.
    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(super) async fn inspect_local_file_target(
        &self,
        target: &ResolvedOutputTarget<'_>,
        expected_size: u64,
    ) -> InspectedLocalFile {
        inspect_local_file_with_fs(
            &self.fs,
            target,
            expected_size,
            self.config.should_overwrite_existing(),
        )
        .await
    }

    /// Classifies a file's current status on disk.
    #[cfg(test)]
    pub(super) async fn inspect_local_file(
        &self,
        path: &str,
        expected_size: u64,
    ) -> InspectedLocalFile {
        let Ok(target) = self.resolve_output_target(path) else {
            return InspectedLocalFile::default();
        };
        self.inspect_local_file_target(&target, expected_size).await
    }

    /// Inspects post-collision candidates against the local filesystem.
    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) async fn inspect_candidates<'a, M>(
        &self,
        candidates: impl IntoIterator<Item = CollectedCandidate<'a, M>>,
        progress: &dyn DownloadProgress,
    ) -> InspectedCandidates<'a, M> {
        inspect_candidates(self, candidates, progress).await
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn output_path_rejects_symlinked_ancestor_outside_download_root_at_io() {
        let workspace = TempDir::new().unwrap();
        let root = workspace.path().join("downloads");
        let outside = workspace.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("linked")).unwrap();

        let client = mega::Client::builder()
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let config = DownloadConfig {
            path: Some(crate::NonEmptyPath::new(root.to_string_lossy()).unwrap()),
            ..DownloadConfig::default()
        };
        let downloader = Downloader::new(client, config);

        let outside_output = root.join("linked/payload.bin.part");
        let io_error = downloader
            .fs
            .open_part_file_for_resume(&outside_output)
            .await
            .expect_err("filesystem must reject writes through an escaping symlink");
        assert_eq!(io_error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!outside.join("payload.bin.part").exists());

        assert!(
            downloader
                .resolve_output_target("linked/payload.bin")
                .is_err(),
            "a path resolving through a symlink outside the configured root must be rejected"
        );
        let valid_target = downloader
            .resolve_output_target("nested/payload.bin")
            .expect("safe relative path should be accepted");
        assert_eq!(valid_target.logical_path(), "nested/payload.bin");
        assert!(valid_target.direct_path().ends_with("nested/payload.bin"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn part_file_open_rejects_final_symlink_inside_download_root() {
        let workspace = TempDir::new().unwrap();
        let root = workspace.path().join("downloads");
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("target.part");
        let link = root.join("link.part");
        std::fs::write(&target, b"preserve me").unwrap();
        symlink(&target, &link).unwrap();

        let client = mega::Client::builder()
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let downloader = Downloader::new(
            client,
            DownloadConfig {
                path: Some(crate::NonEmptyPath::new(root.to_string_lossy()).unwrap()),
                ..DownloadConfig::default()
            },
        );

        let open_error = downloader
            .fs
            .open_part_file_for_resume(Path::new("link.part"))
            .await
            .expect_err("resume open must not follow the final symlink");
        assert!(open_error.raw_os_error().is_some());
        assert_eq!(std::fs::read(target).unwrap(), b"preserve me");
    }
}
