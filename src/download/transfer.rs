use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::config::DownloadConfig;
use crate::error::{Error, Result};
use crate::fs::FileSystem;
use crate::stats::{DownloadStatsTracker, FileStats};

use super::callbacks::{
    ChunkVerifiedState, DownloadCallbackState, DownloadProgress, ProgressCallbackState,
};
use super::disk::ensure_disk_space;
use super::downloader::{Downloader, PausedResumeEntry};
use super::path::ResolvedOutputTarget;
use super::revalidate::{FastTrustProgress, ResumeValidation};
use super::sidecar::delete_sidecar;
use super::sidecar_writer::{LazySidecarWriter, ResumeTracker, SidecarWriterShutdown};
use super::verify::expected_mac;

struct OwnedValidatedResume {
    part_file: tokio::fs::File,
    callback_state: Arc<DownloadCallbackState>,
    trusted_for_download: Arc<[Option<[u8; 16]>]>,
    trusted_bytes: u64,
}

impl OwnedValidatedResume {
    async fn prepare_for_transfer(mut self, file_size: u64) -> io::Result<Self> {
        if self.trusted_bytes == 0 {
            self.part_file.set_len(0).await?;
        }
        self.part_file.set_len(file_size).await?;
        tokio::io::AsyncSeekExt::seek(&mut self.part_file, io::SeekFrom::Start(0)).await?;
        Ok(self)
    }
}

struct DownloadFinishContext<'a, 'b> {
    node: &'a mega::Node,
    target: &'a ResolvedOutputTarget<'b>,
    part_file: &'a tokio::fs::File,
    reused_bytes: u64,
    stats: &'a DownloadStatsTracker,
    chunk_verified: &'a ChunkVerifiedState,
    progress: &'a dyn DownloadProgress,
}

async fn await_download_or_cancel<T, F>(download: F, token: CancellationToken) -> Result<T>
where
    F: Future<Output = std::result::Result<T, mega::Error>>,
{
    tokio::select! {
        result = download => result.map_err(Error::Mega),
        () = token.cancelled() => Err(Error::Cancelled),
    }
}

async fn finish_sidecar_writer_warn(
    chunk_verified: &ChunkVerifiedState,
    shutdown: SidecarWriterShutdown,
    context: &str,
) {
    if let Err(error) = chunk_verified.finish_sidecar_writer(shutdown).await {
        log::warn!("{context}: {error}");
    }
}

const fn is_condensed_mac_mismatch(error: &Error) -> bool {
    match error {
        Error::Mega(mega::Error::CondensedMacMismatch) => true,
        Error::Mega(_)
        | Error::Dlc(_)
        | Error::Io(_)
        | Error::Download(_)
        | Error::InvalidSessionSnapshot(_)
        | Error::Http(_)
        | Error::Cancelled => false,
    }
}

const fn should_delete_resume_state_on_error(config: &DownloadConfig, error: &Error) -> bool {
    is_condensed_mac_mismatch(error) || (config.cleanup_on_error && !error.is_cancelled())
}

impl<F: FileSystem> Downloader<F> {
    async fn ensure_parent_dir(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            self.fs.create_dir_all(parent).await?;
        }
        Ok(())
    }

    async fn try_resume_from_paused_cache(
        &self,
        cached: Option<PausedResumeEntry>,
        node: &mega::Node,
        boundaries: &[mega::MegaChunk],
        part_file: &tokio::fs::File,
        expected_condensed_mac: [u8; 8],
    ) -> Option<ResumeValidation> {
        let entry = cached?;
        if entry.file_size != node.size() || entry.expected_condensed_mac != expected_condensed_mac
        {
            return None;
        }
        let actual = self.fs.fingerprint_open_file(part_file).await?;
        if actual.len != node.size()
            || actual.dev != Some(entry.dev)
            || actual.ino != Some(entry.ino)
        {
            return None;
        }
        let mut validation = ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        };
        for (index, mac) in entry.verified {
            let Ok(pos) = usize::try_from(index) else {
                continue;
            };
            let Some(boundary) = boundaries.get(pos).copied() else {
                continue;
            };
            if boundary.offset.saturating_add(boundary.length) > actual.len {
                continue;
            }
            if let Some(slot) = validation.trusted_chunks.get_mut(pos)
                && slot.is_none()
            {
                *slot = Some(mac);
                validation.trusted_count = validation.trusted_count.saturating_add(1);
                validation.trusted_bytes = validation.trusted_bytes.saturating_add(boundary.length);
            }
        }
        (validation.trusted_count > 0).then_some(validation)
    }

    async fn prepare_transfer_resume(
        &self,
        node: &mega::Node,
        target: &ResolvedOutputTarget<'_>,
        progress: &Arc<dyn DownloadProgress>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<OwnedValidatedResume> {
        let path = target.logical_path();
        let part_path = target.part_path();
        let sidecar_path = target.sidecar_path();
        let expected_condensed_mac = expected_mac(node)?;
        let cached_resume = self.take_paused_resume(part_path);
        let part_file = self.fs.open_part_file_for_resume(part_path).await?;
        let boundaries = mega::mega_chunk_boundaries(node.size());
        log::debug!(
            "Download resume setup for {path}: size={} force_overwrite={} part={} sidecar={} chunks={}",
            node.size(),
            self.config.force_overwrite,
            part_path.display(),
            sidecar_path.display(),
            boundaries.len()
        );
        let resume_validation = if self.config.should_overwrite_existing() {
            ResumeValidation::empty(boundaries.len())
        } else if let Some(cached) = self
            .try_resume_from_paused_cache(
                cached_resume,
                node,
                &boundaries,
                &part_file,
                expected_condensed_mac,
            )
            .await
        {
            log::debug!(
                "Reusing in-memory verified chunks for paused download {path}: chunks={} bytes={}",
                cached.trusted_count,
                cached.trusted_bytes
            );
            cached
        } else {
            self.revalidate_resume_chunks(
                node,
                &boundaries,
                target,
                Some(&part_file),
                expected_condensed_mac,
                Some((path, progress.as_ref())),
                FastTrustProgress::Suppress,
                cancellation_token,
            )
            .await?
        };
        log::debug!(
            "Download resume validation for {path}: sidecar_loaded={} trusted_chunks={} trusted_bytes={}",
            resume_validation.sidecar_loaded,
            resume_validation.trusted_count,
            resume_validation.trusted_bytes,
        );
        if resume_validation.trusted_count == 0 {
            let _ = delete_sidecar(sidecar_path).await;
            if resume_validation.sidecar_loaded {
                log::debug!("Resume sidecar found for {path}, but no chunks were reusable");
            }
        }
        let trusted_bytes = resume_validation.trusted_bytes;
        if trusted_bytes > 0 {
            progress.on_resume_reused(path, resume_validation.trusted_count, trusted_bytes);
        }

        let resume_tracker = ResumeTracker::new(
            node.size(),
            expected_condensed_mac,
            &resume_validation.trusted_chunks,
        );
        let trusted_for_download: Arc<[Option<[u8; 16]>]> = resume_validation.trusted_chunks.into();
        let callback_state = Arc::new(DownloadCallbackState::new(
            ProgressCallbackState::new(
                path.to_string(),
                node.size().saturating_sub(trusted_bytes),
                trusted_bytes,
                Arc::clone(progress),
            )
            .with_throttling(Arc::clone(&self.limiter), cancellation_token.cloned()),
            ChunkVerifiedState::new(
                resume_tracker,
                LazySidecarWriter::new(sidecar_path.to_path_buf(), part_path.to_path_buf())?,
            ),
        ));

        Ok(OwnedValidatedResume {
            part_file,
            callback_state,
            trusted_for_download,
            trusted_bytes,
        })
    }

    async fn ensure_part_path_matches_handle(
        &self,
        path: &Path,
        file: &tokio::fs::File,
    ) -> Result<()> {
        if self.fs.path_matches_open_file(path, file).await? {
            Ok(())
        } else {
            Err(Error::Io(io::Error::other(format!(
                "part file path was replaced during download: {}",
                path.display()
            ))))
        }
    }

    async fn publish_verified_download(&self, ctx: &DownloadFinishContext<'_, '_>) -> Result<()> {
        let logical_path = ctx.target.logical_path();
        let direct_path = ctx.target.direct_path();
        let part_path = ctx.target.part_path();
        let sidecar_path = ctx.target.sidecar_path();
        self.ensure_part_path_matches_handle(part_path, ctx.part_file)
            .await?;
        self.fs
            .sync_open_file(ctx.part_file)
            .await
            .map_err(|error| {
                Error::Io(crate::fs::contextualize_io_error(
                    format!("sync partial file before publish for {logical_path}"),
                    part_path,
                    error,
                ))
            })?;
        self.fs.rename_file(part_path, direct_path).await?;
        // Rename publishes the output path; this sync is the separate
        // durability acknowledgement required before completion.
        let output_parent = crate::fs::parent_or_current_dir(direct_path);
        self.fs
            .sync_directory(output_parent)
            .await
            .map_err(|error| {
                Error::Io(crate::fs::contextualize_io_error(
                    format!(
                        "output rename completed but durability acknowledgement failed for {logical_path}"
                    ),
                    output_parent,
                    error,
                ))
            })?;
        delete_sidecar(sidecar_path).await.map_err(|error| {
            Error::Io(crate::fs::contextualize_io_error(
                format!("output {logical_path} is durable, but resume sidecar cleanup failed for"),
                sidecar_path,
                error,
            ))
        })?;
        Ok(())
    }

    async fn finish_verified_download(
        &self,
        ctx: DownloadFinishContext<'_, '_>,
    ) -> Result<FileStats> {
        let logical_path = ctx.target.logical_path();
        finish_sidecar_writer_warn(
            ctx.chunk_verified,
            SidecarWriterShutdown::Abort,
            "Resume sidecar writer reported an earlier failure",
        )
        .await;
        self.publish_verified_download(&ctx)
            .await
            .inspect_err(|error| ctx.progress.on_error(logical_path, &error.to_string()))?;

        let file_stats = ctx.stats.to_file_stats(ctx.node.size(), ctx.reused_bytes);
        ctx.progress.on_file_complete(logical_path, &file_stats);
        Ok(file_stats)
    }

    async fn finish_download_result(
        &self,
        ctx: DownloadFinishContext<'_, '_>,
        download_result: Result<()>,
    ) -> Result<FileStats> {
        let part_path = ctx.target.part_path();
        let sidecar_path = ctx.target.sidecar_path();
        let logical_path = ctx.target.logical_path();
        match download_result {
            Ok(()) => {
                self.clear_paused_resume(part_path);
                self.finish_verified_download(ctx).await
            }
            Err(e) => {
                if should_delete_resume_state_on_error(&self.config, &e) {
                    self.clear_paused_resume(part_path);
                    finish_sidecar_writer_warn(
                        ctx.chunk_verified,
                        SidecarWriterShutdown::Abort,
                        "Failed to stop resume sidecar writer",
                    )
                    .await;
                    let _ = self.fs.remove_file(part_path).await;
                    if let Err(error) = delete_sidecar(sidecar_path).await {
                        log::warn!(
                            "Failed to clean resume sidecar after download failure: {error}"
                        );
                    }
                } else {
                    match self.fs.sync_open_file(ctx.part_file).await {
                        Ok(()) => {
                            finish_sidecar_writer_warn(
                                ctx.chunk_verified,
                                SidecarWriterShutdown::Flush,
                                "Failed to flush resume sidecar after download failure",
                            )
                            .await;
                            self.remember_paused_resume(&ctx).await;
                        }
                        Err(sync_err) => {
                            self.clear_paused_resume(part_path);
                            finish_sidecar_writer_warn(
                                ctx.chunk_verified,
                                SidecarWriterShutdown::Abort,
                                "Failed to stop resume sidecar writer",
                            )
                            .await;
                            log::warn!(
                                "Failed to sync partial file {} before saving resume sidecar: {sync_err}",
                                part_path.display()
                            );
                        }
                    }
                }
                if !e.is_cancelled() {
                    ctx.progress.on_error(logical_path, &e.to_string());
                }
                Err(e)
            }
        }
    }

    async fn remember_paused_resume(&self, ctx: &DownloadFinishContext<'_, '_>) {
        let verified = ctx.chunk_verified.verified_chunks_map();
        if verified.is_empty() {
            return;
        }
        let Ok(expected_condensed_mac) = expected_mac(ctx.node) else {
            return;
        };
        let part_path = ctx.target.part_path();
        if !self
            .fs
            .path_matches_open_file(part_path, ctx.part_file)
            .await
            .unwrap_or(false)
        {
            return;
        }
        let Some(fingerprint) = self.fs.fingerprint_open_file(ctx.part_file).await else {
            return;
        };
        let (Some(dev), Some(ino)) = (fingerprint.dev, fingerprint.ino) else {
            return;
        };
        self.cache_paused_resume(
            part_path.to_path_buf(),
            PausedResumeEntry {
                file_size: ctx.node.size(),
                expected_condensed_mac,
                dev,
                ino,
                verified,
            },
        );
    }

    /// Downloads a single file using atomic `.part` file semantics.
    ///
    /// Writes to `{path}.part` during download, then renames to `{path}` on success.
    /// On recoverable errors, keeps the `.part` file for resume unless
    /// `cleanup_on_error` is enabled. Final MAC mismatches always discard
    /// resumable state because the assembled plaintext failed verification.
    /// If a `cancellation_token` is provided, the download can be cancelled.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be created or the download fails.
    ///
    /// # Panics
    ///
    /// Panics if the internal resume tracker mutex is poisoned.
    pub async fn download_file(
        &self,
        node: &mega::Node,
        path: &str,
        progress: &Arc<dyn DownloadProgress>,
        cancellation_token: Option<CancellationToken>,
    ) -> Result<FileStats> {
        // A configured root makes the caller's output name a relative,
        // trusted path. With no configured root, preserve the historical
        // direct-path API for library callers.
        let (_chosen_path, target) = self.resolve_output_target_for_download(path).await?;
        if let Some(stats) = self
            .complete_existing_file(node, &target, progress.as_ref())
            .await
        {
            return Ok(stats);
        }

        self.ensure_parent_dir(target.direct_path()).await?;
        progress.on_file_start(target.logical_path(), node.size());

        let prepared = self
            .prepare_transfer_resume(node, &target, progress, cancellation_token.as_ref())
            .await?;

        let remaining_bytes = node.size().saturating_sub(prepared.trusted_bytes);
        ensure_disk_space(
            target.direct_path(),
            remaining_bytes,
            self.config.min_free_bytes,
        )?;

        let prepared = prepared.prepare_for_transfer(node.size()).await?;
        let OwnedValidatedResume {
            part_file,
            callback_state,
            trusted_for_download,
            trusted_bytes,
        } = prepared;
        let validated_part_file = part_file.try_clone().await?;
        let callbacks: Arc<dyn mega::ParallelDownloadCallbacks> = callback_state.clone();

        let download_fut = self
            .client
            .download_node_parallel_resumable_to_file_with_callbacks(
                node,
                part_file,
                self.config.chunks_per_file.get(),
                Some(self.config.mega_chunks_per_request.get()),
                trusted_for_download,
                Some(callbacks),
            );
        let download_result = match cancellation_token {
            Some(token) => await_download_or_cancel(download_fut, token).await,
            None => download_fut.await.map_err(Error::Mega),
        };
        let result = self
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &validated_part_file,
                    reused_bytes: trusted_bytes,
                    stats: &callback_state.progress.stats,
                    chunk_verified: &callback_state.chunk_verified,
                    progress: progress.as_ref(),
                },
                download_result,
            )
            .await;
        super::trim_allocator();
        result
    }
}

#[cfg(test)]
mod finalize_tests;
#[cfg(test)]
mod prepare_tests;
#[cfg(test)]
mod tests;
