use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::super::sidecar::save_sidecar_atomic;
use super::super::sidecar::{part_path, sidecar_path};
use super::super::test_support::*;
use super::*;
use crate::config::DownloadConfig;

async fn read_exact_at_file(file: &tokio::fs::File, offset: u64, buf: &mut [u8]) {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    let mut file = file.try_clone().await.unwrap();
    file.seek(std::io::SeekFrom::Start(offset)).await.unwrap();
    file.read_exact(buf).await.unwrap();
}

#[derive(Default)]
struct ReuseRecordingProgress {
    calls: AtomicUsize,
    chunks: AtomicUsize,
    bytes: AtomicU64,
}

impl DownloadProgress for ReuseRecordingProgress {
    fn on_resume_reused(&self, _name: &str, chunks: usize, bytes: u64) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.chunks.store(chunks, Ordering::SeqCst);
        self.bytes.store(bytes, Ordering::SeqCst);
    }
}

#[test]
fn prepare_transfer_resume_reuses_verified_chunks_and_reports_progress() {
    run_with_large_stack_current_thread_runtime("prepare-transfer-reuse-test", || async {
        let harness = FakeMegaDownloadHarness::new(53, 300_000, DownloadConfig::default()).await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path(harness.fixture().file_name());
        let output_path_string = output_path.to_string_lossy().into_owned();
        let part_path = part_path(&output_path_string);
        let sidecar_path = sidecar_path(&output_path_string);
        let node = harness.node();
        let seeded = seed_first_verified_chunk(&harness, &part_path).await;
        let first = seeded.boundary;
        let expected_fingerprint = seeded.fingerprint;
        let mut sidecar = seeded.sidecar;
        let expected_mac = sidecar.verified_chunks[0].mac;
        sidecar.part_fingerprint = Some(expected_fingerprint);
        save_sidecar_atomic(&sidecar_path, &sidecar).await.unwrap();
        let progress = Arc::new(ReuseRecordingProgress::default());
        let progress_obj: Arc<dyn DownloadProgress> = progress.clone();

        let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
        let prepared = harness
            .downloader
            .prepare_transfer_resume(node, &target, &progress_obj, None)
            .await
            .unwrap();

        assert_eq!(prepared.trusted_bytes, first.length);
        assert_eq!(
            prepared.trusted_for_download[usize_from_u32(first.index)],
            Some(expected_mac)
        );
        assert!(
            prepared
                .trusted_for_download
                .iter()
                .enumerate()
                .all(|(index, mac)| index == usize_from_u32(first.index) || mac.is_none())
        );
        assert_eq!(progress.calls.load(Ordering::SeqCst), 1);
        assert_eq!(progress.chunks.load(Ordering::SeqCst), 1);
        assert_eq!(progress.bytes.load(Ordering::SeqCst), first.length);
        assert!(tokio::fs::try_exists(&sidecar_path).await.unwrap());

        harness.shutdown().await;
    });
}

#[cfg(unix)]
#[test]
fn validated_resume_keeps_the_open_part_when_its_path_is_replaced() {
    run_with_large_stack_current_thread_runtime("resume-path-replacement-test", || async {
        let harness = FakeMegaDownloadHarness::new(57, 300_000, DownloadConfig::default()).await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path(harness.fixture().file_name());
        let output_path_string = output_path.to_string_lossy().into_owned();
        let part_path = part_path(&output_path_string);
        let sidecar_path = sidecar_path(&output_path_string);
        let node = harness.node();
        let seeded = seed_first_verified_chunk(&harness, &part_path).await;
        let expected_chunk = seeded.plaintext;
        let first = seeded.boundary;
        let expected_mac = seeded.sidecar.verified_chunks[0].mac;
        let mut sidecar = seeded.sidecar;
        sidecar.part_fingerprint = Some(seeded.fingerprint);
        save_sidecar_atomic(&sidecar_path, &sidecar).await.unwrap();
        let progress_obj: Arc<dyn DownloadProgress> = Arc::new(ReuseRecordingProgress::default());

        let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
        let validated = harness
            .downloader
            .prepare_transfer_resume(node, &target, &progress_obj, None)
            .await
            .unwrap();
        assert_eq!(validated.trusted_bytes, first.length);
        assert_eq!(
            validated.trusted_for_download[usize_from_u32(first.index)],
            Some(expected_mac)
        );

        let displaced_path = part_path.with_added_extension("displaced");
        tokio::fs::rename(&part_path, &displaced_path)
            .await
            .unwrap();
        let replacement = vec![0xa5; usize_from_u64(first.length)];
        tokio::fs::write(&part_path, &replacement).await.unwrap();

        let mut bytes = vec![0; expected_chunk.len()];
        read_exact_at_file(&validated.part_file, first.offset, &mut bytes).await;
        assert_eq!(bytes, expected_chunk);
        assert_ne!(bytes, tokio::fs::read(&part_path).await.unwrap());

        drop(validated);
        harness.shutdown().await;
    });
}

#[test]
fn prepare_transfer_resume_deletes_sidecar_when_nothing_is_reusable() {
    run_with_large_stack_current_thread_runtime("prepare-transfer-clear-test", || async {
        let harness = FakeMegaDownloadHarness::new(59, 300_000, DownloadConfig::default()).await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path(harness.fixture().file_name());
        let output_path_string = output_path.to_string_lossy().into_owned();
        let part_path = part_path(&output_path_string);
        let sidecar_path = sidecar_path(&output_path_string);
        let node = harness.node();
        tokio::fs::write(&part_path, vec![0xa5; usize_from_u64(node.size())])
            .await
            .unwrap();
        let first = mega::mega_chunk_boundaries(node.size())[0];
        let expected_mac = [5u8; 16];
        let sidecar = sidecar_for_chunk(
            node.size(),
            *node.condensed_mac().unwrap(),
            first.index,
            expected_mac,
        );
        save_sidecar_atomic(&sidecar_path, &sidecar).await.unwrap();
        let progress = Arc::new(ReuseRecordingProgress::default());
        let progress_obj: Arc<dyn DownloadProgress> = progress.clone();

        let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
        let prepared = harness
            .downloader
            .prepare_transfer_resume(node, &target, &progress_obj, None)
            .await
            .unwrap();

        assert_eq!(prepared.trusted_bytes, 0);
        assert!(prepared.trusted_for_download.iter().all(Option::is_none));
        assert_eq!(progress.calls.load(Ordering::SeqCst), 0);
        assert_eq!(progress.chunks.load(Ordering::SeqCst), 0);
        assert_eq!(progress.bytes.load(Ordering::SeqCst), 0);
        assert!(!tokio::fs::try_exists(&sidecar_path).await.unwrap());
        let prepared = prepared.prepare_for_transfer(node.size()).await.unwrap();
        let mut first_bytes = [0xa5; 16];
        read_exact_at_file(&prepared.part_file, 0, &mut first_bytes).await;
        assert_eq!(first_bytes, [0; 16]);

        harness.shutdown().await;
    });
}

#[test]
fn prepare_transfer_resume_ignores_sidecar_when_force_overwrite_is_enabled() {
    run_with_large_stack_current_thread_runtime("prepare-transfer-force-overwrite", || async {
        let harness = FakeMegaDownloadHarness::new(
            61,
            300_000,
            DownloadConfig::default().with_force_overwrite(true),
        )
        .await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path(harness.fixture().file_name());
        let output_path_string = output_path.to_string_lossy().into_owned();
        let part_path = part_path(&output_path_string);
        let sidecar_path = sidecar_path(&output_path_string);
        let node = harness.node();
        let seeded = seed_first_verified_chunk(&harness, &part_path).await;
        let mut sidecar = seeded.sidecar;
        sidecar.part_fingerprint = Some(seeded.fingerprint);
        save_sidecar_atomic(&sidecar_path, &sidecar).await.unwrap();
        let progress = Arc::new(ReuseRecordingProgress::default());
        let progress_obj: Arc<dyn DownloadProgress> = progress.clone();

        let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
        let prepared = harness
            .downloader
            .prepare_transfer_resume(node, &target, &progress_obj, None)
            .await
            .unwrap();

        assert_eq!(prepared.trusted_bytes, 0);
        assert!(prepared.trusted_for_download.iter().all(Option::is_none));
        assert_eq!(progress.calls.load(Ordering::SeqCst), 0);
        assert!(!tokio::fs::try_exists(&sidecar_path).await.unwrap());

        harness.shutdown().await;
    });
}

struct StatFailingFs(crate::fs::TokioFileSystem);

impl crate::fs::FileSystem for StatFailingFs {
    fn file_exists(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = bool> + Send {
        self.0.file_exists(path)
    }

    fn file_size(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = Option<u64>> + Send {
        self.0.file_size(path)
    }

    fn file_fingerprint(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = Option<crate::fs::FileFingerprint>> + Send {
        self.0.file_fingerprint(path)
    }

    fn create_dir_all(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
        self.0.create_dir_all(path)
    }

    fn open_part_file_for_resume(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = std::io::Result<tokio::fs::File>> + Send {
        self.0.open_part_file_for_resume(path)
    }

    fn fingerprint_open_file(
        &self,
        _file: &tokio::fs::File,
    ) -> impl std::future::Future<Output = Option<crate::fs::FileFingerprint>> + Send {
        std::future::ready(None)
    }

    fn rename_file(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
        self.0.rename_file(from, to)
    }

    fn sync_directory(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
        self.0.sync_directory(path)
    }

    fn remove_file(
        &self,
        path: &std::path::Path,
    ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
        self.0.remove_file(path)
    }
}

#[test]
fn prepare_transfer_resume_deletes_sidecar_when_open_file_fingerprint_fails() {
    run_with_large_stack_current_thread_runtime("prepare-transfer-stat-failure", || async {
        let harness = FakeMegaDownloadHarness::new(62, 300_000, DownloadConfig::default()).await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path(harness.fixture().file_name());
        let output_path_string = output_path.to_string_lossy().into_owned();
        let part_path = part_path(&output_path_string);
        let sidecar_path = sidecar_path(&output_path_string);
        let node = harness.node();
        let first = mega::mega_chunk_boundaries(node.size())[0];
        tokio::fs::write(&part_path, vec![0xa5; usize_from_u64(node.size())])
            .await
            .unwrap();
        let sidecar = sidecar_for_chunk(
            node.size(),
            *node.condensed_mac().unwrap(),
            first.index,
            [5u8; 16],
        );
        save_sidecar_atomic(&sidecar_path, &sidecar).await.unwrap();

        let http = mega::http_client_builder().unwrap().build().unwrap();
        let client = mega::Client::builder()
            .origin(harness.server.origin().clone())
            .build(http)
            .unwrap();
        let stat_failing_downloader = Downloader::with_fs(
            client,
            DownloadConfig::default(),
            StatFailingFs(crate::fs::TokioFileSystem::default()),
        );
        let progress: Arc<dyn DownloadProgress> = Arc::new(super::super::callbacks::NoProgress);
        let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
        let prepared = stat_failing_downloader
            .prepare_transfer_resume(node, &target, &progress, None)
            .await
            .unwrap();

        assert_eq!(prepared.trusted_bytes, 0);
        assert!(!tokio::fs::try_exists(&sidecar_path).await.unwrap());

        harness.shutdown().await;
    });
}
