use std::path::Path;

use crate::error::Result;
use crate::fs::FileSystem;

use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::resume_validation::{CURRENT_RESUME_SIDECAR_VERSION, ResumeReverify, ResumeValidation};
use super::sidecar_store::{ResumeSidecar, VerifiedChunks, save_sidecar_atomic};
use super::verify::expected_mac;

impl<F: FileSystem> Downloader<F> {
    /// Revalidates resumable chunk state for a file without downloading new data.
    ///
    /// # Errors
    ///
    /// Returns an error when the remote node is missing required MAC metadata.
    pub async fn reverify_resume_file(
        &self,
        node: &mega::Node,
        path: &str,
    ) -> Result<ResumeReverify> {
        Box::pin(self.reverify_resume_file_with_progress(node, path, None)).await
    }

    /// Revalidates resumable chunks and reports progress while scanning them.
    ///
    /// # Errors
    ///
    /// Returns an error when configuration, filesystem access, sidecar
    /// persistence, or remote-node MAC metadata is invalid.
    pub async fn reverify_resume_file_with_progress(
        &self,
        node: &mega::Node,
        path: &str,
        progress: Option<&dyn DownloadProgress>,
    ) -> Result<ResumeReverify> {
        self.validate_config()?;
        let target = self.resolve_output_target(path)?;
        let expected_condensed_mac = expected_mac(node)?;
        let boundaries = mega::mega_chunk_boundaries(node.size());
        let part_file = self
            .fs
            .open_existing_part_file_read(target.part_path())
            .await?;
        let validation = Box::pin(self.revalidate_resume_chunks(
            node,
            &boundaries,
            &target,
            part_file.as_ref(),
            expected_condensed_mac,
            progress.map(|progress| (target.logical_path(), progress)),
            None,
        ))
        .await?;
        if validation.sidecar_loaded {
            persist_revalidated_sidecar(
                &self.fs,
                target.sidecar_path(),
                target.part_path(),
                part_file.as_ref(),
                node.size(),
                expected_condensed_mac,
                &validation,
            )
            .await?;
            Ok(ResumeReverify::Verified {
                chunks: validation.trusted_count,
                bytes: validation.trusted_bytes,
            })
        } else {
            Ok(ResumeReverify::NoSidecar)
        }
    }
}

async fn persist_revalidated_sidecar<F: FileSystem>(
    fs: &F,
    sidecar_path: &Path,
    part_path: &Path,
    part_file: Option<&tokio::fs::File>,
    file_size: u64,
    expected_condensed_mac: [u8; 8],
    validation: &ResumeValidation,
) -> Result<()> {
    let part_fingerprint = match part_file {
        Some(file) => fs.fingerprint_open_file(file).await,
        None => fs.file_fingerprint(part_path).await,
    };
    let snapshot = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac,
        verified_chunks: VerifiedChunks::from_chunk_macs(&validation.trusted_chunks),
        part_fingerprint,
    };
    save_sidecar_atomic(sidecar_path, &snapshot).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
