use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use tokio_util::compat::TokioAsyncReadCompatExt;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::fs::FileSystem;
use crate::stats::FileStats;

use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::path::ResolvedOutputTarget;

pub(super) const REVALIDATION_BUFFER_BYTES: usize = 128 * 1024;

pub(super) fn revalidation_buffer_len(remaining: u64) -> usize {
    usize::try_from(remaining.min(REVALIDATION_BUFFER_BYTES as u64))
        .unwrap_or(REVALIDATION_BUFFER_BYTES)
}

/// Result of manually checking a completed final file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletedFileVerify {
    pub bytes: u64,
}

pub(super) fn expected_mac(node: &mega::Node) -> Result<[u8; 8]> {
    let mac = node
        .condensed_mac()
        .ok_or(mega::Error::MissingCondensedMac)?;
    Ok(*mac)
}

pub(super) enum ChunkMacError {
    Cancelled,
    Io(std::io::Error),
}

#[cfg(unix)]
pub(super) fn read_exact_at_std_file(
    file: &std::fs::File,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(not(unix))]
pub(super) fn read_exact_at_std_file(
    file: &mut std::fs::File,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    use std::io::{Read, Seek};

    file.seek(std::io::SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

pub(super) fn compute_chunk_mac_blocking<F, P>(
    boundary: mega::MegaChunk,
    aes_key: &[u8; 16],
    aes_iv: [u8; 8],
    buffer: &mut [u8],
    cancellation_token: Option<&CancellationToken>,
    mut read_exact: F,
    mut on_chunk: P,
) -> std::result::Result<[u8; 16], ChunkMacError>
where
    F: FnMut(u64, &mut [u8]) -> std::io::Result<()>,
    P: FnMut(u64) -> std::result::Result<(), ChunkMacError>,
{
    let mut mac = mega::MegaChunkMac::new(aes_key, &aes_iv);
    let mut offset = boundary.offset;
    let end = boundary.offset.saturating_add(boundary.length);
    while offset < end {
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(ChunkMacError::Cancelled);
        }
        let read_len = revalidation_buffer_len(end - offset);
        let read_buffer = &mut buffer[..read_len];
        read_exact(offset, read_buffer).map_err(ChunkMacError::Io)?;
        mac.update(read_buffer);
        let read_len_u64 = u64::try_from(read_len).unwrap_or(0);
        on_chunk(read_len_u64)?;
        offset = offset.saturating_add(read_len_u64);
    }
    Ok(mac.finalize())
}

async fn compute_completed_file_mac_from_file(
    final_path: &Path,
    file_size: u64,
    aes_key: &[u8; 16],
    aes_iv: &[u8; 8],
    progress: Option<(&str, &dyn DownloadProgress)>,
) -> Result<[u8; 8]> {
    if file_size == 0 {
        let file = tokio::fs::File::open(final_path).await?;
        return Ok(mega::compute_condensed_mac(file.compat(), file_size, aes_key, aes_iv).await?);
    }

    let final_path = final_path.to_path_buf();
    let aes_key = *aes_key;
    let aes_iv = *aes_iv;
    let (progress_tx, progress_rx) = if progress.is_some() {
        let (tx, rx) = tokio::sync::mpsc::channel::<u64>(256);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let handle = tokio::task::spawn_blocking(move || -> Result<[u8; 8]> {
        let mut condensed_mac = mega::MegaCondensedMac::new(&aes_key);
        #[cfg(not(unix))]
        let mut file = std::fs::File::open(&final_path)?;
        #[cfg(unix)]
        let file = std::fs::File::open(&final_path)?;
        let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
        for boundary in mega::mega_chunk_boundaries_iter(file_size) {
            let chunk_mac = compute_chunk_mac_blocking(
                boundary,
                &aes_key,
                aes_iv,
                &mut buffer,
                None,
                |offset, read_buffer| {
                    #[cfg(unix)]
                    {
                        read_exact_at_std_file(&file, offset, read_buffer)
                    }
                    #[cfg(not(unix))]
                    {
                        read_exact_at_std_file(&mut file, offset, read_buffer)
                    }
                },
                |read_len| {
                    if let Some(tx) = progress_tx.as_ref() {
                        let _ = tx.blocking_send(read_len);
                    }
                    Ok(())
                },
            )
            .map_err(|error| match error {
                ChunkMacError::Cancelled => Error::Cancelled,
                ChunkMacError::Io(io_error) => Error::Io(io_error),
            })?;
            condensed_mac.update_chunk_mac(&chunk_mac);
        }
        Ok(condensed_mac.finalize())
    });

    if let (Some((name, progress)), Some(mut rx)) = (progress, progress_rx) {
        while let Some(bytes_delta) = rx.recv().await {
            progress.on_progress(name, crate::core::ProgressDelta::local(bytes_delta));
        }
    }

    handle
        .await
        .map_err(|error| Error::Io(std::io::Error::other(error)))?
}

impl<F: FileSystem> Downloader<F> {
    pub(super) async fn complete_existing_file(
        &self,
        node: &mega::Node,
        target: &ResolvedOutputTarget,
        progress: &Arc<dyn DownloadProgress>,
    ) -> Result<Option<FileStats>> {
        self.validate_config()?;
        let logical_path = target.logical_path();
        if self.config.force_overwrite
            || self
                .fs
                .file_size(target.direct_path())
                .await
                .is_none_or(|size| size != node.size())
        {
            return Ok(None);
        }
        match self.verify_completed_file_target(node, target, None).await {
            Ok(verified) => {
                let stats = FileStats {
                    size: verified.bytes,
                    network_bytes: 0,
                    reused_bytes: 0,
                    elapsed: std::time::Duration::ZERO,
                    average_speed: 0,
                    peak_speed: 0,
                    ramp_up_time: None,
                };
                progress.on_file_complete(logical_path, &stats);
                Ok(Some(stats))
            }
            Err(error) => {
                log::warn!(
                    "Existing completed file {logical_path} failed verification; keeping it and redownloading: {error}"
                );
                Ok(None)
            }
        }
    }

    /// Verifies the completed destination file against the remote node MAC.
    ///
    /// # Errors
    ///
    /// Returns an error when the file is missing, has the wrong size, or its
    /// computed MEGA condensed MAC does not match the node.
    pub async fn verify_completed_file(
        &self,
        node: &mega::Node,
        path: &str,
    ) -> Result<CompletedFileVerify> {
        self.verify_completed_file_with_progress(node, path, None)
            .await
    }

    /// Verifies a completed file and reports progress for bytes read.
    ///
    /// # Errors
    ///
    /// Returns an error when the file is missing, has the wrong size, or its
    /// computed MEGA condensed MAC does not match the node.
    pub async fn verify_completed_file_with_progress(
        &self,
        node: &mega::Node,
        path: &str,
        progress: Option<&dyn DownloadProgress>,
    ) -> Result<CompletedFileVerify> {
        self.validate_config()?;
        let target = self.resolve_output_target(path)?;
        self.verify_completed_file_target(node, &target, progress)
            .await
    }

    async fn verify_completed_file_target(
        &self,
        node: &mega::Node,
        target: &ResolvedOutputTarget,
        progress: Option<&dyn DownloadProgress>,
    ) -> Result<CompletedFileVerify> {
        let logical_path = target.logical_path();
        let final_path = target.direct_path();
        let size = self.fs.file_size(final_path).await.ok_or_else(|| {
            let mut message =
                String::with_capacity("Completed file is missing: ".len() + logical_path.len());
            message.push_str("Completed file is missing: ");
            message.push_str(logical_path);
            Error::Download(message)
        })?;
        if size != node.size() {
            let mut message = String::with_capacity(
                "Completed file size mismatch for : local= remote=".len() + logical_path.len() + 40,
            );
            let _ = write!(
                message,
                "Completed file size mismatch for {logical_path}: local={size} remote={}",
                node.size()
            );
            return Err(Error::Download(message));
        }

        let aes_iv = node.aes_iv().ok_or(mega::Error::MissingNodeAesIv)?;
        let expected_mac = *node
            .condensed_mac()
            .ok_or(mega::Error::MissingCondensedMac)?;
        let actual_mac = self
            .compute_completed_file_mac(
                final_path,
                node,
                *aes_iv,
                progress.map(|p| (logical_path, p)),
            )
            .await?;
        if actual_mac != expected_mac {
            return Err(Error::Mega(mega::Error::CondensedMacMismatch));
        }

        Ok(CompletedFileVerify { bytes: size })
    }

    async fn compute_completed_file_mac(
        &self,
        final_path: &Path,
        node: &mega::Node,
        aes_iv: [u8; 8],
        progress: Option<(&str, &dyn DownloadProgress)>,
    ) -> Result<[u8; 8]> {
        compute_completed_file_mac_from_file(
            final_path,
            node.size(),
            node.aes_key(),
            &aes_iv,
            progress,
        )
        .await
    }
}

#[cfg(test)]
mod tests;
