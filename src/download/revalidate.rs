use std::path::Path;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::core::ProgressDelta;
use crate::error::{Error, Result};
use crate::fs::{FileFingerprint, FileSystem};

use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::path::ResolvedOutputTarget;
use super::sidecar::{
    CURRENT_RESUME_SIDECAR_VERSION, ResumeSidecar, VerifiedChunks, load_sidecar,
    save_sidecar_atomic,
};
use super::verify::{
    ChunkMacError, REVALIDATION_BUFFER_BYTES, compute_chunk_mac_blocking, expected_mac,
    read_exact_at_std_file,
};

/// Result of manually checking resumable state without starting a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeReverify {
    NoSidecar,
    Verified { chunks: usize, bytes: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FastTrustProgress {
    Emit,
    Suppress,
}

#[must_use]
#[cfg(any(feature = "cli", test))]
pub fn resume_validation_percent(checked_bytes: u64, total_bytes: u64) -> u64 {
    if total_bytes == 0 {
        return 0;
    }
    u64::try_from((u128::from(checked_bytes.min(total_bytes)) * 100) / u128::from(total_bytes))
        .unwrap_or(100)
}

#[derive(Debug)]
pub(super) struct ResumeValidation {
    pub(super) trusted_chunks: Vec<Option<[u8; 16]>>,
    pub(super) trusted_count: usize,
    pub(super) trusted_bytes: u64,
    pub(super) sidecar_loaded: bool,
}

impl ResumeValidation {
    pub(super) fn empty(chunk_count: usize) -> Self {
        Self {
            trusted_chunks: vec![None; chunk_count],
            trusted_count: 0,
            trusted_bytes: 0,
            sidecar_loaded: false,
        }
    }

    fn trust_candidate(&mut self, candidate: TrustedResumeChunkCandidate) -> bool {
        let Some(chunk) = self.trusted_chunks.get_mut(candidate.index) else {
            return false;
        };
        if chunk.is_some() {
            return false;
        }
        *chunk = Some(candidate.expected_mac);
        self.trusted_count = self.trusted_count.saturating_add(1);
        self.trusted_bytes = self.trusted_bytes.saturating_add(candidate.boundary.length);
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct TrustedResumeChunkCandidate {
    index: usize,
    boundary: mega::MegaChunk,
    expected_mac: [u8; 16],
}

fn should_emit_resume_validation_progress(last_report_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_report_at) >= Duration::from_secs(30)
}

fn resume_fingerprint_matches(expected: FileFingerprint, actual: FileFingerprint) -> bool {
    expected.len == actual.len
        && (expected.modified_ns == 0 || expected.modified_ns == actual.modified_ns)
        // Older or non-Unix captures may not have stable device/inode
        // identifiers, so only enforce them when the sidecar recorded them.
        // Intentionally ignore `allocated_bytes` (`st_blocks`): copy-on-write
        // filesystems with transparent compression (such as ZFS with lz4) and
        // delayed-allocation extents update `st_blocks` asynchronously after
        // writes and `fdatasync()`, which would falsely force disk revalidation.
        && expected.dev.is_none_or(|dev| actual.dev == Some(dev))
        && expected.ino.is_none_or(|ino| actual.ino == Some(ino))
}

const fn resume_fingerprint_is_complete(fingerprint: FileFingerprint) -> bool {
    fingerprint.modified_ns > 0 && fingerprint.dev.is_some() && fingerprint.ino.is_some()
}

enum RevalidationProgressEvent {
    Chunk(u64),
    Summary {
        checked_bytes: u64,
        total_bytes: u64,
    },
}

struct RevalidationAccumulator {
    validation: ResumeValidation,
    revalidated: usize,
    rejected: usize,
    checked_bytes: u64,
    last_progress_report: Instant,
}

impl RevalidationAccumulator {
    fn new(validation: ResumeValidation) -> Self {
        Self {
            validation,
            revalidated: 0,
            rejected: 0,
            checked_bytes: 0,
            last_progress_report: Instant::now(),
        }
    }

    fn candidate_is_trusted(&self, candidate: &TrustedResumeChunkCandidate) -> bool {
        self.validation
            .trusted_chunks
            .get(candidate.index)
            .is_some_and(Option::is_some)
    }

    fn record(&mut self, candidate: TrustedResumeChunkCandidate, trusted: bool) {
        if trusted {
            self.revalidated = self.revalidated.saturating_add(1);
            self.validation.trust_candidate(candidate);
        } else {
            self.rejected = self.rejected.saturating_add(1);
        }
        self.checked_bytes = self.checked_bytes.saturating_add(candidate.boundary.length);
    }

    fn take_progress(&mut self, total_bytes: u64, now: Instant) -> Option<(u64, u64)> {
        if total_bytes == 0
            || !should_emit_resume_validation_progress(self.last_progress_report, now)
        {
            return None;
        }
        self.last_progress_report = now;
        Some((self.checked_bytes.min(total_bytes), total_bytes))
    }

    fn into_parts(self) -> (ResumeValidation, usize, usize) {
        (self.validation, self.revalidated, self.rejected)
    }
}

struct BlockingRevalidationTask {
    file: std::fs::File,
    aes_key: [u8; 16],
    aes_iv: [u8; 8],
    candidates: Vec<TrustedResumeChunkCandidate>,
    trusted_candidate_bytes: u64,
    validation: ResumeValidation,
    cancellation_token: Option<CancellationToken>,
    progress_tx: Option<mpsc::Sender<RevalidationProgressEvent>>,
}

fn revalidate_candidates_blocking(
    task: BlockingRevalidationTask,
) -> Result<(ResumeValidation, usize, usize)> {
    let BlockingRevalidationTask {
        file,
        aes_key,
        aes_iv,
        candidates,
        trusted_candidate_bytes,
        validation,
        cancellation_token,
        progress_tx,
    } = task;
    let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
    let mut accumulator = RevalidationAccumulator::new(validation);

    for candidate in candidates {
        if cancellation_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(Error::Cancelled);
        }
        if accumulator.candidate_is_trusted(&candidate) {
            continue;
        }

        let trusted = match compute_chunk_mac_blocking(
            candidate.boundary,
            &aes_key,
            aes_iv,
            &mut buffer,
            cancellation_token.as_ref(),
            |offset, read_buffer| read_exact_at_std_file(&file, offset, read_buffer),
            |read_len_u64| {
                if let Some(tx) = progress_tx.as_ref()
                    && tx
                        .blocking_send(RevalidationProgressEvent::Chunk(read_len_u64))
                        .is_err()
                {
                    return Err(ChunkMacError::Cancelled);
                }
                Ok(())
            },
        ) {
            Ok(digest) => digest == candidate.expected_mac,
            Err(ChunkMacError::Cancelled) => return Err(Error::Cancelled),
            Err(ChunkMacError::Io(_)) => false,
        };

        accumulator.record(candidate, trusted);
        let now = Instant::now();
        if let Some(tx) = progress_tx.as_ref()
            && let Some((checked_bytes, total_bytes)) =
                accumulator.take_progress(trusted_candidate_bytes, now)
            && tx
                .blocking_send(RevalidationProgressEvent::Summary {
                    checked_bytes,
                    total_bytes,
                })
                .is_err()
        {
            return Err(Error::Cancelled);
        }
    }

    Ok(accumulator.into_parts())
}

#[expect(
    clippy::too_many_arguments,
    reason = "Disk revalidation needs the open handle, keys, candidates, progress sink, and cancellation token"
)]
async fn revalidate_candidates_from_open_file(
    part_path: &Path,
    part_file: &tokio::fs::File,
    aes_key: &[u8; 16],
    aes_iv: &[u8; 8],
    candidates: Vec<TrustedResumeChunkCandidate>,
    validation: ResumeValidation,
    trusted_candidate_bytes: u64,
    allocated_bytes: Option<u64>,
    progress: Option<(&str, &dyn DownloadProgress)>,
    cancellation_token: Option<&CancellationToken>,
) -> Result<ResumeValidation> {
    if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    if candidates.is_empty() {
        return Ok(validation);
    }
    if let Some((name, progress)) = progress {
        progress.on_resume_validation_start(name);
    }
    log::debug!(
        "Resume sidecar for {} needs disk revalidation: candidate_bytes={} allocated_bytes={allocated_bytes:?}",
        part_path.display(),
        trusted_candidate_bytes
    );

    let std_file = part_file.try_clone().await?.into_std().await;
    let (progress_tx, mut progress_rx) = progress
        .map(|_| mpsc::channel::<RevalidationProgressEvent>(256))
        .unzip();
    let task = BlockingRevalidationTask {
        file: std_file,
        aes_key: *aes_key,
        aes_iv: *aes_iv,
        candidates,
        trusted_candidate_bytes,
        validation,
        cancellation_token: cancellation_token.cloned(),
        progress_tx,
    };

    let blocking_handle = tokio::task::spawn_blocking(move || revalidate_candidates_blocking(task));

    if let Some(ref mut rx) = progress_rx {
        while let Some(event) = rx.recv().await {
            if let Some((name, progress)) = progress {
                match event {
                    RevalidationProgressEvent::Chunk(bytes) => {
                        progress.on_resume_validation_chunk(name, bytes);
                    }
                    RevalidationProgressEvent::Summary {
                        checked_bytes,
                        total_bytes,
                    } => {
                        progress.on_resume_validation_progress(name, checked_bytes, total_bytes);
                    }
                }
            }
        }
    }

    let (validation, revalidated, rejected) = blocking_handle
        .await
        .map_err(|error| Error::Io(std::io::Error::other(error)))??;

    if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(Error::Cancelled);
    }

    log::debug!(
        "Resume sidecar disk revalidation finished for {}: trusted={} rejected={} bytes={}",
        part_path.display(),
        revalidated,
        rejected,
        validation.trusted_bytes
    );

    Ok(validation)
}

async fn fingerprint_part<F: FileSystem>(
    fs: &F,
    part_path: &Path,
    part_file: Option<&tokio::fs::File>,
) -> Option<FileFingerprint> {
    match part_file {
        Some(file) => fs.fingerprint_open_file(file).await,
        None => fs.file_fingerprint(part_path).await,
    }
}

fn total_candidate_bytes(candidates: &[TrustedResumeChunkCandidate], boundary_count: usize) -> u64 {
    let mut seen_candidate_indexes = vec![false; boundary_count];
    candidates
        .iter()
        .filter_map(|candidate| {
            let seen = seen_candidate_indexes.get_mut(candidate.index)?;
            if *seen {
                return None;
            }
            *seen = true;
            Some(candidate.boundary.length)
        })
        .sum()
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
    let part_fingerprint = fingerprint_part(fs, part_path, part_file).await;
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

impl<F: FileSystem> Downloader<F> {
    #[expect(
        clippy::too_many_arguments,
        reason = "Resume validation needs the file, target, integrity, progress, and cancellation inputs together"
    )]
    pub(super) async fn revalidate_resume_chunks(
        &self,
        node: &mega::Node,
        boundaries: &[mega::MegaChunk],
        target: &ResolvedOutputTarget<'_>,
        part_file: Option<&tokio::fs::File>,
        expected_condensed_mac: [u8; 8],
        progress: Option<(&str, &dyn DownloadProgress)>,
        fast_trust_progress: FastTrustProgress,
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
            boundaries,
            target.part_path(),
            part_file,
            &sidecar,
            node.size(),
            expected_condensed_mac,
            node.aes_key(),
            aes_iv,
            progress,
            fast_trust_progress,
            cancellation_token,
        ))
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "The validation pass keeps sidecar checks, fast-trust, and disk fallback together"
    )]
    async fn revalidate_sidecar_chunks(
        &self,
        boundaries: &[mega::MegaChunk],
        part_path: &Path,
        part_file: Option<&tokio::fs::File>,
        sidecar: &ResumeSidecar,
        file_size: u64,
        expected_condensed_mac: [u8; 8],
        aes_key: &[u8; 16],
        aes_iv: &[u8; 8],
        progress: Option<(&str, &dyn DownloadProgress)>,
        fast_trust_progress: FastTrustProgress,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ResumeValidation> {
        let mut validation = ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        };

        if sidecar.version != CURRENT_RESUME_SIDECAR_VERSION
            || sidecar.file_size != file_size
            || sidecar.expected_condensed_mac != expected_condensed_mac
        {
            log::debug!(
                "Resume sidecar rejected for {}: metadata mismatch version={} file_size={} expected_file_size={}",
                part_path.display(),
                sidecar.version,
                sidecar.file_size,
                file_size
            );
            return Ok(validation);
        }

        let part_size = match part_file {
            Some(file) => file.metadata().await.map_or(0, |metadata| metadata.len()),
            None => self.fs.file_size(part_path).await.unwrap_or(0),
        };
        let mut candidates = Vec::with_capacity(sidecar.verified_chunks.len());

        for record in &sidecar.verified_chunks {
            let Ok(index) = usize::try_from(record.index) else {
                continue;
            };
            let Some(boundary) = boundaries.get(index).copied() else {
                continue;
            };
            if boundary.offset.saturating_add(boundary.length) > part_size {
                continue;
            }
            candidates.push(TrustedResumeChunkCandidate {
                index,
                boundary,
                expected_mac: record.mac,
            });
        }

        log::debug!(
            "Resume sidecar loaded for {}: records={} candidates={} part_size={} file_size={} fingerprint_present={}",
            part_path.display(),
            sidecar.verified_chunks.len(),
            candidates.len(),
            part_size,
            file_size,
            sidecar.part_fingerprint.is_some()
        );

        let expected_fingerprint = sidecar
            .part_fingerprint
            .filter(|fingerprint| resume_fingerprint_is_complete(*fingerprint));
        let fast_trusted = if let Some(expected_fingerprint) = expected_fingerprint {
            match fingerprint_part(&self.fs, part_path, part_file).await {
                Some(actual_fingerprint)
                    if resume_fingerprint_matches(expected_fingerprint, actual_fingerprint) =>
                {
                    true
                }
                Some(actual_fingerprint) => {
                    log::debug!(
                        "Resume sidecar for {} has stale part fingerprint; falling back to disk revalidation: expected={expected_fingerprint:?} actual={actual_fingerprint:?}",
                        part_path.display()
                    );
                    false
                }
                None => {
                    log::debug!(
                        "Resume sidecar for {} could not fingerprint part file; falling back to disk revalidation",
                        part_path.display()
                    );
                    false
                }
            }
        } else {
            log::debug!(
                "Resume sidecar for {} has no complete part fingerprint; falling back to disk revalidation",
                part_path.display()
            );
            false
        };

        if fast_trusted {
            for candidate in candidates {
                validation.trust_candidate(candidate);
            }
            if fast_trust_progress == FastTrustProgress::Emit
                && validation.trusted_bytes > 0
                && let Some((name, progress)) = progress
            {
                progress.on_progress(name, ProgressDelta::local(validation.trusted_bytes));
            }
            log::debug!(
                "Resume sidecar fast-trusted for {}: chunks={} bytes={}",
                part_path.display(),
                validation.trusted_count,
                validation.trusted_bytes
            );
            return Ok(validation);
        }

        let Some(part_file) = part_file else {
            return Ok(validation);
        };

        let trusted_candidate_bytes = total_candidate_bytes(&candidates, boundaries.len());
        revalidate_candidates_from_open_file(
            part_path,
            part_file,
            aes_key,
            aes_iv,
            candidates,
            validation,
            trusted_candidate_bytes,
            expected_fingerprint.and_then(|fingerprint| fingerprint.allocated_bytes),
            progress,
            cancellation_token,
        )
        .await
    }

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
        let target = self.resolve_output_target(path)?;
        self.clear_paused_resume(target.part_path());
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
            FastTrustProgress::Emit,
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

#[cfg(test)]
mod reverify_tests;
#[cfg(test)]
mod tests;
