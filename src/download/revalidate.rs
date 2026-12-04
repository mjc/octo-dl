use tokio_util::sync::CancellationToken;

use crate::core::ProgressDelta;
use crate::error::{Error, Result};
use crate::fs::FileSystem;

use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::path::ResolvedOutputTarget;
use super::resume_validation::{
    CURRENT_RESUME_SIDECAR_VERSION, ResumeValidation, SidecarValidationInput,
    TrustedResumeChunkCandidate, mark_sidecar_source_if_trusted, resume_fingerprint_is_complete,
    resume_fingerprint_matches, trust_resume_candidate,
};
use super::revalidate_part::revalidate_candidates_from_part;
use super::sidecar_store::load_sidecar;

impl<F: FileSystem> Downloader<F> {
    #[expect(
        clippy::too_many_arguments,
        reason = "Resume validation needs the file, target, integrity, progress, and cancellation inputs together"
    )]
    pub(super) async fn revalidate_resume_chunks(
        &self,
        node: &mega::Node,
        boundaries: &[mega::MegaChunk],
        target: &ResolvedOutputTarget,
        part_file: Option<&tokio::fs::File>,
        expected_condensed_mac: [u8; 8],
        progress: Option<(&str, &dyn DownloadProgress)>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ResumeValidation> {
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let Some(sidecar) = load_sidecar(target.sidecar_path()).await else {
            return Ok(ResumeValidation::empty(boundaries.len()));
        };
        let aes_iv = node.aes_iv().ok_or(mega::Error::MissingNodeAesIv)?;

        Box::pin(self.revalidate_sidecar_chunks(
            SidecarValidationInput {
                boundaries,
                part_path: target.part_path(),
                part_file,
                sidecar: &sidecar,
                file_size: node.size(),
                expected_condensed_mac,
                aes_key: node.aes_key(),
                aes_iv,
                progress,
            },
            cancellation_token,
        ))
        .await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "The validation loop keeps each sidecar trust and cancellation check in one ordered pass"
    )]
    pub(super) async fn revalidate_sidecar_chunks(
        &self,
        input: SidecarValidationInput<'_>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ResumeValidation> {
        let mut validation = ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(input.boundaries.len())
        };

        if input.sidecar.version != CURRENT_RESUME_SIDECAR_VERSION
            || input.sidecar.file_size != input.file_size
            || input.sidecar.expected_condensed_mac != input.expected_condensed_mac
        {
            log::debug!(
                "Resume sidecar rejected for {}: metadata mismatch version={} file_size={} expected_file_size={}",
                input.part_path.display(),
                input.sidecar.version,
                input.sidecar.file_size,
                input.file_size
            );
            return Ok(validation);
        }

        let part_size = match input.part_file {
            Some(file) => file.metadata().await.map_or(0, |metadata| metadata.len()),
            None => self.fs.file_size(input.part_path).await.unwrap_or(0),
        };
        let mut candidates = Vec::with_capacity(input.sidecar.verified_chunks.len());

        for record in &input.sidecar.verified_chunks {
            let Ok(index) = usize::try_from(record.index) else {
                continue;
            };
            let Some(boundary) = input.boundaries.get(index).copied() else {
                continue;
            };
            if boundary.offset.saturating_add(boundary.length) > part_size {
                continue;
            }
            candidates.push(TrustedResumeChunkCandidate {
                index,
                length: boundary.length,
                expected_mac: record.mac,
            });
        }

        log::debug!(
            "Resume sidecar loaded for {}: records={} candidates={} part_size={} file_size={} fingerprint_present={}",
            input.part_path.display(),
            input.sidecar.verified_chunks.len(),
            candidates.len(),
            part_size,
            input.file_size,
            input.sidecar.part_fingerprint.is_some()
        );

        let mut seen_candidate_indexes = vec![false; input.boundaries.len()];
        let trusted_candidate_bytes = candidates
            .iter()
            .filter_map(|candidate| {
                let seen = seen_candidate_indexes.get_mut(candidate.index)?;
                if *seen {
                    return None;
                }
                *seen = true;
                Some(candidate.length)
            })
            .sum::<u64>();
        let part_fingerprint = input.sidecar.part_fingerprint;
        let Some(expected_fingerprint) =
            part_fingerprint.filter(|fingerprint| resume_fingerprint_is_complete(*fingerprint))
        else {
            log::debug!(
                "Resume sidecar for {} has no complete part fingerprint; falling back to disk revalidation",
                input.part_path.display()
            );
            return self
                .revalidate_candidates_from_part(
                    input,
                    candidates,
                    trusted_candidate_bytes,
                    None,
                    cancellation_token,
                )
                .await;
        };
        let actual_fingerprint = match input.part_file {
            Some(file) => self.fs.fingerprint_open_file(file).await,
            None => self.fs.file_fingerprint(input.part_path).await,
        };
        let Some(actual_fingerprint) = actual_fingerprint else {
            log::debug!(
                "Resume sidecar for {} could not fingerprint part file; falling back to disk revalidation",
                input.part_path.display()
            );
            return self
                .revalidate_candidates_from_part(
                    input,
                    candidates,
                    trusted_candidate_bytes,
                    expected_fingerprint.allocated_bytes,
                    cancellation_token,
                )
                .await;
        };
        let fingerprint_matches =
            resume_fingerprint_matches(expected_fingerprint, actual_fingerprint);
        if !fingerprint_matches {
            log::debug!(
                "Resume sidecar for {} has stale part fingerprint; falling back to disk revalidation: expected={expected_fingerprint:?} actual={actual_fingerprint:?}",
                input.part_path.display()
            );
        }

        if fingerprint_matches {
            for candidate in candidates {
                trust_resume_candidate(&mut validation, candidate);
            }
            if validation.trusted_bytes > 0
                && let Some((name, progress)) = input.progress
            {
                progress.on_progress(
                    name,
                    ProgressDelta {
                        total_bytes_delta: validation.trusted_bytes,
                        network_bytes_delta: 0,
                    },
                );
            }
            log::debug!(
                "Resume sidecar fast-trusted for {}: chunks={} bytes={}",
                input.part_path.display(),
                validation.trusted_count,
                validation.trusted_bytes
            );
        } else {
            validation = self
                .revalidate_candidates_from_part(
                    input,
                    candidates,
                    trusted_candidate_bytes,
                    expected_fingerprint.allocated_bytes,
                    cancellation_token,
                )
                .await?;
        }
        mark_sidecar_source_if_trusted(&mut validation);
        Ok(validation)
    }

    pub(super) async fn revalidate_candidates_from_part(
        &self,
        input: SidecarValidationInput<'_>,
        candidates: Vec<TrustedResumeChunkCandidate>,
        trusted_candidate_bytes: u64,
        allocated_bytes: Option<u64>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ResumeValidation> {
        revalidate_candidates_from_part(
            &self.fs,
            input,
            candidates,
            trusted_candidate_bytes,
            allocated_bytes,
            cancellation_token,
        )
        .await
    }
}

#[cfg(test)]
mod tests;
