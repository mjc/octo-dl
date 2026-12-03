use std::time::Instant;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::fs::FileSystem;

use super::resume_validation::{
    ResumeValidation, SidecarValidationInput, TrustedResumeChunkCandidate,
    mark_sidecar_source_if_trusted, should_emit_resume_validation_progress, trust_resume_candidate,
};
use super::revalidation_buffer::{REVALIDATION_BUFFER_BYTES, revalidation_buffer_len};

enum RevalidationProgressEvent {
    Chunk(u64),
    Summary {
        checked_bytes: u64,
        total_bytes: u64,
    },
}

#[cfg(unix)]
fn read_exact_at_std_file(
    file: &std::fs::File,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(not(unix))]
fn read_exact_at_std_file(
    file: &mut std::fs::File,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    use std::io::{Read, Seek};

    file.seek(std::io::SeekFrom::Start(offset))?;
    file.read_exact(buf)
}

struct BlockingRevalidationTask {
    file: std::fs::File,
    boundaries: Vec<mega::MegaChunk>,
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
        #[cfg(not(unix))]
        mut file,
        #[cfg(unix)]
        file,
        boundaries,
        aes_key,
        aes_iv,
        candidates,
        trusted_candidate_bytes,
        mut validation,
        cancellation_token,
        progress_tx,
    } = task;
    let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
    let mut revalidated = 0usize;
    let mut rejected = 0usize;
    let mut checked_bytes = 0_u64;
    let mut last_progress_report = Instant::now();

    for candidate in candidates {
        if cancellation_token
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(Error::Cancelled);
        }
        if validation
            .trusted_chunks
            .get(candidate.index)
            .is_some_and(Option::is_some)
        {
            continue;
        }

        let trusted = match boundaries.get(candidate.index) {
            None => false,
            Some(boundary) => {
                let mut mac = mega::MegaChunkMac::new(&aes_key, &aes_iv);
                let mut offset = boundary.offset;
                let end = boundary.offset.saturating_add(boundary.length);
                let mut read_ok = true;

                while offset < end {
                    if cancellation_token
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(Error::Cancelled);
                    }
                    let read_len = revalidation_buffer_len(end - offset);
                    let read_buffer = &mut buffer[..read_len];
                    #[cfg(unix)]
                    let read_result = read_exact_at_std_file(&file, offset, read_buffer);
                    #[cfg(not(unix))]
                    let read_result = read_exact_at_std_file(&mut file, offset, read_buffer);
                    if read_result.is_err() {
                        read_ok = false;
                        break;
                    }
                    mac.update(read_buffer);
                    let read_len_u64 = u64::try_from(read_len).unwrap_or(0);
                    if let Some(tx) = progress_tx.as_ref()
                        && tx
                            .blocking_send(RevalidationProgressEvent::Chunk(read_len_u64))
                            .is_err()
                    {
                        return Err(Error::Cancelled);
                    }
                    offset = offset.saturating_add(read_len_u64);
                }

                read_ok && mac.finalize() == candidate.expected_mac
            }
        };

        if trusted {
            revalidated = revalidated.saturating_add(1);
            trust_resume_candidate(&mut validation, candidate);
        } else {
            rejected = rejected.saturating_add(1);
        }

        checked_bytes = checked_bytes.saturating_add(candidate.length);
        let now = Instant::now();
        if let Some(tx) = progress_tx.as_ref()
            && trusted_candidate_bytes > 0
            && should_emit_resume_validation_progress(last_progress_report, now)
        {
            if tx
                .blocking_send(RevalidationProgressEvent::Summary {
                    checked_bytes: checked_bytes.min(trusted_candidate_bytes),
                    total_bytes: trusted_candidate_bytes,
                })
                .is_err()
            {
                return Err(Error::Cancelled);
            }
            last_progress_report = now;
        }
    }

    Ok((validation, revalidated, rejected))
}

async fn revalidate_candidates_from_open_file(
    part_file: &tokio::fs::File,
    input: &SidecarValidationInput<'_>,
    candidates: Vec<TrustedResumeChunkCandidate>,
    trusted_candidate_bytes: u64,
    validation: ResumeValidation,
    cancellation_token: Option<&CancellationToken>,
) -> Result<(ResumeValidation, usize, usize)> {
    let std_file = part_file.try_clone().await?.into_std().await;
    let (progress_tx, mut progress_rx) = input
        .progress
        .map(|_| mpsc::channel::<RevalidationProgressEvent>(256))
        .unzip();
    let task = BlockingRevalidationTask {
        file: std_file,
        boundaries: input.boundaries.to_vec(),
        aes_key: *input.aes_key,
        aes_iv: *input.aes_iv,
        candidates,
        trusted_candidate_bytes,
        validation,
        cancellation_token: cancellation_token.cloned(),
        progress_tx,
    };

    let blocking_handle = tokio::task::spawn_blocking(move || revalidate_candidates_blocking(task));

    if let Some(ref mut rx) = progress_rx {
        while let Some(event) = rx.recv().await {
            if let Some((name, progress)) = input.progress {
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

    blocking_handle
        .await
        .map_err(|error| Error::Io(std::io::Error::other(error)))?
}

pub(super) async fn revalidate_candidate_from_part<F: FileSystem>(
    fs: &F,
    input: &SidecarValidationInput<'_>,
    candidate: TrustedResumeChunkCandidate,
    buffer: &mut [u8],
    cancellation_token: Option<&CancellationToken>,
) -> Result<bool> {
    if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    let Some(boundary) = input.boundaries.get(candidate.index) else {
        return Ok(false);
    };
    let mut mac = mega::MegaChunkMac::new(input.aes_key, input.aes_iv);
    let mut offset = boundary.offset;
    let end = boundary.offset.saturating_add(boundary.length);

    while offset < end {
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        let read_len = revalidation_buffer_len(end - offset);
        let read_buffer = &mut buffer[..read_len];
        let read_result = match input.part_file {
            Some(file) => fs.read_exact_at_open_file(file, offset, read_buffer).await,
            None => fs.read_exact_at(input.part_path, offset, read_buffer).await,
        };
        if read_result.is_err() {
            return Ok(false);
        }
        mac.update(read_buffer);
        if let Some((name, progress)) = input.progress {
            progress.on_resume_validation_chunk(name, u64::try_from(read_len).unwrap_or(0));
        }
        offset = offset.saturating_add(u64::try_from(read_len).unwrap_or(0));
        tokio::task::yield_now().await;
    }

    Ok(mac.finalize() == candidate.expected_mac)
}

async fn revalidate_candidates_via_fs<F: FileSystem>(
    fs: &F,
    input: &SidecarValidationInput<'_>,
    candidates: Vec<TrustedResumeChunkCandidate>,
    trusted_candidate_bytes: u64,
    mut validation: ResumeValidation,
    cancellation_token: Option<&CancellationToken>,
) -> Result<(ResumeValidation, usize, usize)> {
    let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];
    let mut revalidated = 0usize;
    let mut rejected = 0usize;
    let mut checked_bytes = 0_u64;
    let mut last_progress_report = Instant::now();
    for candidate in candidates {
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(Error::Cancelled);
        }
        if validation
            .trusted_chunks
            .get(candidate.index)
            .is_some_and(Option::is_some)
        {
            continue;
        }
        if revalidate_candidate_from_part(fs, input, candidate, &mut buffer, cancellation_token)
            .await?
        {
            revalidated = revalidated.saturating_add(1);
            trust_resume_candidate(&mut validation, candidate);
        } else {
            rejected = rejected.saturating_add(1);
        }
        checked_bytes = checked_bytes.saturating_add(candidate.length);
        let now = Instant::now();
        if let Some((name, progress)) = input.progress
            && trusted_candidate_bytes > 0
            && should_emit_resume_validation_progress(last_progress_report, now)
        {
            progress.on_resume_validation_progress(
                name,
                checked_bytes.min(trusted_candidate_bytes),
                trusted_candidate_bytes,
            );
            last_progress_report = now;
        }
    }

    Ok((validation, revalidated, rejected))
}

pub(super) async fn revalidate_candidates_from_part<F: FileSystem>(
    fs: &F,
    input: SidecarValidationInput<'_>,
    candidates: Vec<TrustedResumeChunkCandidate>,
    trusted_candidate_bytes: u64,
    allocated_bytes: Option<u64>,
    cancellation_token: Option<&CancellationToken>,
) -> Result<ResumeValidation> {
    let validation = ResumeValidation {
        sidecar_loaded: true,
        ..ResumeValidation::empty(input.boundaries.len())
    };
    if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(Error::Cancelled);
    }
    if candidates.is_empty() {
        return Ok(validation);
    }
    if let Some((name, progress)) = input.progress {
        progress.on_resume_validation_start(name);
    }
    log::debug!(
        "Resume sidecar for {} needs disk revalidation: candidate_bytes={} allocated_bytes={allocated_bytes:?}",
        input.part_path.display(),
        trusted_candidate_bytes
    );

    let (mut validation, revalidated, rejected) = match input.part_file {
        Some(part_file) => {
            revalidate_candidates_from_open_file(
                part_file,
                &input,
                candidates,
                trusted_candidate_bytes,
                validation,
                cancellation_token,
            )
            .await?
        }
        None => {
            revalidate_candidates_via_fs(
                fs,
                &input,
                candidates,
                trusted_candidate_bytes,
                validation,
                cancellation_token,
            )
            .await?
        }
    };

    log::debug!(
        "Resume sidecar disk revalidation finished for {}: trusted={} rejected={} bytes={}",
        input.part_path.display(),
        revalidated,
        rejected,
        validation.trusted_bytes
    );

    mark_sidecar_source_if_trusted(&mut validation);
    Ok(validation)
}

#[cfg(test)]
mod tests;
