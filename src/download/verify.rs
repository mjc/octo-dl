use std::fmt::Write as _;
use std::io::{Read, Seek};
use std::path::Path;
use std::sync::Arc;

use tokio_util::compat::TokioAsyncReadCompatExt;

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
    let (condensed_mac, progress_deltas) =
        tokio::task::spawn_blocking(move || -> Result<([u8; 8], Vec<u64>)> {
            let mut condensed_mac = mega::MegaCondensedMac::new(&aes_key);
            let mut file = std::fs::File::open(&final_path)?;
            let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
            let mut progress_deltas = Vec::new();
            for boundary in mega::mega_chunk_boundaries_iter(file_size) {
                let mut mac = mega::MegaChunkMac::new(&aes_key, &aes_iv);
                let mut offset = boundary.offset;
                let end = boundary.offset.saturating_add(boundary.length);
                file.seek(std::io::SeekFrom::Start(boundary.offset))?;
                while offset < end {
                    let read_len = revalidation_buffer_len(end - offset);
                    let read_buffer = &mut buffer[..read_len];
                    file.read_exact(read_buffer)?;
                    mac.update(read_buffer);
                    progress_deltas.push(u64::try_from(read_len).unwrap_or(0));
                    offset = offset.saturating_add(u64::try_from(read_len).unwrap_or(0));
                }
                condensed_mac.update_chunk_mac(&mac.finalize());
            }
            Ok((condensed_mac.finalize(), progress_deltas))
        })
        .await
        .map_err(|error| Error::Io(std::io::Error::other(error)))??;

    if let Some((name, progress)) = progress {
        for bytes_delta in progress_deltas {
            progress.on_progress(
                name,
                crate::core::ProgressDelta {
                    total_bytes_delta: bytes_delta,
                    network_bytes_delta: 0,
                },
            );
        }
    }

    Ok(condensed_mac)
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
