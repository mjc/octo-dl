use std::path::Path;
use std::sync::atomic::Ordering;

use tokio_util::sync::CancellationToken;

use crate::error::Error;
use crate::{DownloadProgress, TokioFileSystem};

use super::super::resume_validation::{ResumeReuseSource, TrustedResumeChunkCandidate};
use super::super::test_support::*;
use super::*;

#[tokio::test]
async fn revalidate_candidate_from_part_reads_through_filesystem_trait() {
    let fs = MockFileSystem::new();
    let part_path = Path::new("virtual.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    fs.add_bytes(part_path, data.clone());
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, &first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, mac);
    let input = sidecar_validation_input(&boundaries, part_path, &sidecar, None);
    let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];

    let trusted = revalidate_candidate_from_part(
        &fs,
        &input,
        TrustedResumeChunkCandidate {
            index: usize_from_u32(first.index),
            length: first.length,
            expected_mac: mac,
        },
        &mut buffer,
        None,
    )
    .await
    .unwrap();

    assert!(trusted);
}

#[tokio::test]
async fn revalidate_candidate_from_part_returns_false_when_filesystem_short_reads() {
    let fs = MockFileSystem::new();
    let part_path = Path::new("virtual.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size / 2));
    fs.add_bytes(part_path, data.clone());
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, [4_u8; 16]);
    let input = sidecar_validation_input(&boundaries, part_path, &sidecar, None);
    let mut buffer = vec![0; REVALIDATION_BUFFER_BYTES];

    let trusted = revalidate_candidate_from_part(
        &fs,
        &input,
        TrustedResumeChunkCandidate {
            index: usize_from_u32(first.index),
            length: first.length,
            expected_mac: [4_u8; 16],
        },
        &mut buffer,
        None,
    )
    .await
    .unwrap();

    assert!(!trusted);
}

#[tokio::test]
async fn revalidate_candidates_from_part_reports_start_and_trusts_matches() {
    let fs = MockFileSystem::new();
    let part_path = Path::new("virtual.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    fs.add_bytes(part_path, data.clone());
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, &first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, mac);
    let progress = RecordingProgress::default();

    let candidates = vec![TrustedResumeChunkCandidate {
        index: usize_from_u32(first.index),
        length: first.length,
        expected_mac: mac,
    }];
    let validation = revalidate_candidates_from_part(
        &fs,
        sidecar_validation_input(
            &boundaries,
            part_path,
            &sidecar,
            Some(("virtual.part", &progress)),
        ),
        candidates,
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        first.length,
        Some(first.length),
        None,
    )
    .await
    .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.source, Some(ResumeReuseSource::Sidecar));
    assert_eq!(progress.validation_starts.load(Ordering::SeqCst), 1);
    assert_eq!(progress.total.load(Ordering::SeqCst), first.length);
    assert_eq!(progress.network.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn revalidate_candidates_from_part_honors_pre_cancelled_token() {
    let fs = MockFileSystem::new();
    let part_path = Path::new("virtual.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    fs.add_bytes(part_path, data.clone());
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, &first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, mac);
    let token = CancellationToken::new();
    token.cancel();

    let error = revalidate_candidates_from_part(
        &fs,
        sidecar_validation_input(&boundaries, part_path, &sidecar, None),
        vec![TrustedResumeChunkCandidate {
            index: usize_from_u32(first.index),
            length: first.length,
            expected_mac: mac,
        }],
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        first.length,
        Some(first.length),
        Some(&token),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, Error::Cancelled));
}

#[tokio::test]
async fn revalidate_candidates_from_part_ignores_out_of_range_candidate_indexes() {
    let fs = MockFileSystem::new();
    let part_path = Path::new("virtual.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    fs.add_bytes(part_path, data.clone());
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, &first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, mac);

    let validation = revalidate_candidates_from_part(
        &fs,
        sidecar_validation_input(&boundaries, part_path, &sidecar, None),
        vec![TrustedResumeChunkCandidate {
            index: boundaries.len(),
            length: first.length,
            expected_mac: mac,
        }],
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        first.length,
        Some(first.length),
        None,
    )
    .await
    .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert_eq!(validation.source, None);
}

#[tokio::test]
async fn revalidate_candidates_from_part_reads_open_file_and_emits_live_progress() {
    let dir = tempfile::tempdir().unwrap();
    let part_path = dir.path().join("open.part");
    let file_size = 300_000_u64;
    let mut data = test_incompressible_plaintext(usize_from_u64(file_size));
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = boundaries[0];
    let second = boundaries[1];
    let first_mac =
        mega::compute_mega_chunk_mac(chunk_data(&data, &first), &TEST_AES_KEY, &TEST_AES_IV);
    let wrong_second_mac = [0xee; 16];
    // Corrupt chunk 1 on disk relative to wrong_second_mac anyway, while keeping chunk 0 valid.
    data[usize_from_u64(second.offset)] ^= 0xff;
    tokio::fs::write(&part_path, &data).await.unwrap();

    let fs = TokioFileSystem::new();
    let open_file = fs.open_part_file_for_resume(&part_path).await.unwrap();
    // Replace the directory entry after opening to verify validation reads from the open FD.
    tokio::fs::remove_file(&part_path).await.unwrap();
    tokio::fs::write(&part_path, vec![0xaa; usize_from_u64(file_size)])
        .await
        .unwrap();

    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], first.index, first_mac);
    let progress = RecordingProgress::default();
    let mut input = sidecar_validation_input(
        &boundaries,
        &part_path,
        &sidecar,
        Some(("open.part", &progress)),
    );
    input.part_file = Some(&open_file);

    let validation = revalidate_candidates_from_part(
        &fs,
        input,
        vec![
            TrustedResumeChunkCandidate {
                index: usize_from_u32(first.index),
                length: first.length,
                expected_mac: first_mac,
            },
            TrustedResumeChunkCandidate {
                index: usize_from_u32(second.index),
                length: second.length,
                expected_mac: wrong_second_mac,
            },
        ],
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        file_size,
        Some(file_size),
        None,
    )
    .await
    .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(first.index)],
        Some(first_mac)
    );
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        None
    );
    assert_eq!(validation.source, Some(ResumeReuseSource::Sidecar));
    assert_eq!(progress.validation_starts.load(Ordering::SeqCst), 1);
    assert_eq!(progress.total.load(Ordering::SeqCst), file_size);
    assert_eq!(progress.network.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn revalidate_candidates_from_part_cancels_mid_open_file_loop() {
    struct CancelOnFirstBlockProgress {
        token: CancellationToken,
        observed_bytes: std::sync::atomic::AtomicU64,
    }

    impl DownloadProgress for CancelOnFirstBlockProgress {
        fn on_resume_validation_chunk(&self, _name: &str, bytes_delta: u64) {
            self.observed_bytes.fetch_add(bytes_delta, Ordering::SeqCst);
            self.token.cancel();
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let part_path = dir.path().join("cancel.part");
    // Ensure at least one chunk spans multiple 128 KiB blocks (second chunk is > 128 KiB).
    let file_size = 524_288_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part_path, &data).await.unwrap();
    let fs = TokioFileSystem::new();
    let open_file = fs.open_part_file_for_resume(&part_path).await.unwrap();

    let boundaries = mega::mega_chunk_boundaries(file_size);
    let candidates = boundaries
        .iter()
        .map(|boundary| TrustedResumeChunkCandidate {
            index: usize_from_u32(boundary.index),
            length: boundary.length,
            expected_mac: mega::compute_mega_chunk_mac(
                chunk_data(&data, boundary),
                &TEST_AES_KEY,
                &TEST_AES_IV,
            ),
        })
        .collect::<Vec<_>>();
    let sidecar = sidecar_for_chunk(file_size, [9_u8; 8], 0, candidates[0].expected_mac);
    let token = CancellationToken::new();
    let progress = CancelOnFirstBlockProgress {
        token: token.clone(),
        observed_bytes: std::sync::atomic::AtomicU64::new(0),
    };
    let mut input = sidecar_validation_input(
        &boundaries,
        &part_path,
        &sidecar,
        Some(("cancel.part", &progress)),
    );
    input.part_file = Some(&open_file);

    let error = revalidate_candidates_from_part(
        &fs,
        input,
        candidates,
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        file_size,
        Some(file_size),
        Some(&token),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, Error::Cancelled));
    let observed = progress.observed_bytes.load(Ordering::SeqCst);
    assert!(observed > 0);
    assert!(observed < file_size);
}
