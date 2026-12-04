use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::config::DownloadConfig;
use crate::error::{Error, Result};
use crate::fs::FileSystem;
use crate::stats::{DownloadStatsTracker, FileStats};

use super::callbacks::ChunkVerifiedState;
use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::path::ResolvedOutputTarget;
use super::sidecar::delete_sidecar;
use super::sidecar_writer::SidecarWriterShutdown;

pub(super) struct DownloadFinishContext<'a> {
    pub(super) node: &'a mega::Node,
    pub(super) target: &'a ResolvedOutputTarget,
    pub(super) part_file: &'a tokio::fs::File,
    pub(super) reused_bytes: u64,
    pub(super) stats: &'a DownloadStatsTracker,
    pub(super) chunk_verified: &'a ChunkVerifiedState,
    pub(super) progress: &'a Arc<dyn DownloadProgress>,
}

const fn is_condensed_mac_mismatch(error: &Error) -> bool {
    match error {
        Error::Mega(mega::Error::CondensedMacMismatch) => true,
        Error::Mega(_)
        | Error::Dlc(_)
        | Error::Io(_)
        | Error::FileExists { .. }
        | Error::Download(_)
        | Error::InvalidDownloadConfig(_)
        | Error::InvalidSessionSnapshot(_)
        | Error::Http(_)
        | Error::Cancelled => false,
    }
}

pub(super) const fn should_delete_resume_state_on_error(
    config: &DownloadConfig,
    error: &Error,
) -> bool {
    is_condensed_mac_mismatch(error) || (config.cleanup_on_error && !error.is_cancelled())
}

impl<F: FileSystem> Downloader<F> {
    async fn ensure_part_path_matches_handle(
        &self,
        path: &Path,
        file: &tokio::fs::File,
    ) -> Result<()> {
        if self.fs.path_matches_open_file(path, file).await? {
            Ok(())
        } else {
            Err(Error::Io(io::Error::other(format!(
                "part file path was replaced during download: {}",
                path.display()
            ))))
        }
    }

    fn report_part_path_mismatch(ctx: &DownloadFinishContext<'_>, error: Error) -> Error {
        ctx.progress
            .on_error(ctx.target.logical_path(), &error.to_string());
        error
    }

    async fn finish_verified_download(&self, ctx: DownloadFinishContext<'_>) -> Result<FileStats> {
        let logical_path = ctx.target.logical_path();
        let direct_path = ctx.target.direct_path();
        let part_path = ctx.target.part_path();
        let sidecar_path = ctx.target.sidecar_path();
        if let Err(error) = ctx
            .chunk_verified
            .finish_sidecar_writer(SidecarWriterShutdown::Abort)
            .await
        {
            log::warn!("Resume sidecar writer reported an earlier failure: {error}");
        }
        if let Err(error) = self
            .ensure_part_path_matches_handle(part_path, ctx.part_file)
            .await
        {
            return Err(Self::report_part_path_mismatch(&ctx, error));
        }
        if let Err(error) = self.fs.sync_open_file(ctx.part_file).await {
            let error = Error::Io(crate::fs::contextualize_io_error(
                &format!("sync partial file before publish for {logical_path}"),
                part_path,
                error,
            ));
            return Err(Self::report_part_path_mismatch(&ctx, error));
        }
        if let Err(error) = self.fs.rename_file(part_path, direct_path).await {
            return Err(Self::report_part_path_mismatch(&ctx, Error::Io(error)));
        }
        // Rename publishes the output path; this sync is the separate
        // durability acknowledgement required before completion.
        let output_parent = crate::fs::parent_or_current_dir(direct_path);
        if let Err(error) = self.fs.sync_directory(output_parent).await {
            let error = Error::Io(crate::fs::contextualize_io_error(
                &format!(
                    "output rename completed but durability acknowledgement failed for {logical_path}"
                ),
                output_parent,
                error,
            ));
            return Err(Self::report_part_path_mismatch(&ctx, error));
        }
        if let Err(error) = delete_sidecar(sidecar_path).await {
            let error = Error::Io(crate::fs::contextualize_io_error(
                &format!("output {logical_path} is durable, but resume sidecar cleanup failed for"),
                sidecar_path,
                error,
            ));
            return Err(Self::report_part_path_mismatch(&ctx, error));
        }

        let file_stats = FileStats {
            size: ctx.node.size(),
            network_bytes: ctx.stats.downloaded_bytes(),
            reused_bytes: ctx.reused_bytes,
            elapsed: ctx.stats.elapsed(),
            average_speed: ctx.stats.average_speed(),
            peak_speed: ctx.stats.peak_speed(),
            ramp_up_time: ctx.stats.time_to_80pct(),
        };
        ctx.progress.on_file_complete(logical_path, &file_stats);
        Ok(file_stats)
    }

    pub(super) async fn finish_download_result(
        &self,
        ctx: DownloadFinishContext<'_>,
        download_result: Result<()>,
    ) -> Result<FileStats> {
        let part_path = ctx.target.part_path();
        let sidecar_path = ctx.target.sidecar_path();
        let logical_path = ctx.target.logical_path();
        match download_result {
            Ok(()) => self.finish_verified_download(ctx).await,
            Err(e) => {
                if should_delete_resume_state_on_error(&self.config, &e) {
                    if let Err(error) = ctx
                        .chunk_verified
                        .finish_sidecar_writer(SidecarWriterShutdown::Abort)
                        .await
                    {
                        log::warn!("Failed to stop resume sidecar writer: {error}");
                    }
                    let _ = self.fs.remove_file(part_path).await;
                    if let Err(error) = delete_sidecar(sidecar_path).await {
                        log::warn!(
                            "Failed to clean resume sidecar after download failure: {error}"
                        );
                    }
                } else {
                    match self.fs.sync_open_file(ctx.part_file).await {
                        Ok(()) => {
                            if let Err(error) = ctx
                                .chunk_verified
                                .finish_sidecar_writer(SidecarWriterShutdown::Flush)
                                .await
                            {
                                log::warn!(
                                    "Failed to flush resume sidecar after download failure: {error}"
                                );
                            }
                        }
                        Err(sync_err) => {
                            ctx.chunk_verified
                                .finish_sidecar_writer(SidecarWriterShutdown::Abort)
                                .await
                                .unwrap_or_else(|error| {
                                    log::warn!("Failed to stop resume sidecar writer: {error}");
                                });
                            log::warn!(
                                "Failed to sync partial file {} before saving resume sidecar: {sync_err}",
                                part_path.display()
                            );
                        }
                    }
                }
                if !e.is_cancelled() {
                    ctx.progress.on_error(logical_path, &e.to_string());
                }
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::DownloadConfig;
    use crate::error::Error;
    use crate::stats::DownloadStatsTracker;

    use super::{DownloadFinishContext, should_delete_resume_state_on_error};

    #[test]
    fn cleanup_policy_preserves_recoverable_errors_by_default() {
        let config = DownloadConfig::default();

        assert!(!should_delete_resume_state_on_error(
            &config,
            &Error::Download("temporary network failure".to_string()),
        ));
        assert!(!should_delete_resume_state_on_error(
            &config,
            &Error::Cancelled,
        ));
        assert!(should_delete_resume_state_on_error(
            &config,
            &Error::Mega(mega::Error::CondensedMacMismatch),
        ));
    }

    #[test]
    fn cleanup_policy_honors_explicit_cleanup_except_cancel() {
        let config = DownloadConfig {
            cleanup_on_error: true,
            ..DownloadConfig::default()
        };

        assert!(should_delete_resume_state_on_error(
            &config,
            &Error::Download("temporary network failure".to_string()),
        ));
        assert!(!should_delete_resume_state_on_error(
            &config,
            &Error::Cancelled,
        ));
    }

    #[test]
    fn force_overwrite_keeps_destination_when_replacement_fails() {
        super::super::test_support::run_with_large_stack_current_thread_runtime(
            "force-overwrite-finalize-test",
            || async {
                let harness = super::super::test_support::FakeMegaDownloadHarness::new(
                    61,
                    300_000,
                    DownloadConfig {
                        force_overwrite: true,
                        ..DownloadConfig::default()
                    },
                )
                .await;
                tokio::fs::create_dir_all(&harness.output_dir)
                    .await
                    .unwrap();
                let output_path = harness.output_path(harness.fixture.file_name());
                let output_path_string = output_path.to_string_lossy().into_owned();
                let part_path = super::super::sidecar::part_path(&output_path_string);
                let sidecar_path = super::super::sidecar::sidecar_path(&output_path_string);
                let old_contents = b"keep this valid destination";
                tokio::fs::write(&output_path, old_contents).await.unwrap();
                let part_file = tokio::fs::File::open(&output_path).await.unwrap();
                let node = harness.node();
                let chunk_verified = super::super::callbacks::ChunkVerifiedState::new(
                    super::super::resume_tracker::ResumeTracker::new(
                        node.size(),
                        *node.condensed_mac().unwrap(),
                        vec![None; mega::mega_chunk_boundaries(node.size()).len()],
                    ),
                    super::super::sidecar_writer::LazySidecarWriter::new(
                        sidecar_path.clone(),
                        part_path.clone(),
                    )
                    .expect("sidecar writer should start"),
                );
                let progress: Arc<dyn super::super::callbacks::DownloadProgress> =
                    Arc::new(super::super::callbacks::NoProgress);
                let stats = DownloadStatsTracker::new(node.size());

                let target = super::super::path::ResolvedOutputTarget::direct(&output_path_string);
                let result = harness
                    .downloader
                    .finish_download_result(
                        DownloadFinishContext {
                            node,
                            target: &target,
                            part_file: &part_file,
                            reused_bytes: 0,
                            stats: &stats,
                            chunk_verified: &chunk_verified,
                            progress: &progress,
                        },
                        Ok(()),
                    )
                    .await;

                assert!(result.is_err());
                assert_eq!(tokio::fs::read(&output_path).await.unwrap(), old_contents);
                harness.shutdown().await;
            },
        );
    }

    #[tokio::test]
    async fn finalize_rejects_a_replaced_part_path() {
        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            64,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        tokio::fs::create_dir_all(&harness.output_dir)
            .await
            .unwrap();
        let output_path = harness.output_path("result.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        tokio::fs::write(&part_path, b"downloaded through open handle")
            .await
            .unwrap();
        let part_file = tokio::fs::File::open(&part_path).await.unwrap();
        tokio::fs::remove_file(&part_path).await.unwrap();
        tokio::fs::write(&part_path, b"replacement at part path")
            .await
            .unwrap();

        let node = harness.node();
        let chunk_verified = super::super::callbacks::ChunkVerifiedState::new(
            super::super::resume_tracker::ResumeTracker::new(
                node.size(),
                *node.condensed_mac().unwrap(),
                vec![None; mega::mega_chunk_boundaries(node.size()).len()],
            ),
            super::super::sidecar_writer::LazySidecarWriter::new(
                sidecar_path.clone(),
                part_path.clone(),
            )
            .expect("sidecar writer should start"),
        );
        let progress: Arc<dyn super::super::callbacks::DownloadProgress> =
            Arc::new(super::super::callbacks::NoProgress);
        let stats = DownloadStatsTracker::new(node.size());

        let target = super::super::path::ResolvedOutputTarget::direct(&output);
        let result = harness
            .downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress,
                },
                Ok(()),
            )
            .await;

        let error = result.expect_err("a replaced part path must not be published");
        assert!(error.to_string().contains("part file path was replaced"));
        assert_eq!(
            tokio::fs::read(&part_path).await.unwrap(),
            b"replacement at part path"
        );
        assert!(!tokio::fs::try_exists(&output_path).await.unwrap());
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn output_directory_sync_failure_is_not_reported_as_completion() {
        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            62,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        let node = harness.node();
        let output_path = harness.output_path("result.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        let part_file_path = harness.output_path("result.bin.part");
        tokio::fs::create_dir_all(part_file_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&part_file_path, b"part").await.unwrap();
        let part_file = tokio::fs::File::open(&part_file_path).await.unwrap();
        let fs = super::super::test_support::MockFileSystem::new();
        fs.fail_directory_sync("injected output directory sync failure");
        let downloader = super::super::test_support::mock_downloader(fs);
        let chunk_verified = super::super::callbacks::ChunkVerifiedState::new(
            super::super::resume_tracker::ResumeTracker::new(
                node.size(),
                *node.condensed_mac().unwrap(),
                vec![None; mega::mega_chunk_boundaries(node.size()).len()],
            ),
            super::super::sidecar_writer::LazySidecarWriter::new(
                sidecar_path.clone(),
                part_path.clone(),
            )
            .expect("sidecar writer should start"),
        );
        let progress = Arc::new(super::super::test_support::RecordingProgress::default());
        let progress_callback: Arc<dyn super::super::callbacks::DownloadProgress> =
            progress.clone();
        let stats = DownloadStatsTracker::new(node.size());

        let target = super::super::path::ResolvedOutputTarget::direct(&output);
        let result = downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress_callback,
                },
                Ok(()),
            )
            .await;

        let error = result.expect_err("directory sync failure must fail completion");
        assert!(error.to_string().contains("rename completed"));
        assert_eq!(
            progress.completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "completion callback must follow durable directory acknowledgement"
        );
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn sidecar_cleanup_failure_is_returned_after_durable_output() {
        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            63,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        let node = harness.node();
        let output_path = harness.output_path("result.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .expect("output parent should be available for sidecar setup");
        tokio::fs::write(&part_path, b"part").await.unwrap();
        let part_file = tokio::fs::File::open(&part_path).await.unwrap();
        tokio::fs::create_dir(&sidecar_path)
            .await
            .expect("directory at sidecar path should force cleanup failure");
        let fs = super::super::test_support::MockFileSystem::new();
        let downloader = super::super::test_support::mock_downloader(fs);
        let chunk_verified = super::super::callbacks::ChunkVerifiedState::new(
            super::super::resume_tracker::ResumeTracker::new(
                node.size(),
                *node.condensed_mac().unwrap(),
                vec![None; mega::mega_chunk_boundaries(node.size()).len()],
            ),
            super::super::sidecar_writer::LazySidecarWriter::new(
                sidecar_path.clone(),
                part_path.clone(),
            )
            .expect("sidecar writer should start"),
        );
        let progress = Arc::new(super::super::test_support::RecordingProgress::default());
        let progress_callback: Arc<dyn super::super::callbacks::DownloadProgress> =
            progress.clone();
        let stats = DownloadStatsTracker::new(node.size());

        let target = super::super::path::ResolvedOutputTarget::direct(&output);
        let result = downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress_callback,
                },
                Ok(()),
            )
            .await;

        let error = result.expect_err("sidecar cleanup failure must be returned");
        assert!(error.to_string().contains("output "));
        assert!(error.to_string().contains("sidecar cleanup failed"));
        assert_eq!(
            progress.completed.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "completion callback must follow sidecar cleanup"
        );
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn finish_download_result_preserves_original_error_when_sidecar_flush_fails() {
        #[derive(Default)]
        struct ErrorRecordingProgress(std::sync::Mutex<Vec<(String, String)>>);

        impl super::super::callbacks::DownloadProgress for ErrorRecordingProgress {
            fn on_error(&self, name: &str, error: &str) {
                self.0
                    .lock()
                    .unwrap()
                    .push((name.to_string(), error.to_string()));
            }
        }

        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            63,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        let node = harness.node();
        let output_path = harness.output_path("video.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&part_path, b"part").await.unwrap();
        let part_file = tokio::fs::File::open(&part_path).await.unwrap();
        tokio::fs::create_dir(&sidecar_path).await.unwrap();

        let fs = super::super::test_support::MockFileSystem::new();
        let downloader = super::super::test_support::mock_downloader(fs);
        let tracker = super::super::resume_tracker::ResumeTracker::new(
            node.size(),
            *node.condensed_mac().unwrap(),
            vec![None; mega::mega_chunk_boundaries(node.size()).len()],
        );
        let sidecar_writer = super::super::sidecar_writer::LazySidecarWriter::new(
            sidecar_path.clone(),
            part_path.clone(),
        )
        .unwrap();
        let chunk_verified =
            super::super::callbacks::ChunkVerifiedState::new(tracker, sidecar_writer);
        chunk_verified.mark_verified(0, [1u8; 16]);
        let progress = Arc::new(ErrorRecordingProgress::default());
        let progress_callback: Arc<dyn super::super::callbacks::DownloadProgress> =
            progress.clone();
        let stats = DownloadStatsTracker::new(node.size());
        let target = super::super::path::ResolvedOutputTarget::direct(&output);

        let result = downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress_callback,
                },
                Err(Error::Download("original network failure".to_string())),
            )
            .await;

        let error = result.expect_err("original download failure must be preserved");
        assert!(error.to_string().contains("original network failure"));
        assert_eq!(
            progress.0.lock().unwrap().as_slice(),
            &[(
                output.clone(),
                "Download failed: original network failure".to_string()
            )]
        );
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn finish_verified_download_syncs_open_part_file_before_rename() {
        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            65,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        let node = harness.node();
        let output_path = harness.output_path("sync-before-rename.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&part_path, b"part").await.unwrap();
        let part_file = tokio::fs::File::open(&part_path).await.unwrap();

        let fs = super::super::test_support::MockFileSystem::new();
        fs.fail_open_file_sync("injected part sync failure");
        let downloader = super::super::test_support::mock_downloader(fs);
        let chunk_verified = super::super::callbacks::ChunkVerifiedState::new(
            super::super::resume_tracker::ResumeTracker::new(
                node.size(),
                *node.condensed_mac().unwrap(),
                vec![None; mega::mega_chunk_boundaries(node.size()).len()],
            ),
            super::super::sidecar_writer::LazySidecarWriter::new(
                sidecar_path.clone(),
                part_path.clone(),
            )
            .expect("sidecar writer should start"),
        );
        let progress = Arc::new(super::super::test_support::RecordingProgress::default());
        let progress_callback: Arc<dyn super::super::callbacks::DownloadProgress> =
            progress.clone();
        let stats = DownloadStatsTracker::new(node.size());
        let target = super::super::path::ResolvedOutputTarget::direct(&output);

        let result = downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress_callback,
                },
                Ok(()),
            )
            .await;

        let error = result.expect_err("part sync failure must prevent rename and completion");
        assert!(
            error
                .to_string()
                .contains("sync partial file before publish")
        );
        assert_eq!(downloader.fs.open_file_sync_call_count(), 1);
        assert_eq!(downloader.fs.rename_call_count(), 0);
        assert_eq!(
            progress.completed.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn recoverable_error_syncs_open_part_file_without_reopening_path() {
        let harness = super::super::test_support::FakeMegaDownloadHarness::new(
            66,
            300_000,
            DownloadConfig::default(),
        )
        .await;
        let node = harness.node();
        let output_path = harness.output_path("error-open-fd-sync.bin");
        let output = output_path.to_string_lossy().into_owned();
        let part_path = super::super::sidecar::part_path(&output);
        let sidecar_path = super::super::sidecar::sidecar_path(&output);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&part_path, b"part").await.unwrap();
        let part_file = tokio::fs::File::open(&part_path).await.unwrap();

        let fs = super::super::test_support::MockFileSystem::new();
        fs.fail_open_file_sync("injected open fd sync failure");
        let downloader = super::super::test_support::mock_downloader(fs);
        let tracker = super::super::resume_tracker::ResumeTracker::new(
            node.size(),
            *node.condensed_mac().unwrap(),
            vec![None; mega::mega_chunk_boundaries(node.size()).len()],
        );
        let sidecar_writer = super::super::sidecar_writer::LazySidecarWriter::new(
            sidecar_path.clone(),
            part_path.clone(),
        )
        .unwrap();
        let chunk_verified =
            super::super::callbacks::ChunkVerifiedState::new(tracker, sidecar_writer);
        let progress: Arc<dyn super::super::callbacks::DownloadProgress> =
            Arc::new(super::super::callbacks::NoProgress);
        let stats = DownloadStatsTracker::new(node.size());
        let target = super::super::path::ResolvedOutputTarget::direct(&output);

        let result = downloader
            .finish_download_result(
                DownloadFinishContext {
                    node,
                    target: &target,
                    part_file: &part_file,
                    reused_bytes: 0,
                    stats: &stats,
                    chunk_verified: &chunk_verified,
                    progress: &progress,
                },
                Err(Error::Download("temporary failure".to_string())),
            )
            .await;

        assert!(result.is_err());
        assert_eq!(downloader.fs.open_file_sync_call_count(), 1);
        assert_eq!(downloader.fs.path_sync_call_count(), 0);
        assert!(
            !tokio::fs::try_exists(&sidecar_path).await.unwrap(),
            "sidecar must not be flushed when open part file sync fails"
        );
        harness.shutdown().await;
    }
}
