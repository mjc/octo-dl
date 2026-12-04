use super::super::sidecar::{VerifiedChunkRecord, VerifiedChunks, load_sidecar, sidecar_tmp_path};
use crate::download::test_support::sidecar_for_chunk;
use crate::download::{part_path, sidecar_path};
use crate::fs::{FileFingerprint, FileSystem, TokioFileSystem};
use proptest::prelude::*;

use super::{
    LazySidecarWriter, ResumeSidecar, ResumeTracker, SidecarFailurePoint, SidecarGeneration,
    SidecarWriterShutdown, fingerprint_part_sync,
};

#[tokio::test]
async fn malformed_path_cannot_panic_worker_startup() {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        LazySidecarWriter::new("invalid\0name".into(), "partial.bin".into())
    }));
    assert!(
        result.is_ok(),
        "worker startup must not panic on a malformed path"
    );
    let writer = match result.unwrap() {
        Ok(writer) => writer,
        Err(error) => panic!("worker thread should start: {error}"),
    };
    writer.finish(SidecarWriterShutdown::Abort).await.unwrap();
}

fn sidecar_with_chunks(file_size: u64, chunks: &[(u32, [u8; 16])]) -> ResumeSidecar {
    let (&(first_index, first_mac), rest) = chunks
        .split_first()
        .expect("sidecar test fixtures require at least one chunk");
    let mut sidecar = sidecar_for_chunk(file_size, [9u8; 8], first_index, first_mac);
    sidecar.verified_chunks = std::iter::once((first_index, first_mac))
        .chain(rest.iter().copied())
        .map(|(index, mac)| VerifiedChunkRecord { index, mac })
        .collect();
    sidecar
}

#[tokio::test]
async fn sidecar_writer_persists_verified_snapshots_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let part_path = dir.path().join("file.bin.part");
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path.clone())
        .expect("sidecar writer should start");
    let first = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    let second = sidecar_with_chunks(42, &[(0, [1u8; 16]), (1, [2u8; 16])]);

    writer.persist_verified_snapshot(SidecarGeneration::new(1), first);
    writer.persist_verified_snapshot(SidecarGeneration::new(2), second.clone());
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();

    let loaded = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(loaded.verified_chunks, second.verified_chunks);
    assert_eq!(
        loaded.part_fingerprint,
        TokioFileSystem::new().file_fingerprint(&part_path).await
    );
}

#[tokio::test]
async fn sidecar_writer_saves_snapshot_without_fingerprint_when_part_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let part_path = dir.path().join("file.bin.part");
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path.clone())
        .expect("sidecar writer should start");
    let mut snapshot = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    snapshot.part_fingerprint = Some(FileFingerprint {
        len: 999,
        modified_ns: 999,
        allocated_bytes: Some(999),
        dev: None,
        ino: None,
    });

    writer.persist_verified_snapshot(SidecarGeneration::new(1), snapshot);
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();

    let loaded = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(loaded.verified_chunks.len(), 1);
    assert_eq!(loaded.part_fingerprint, None);
}

#[tokio::test]
async fn sidecar_writer_allows_equal_generation_for_final_flush() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let part_path = dir.path().join("file.bin.part");
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path)
        .expect("sidecar writer should start");
    let first = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    let final_snapshot = sidecar_with_chunks(42, &[(0, [1u8; 16]), (1, [2u8; 16])]);

    writer.persist_verified_snapshot(SidecarGeneration::new(2), first);
    writer.persist_final_snapshot(SidecarGeneration::new(2), final_snapshot.clone());
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();

    let loaded = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(loaded.verified_chunks, final_snapshot.verified_chunks);
}

#[tokio::test]
async fn sidecar_writer_rejects_older_final_snapshot_after_newer_generation() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let part_path = dir.path().join("file.bin.part");
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path)
        .expect("sidecar writer should start");
    let older = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    let newer = sidecar_with_chunks(42, &[(0, [1u8; 16]), (1, [2u8; 16])]);

    writer.persist_verified_snapshot(SidecarGeneration::new(3), newer.clone());
    writer.persist_final_snapshot(SidecarGeneration::new(2), older);
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();

    let loaded = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(loaded.verified_chunks, newer.verified_chunks);
}

#[tokio::test]
async fn sidecar_writer_rejects_older_verified_snapshot_after_newer_generation() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path)
        .expect("sidecar writer should start");
    let first_snapshot = sidecar_for_chunk(300_000, [9_u8; 8], 1, [1_u8; 16]);
    let second_snapshot = sidecar_with_chunks(300_000, &[(1, [1_u8; 16]), (2, [2_u8; 16])]);

    writer.persist_verified_snapshot(SidecarGeneration::new(2), second_snapshot);
    writer.persist_verified_snapshot(SidecarGeneration::new(1), first_snapshot);
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();

    let loaded = load_sidecar(&sidecar_path)
        .await
        .expect("sidecar should be present after both writes");
    assert_eq!(
        loaded.verified_chunks.len(),
        2,
        "an older snapshot must not overwrite newer trusted-chunk state"
    );
    assert_eq!(loaded.verified_chunks[0].index, 1);
    assert_eq!(loaded.verified_chunks[0].mac, [1_u8; 16]);
    assert_eq!(loaded.verified_chunks[1].index, 2);
    assert_eq!(loaded.verified_chunks[1].mac, [2_u8; 16]);
}

#[tokio::test]
async fn sidecar_writer_ignores_persist_requests_after_finish() {
    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let part_path = dir.path().join("file.bin.part");
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path)
        .expect("sidecar writer should start");
    let first = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    let second = sidecar_with_chunks(42, &[(0, [1u8; 16]), (1, [2u8; 16])]);

    writer.persist_verified_snapshot(SidecarGeneration::new(1), first.clone());
    writer.finish(SidecarWriterShutdown::Flush).await.unwrap();
    writer.persist_verified_snapshot(SidecarGeneration::new(2), second);

    let loaded = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(loaded.verified_chunks, first.verified_chunks);
}

#[tokio::test]
async fn sync_and_fingerprint_part_reports_missing_files_as_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.part");

    assert_eq!(fingerprint_part_sync(&missing), None);
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_writer_rejects_preexisting_temp_symlink() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let sidecar_path = dir.path().join("file.bin.part.postcard");
    let temp_path = sidecar_tmp_path(&sidecar_path);
    let target_path = dir.path().join("target");
    let part_path = dir.path().join("file.bin.part");
    let snapshot = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    tokio::fs::write(&part_path, b"partial").await.unwrap();
    tokio::fs::write(&target_path, b"keep target")
        .await
        .unwrap();
    symlink(&target_path, &temp_path).unwrap();

    let writer = LazySidecarWriter::new(sidecar_path.clone(), part_path)
        .expect("sidecar writer should start");
    writer.persist_verified_snapshot(SidecarGeneration::new(1), snapshot);
    writer
        .finish(SidecarWriterShutdown::Flush)
        .await
        .expect_err("pre-existing temp symlink should fail the durable flush");

    assert!(!sidecar_path.exists());
    assert_eq!(tokio::fs::read(&target_path).await.unwrap(), b"keep target");
}

#[tokio::test]
async fn sidecar_publication_failures_are_reported_and_restart_can_persist() {
    for failpoint in [
        SidecarFailurePoint::Write,
        SidecarFailurePoint::FileSync,
        SidecarFailurePoint::Rename,
        SidecarFailurePoint::DirectorySync,
        SidecarFailurePoint::WorkerDisconnect,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let sidecar_path = dir.path().join("file.bin.part.postcard");
        let part_path = dir.path().join("file.bin.part");
        tokio::fs::write(&part_path, b"partial").await.unwrap();
        let snapshot = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
        let writer = LazySidecarWriter::new_with_failpoint(
            sidecar_path.clone(),
            part_path.clone(),
            failpoint,
        )
        .unwrap();
        writer.persist_verified_snapshot(SidecarGeneration::new(1), snapshot.clone());
        writer
            .finish(SidecarWriterShutdown::Flush)
            .await
            .expect_err("injected publication boundary must fail the flush acknowledgement");

        // Before restarting, the failed write may expose no sidecar or one
        // complete atomically-published generation, never a partial record.
        let published = tokio::fs::try_exists(&sidecar_path).await.unwrap();
        assert_eq!(
            published,
            failpoint == SidecarFailurePoint::DirectorySync,
            "unexpected visible publication after {failpoint:?}"
        );
        if published {
            let visible = load_sidecar(&sidecar_path)
                .await
                .expect("a visible sidecar after failed durability sync must parse");
            assert_eq!(visible.verified_chunks, snapshot.verified_chunks);
        }

        // A fresh worker can publish a new durable generation after each
        // failure boundary, including after an uncertain directory sync.
        let restarted = LazySidecarWriter::new(sidecar_path.clone(), part_path)
            .expect("restart worker should start");
        restarted.persist_verified_snapshot(SidecarGeneration::new(2), snapshot.clone());
        restarted
            .finish(SidecarWriterShutdown::Flush)
            .await
            .expect("restarted worker should durably publish a snapshot");
        let loaded = load_sidecar(&sidecar_path)
            .await
            .expect("restart must leave a readable sidecar");
        assert_eq!(
            loaded.verified_chunks, snapshot.verified_chunks,
            "{failpoint:?}"
        );
    }
}

fn expected_verified_chunks(chunk_macs: &[Option<[u8; 16]>]) -> VerifiedChunks {
    chunk_macs
        .iter()
        .enumerate()
        .filter_map(|(index, mac)| {
            mac.map(|mac| VerifiedChunkRecord {
                index: u32::try_from(index).unwrap(),
                mac,
            })
        })
        .collect()
}

proptest! {
    #[test]
    fn resume_tracker_snapshot_matches_latest_verified_state(
        initial in proptest::collection::vec(proptest::option::of(any::<[u8; 16]>()), 0..16),
        updates in proptest::collection::vec((0usize..32, any::<[u8; 16]>()), 0..32),
    ) {
        let mut tracker = ResumeTracker::new(300_000, [9_u8; 8], &initial);
        let mut expected = initial;

        for (raw_index, mac) in updates {
            let changed = expected.get_mut(raw_index).is_some_and(|slot| {
                let changed = slot.as_ref() != Some(&mac);
                if changed {
                    *slot = Some(mac);
                }
                changed
            });
            prop_assert_eq!(tracker.mark_verified(u32::try_from(raw_index).unwrap(), mac), changed);
        }

        let snapshot = tracker.snapshot();
        prop_assert_eq!(snapshot.file_size, 300_000);
        prop_assert_eq!(snapshot.expected_condensed_mac, [9_u8; 8]);
        prop_assert_eq!(snapshot.verified_chunks, expected_verified_chunks(&expected));
    }
}

#[test]
fn resume_tracker_rejects_out_of_range_chunk_indexes() {
    let mut tracker = ResumeTracker::new(300_000, [9_u8; 8], &[None; 2]);

    assert!(!tracker.mark_verified(5, [1_u8; 16]));
    assert!(tracker.snapshot().verified_chunks.is_empty());
}
