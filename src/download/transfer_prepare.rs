use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::error::Result;
use crate::fs::FileSystem;

use super::callbacks::{
    ChunkVerifiedState, DownloadCallbackState, DownloadProgress, ProgressCallbackState,
    ResumeValidationStatusProgress,
};
use super::downloader::Downloader;
use super::path::ResolvedOutputTarget;
use super::resume_tracker::ResumeTracker;
use super::resume_validation::{ResumeValidation, should_reuse_resume_state};
use super::sidecar::delete_sidecar;
use super::sidecar_writer::LazySidecarWriter;
use super::verify::expected_mac;

pub(super) struct OwnedValidatedResume {
    pub(super) part_file: tokio::fs::File,
    pub(super) callback_state: Arc<DownloadCallbackState>,
    pub(super) trusted_for_download: Arc<[Option<[u8; 16]>]>,
    pub(super) trusted_bytes: u64,
}

impl OwnedValidatedResume {
    pub(super) async fn prepare_for_transfer(mut self, file_size: u64) -> std::io::Result<Self> {
        if self.trusted_bytes == 0 {
            self.part_file.set_len(0).await?;
        }
        self.part_file.set_len(file_size).await?;
        tokio::io::AsyncSeekExt::seek(&mut self.part_file, std::io::SeekFrom::Start(0)).await?;
        Ok(self)
    }
}

impl<F: FileSystem> Downloader<F> {
    pub(super) async fn prepare_transfer_resume(
        &self,
        node: &mega::Node,
        target: &ResolvedOutputTarget<'_>,
        progress: &Arc<dyn DownloadProgress>,
        cancellation_token: Option<&CancellationToken>,
    ) -> Result<OwnedValidatedResume> {
        let path = target.logical_path();
        let part_path = target.part_path();
        let sidecar_path = target.sidecar_path();
        let expected_condensed_mac = expected_mac(node)?;
        let part_file = self.fs.open_part_file_for_resume(part_path).await?;
        let boundaries = mega::mega_chunk_boundaries(node.size());
        log::debug!(
            "Download resume setup for {path}: size={} force_overwrite={} part={} sidecar={} chunks={}",
            node.size(),
            self.config.force_overwrite,
            part_path.display(),
            sidecar_path.display(),
            boundaries.len()
        );
        let reuse_resume_state = should_reuse_resume_state(self.config.force_overwrite);
        let resume_validation = if reuse_resume_state {
            let resume_status_progress = ResumeValidationStatusProgress::new(progress.as_ref());
            self.revalidate_resume_chunks(
                node,
                &boundaries,
                target,
                Some(&part_file),
                expected_condensed_mac,
                Some((path, &resume_status_progress)),
                cancellation_token,
            )
            .await?
        } else {
            ResumeValidation::empty(boundaries.len())
        };
        log::debug!(
            "Download resume validation for {path}: sidecar_loaded={} trusted_chunks={} trusted_bytes={} source={:?}",
            resume_validation.sidecar_loaded,
            resume_validation.trusted_count,
            resume_validation.trusted_bytes,
            resume_validation.source
        );
        let preserve_existing = resume_validation.trusted_count > 0;
        if !preserve_existing {
            let _ = delete_sidecar(sidecar_path).await;
        }
        if resume_validation.sidecar_loaded && resume_validation.trusted_count == 0 {
            log::debug!("Resume sidecar found for {path}, but no chunks were reusable");
        }
        let trusted_bytes = resume_validation.trusted_bytes;
        if trusted_bytes > 0 {
            progress.on_resume_reused(path, resume_validation.trusted_count, trusted_bytes);
        }

        let resume_tracker = ResumeTracker::new(
            node.size(),
            expected_condensed_mac,
            &resume_validation.trusted_chunks,
        );
        let trusted_for_download: Arc<[Option<[u8; 16]>]> = resume_validation.trusted_chunks.into();
        let callback_state = Arc::new(DownloadCallbackState::new(
            ProgressCallbackState::new(
                path.to_string(),
                node.size().saturating_sub(trusted_bytes),
                trusted_bytes,
                Arc::clone(progress),
            ),
            ChunkVerifiedState::new(
                resume_tracker,
                LazySidecarWriter::new(sidecar_path.to_path_buf(), part_path.to_path_buf())?,
            ),
        ));

        Ok(OwnedValidatedResume {
            part_file,
            callback_state,
            trusted_for_download,
            trusted_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use super::super::sidecar::{part_path, sidecar_path};
    use super::super::sidecar_store::save_sidecar_atomic;
    use super::super::test_support::*;
    use super::*;
    use crate::config::DownloadConfig;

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
            let harness =
                FakeMegaDownloadHarness::new(53, 300_000, DownloadConfig::default()).await;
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
            let harness =
                FakeMegaDownloadHarness::new(57, 300_000, DownloadConfig::default()).await;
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
            let progress_obj: Arc<dyn DownloadProgress> =
                Arc::new(ReuseRecordingProgress::default());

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
            harness
                .downloader
                .fs
                .read_exact_at_open_file(&validated.part_file, first.offset, &mut bytes)
                .await
                .unwrap();
            assert_eq!(bytes, expected_chunk);
            assert_ne!(bytes, tokio::fs::read(&part_path).await.unwrap());

            drop(validated);
            harness.shutdown().await;
        });
    }

    #[test]
    fn prepare_transfer_resume_deletes_sidecar_when_nothing_is_reusable() {
        run_with_large_stack_current_thread_runtime("prepare-transfer-clear-test", || async {
            let harness =
                FakeMegaDownloadHarness::new(59, 300_000, DownloadConfig::default()).await;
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
            harness
                .downloader
                .fs
                .read_exact_at_open_file(&prepared.part_file, 0, &mut first_bytes)
                .await
                .unwrap();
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

        fn create_file(
            &self,
            path: &std::path::Path,
            size: u64,
        ) -> impl std::future::Future<Output = std::io::Result<tokio::fs::File>> + Send {
            self.0.create_file(path, size)
        }

        fn open_part_file(
            &self,
            path: &std::path::Path,
            size: u64,
            preserve_existing: bool,
        ) -> impl std::future::Future<Output = std::io::Result<tokio::fs::File>> + Send {
            self.0.open_part_file(path, size, preserve_existing)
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

        fn read_exact_at(
            &self,
            path: &std::path::Path,
            offset: u64,
            buf: &mut [u8],
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            self.0.read_exact_at(path, offset, buf)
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

        fn sync_file(
            &self,
            path: &std::path::Path,
        ) -> impl std::future::Future<Output = std::io::Result<()>> + Send {
            self.0.sync_file(path)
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
            let harness =
                FakeMegaDownloadHarness::new(62, 300_000, DownloadConfig::default()).await;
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
}
