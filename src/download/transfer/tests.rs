use std::future;
use std::sync::Arc;
use std::time::Duration;

use super::super::NoProgress;
use super::super::sidecar::{part_path, sidecar_path};
use super::super::test_support::*;
use super::*;
use crate::config::DownloadConfig;

#[tokio::test]
async fn cancellation_returns_when_the_download_future_never_resolves() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();

    let result = tokio::time::timeout(
        Duration::from_millis(20),
        super::await_download_or_cancel(
            future::pending::<std::result::Result<(), mega::Error>>(),
            cancellation,
        ),
    )
    .await
    .expect("cancellation must not wait for a permanently pending download");

    assert!(matches!(result, Err(crate::Error::Cancelled)));
}

#[tokio::test]
async fn ensure_parent_dir_creates_missing_ancestors() {
    let temp = tempfile::tempdir().unwrap();
    let downloader = tokio_downloader();
    let output_path = temp
        .path()
        .join("a")
        .join("deep")
        .join("tree")
        .join("payload.bin");

    downloader.ensure_parent_dir(&output_path).await.unwrap();

    assert!(
        tokio::fs::try_exists(output_path.parent().unwrap())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn download_file_creates_missing_parent_dirs_and_writes_plaintext() {
    let harness = FakeMegaDownloadHarness::new(
        43,
        262_219,
        DownloadConfig::default()
            .with_chunks_per_file(std::num::NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(std::num::NonZeroUsize::new(1).unwrap())
            .with_force_overwrite(true),
    )
    .await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
    let output_path = harness.output_path(
        std::path::Path::new("nested")
            .join("leaf")
            .join(harness.fixture().file_name()),
    );
    let output_path_string = output_path.to_string_lossy().into_owned();
    let total_bytes;
    let stats = {
        let node = harness.node();
        total_bytes = node.size();
        harness
            .downloader
            .download_file(node, &output_path_string, &progress, None)
            .await
            .unwrap()
    };

    let actual = tokio::fs::read(&output_path).await.unwrap();
    let mut expected = vec![0u8; actual.len()];
    harness.fixture().fill_plaintext(0, &mut expected);
    assert_eq!(actual, expected);
    assert_eq!(stats.size, total_bytes);
    assert_eq!(stats.network_bytes, total_bytes);
    assert!(
        tokio::fs::try_exists(output_path.parent().unwrap())
            .await
            .unwrap()
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn rooted_download_keeps_sidecars_and_output_under_download_root() {
    let harness = FakeMegaDownloadHarness::new_with_download_root(
        53,
        262_219,
        DownloadConfig::default()
            .with_chunks_per_file(std::num::NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(std::num::NonZeroUsize::new(1).unwrap()),
    )
    .await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
    let output = std::path::Path::new("nested/leaf/payload.bin");
    let output_path = harness.output_path(output);
    let stats = {
        let node = harness.node();
        harness
            .downloader
            .download_file(node, output.to_str().unwrap(), &progress, None)
            .await
            .unwrap()
    };

    assert_eq!(
        stats.size,
        tokio::fs::metadata(&output_path).await.unwrap().len()
    );
    assert!(!part_path(&output_path.to_string_lossy()).exists());
    assert!(!sidecar_path(&output_path.to_string_lossy()).exists());
    harness.shutdown().await;
}

#[tokio::test]
async fn download_file_short_circuits_for_verified_existing_output() {
    let harness = FakeMegaDownloadHarness::new(47, 300_000, DownloadConfig::default()).await;
    let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
    tokio::fs::create_dir_all(&harness.output_dir)
        .await
        .unwrap();
    let output_path = harness.output_path(harness.fixture().file_name());
    let output_path_string = output_path.to_string_lossy().into_owned();
    let total_bytes = {
        let node = harness.node();
        node.size()
    };
    let mut expected = vec![0u8; usize_from_u64(total_bytes)];
    harness.fixture().fill_plaintext(0, &mut expected);
    tokio::fs::write(&output_path, &expected).await.unwrap();

    let stats = {
        let node = harness.node();
        harness
            .downloader
            .download_file(node, &output_path_string, &progress, None)
            .await
            .unwrap()
    };

    assert_eq!(stats.size, total_bytes);
    assert_eq!(stats.network_bytes, 0);
    assert_eq!(stats.reused_bytes, 0);
    assert!(
        !tokio::fs::try_exists(part_path(&output_path_string))
            .await
            .unwrap()
    );

    harness.shutdown().await;
}

#[tokio::test]
async fn download_file_reuses_verified_part_and_sidecar_without_session_tracking() {
    let harness = FakeMegaDownloadHarness::new(
        63,
        300_000,
        DownloadConfig::default()
            .with_chunks_per_file(std::num::NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(std::num::NonZeroUsize::new(1).unwrap()),
    )
    .await;
    tokio::fs::create_dir_all(&harness.output_dir)
        .await
        .unwrap();
    let output_path = harness.output_path(harness.fixture().file_name());
    let output_path_string = output_path.to_string_lossy().into_owned();
    let part = part_path(&output_path_string);
    let sidecar = sidecar_path(&output_path_string);
    let seeded = seed_first_verified_chunk(&harness, &part).await;
    let mut sidecar_data = seeded.sidecar;
    sidecar_data.part_fingerprint = Some(seeded.fingerprint);
    super::super::sidecar::save_sidecar_atomic(&sidecar, &sidecar_data)
        .await
        .unwrap();
    let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
    let (total_bytes, stats) = {
        let node = harness.node();
        let total_bytes = node.size();
        let stats = harness
            .downloader
            .download_file(node, &output_path_string, &progress, None)
            .await
            .unwrap();
        (total_bytes, stats)
    };

    assert_eq!(stats.size, total_bytes);
    assert_eq!(stats.reused_bytes, seeded.boundary.length);
    assert_eq!(stats.network_bytes, total_bytes - seeded.boundary.length);
    let actual = tokio::fs::read(&output_path).await.unwrap();
    let mut expected = vec![0u8; actual.len()];
    harness.fixture().fill_plaintext(0, &mut expected);
    assert_eq!(actual, expected);

    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn pause_and_resume_reuses_verified_chunks_without_disk_revalidation() {
    use std::sync::atomic::Ordering;

    let harness = FakeMegaDownloadHarness::new(
        71,
        300_000,
        DownloadConfig::default()
            .with_chunks_per_file(std::num::NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(std::num::NonZeroUsize::new(1).unwrap()),
    )
    .await;
    tokio::fs::create_dir_all(&harness.output_dir)
        .await
        .unwrap();
    let output_path = harness.output_path(harness.fixture().file_name());
    let output_path_string = output_path.to_string_lossy().into_owned();
    let part = part_path(&output_path_string);
    let sidecar = sidecar_path(&output_path_string);

    // Seed chunk 0 on disk and pre-size .part to full file_size (as
    // prepare_for_transfer does for an active download) before simulating pause.
    let seeded = seed_first_verified_chunk(&harness, &part).await;
    let node = harness.node();
    let total_bytes = node.size();
    let part_file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&part)
        .await
        .unwrap();
    part_file.set_len(total_bytes).await.unwrap();
    let chunk_verified = ChunkVerifiedState::new(
        ResumeTracker::new(
            total_bytes,
            *node.condensed_mac().unwrap(),
            &vec![None; mega::mega_chunk_boundaries(total_bytes).len()],
        ),
        LazySidecarWriter::new(sidecar.clone(), part.clone()).expect("sidecar writer should start"),
    );
    chunk_verified.mark_verified(seeded.boundary.index, seeded.sidecar.verified_chunks[0].mac);
    let stats = DownloadStatsTracker::new(total_bytes);
    let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
    let pause_result = harness
        .downloader
        .finish_download_result(
            DownloadFinishContext {
                node,
                target: &target,
                part_file: &part_file,
                reused_bytes: 0,
                stats: &stats,
                chunk_verified: &chunk_verified,
                progress: &NoProgress,
            },
            Err(Error::Cancelled),
        )
        .await;
    assert!(matches!(pause_result, Err(Error::Cancelled)));

    // Simulate an orphan in-flight chunk write mutating mtime on the same .part
    // inode *after* pause flushed the sidecar (plus removing the sidecar).
    let mut part_bytes = tokio::fs::read(&part).await.unwrap();
    let second_offset = usize_from_u64(seeded.boundary.length);
    part_bytes[second_offset] ^= 0xaa;
    let file = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
    std::os::unix::fs::FileExt::write_all_at(
        &file,
        &part_bytes[second_offset..second_offset + 16],
        seeded.boundary.length,
    )
    .unwrap();
    drop(file);
    let _ = tokio::fs::remove_file(&sidecar).await;

    let progress = Arc::new(RecordingProgress::default());
    let progress_dyn: Arc<dyn DownloadProgress> = progress.clone();
    let resumed_stats = harness
        .downloader
        .download_file(node, &output_path_string, &progress_dyn, None)
        .await
        .unwrap();

    assert_eq!(
        progress.validation_starts.load(Ordering::SeqCst),
        0,
        "resuming after an in-process pause must not re-read or reverify .part from disk"
    );
    assert_eq!(resumed_stats.size, total_bytes);
    assert_eq!(resumed_stats.reused_bytes, seeded.boundary.length);
    assert_eq!(
        resumed_stats.network_bytes,
        total_bytes - seeded.boundary.length
    );

    let actual = tokio::fs::read(&output_path).await.unwrap();
    let mut expected = vec![0u8; actual.len()];
    harness.fixture().fill_plaintext(0, &mut expected);
    assert_eq!(actual, expected);

    harness.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn paused_resume_cache_is_ignored_when_part_file_is_replaced() {
    use std::sync::atomic::Ordering;

    let harness = FakeMegaDownloadHarness::new(
        73,
        300_000,
        DownloadConfig::default()
            .with_chunks_per_file(std::num::NonZeroUsize::new(1).unwrap())
            .with_concurrent_files(std::num::NonZeroUsize::new(1).unwrap()),
    )
    .await;
    tokio::fs::create_dir_all(&harness.output_dir)
        .await
        .unwrap();
    let output_path = harness.output_path(harness.fixture().file_name());
    let output_path_string = output_path.to_string_lossy().into_owned();
    let part = part_path(&output_path_string);
    let sidecar = sidecar_path(&output_path_string);

    let seeded = seed_first_verified_chunk(&harness, &part).await;
    let node = harness.node();
    let total_bytes = node.size();
    let part_file = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&part)
        .await
        .unwrap();
    part_file.set_len(total_bytes).await.unwrap();
    let chunk_verified = ChunkVerifiedState::new(
        ResumeTracker::new(
            total_bytes,
            *node.condensed_mac().unwrap(),
            &vec![None; mega::mega_chunk_boundaries(total_bytes).len()],
        ),
        LazySidecarWriter::new(sidecar.clone(), part.clone()).expect("sidecar writer should start"),
    );
    chunk_verified.mark_verified(seeded.boundary.index, seeded.sidecar.verified_chunks[0].mac);
    let stats = DownloadStatsTracker::new(total_bytes);
    let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
    let pause_result = harness
        .downloader
        .finish_download_result(
            DownloadFinishContext {
                node,
                target: &target,
                part_file: &part_file,
                reused_bytes: 0,
                stats: &stats,
                chunk_verified: &chunk_verified,
                progress: &NoProgress,
            },
            Err(Error::Cancelled),
        )
        .await;
    assert!(matches!(pause_result, Err(Error::Cancelled)));

    // Replace .part with a fresh file (new inode) containing garbage.
    tokio::fs::remove_file(&part).await.unwrap();
    tokio::fs::write(&part, vec![0x55_u8; usize_from_u64(total_bytes)])
        .await
        .unwrap();

    let progress = Arc::new(RecordingProgress::default());
    let progress_dyn: Arc<dyn DownloadProgress> = progress.clone();
    let resumed_stats = harness
        .downloader
        .download_file(node, &output_path_string, &progress_dyn, None)
        .await
        .unwrap();

    assert_eq!(
        progress.validation_starts.load(Ordering::SeqCst),
        1,
        "a replaced .part inode must fall back to disk verification instead of trusting stale cache"
    );
    assert_eq!(resumed_stats.reused_bytes, 0);
    assert_eq!(resumed_stats.network_bytes, total_bytes);

    let actual = tokio::fs::read(&output_path).await.unwrap();
    let mut expected = vec![0u8; actual.len()];
    harness.fixture().fill_plaintext(0, &mut expected);
    assert_eq!(actual, expected);

    harness.shutdown().await;
}
