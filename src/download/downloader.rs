use std::io;
use std::sync::Arc;

use crate::config::DownloadConfig;
use crate::error::{Error, Result};
use crate::fs::{FileSystem, TokioFileSystem};

use super::callbacks::DownloadProgress;
use super::collect::{CollectedFiles, collect_files_with_downloader};
#[cfg(any(feature = "cli", feature = "tui", test))]
use super::collect::{
    CollisionPolicy, InspectedSource, PureCollectedSource, ResolvedCollectedSource,
    inspect_resolved_sources_with_downloader, resolve_source_collisions,
};
use super::inspect::{InspectedLocalFile, inspect_local_file as inspect_local_file_with_fs};
use super::path::{
    DownloadRoot, RelativeOutputPath, ResolvedOutputTarget, ValidatedOutputPath,
    has_reserved_artifact_name,
};
use super::sidecar;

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

/// Deletes resumable download artifacts for a final output path.
///
/// # Errors
///
/// Returns an error when an artifact cannot be removed.
pub async fn delete_resume_artifacts(path: &str) -> io::Result<()> {
    sidecar::delete_resume_artifacts_for_path(path).await
}

/// Deletes the final output and resumable download artifacts for a path.
///
/// # Errors
///
/// Returns an error when an artifact cannot be removed.
pub async fn delete_download_artifacts(path: &str) -> io::Result<()> {
    sidecar::delete_download_artifacts_for_path(path).await
}

/// Core downloader that handles MEGA file downloads.
pub struct Downloader<F: FileSystem = TokioFileSystem> {
    pub(super) client: mega::Client,
    pub(super) config: DownloadConfig,
    pub(super) fs: F,
}

impl Downloader<TokioFileSystem> {
    /// Creates a new downloader with the default file system.
    #[must_use]
    pub fn new(client: mega::Client, config: DownloadConfig) -> Self {
        Self {
            client,
            fs: TokioFileSystem::new()
                .with_download_root(config.path.as_deref().map(std::path::PathBuf::from)),
            config,
        }
    }
}

impl<F: FileSystem> Downloader<F> {
    pub(super) fn validate_config(&self) -> Result<()> {
        self.config.validate().map_err(Error::from)
    }

    /// Validates a configured relative output path without allowing it to
    /// escape the configured download root.
    pub(super) fn validate_output_path(&self, path: &str) -> Result<ValidatedOutputPath> {
        if has_reserved_artifact_name(std::path::Path::new(path)) {
            return Err(Error::Download(
                "output path uses a reserved download artifact name".into(),
            ));
        }
        let Some(root) = self.config.path.as_deref() else {
            return Ok(ValidatedOutputPath::Direct(std::path::PathBuf::from(path)));
        };
        let root = DownloadRoot::new(root).map_err(|message| Error::Download(message.into()))?;
        let output =
            RelativeOutputPath::new(path).map_err(|message| Error::Download(message.into()))?;
        root.validate_existing_ancestors(&output)
            .map_err(|error| Error::Download(error.to_string()))?;
        Ok(ValidatedOutputPath::Relative(output))
    }

    pub(super) fn resolve_output_path_for_direct_io(
        &self,
        path: &ValidatedOutputPath,
    ) -> Result<std::path::PathBuf> {
        match path {
            ValidatedOutputPath::Direct(_) => Ok(path.as_path().to_path_buf()),
            ValidatedOutputPath::Relative(path) => {
                let root = self.config.path.as_deref().ok_or_else(|| {
                    Error::Download("validated relative output path has no download root".into())
                })?;
                let root =
                    DownloadRoot::new(root).map_err(|message| Error::Download(message.into()))?;
                root.resolve_absolute(path)
                    .map_err(|error| Error::Download(error.to_string()))
            }
        }
    }

    pub(super) fn resolve_output_target(&self, path: &str) -> Result<ResolvedOutputTarget> {
        let validated = self.validate_output_path(path)?;
        let direct_path = self.resolve_output_path_for_direct_io(&validated)?;
        Ok(ResolvedOutputTarget::from_direct_path(path, direct_path))
    }

    /// Creates a new downloader with a custom file system implementation.
    #[must_use]
    pub const fn with_fs(client: mega::Client, config: DownloadConfig, fs: F) -> Self {
        Self { client, config, fs }
    }

    /// Returns a reference to the underlying MEGA client.
    #[must_use]
    pub const fn client(&self) -> &mega::Client {
        &self.client
    }

    /// Returns a mutable reference to the underlying MEGA client.
    pub const fn client_mut(&mut self) -> &mut mega::Client {
        &mut self.client
    }

    /// Returns a reference to the download configuration.
    #[must_use]
    pub const fn config(&self) -> &DownloadConfig {
        &self.config
    }

    /// Classifies a file's current status on disk for an already-resolved target.
    pub(super) async fn inspect_local_file_target(
        &self,
        target: &ResolvedOutputTarget,
        expected_size: u64,
    ) -> InspectedLocalFile {
        inspect_local_file_with_fs(&self.fs, target, expected_size, self.config.force_overwrite)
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

    /// Collects files from nodes, checking which need to be downloaded.
    pub async fn collect_files<'a>(
        &self,
        nodes: &'a mega::Nodes,
        progress: &Arc<dyn DownloadProgress>,
    ) -> CollectedFiles<'a> {
        collect_files_with_downloader(self, nodes, progress).await
    }

    /// Inspects post-collision package sources against the local filesystem.
    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) async fn inspect_resolved_sources<'a, M>(
        &self,
        sources: Vec<ResolvedCollectedSource<'a, M>>,
        progress: &Arc<dyn DownloadProgress>,
    ) -> Vec<InspectedSource<'a, M>> {
        inspect_resolved_sources_with_downloader(self, sources, progress).await
    }

    /// Resolves output path collisions across pure collected sources, then inspects
    /// the surviving items on disk.
    #[cfg(any(feature = "cli", feature = "tui", test))]
    pub(crate) async fn collect_and_inspect_batch<'a, M>(
        &self,
        sources: Vec<PureCollectedSource<'a, M>>,
        policy: CollisionPolicy,
        progress: &Arc<dyn DownloadProgress>,
    ) -> std::result::Result<Vec<InspectedSource<'a, M>>, super::OutputPathCollision> {
        let resolved = resolve_source_collisions(policy, sources)?;
        Ok(self.inspect_resolved_sources(resolved, progress).await)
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
            .open_part_file(&outside_output, 16, false)
            .await
            .expect_err("filesystem must reject writes through an escaping symlink");
        assert_eq!(io_error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(!outside.join("payload.bin.part").exists());

        assert!(
            downloader
                .validate_output_path("linked/payload.bin")
                .is_err(),
            "a path resolving through a symlink outside the configured root must be rejected"
        );
        let valid_path = downloader
            .validate_output_path("nested/payload.bin")
            .expect("safe relative path should be accepted");
        assert_eq!(valid_path.as_path(), Path::new("nested/payload.bin"));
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
