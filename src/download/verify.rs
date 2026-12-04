use std::path::Path;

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

impl From<ChunkMacError> for Error {
    fn from(error: ChunkMacError) -> Self {
        match error {
            ChunkMacError::Cancelled => Self::Cancelled,
            ChunkMacError::Io(io_error) => Self::Io(io_error),
        }
    }
}

pub(super) fn read_exact_at_std_file(
    file: &std::fs::File,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek};

        let mut file = file;
        file.seek(std::io::SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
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
    let (progress_tx, progress_rx) = progress
        .map(|_| tokio::sync::mpsc::channel::<u64>(256))
        .unzip();
    let handle = tokio::task::spawn_blocking(move || -> Result<[u8; 8]> {
        let mut condensed_mac = mega::MegaCondensedMac::new(&aes_key);
        let file = std::fs::File::open(&final_path)?;
        let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
        for boundary in mega::mega_chunk_boundaries_iter(file_size) {
            let chunk_mac = compute_chunk_mac_blocking(
                boundary,
                &aes_key,
                aes_iv,
                &mut buffer,
                None,
                |offset, read_buffer| read_exact_at_std_file(&file, offset, read_buffer),
                |read_len| {
                    if let Some(tx) = progress_tx.as_ref() {
                        let _ = tx.blocking_send(read_len);
                    }
                    Ok(())
                },
            )?;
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
        target: &ResolvedOutputTarget<'_>,
        progress: &dyn DownloadProgress,
    ) -> Option<FileStats> {
        if self.config.force_overwrite
            || self
                .fs
                .file_size(target.direct_path())
                .await
                .is_none_or(|size| size != node.size())
        {
            return None;
        }
        Self::verify_existing_complete_target(node, target, progress).await
    }

    pub(super) async fn verify_existing_complete_target(
        node: &mega::Node,
        target: &ResolvedOutputTarget<'_>,
        progress: &dyn DownloadProgress,
    ) -> Option<FileStats> {
        let logical_path = target.logical_path();
        match Self::verify_completed_file_mac(node, target, None).await {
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
                Some(stats)
            }
            Err(error) => {
                log::warn!(
                    "Existing completed file {logical_path} failed verification; keeping it and redownloading: {error}"
                );
                None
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
        target: &ResolvedOutputTarget<'_>,
        progress: Option<&dyn DownloadProgress>,
    ) -> Result<CompletedFileVerify> {
        let logical_path = target.logical_path();
        let size = self
            .fs
            .file_size(target.direct_path())
            .await
            .ok_or_else(|| Error::Download(format!("Completed file is missing: {logical_path}")))?;
        if size != node.size() {
            return Err(Error::Download(format!(
                "Completed file size mismatch for {logical_path}: local={size} remote={}",
                node.size()
            )));
        }
        Self::verify_completed_file_mac(node, target, progress).await
    }

    async fn verify_completed_file_mac(
        node: &mega::Node,
        target: &ResolvedOutputTarget<'_>,
        progress: Option<&dyn DownloadProgress>,
    ) -> Result<CompletedFileVerify> {
        let logical_path = target.logical_path();
        let aes_iv = node.aes_iv().ok_or(mega::Error::MissingNodeAesIv)?;
        let expected = expected_mac(node)?;
        let actual_mac = compute_completed_file_mac_from_file(
            target.direct_path(),
            node.size(),
            node.aes_key(),
            aes_iv,
            progress.map(|p| (logical_path, p)),
        )
        .await?;
        if actual_mac != expected {
            return Err(Error::Mega(mega::Error::CondensedMacMismatch));
        }

        Ok(CompletedFileVerify { bytes: node.size() })
    }
}

#[cfg(test)]
mod tests;
