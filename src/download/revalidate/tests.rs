use std::path::PathBuf;
use std::sync::atomic::Ordering;

use super::super::sidecar::{
    ResumeSidecar, VerifiedChunkRecord, VerifiedChunks, save_sidecar_atomic,
};
use super::super::test_support::*;
use super::super::verify::REVALIDATION_BUFFER_BYTES;
use super::*;
use crate::fs::{FileSystem, TokioFileSystem};

struct TestSidecarInput<'a> {
    boundaries: &'a [mega::MegaChunk],
    part_path: &'a Path,
    sidecar: &'a ResumeSidecar,
    expected_condensed_mac: [u8; 8],
    progress: Option<(&'a str, &'a dyn DownloadProgress)>,
}

fn sidecar_validation_input<'a>(
    boundaries: &'a [mega::MegaChunk],
    part_path: &'a Path,
    sidecar: &'a ResumeSidecar,
    progress: Option<(&'a str, &'a dyn DownloadProgress)>,
) -> TestSidecarInput<'a> {
    sidecar_validation_input_with_expected(
        boundaries,
        part_path,
        sidecar,
        sidecar.expected_condensed_mac,
        progress,
    )
}

fn sidecar_validation_input_with_expected<'a>(
    boundaries: &'a [mega::MegaChunk],
    part_path: &'a Path,
    sidecar: &'a ResumeSidecar,
    expected_condensed_mac: [u8; 8],
    progress: Option<(&'a str, &'a dyn DownloadProgress)>,
) -> TestSidecarInput<'a> {
    TestSidecarInput {
        boundaries,
        part_path,
        sidecar,
        expected_condensed_mac,
        progress,
    }
}

impl<F: FileSystem> Downloader<F> {
    async fn revalidate_sidecar_for_test(
        &self,
        input: TestSidecarInput<'_>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<ResumeValidation> {
        let part_file = tokio::fs::File::open(input.part_path).await.ok();
        self.revalidate_sidecar_chunks(
            input.boundaries,
            input.part_path,
            part_file.as_ref(),
            input.sidecar,
            input.sidecar.file_size,
            input.expected_condensed_mac,
            &TEST_AES_KEY,
            &TEST_AES_IV,
            input.progress,
            FastTrustProgress::Emit,
            cancellation_token,
        )
        .await
    }
}

#[tokio::test]
async fn revalidate_sidecar_without_part_fingerprint_recomputes_from_part() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert!(validation.sidecar_loaded);
    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some(mac));
    assert!(validation.trusted_chunks[1].is_none());
}

#[tokio::test]
async fn revalidate_sidecar_trusts_matching_part_fingerprint_without_reread() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, [4u8; 16]);
    let fingerprint = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some([4u8; 16]));
}

#[tokio::test]
async fn revalidate_sidecar_rejects_incomplete_fingerprint_without_disk_match() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, [4u8; 16]);
    let mut fingerprint = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    fingerprint.dev = None;
    fingerprint.ino = None;
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert_eq!(validation.trusted_chunks[0], None);
}

#[tokio::test]
async fn revalidate_sidecar_recomputes_old_fingerprint_chunk_from_part() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    sidecar.part_fingerprint = TokioFileSystem::new().file_fingerprint(&part).await;
    if let Some(fingerprint) = sidecar.part_fingerprint.as_mut() {
        fingerprint.dev = None;
        fingerprint.ino = None;
    }

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(first.index)],
        Some(mac)
    );
}

#[tokio::test]
async fn revalidate_sidecar_recomputes_chunk_index_at_its_offset() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let mut data = test_incompressible_plaintext(usize_from_u64(file_size));
    data[..32].fill(0);
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    sidecar.part_fingerprint = TokioFileSystem::new().file_fingerprint(&part).await;
    if let Some(fingerprint) = sidecar.part_fingerprint.as_mut() {
        fingerprint.dev = None;
        fingerprint.ino = None;
    }

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, second.length);
    assert_eq!(validation.trusted_chunks[0], None);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        Some(mac)
    );
}

#[tokio::test]
async fn revalidate_sidecar_trusts_matching_fingerprint_even_with_low_allocation_hint() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let second = &boundaries[1];
    let mut sidecar = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac: expected,
        verified_chunks: vec![
            VerifiedChunkRecord {
                index: first.index,
                mac: [4u8; 16],
            },
            VerifiedChunkRecord {
                index: second.index,
                mac: [5u8; 16],
            },
        ]
        .into_iter()
        .collect(),
        part_fingerprint: None,
    };
    let allocated = first.length.saturating_add(second.length).saturating_sub(1);
    let fingerprint = fingerprint_with_allocated_bytes(file_size, Some(allocated));
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 2);
    assert_eq!(validation.trusted_bytes, first.length + second.length);
    assert_eq!(validation.trusted_chunks[0], Some([4u8; 16]));
    assert_eq!(validation.trusted_chunks[1], Some([5u8; 16]));
}

#[tokio::test]
async fn revalidate_sidecar_rejects_multiple_chunks_with_incomplete_fingerprint() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let second = &boundaries[1];
    let mut incomplete = fingerprint_with_allocated_bytes(file_size, Some(1));
    incomplete.dev = None;
    incomplete.ino = None;
    let sidecar = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac: expected,
        verified_chunks: vec![
            VerifiedChunkRecord {
                index: first.index,
                mac: [4u8; 16],
            },
            VerifiedChunkRecord {
                index: second.index,
                mac: [5u8; 16],
            },
        ]
        .into_iter()
        .collect(),
        part_fingerprint: Some(incomplete),
    };
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint_with_allocated_bytes(file_size, Some(1)));

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert_eq!(validation.trusted_chunks[0], None);
    assert_eq!(validation.trusted_chunks[1], None);
}

#[tokio::test]
async fn revalidate_sidecar_rejects_matching_allocation_when_device_changes() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mut actual = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    actual.dev = Some(actual.dev.unwrap_or(0).saturating_add(1));
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, [4u8; 16]);
    sidecar.part_fingerprint = Some(fingerprint_with_allocated_bytes(
        file_size,
        Some(first.length),
    ));
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, actual);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_trusts_matching_fingerprint_with_sufficient_allocation() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, [4u8; 16]);
    let fingerprint = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some([4u8; 16]));
}

#[tokio::test]
async fn revalidate_sidecar_reports_progress_for_fast_trusted_bytes() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, [4u8; 16]);
    let fingerprint = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);
    let progress = RecordingProgress::default();

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        first.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(progress.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        progress
            .validation_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        progress
            .validation_starts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn revalidate_sidecar_reports_progress_for_disk_revalidation_reads() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 131_072;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    let progress = RecordingProgress::default();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        first.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(progress.calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
    assert_eq!(
        progress
            .validation_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        progress
            .validation_starts
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn revalidate_sidecar_disk_revalidation_honors_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    let token = CancellationToken::new();
    let progress = CancelOnProgress {
        token: token.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };

    let err = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            Some(&token),
        )
        .await
        .unwrap_err();

    assert!(matches!(err, Error::Cancelled));
    assert!(progress.calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn revalidate_sidecar_trusts_nothing_when_part_fingerprint_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();
    let mut stale_fingerprint = TokioFileSystem::new().file_fingerprint(&part).await;
    if let Some(fingerprint) = stale_fingerprint.as_mut() {
        fingerprint.len = fingerprint.len.saturating_add(1);
    }
    let mut changed = data.clone();
    changed[0] ^= 0xff;
    tokio::fs::write(&part, &changed).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let first_data = chunk_data(&data, first);
    let mac = mega::compute_mega_chunk_mac(first_data, &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    sidecar.part_fingerprint = stale_fingerprint;

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_trusts_nothing_when_allocated_bytes_hint_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let first_data = chunk_data(&data, first);
    let mac = mega::compute_mega_chunk_mac(first_data, &TEST_AES_KEY, &TEST_AES_IV);
    let mut stale_fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    stale_fingerprint.allocated_bytes = stale_fingerprint
        .allocated_bytes
        .map(|allocated| allocated.saturating_add(512))
        .or_else(|| Some(first.length.saturating_add(512)));

    let mut changed = data.clone();
    changed[0] ^= 0xff;
    tokio::fs::write(&part, &changed).await.unwrap();

    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    sidecar.part_fingerprint = Some(stale_fingerprint);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_trusts_nothing_when_modified_time_hint_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let first_data = chunk_data(&data, first);
    let mac = mega::compute_mega_chunk_mac(first_data, &TEST_AES_KEY, &TEST_AES_IV);
    let mut stale_fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    stale_fingerprint.modified_ns = stale_fingerprint.modified_ns.saturating_add(1);

    let mut changed = data.clone();
    changed[0] ^= 0xff;
    tokio::fs::write(&part, &changed).await.unwrap();

    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    sidecar.part_fingerprint = Some(stale_fingerprint);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_recomputes_when_later_writes_stale_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let mut data = test_incompressible_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();
    let stale_fingerprint = TokioFileSystem::new().file_fingerprint(&part).await;

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    sidecar.part_fingerprint = stale_fingerprint;

    let second_start = usize_from_u64(second.offset);
    data[second_start] ^= 0xff;
    tokio::fs::write(&part, &data).await.unwrap();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some(mac));
}

#[tokio::test]
async fn revalidate_sidecar_trusts_when_only_modified_time_changes() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    let mut stale_fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    stale_fingerprint.modified_ns = stale_fingerprint.modified_ns.saturating_add(1);
    sidecar.part_fingerprint = Some(stale_fingerprint);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some(mac));
}

#[tokio::test]
async fn revalidate_sidecar_trusts_when_only_allocated_bytes_change() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, first), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, first.index, mac);
    let mut stale_fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    stale_fingerprint.allocated_bytes = stale_fingerprint
        .allocated_bytes
        .map(|allocated| allocated.saturating_add(512))
        .or(Some(512));
    sidecar.part_fingerprint = Some(stale_fingerprint);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some(mac));
}

#[tokio::test]
async fn revalidate_sidecar_revalidates_when_only_modified_time_changes() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    let mut fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    fingerprint.modified_ns = fingerprint.modified_ns.saturating_add(1);
    sidecar.part_fingerprint = Some(fingerprint);
    let progress = RecordingProgress::default();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, second.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        Some(mac)
    );
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        second.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        progress.calls.load(std::sync::atomic::Ordering::SeqCst),
        usize::try_from(second.length.div_ceil(REVALIDATION_BUFFER_BYTES as u64)).unwrap()
    );
    assert_eq!(
        progress.max_delta.load(std::sync::atomic::Ordering::SeqCst),
        REVALIDATION_BUFFER_BYTES as u64
    );
}

#[tokio::test]
async fn revalidate_sidecar_fast_trusts_when_only_allocated_bytes_change() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    let mut fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    // Simulate ZFS/delayed-allocation block-count drift after TXG commit while
    // file length, mtime, device, and inode remain unchanged.
    fingerprint.allocated_bytes = fingerprint
        .allocated_bytes
        .map(|allocated| allocated.saturating_add(512))
        .or(Some(512));
    sidecar.part_fingerprint = Some(fingerprint);
    let progress = RecordingProgress::default();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, second.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        Some(mac)
    );
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        second.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(progress.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        progress
            .validation_starts
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn revalidate_sidecar_revalidates_when_modified_time_and_allocated_bytes_change() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    let mut fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    fingerprint.modified_ns = fingerprint.modified_ns.saturating_add(1);
    fingerprint.allocated_bytes = fingerprint
        .allocated_bytes
        .map(|allocated| allocated.saturating_add(512))
        .or(Some(512));
    sidecar.part_fingerprint = Some(fingerprint);
    let progress = RecordingProgress::default();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, second.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        Some(mac)
    );
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        second.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        progress.calls.load(std::sync::atomic::Ordering::SeqCst),
        usize::try_from(second.length.div_ceil(REVALIDATION_BUFFER_BYTES as u64)).unwrap()
    );
    assert_eq!(
        progress.max_delta.load(std::sync::atomic::Ordering::SeqCst),
        REVALIDATION_BUFFER_BYTES as u64
    );
}

#[tokio::test]
async fn revalidate_sidecar_disk_validates_when_saved_fingerprint_lacks_device_and_inode() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let mac = mega::compute_mega_chunk_mac(chunk_data(&data, second), &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);
    let mut fingerprint = TokioFileSystem::new()
        .file_fingerprint(&part)
        .await
        .unwrap();
    fingerprint.dev = None;
    fingerprint.ino = None;
    sidecar.part_fingerprint = Some(fingerprint);
    let progress = RecordingProgress::default();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, Some(("file.bin", &progress))),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(
        progress
            .validation_starts
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(validation.trusted_bytes, second.length);
    assert_eq!(
        validation.trusted_chunks[usize_from_u32(second.index)],
        Some(mac)
    );
    assert_eq!(
        progress.total.load(std::sync::atomic::Ordering::SeqCst),
        second.length
    );
    assert_eq!(
        progress.network.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(progress.calls.load(std::sync::atomic::Ordering::SeqCst) > 1);
    assert_eq!(
        progress.max_delta.load(std::sync::atomic::Ordering::SeqCst),
        second
            .length
            .min(u64::try_from(REVALIDATION_BUFFER_BYTES).unwrap())
    );
}

#[tokio::test]
async fn revalidate_sidecar_with_matching_fingerprint_keeps_first_duplicate_chunk() {
    let part = PathBuf::from("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let first_data = chunk_data(&data, first);
    let mac = mega::compute_mega_chunk_mac(first_data, &TEST_AES_KEY, &TEST_AES_IV);
    let mut sidecar = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac: expected,
        verified_chunks: VerifiedChunks::from_raw_for_test(vec![
            VerifiedChunkRecord {
                index: first.index,
                mac: [1u8; 16],
            },
            VerifiedChunkRecord {
                index: first.index,
                mac,
            },
        ]),
        part_fingerprint: None,
    };
    let fingerprint = fingerprint_with_allocated_bytes(file_size, Some(first.length));
    sidecar.part_fingerprint = Some(fingerprint);
    let fs = MockFileSystem::new();
    fs.add_file(&part, file_size);
    fs.add_fingerprint(&part, fingerprint);

    let validation = mock_downloader(fs)
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 1);
    assert_eq!(validation.trusted_bytes, first.length);
    assert_eq!(validation.trusted_chunks[0], Some([1u8; 16]));
}

#[tokio::test]
async fn revalidate_sidecar_rejects_bad_chunk_mac() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let sidecar = sidecar_for_chunk(file_size, expected, 0, [1u8; 16]);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert!(validation.sidecar_loaded);
    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_rejects_short_part_file() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let second = &boundaries[1];
    let second_data = chunk_data(&data, second);
    let mac = mega::compute_mega_chunk_mac(second_data, &TEST_AES_KEY, &TEST_AES_IV);
    let sidecar = sidecar_for_chunk(file_size, expected, second.index, mac);

    tokio::fs::write(&part, &data[..usize_from_u64(second.offset)])
        .await
        .unwrap();

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_sidecar_rejects_stale_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let boundaries = mega::mega_chunk_boundaries(file_size);
    let sidecar = sidecar_for_chunk(file_size, [0u8; 8], 0, [1u8; 16]);

    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert!(validation.sidecar_loaded);
    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn stale_sidecar_without_matching_metadata_trusts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let sidecar = dir.path().join("file.bin.part.postcard");
    let file_size = 300_000_u64;
    let data = test_plaintext(200_000);
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    save_sidecar_atomic(
        &sidecar,
        &ResumeSidecar {
            version: CURRENT_RESUME_SIDECAR_VERSION,
            file_size,
            expected_condensed_mac: [0u8; 8],
            verified_chunks: vec![VerifiedChunkRecord {
                index: 0,
                mac: [1u8; 16],
            }]
            .into_iter()
            .collect(),
            part_fingerprint: None,
        },
    )
    .await
    .unwrap();
    let loaded_sidecar = load_sidecar(&sidecar).await.unwrap();
    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input_with_expected(
                &boundaries,
                &part,
                &loaded_sidecar,
                expected,
                None,
            ),
            None,
        )
        .await
        .unwrap();

    assert!(validation.sidecar_loaded);
    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn legacy_v1_sidecar_trusts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let part = dir.path().join("file.bin.part");
    let sidecar = dir.path().join("file.bin.part.postcard");
    let file_size = 300_000_u64;
    let data = test_plaintext(usize_from_u64(file_size));
    tokio::fs::write(&part, &data).await.unwrap();

    let expected = [9u8; 8];
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let first = &boundaries[0];
    let first_data = chunk_data(&data, first);
    let mac = mega::compute_mega_chunk_mac(first_data, &TEST_AES_KEY, &TEST_AES_IV);
    let v1_sidecar = ResumeSidecar {
        version: 1,
        file_size,
        expected_condensed_mac: expected,
        verified_chunks: vec![VerifiedChunkRecord {
            index: first.index,
            mac,
        }]
        .into_iter()
        .collect(),
        part_fingerprint: None,
    };
    save_sidecar_atomic(&sidecar, &v1_sidecar).await.unwrap();

    assert!(load_sidecar(&sidecar).await.is_none());
    let validation = tokio_downloader()
        .revalidate_sidecar_for_test(
            sidecar_validation_input(&boundaries, &part, &v1_sidecar, None),
            None,
        )
        .await
        .unwrap();

    assert!(validation.sidecar_loaded);
    assert_eq!(validation.trusted_count, 0);
    assert_eq!(validation.trusted_bytes, 0);
    assert!(validation.trusted_chunks.iter().all(Option::is_none));
}

#[tokio::test]
async fn revalidate_candidates_from_open_file_reads_open_fd_and_emits_live_progress() {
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
    data[usize_from_u64(second.offset)] ^= 0xff;
    tokio::fs::write(&part_path, &data).await.unwrap();

    let fs = TokioFileSystem::new();
    let open_file = fs.open_part_file_for_resume(&part_path).await.unwrap();
    // Replace the directory entry after opening to verify validation reads from the open FD.
    tokio::fs::remove_file(&part_path).await.unwrap();
    tokio::fs::write(&part_path, vec![0xaa; usize_from_u64(file_size)])
        .await
        .unwrap();

    let progress = RecordingProgress::default();
    let validation = revalidate_candidates_from_open_file(
        &part_path,
        &open_file,
        &TEST_AES_KEY,
        &TEST_AES_IV,
        vec![
            TrustedResumeChunkCandidate {
                index: usize_from_u32(first.index),
                boundary: first,
                expected_mac: first_mac,
            },
            TrustedResumeChunkCandidate {
                index: usize_from_u32(second.index),
                boundary: second,
                expected_mac: wrong_second_mac,
            },
        ],
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        file_size,
        Some(file_size),
        Some(("open.part", &progress)),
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
    assert_eq!(progress.validation_starts.load(Ordering::SeqCst), 1);
    assert_eq!(progress.total.load(Ordering::SeqCst), file_size);
    assert_eq!(progress.network.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn revalidate_candidates_from_open_file_cancels_mid_loop() {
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
            boundary: *boundary,
            expected_mac: mega::compute_mega_chunk_mac(
                chunk_data(&data, boundary),
                &TEST_AES_KEY,
                &TEST_AES_IV,
            ),
        })
        .collect::<Vec<_>>();
    let token = CancellationToken::new();
    let progress = CancelOnFirstBlockProgress {
        token: token.clone(),
        observed_bytes: std::sync::atomic::AtomicU64::new(0),
    };

    let error = revalidate_candidates_from_open_file(
        &part_path,
        &open_file,
        &TEST_AES_KEY,
        &TEST_AES_IV,
        candidates,
        ResumeValidation {
            sidecar_loaded: true,
            ..ResumeValidation::empty(boundaries.len())
        },
        file_size,
        Some(file_size),
        Some(("cancel.part", &progress)),
        Some(&token),
    )
    .await
    .unwrap_err();

    assert!(matches!(error, Error::Cancelled));
    let observed = progress.observed_bytes.load(Ordering::SeqCst);
    assert!(observed > 0);
    assert!(observed < file_size);
}

mod validation_property_tests {
    use super::*;
    use proptest::prelude::*;

    fn matching_fingerprint(
        len: u64,
        modified_ns: u128,
        allocated_bytes: Option<u64>,
    ) -> FileFingerprint {
        FileFingerprint {
            len,
            modified_ns,
            allocated_bytes,
            dev: Some(7),
            ino: Some(11),
        }
    }

    proptest! {
        #[test]
        fn resume_validation_progress_stays_silent_before_threshold(secs in 0u64..30) {
            let start = Instant::now();
            prop_assert!(!should_emit_resume_validation_progress(
                start,
                start + Duration::from_secs(secs),
            ));
        }

        #[test]
        fn resume_validation_progress_emits_at_or_after_threshold(secs in 30u64..300) {
            let start = Instant::now();
            prop_assert!(should_emit_resume_validation_progress(
                start,
                start + Duration::from_secs(secs),
            ));
        }

        #[test]
        fn resume_fingerprint_matches_handles_optional_fields_and_rejects_mismatches(
            len in any::<u64>(),
            modified_ns in 1u128..u128::MAX,
            delta in 1u64..1024,
        ) {
            let expected_no_alloc = matching_fingerprint(len, 123, None);
            prop_assert!(resume_fingerprint_matches(
                expected_no_alloc,
                matching_fingerprint(len, 123, Some(512)),
            ));

            let expected_zero_mtime = matching_fingerprint(len, 0, Some(512));
            prop_assert!(resume_fingerprint_matches(
                expected_zero_mtime,
                matching_fingerprint(len, modified_ns, Some(512)),
            ));

            let expected = matching_fingerprint(len, modified_ns, Some(512));
            let mut wrong_mtime = expected;
            wrong_mtime.modified_ns = wrong_mtime.modified_ns.wrapping_add(u128::from(delta));
            prop_assert!(!resume_fingerprint_matches(expected, wrong_mtime));

            let mut wrong_len = expected;
            wrong_len.len = wrong_len.len.wrapping_add(delta);
            prop_assert!(!resume_fingerprint_matches(expected, wrong_len));

            let mut changed_alloc = expected;
            changed_alloc.allocated_bytes = Some(512u64.wrapping_add(delta));
            prop_assert!(resume_fingerprint_matches(expected, changed_alloc));

            let mut wrong_dev = expected;
            wrong_dev.dev = Some(7u64.wrapping_add(delta));
            prop_assert!(!resume_fingerprint_matches(expected, wrong_dev));

            let mut wrong_ino = expected;
            wrong_ino.ino = Some(11u64.wrapping_add(delta));
            prop_assert!(!resume_fingerprint_matches(expected, wrong_ino));
        }

        #[test]
        fn trust_resume_candidate_counts_each_chunk_once(
            chunk_count in 1usize..16,
            candidates in proptest::collection::vec((0usize..32, 0u64..1_000_001, any::<[u8; 16]>()), 0..32),
        ) {
            let mut validation = ResumeValidation::empty(chunk_count);
            let mut expected_chunks = vec![None; chunk_count];
            let mut expected_count = 0usize;
            let mut expected_bytes = 0u64;

            for (raw_index, length, expected_mac) in candidates {
                let index = raw_index % chunk_count;
                let changed = if expected_chunks[index].is_none() {
                    expected_chunks[index] = Some(expected_mac);
                    expected_count = expected_count.saturating_add(1);
                    expected_bytes = expected_bytes.saturating_add(length);
                    true
                } else {
                    false
                };

                prop_assert_eq!(
                    validation.trust_candidate(TrustedResumeChunkCandidate {
                        index,
                        boundary: mega::MegaChunk {
                            index: u32::try_from(index).unwrap(),
                            offset: 0,
                            length,
                        },
                        expected_mac,
                    }),
                    changed
                );
            }

            prop_assert_eq!(validation.trusted_chunks, expected_chunks);
            prop_assert_eq!(validation.trusted_count, expected_count);
            prop_assert_eq!(validation.trusted_bytes, expected_bytes);
            prop_assert!(!validation.sidecar_loaded);
        }

        #[test]
        fn resume_validation_percent_clamps_checked_bytes(
            checked_bytes in any::<u64>(),
            total_bytes in 1u64..u64::MAX,
        ) {
            let expected = u64::try_from(
                (u128::from(checked_bytes.min(total_bytes)) * 100) / u128::from(total_bytes),
            )
            .unwrap();
            prop_assert_eq!(resume_validation_percent(checked_bytes, total_bytes), expected);
            prop_assert_eq!(resume_validation_percent(checked_bytes, 0), 0);
        }
    }

    #[test]
    fn trust_resume_candidate_rejects_out_of_range_indexes() {
        let mut validation = ResumeValidation::empty(1);

        assert!(!validation.trust_candidate(TrustedResumeChunkCandidate {
            index: 1,
            boundary: mega::MegaChunk {
                index: 1,
                offset: 0,
                length: 99,
            },
            expected_mac: [7_u8; 16],
        }));
        assert_eq!(validation.trusted_chunks, vec![None]);
        assert_eq!(validation.trusted_count, 0);
        assert_eq!(validation.trusted_bytes, 0);
    }
}
