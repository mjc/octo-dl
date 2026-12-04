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
