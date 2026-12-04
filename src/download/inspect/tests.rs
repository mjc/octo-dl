use super::super::resume_validation::CURRENT_RESUME_SIDECAR_VERSION;
use super::super::sidecar::{part_path, sidecar_path};
use super::super::sidecar_store::{ResumeSidecar, VerifiedChunkRecord, save_sidecar_atomic};
use super::super::test_support::*;
use super::*;
use crate::{DownloadConfig, Downloader};

#[test]
fn file_status_variants() {
    assert_ne!(FileStatus::Complete, FileStatus::Partial);
    assert_ne!(FileStatus::Partial, FileStatus::Missing);
    assert_ne!(FileStatus::Complete, FileStatus::Missing);
}

mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn classify_force_overwrite_always_reports_missing(
            final_size in proptest::option::of(0u64..1_000_001),
            part_size in proptest::option::of(0u64..1_000_001),
            part_allocated_bytes in proptest::option::of(0u64..2_000_001),
            has_sidecar in any::<bool>(),
            verified_resume_bytes in 0u64..2_000_001,
            expected_size in 0u64..1_000_001,
        ) {
            let local = classify_observed_local_file(
                ObservedLocalFile {
                    final_size,
                    part_size,
                    part_allocated_bytes,
                    resume_sidecar_bytes: has_sidecar.then_some(verified_resume_bytes),
                },
                expected_size,
                true,
            );

            prop_assert_eq!(local, InspectedLocalFile::Missing);
        }

        #[test]
        fn classify_matching_final_size_is_complete_when_not_force_overwrite(
            part_size in proptest::option::of(0u64..1_000_001),
            part_allocated_bytes in proptest::option::of(0u64..2_000_001),
            has_sidecar in any::<bool>(),
            verified_resume_bytes in 0u64..2_000_001,
            expected_size in 0u64..1_000_001,
        ) {
            let local = classify_observed_local_file(
                ObservedLocalFile {
                    final_size: Some(expected_size),
                    part_size,
                    part_allocated_bytes,
                    resume_sidecar_bytes: has_sidecar.then_some(verified_resume_bytes),
                },
                expected_size,
                false,
            );

            prop_assert_eq!(local, InspectedLocalFile::Complete);
        }

        #[test]
        fn classify_partial_clamps_bytes_and_preserves_sidecar_flag(
            part_size in 0u64..1_000_001,
            expected_size in 0u64..1_000_001,
            part_allocated_bytes in proptest::option::of(0u64..2_000_001),
            has_sidecar in any::<bool>(),
            verified_resume_bytes in 0u64..2_000_001,
        ) {
            let resume_sidecar_bytes = has_sidecar.then_some(verified_resume_bytes);
            let local = classify_observed_local_file(
                ObservedLocalFile {
                    final_size: None,
                    part_size: Some(part_size),
                    part_allocated_bytes,
                    resume_sidecar_bytes,
                },
                expected_size,
                false,
            );

            let verified_clamped = verified_resume_bytes.min(part_size).min(expected_size);
            let InspectedLocalFile::Partial {
                existing_partial_bytes,
                resume_sidecar_bytes,
            } = local else {
                prop_assert!(false, "expected Partial, got {local:?}");
                unreachable!();
            };
            prop_assert_eq!(resume_sidecar_bytes, has_sidecar.then_some(verified_clamped));
            prop_assert!(existing_partial_bytes >= resume_sidecar_bytes.unwrap_or(0));
            prop_assert!(existing_partial_bytes <= part_size.min(expected_size));

            if part_allocated_bytes.is_none() && !has_sidecar {
                prop_assert_eq!(existing_partial_bytes, part_size.min(expected_size));
            }
        }
    }
}

#[tokio::test]
async fn classify_file_complete() {
    let fs = MockFileSystem::new();
    fs.add_file("movie.mkv", 1_000_000);
    let dl = mock_downloader(fs);
    assert_eq!(
        dl.inspect_local_file("movie.mkv", 1_000_000).await.status(),
        FileStatus::Complete
    );
}

#[tokio::test]
async fn classify_file_size_mismatch_checks_part() {
    let fs = MockFileSystem::new();
    fs.add_file("movie.mkv", 500);
    let dl = mock_downloader(fs);
    assert_eq!(
        dl.inspect_local_file("movie.mkv", 1_000_000).await.status(),
        FileStatus::Missing
    );
}

#[tokio::test]
async fn classify_file_partial() {
    let fs = MockFileSystem::new();
    fs.add_file(part_path("movie.mkv"), 500_000);
    let dl = mock_downloader(fs);
    assert_eq!(
        dl.inspect_local_file("movie.mkv", 1_000_000).await.status(),
        FileStatus::Partial
    );
}

#[tokio::test]
async fn classify_file_ignores_legacy_unhashed_part_and_sidecar_formats() {
    let fs = MockFileSystem::new();
    fs.add_file("movie.mkv.part", 500_000);
    fs.add_file("movie.mkv.part.postcard", 128);
    fs.add_file("movie.mkv.part.meta.json", 128);
    fs.add_file("movie.mkv.part.meta.bin", 128);
    let dl = mock_downloader(fs);
    let local = dl.inspect_local_file("movie.mkv", 1_000_000).await;

    assert_eq!(local, InspectedLocalFile::Missing);
}

#[tokio::test]
async fn classify_file_missing() {
    let fs = MockFileSystem::new();
    let dl = mock_downloader(fs);
    assert_eq!(
        dl.inspect_local_file("movie.mkv", 1_000_000).await.status(),
        FileStatus::Missing
    );
}

#[tokio::test]
async fn classify_file_force_overwrite() {
    let fs = MockFileSystem::new();
    fs.add_file("movie.mkv", 1_000_000);
    let dl = mock_downloader_force(fs);
    assert_eq!(
        dl.inspect_local_file("movie.mkv", 1_000_000).await.status(),
        FileStatus::Missing
    );
}

#[tokio::test]
async fn inspect_local_file_clamps_binary_sidecar_verified_bytes_to_part_size() {
    let dir = tempfile::tempdir().unwrap();
    let path_str = dir.path().join("movie.mkv").to_string_lossy().to_string();
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(
        part_path(&path_str),
        vec![0u8; usize_from_u64(boundaries[0].length)],
    )
    .await
    .unwrap();
    let sidecar = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac: [9u8; 8],
        verified_chunks: vec![
            VerifiedChunkRecord {
                index: boundaries[0].index,
                mac: [1u8; 16],
            },
            VerifiedChunkRecord {
                index: boundaries[1].index,
                mac: [2u8; 16],
            },
        ]
        .into_iter()
        .collect(),
        part_fingerprint: None,
    };
    tokio::fs::write(
        &sidecar_path(&path_str),
        postcard::to_stdvec(&sidecar).unwrap(),
    )
    .await
    .unwrap();

    let local = tokio_downloader()
        .inspect_local_file(&path_str, file_size)
        .await;

    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: boundaries[0].length,
            resume_sidecar_bytes: Some(boundaries[0].length),
        }
    );
}

#[tokio::test]
async fn inspect_local_file_uses_allocated_bytes_for_preallocated_sparse_part() {
    let fs = MockFileSystem::new();
    let expected_size = 1_000_000;
    let part = part_path("movie.mkv");
    fs.add_file(&part, expected_size);
    fs.add_fingerprint(
        &part,
        fingerprint_with_allocated_bytes(expected_size, Some(64 * 1024)),
    );
    let dl = mock_downloader(fs);

    let local = dl.inspect_local_file("movie.mkv", expected_size).await;

    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: 64 * 1024,
            resume_sidecar_bytes: None,
        }
    );
}

#[tokio::test]
async fn inspect_local_file_reports_exact_sized_part_as_existing_bytes_without_sidecar() {
    let fs = MockFileSystem::new();
    let expected_size = 1_000_000;
    fs.add_file(part_path("movie.mkv"), expected_size);
    let dl = mock_downloader(fs);

    let local = dl.inspect_local_file("movie.mkv", expected_size).await;

    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: expected_size,
            resume_sidecar_bytes: None,
        }
    );
}

#[tokio::test]
async fn inspect_local_file_reports_oversized_part_as_expected_existing_bytes_without_sidecar() {
    let fs = MockFileSystem::new();
    let expected_size = 1_000_000;
    fs.add_file(part_path("movie.mkv"), expected_size + 512);
    let dl = mock_downloader(fs);

    let local = dl.inspect_local_file("movie.mkv", expected_size).await;

    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: expected_size,
            resume_sidecar_bytes: None,
        }
    );
}

#[tokio::test]
async fn inspect_local_file_clamps_sidecar_verified_bytes_to_part_size() {
    let dir = tempfile::tempdir().unwrap();
    let path_str = dir.path().join("movie.mkv").to_string_lossy().to_string();
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(
        part_path(&path_str),
        vec![0u8; usize_from_u64(boundaries[0].length)],
    )
    .await
    .unwrap();
    let mut sidecar = sidecar_for_chunk(file_size, [9u8; 8], boundaries[0].index, [1u8; 16]);
    sidecar.verified_chunks = vec![
        VerifiedChunkRecord {
            index: boundaries[0].index,
            mac: [1u8; 16],
        },
        VerifiedChunkRecord {
            index: boundaries[1].index,
            mac: [2u8; 16],
        },
    ]
    .into_iter()
    .collect();
    save_sidecar_atomic(&sidecar_path(&path_str), &sidecar)
        .await
        .unwrap();

    let local = tokio_downloader()
        .inspect_local_file(&path_str, file_size)
        .await;

    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: boundaries[0].length,
            resume_sidecar_bytes: Some(boundaries[0].length),
        }
    );
}

struct CountingFs {
    inner: MockFileSystem,
    exists_calls: std::sync::Mutex<Vec<std::path::PathBuf>>,
    size_calls: std::sync::Mutex<Vec<std::path::PathBuf>>,
    fingerprint_calls: std::sync::Mutex<Vec<std::path::PathBuf>>,
}

impl CountingFs {
    fn new(inner: MockFileSystem) -> Self {
        Self {
            inner,
            exists_calls: std::sync::Mutex::new(Vec::new()),
            size_calls: std::sync::Mutex::new(Vec::new()),
            fingerprint_calls: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl FileSystem for CountingFs {
    async fn file_exists(&self, path: &std::path::Path) -> bool {
        self.exists_calls.lock().unwrap().push(path.to_path_buf());
        self.inner.file_exists(path).await
    }

    async fn file_size(&self, path: &std::path::Path) -> Option<u64> {
        self.size_calls.lock().unwrap().push(path.to_path_buf());
        self.inner.file_size(path).await
    }

    async fn file_fingerprint(&self, path: &std::path::Path) -> Option<crate::fs::FileFingerprint> {
        self.fingerprint_calls
            .lock()
            .unwrap()
            .push(path.to_path_buf());
        self.inner.file_fingerprint(path).await
    }

    async fn create_dir_all(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.inner.create_dir_all(path).await
    }

    async fn create_file(
        &self,
        path: &std::path::Path,
        size: u64,
    ) -> std::io::Result<tokio::fs::File> {
        self.inner.create_file(path, size).await
    }

    async fn open_part_file(
        &self,
        path: &std::path::Path,
        size: u64,
        preserve_existing: bool,
    ) -> std::io::Result<tokio::fs::File> {
        self.inner
            .open_part_file(path, size, preserve_existing)
            .await
    }

    async fn read_exact_at(
        &self,
        path: &std::path::Path,
        offset: u64,
        buf: &mut [u8],
    ) -> std::io::Result<()> {
        self.inner.read_exact_at(path, offset, buf).await
    }

    async fn rename_file(
        &self,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> std::io::Result<()> {
        self.inner.rename_file(from, to).await
    }

    async fn sync_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.inner.sync_file(path).await
    }

    async fn remove_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.inner.remove_file(path).await
    }
}

#[tokio::test]
async fn inspect_local_file_short_circuits_probes_for_overwrite_complete_missing_and_partial() {
    use std::path::PathBuf;

    let target = ResolvedOutputTarget::direct("movie.mkv");

    // 1. force_overwrite = true makes zero filesystem probes.
    let overwrite_fs = CountingFs::new(MockFileSystem::new());
    let local = inspect_local_file(&overwrite_fs, &target, 1_000, true).await;
    assert_eq!(local.status(), FileStatus::Missing);
    assert!(overwrite_fs.exists_calls.lock().unwrap().is_empty());
    assert!(overwrite_fs.size_calls.lock().unwrap().is_empty());
    assert!(overwrite_fs.fingerprint_calls.lock().unwrap().is_empty());

    // 2. Complete final file stops after checking final file_size.
    let complete_inner = MockFileSystem::new();
    complete_inner.add_file("movie.mkv", 1_000);
    let complete_fs = CountingFs::new(complete_inner);
    let local = inspect_local_file(&complete_fs, &target, 1_000, false).await;
    assert_eq!(local.status(), FileStatus::Complete);
    assert_eq!(complete_fs.size_calls.lock().unwrap().len(), 1);
    assert!(complete_fs.fingerprint_calls.lock().unwrap().is_empty());
    assert!(complete_fs.exists_calls.lock().unwrap().is_empty());

    // 3. Missing final and part file performs zero sidecar existence probes.
    let missing_fs = CountingFs::new(MockFileSystem::new());
    let local = inspect_local_file(&missing_fs, &target, 1_000, false).await;
    assert_eq!(local.status(), FileStatus::Missing);
    assert!(missing_fs.exists_calls.lock().unwrap().is_empty());

    // 4. Partial file with primary part fingerprint skips redundant part file_size probes.
    let partial_inner = MockFileSystem::new();
    partial_inner.add_fingerprint(
        part_path("movie.mkv"),
        fingerprint_with_allocated_bytes(500, Some(256)),
    );
    let partial_fs = CountingFs::new(partial_inner);
    let local = inspect_local_file(&partial_fs, &target, 1_000, false).await;
    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: 256,
            resume_sidecar_bytes: None,
        }
    );
    assert_eq!(
        partial_fs.size_calls.lock().unwrap().as_slice(),
        &[PathBuf::from("movie.mkv")]
    );
    assert_eq!(
        partial_fs.fingerprint_calls.lock().unwrap().as_slice(),
        &[part_path("movie.mkv")]
    );
}

#[tokio::test]
async fn inspect_local_file_reads_rooted_part_and_sidecar_not_cwd() {
    let cwd_dir = tempfile::tempdir().unwrap();
    let _cwd = crate::test_support::CurrentDirGuard::set(cwd_dir.path());
    let root_dir = tempfile::tempdir().unwrap();
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);

    let config = DownloadConfig {
        path: Some(crate::NonEmptyPath::new(root_dir.path().to_string_lossy()).unwrap()),
        ..DownloadConfig::default()
    };
    let http = mega::http_client_builder().unwrap().build().unwrap();
    let client = mega::Client::builder().build(http).unwrap();
    let downloader = Downloader::new(client, config);
    let target = downloader.resolve_output_target("sub/movie.mkv").unwrap();
    tokio::fs::create_dir_all(target.direct_path().parent().unwrap())
        .await
        .unwrap();
    tokio::fs::write(
        target.part_path(),
        vec![0u8; usize_from_u64(boundaries[0].length)],
    )
    .await
    .unwrap();
    let sidecar = ResumeSidecar {
        version: CURRENT_RESUME_SIDECAR_VERSION,
        file_size,
        expected_condensed_mac: [9u8; 8],
        verified_chunks: vec![VerifiedChunkRecord {
            index: 0,
            mac: [1u8; 16],
        }]
        .into_iter()
        .collect(),
        part_fingerprint: None,
    };
    save_sidecar_atomic(target.sidecar_path(), &sidecar)
        .await
        .unwrap();

    let local = downloader
        .inspect_local_file("sub/movie.mkv", file_size)
        .await;
    assert_eq!(
        local,
        InspectedLocalFile::Partial {
            existing_partial_bytes: boundaries[0].length,
            resume_sidecar_bytes: Some(boundaries[0].length),
        }
    );
}
