use std::sync::Arc;

use super::super::sidecar::load_sidecar;
use super::super::sidecar_writer::wait_for_persist_event;
use super::{
    ChunkVerifiedState, DownloadCallbackState, LazySidecarWriter, NoProgress,
    ProgressCallbackState, ResumeTracker, SidecarWriterShutdown,
};
use crate::download::{part_path, sidecar_path};

#[test]
fn no_progress_is_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<NoProgress>();
}

#[test]
fn download_callbacks_avoid_per_chunk_durable_syncs() {
    let callbacks = DownloadCallbackState::new(
        ProgressCallbackState::new("file.bin".to_string(), 1024, 0, Arc::new(NoProgress)),
        ChunkVerifiedState::new(
            ResumeTracker::new(1024, [0; 8], &[None; 1]),
            LazySidecarWriter::new("file.bin.part.postcard".into(), "file.bin.part".into())
                .expect("sidecar writer should start"),
        ),
    );

    assert!(!mega::ParallelDownloadCallbacks::tracks_chunk_verification(
        &callbacks
    ));
}

#[tokio::test]
async fn chunk_verified_persists_incremental_without_fingerprint_and_final_with_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(&part_path, vec![0_u8; usize::try_from(file_size).unwrap()])
        .await
        .unwrap();

    let writer = LazySidecarWriter::new_with_checkpoint_interval(
        sidecar_path.clone(),
        part_path.clone(),
        std::time::Duration::ZERO,
    )
    .expect("sidecar writer should start");
    let persist_events = writer.persist_event_listener();
    let verified = ChunkVerifiedState::new(
        ResumeTracker::new(file_size, [9_u8; 8], &vec![None; boundaries.len()]),
        writer,
    );

    verified.mark_verified(boundaries[0].index, [1_u8; 16]);
    assert!(wait_for_persist_event(persist_events.clone()).await);
    let first = load_sidecar(&sidecar_path)
        .await
        .expect("first verified chunk should be persisted");
    assert_eq!(first.verified_chunks.len(), 1);
    assert_eq!(first.verified_chunks[0].index, boundaries[0].index);
    assert_eq!(first.verified_chunks[0].mac, [1_u8; 16]);
    assert!(
        first.part_fingerprint.is_none(),
        "unsynced mid-transfer checkpoints must omit part_fingerprint"
    );

    verified.mark_verified(boundaries[1].index, [2_u8; 16]);
    assert!(wait_for_persist_event(persist_events).await);
    let second = load_sidecar(&sidecar_path)
        .await
        .expect("second verified chunk should be persisted");
    assert_eq!(second.verified_chunks.len(), 2);
    assert_eq!(second.verified_chunks[0].index, boundaries[0].index);
    assert_eq!(second.verified_chunks[0].mac, [1_u8; 16]);
    assert_eq!(second.verified_chunks[1].index, boundaries[1].index);
    assert_eq!(second.verified_chunks[1].mac, [2_u8; 16]);
    assert!(
        second.part_fingerprint.is_none(),
        "unsynced mid-transfer checkpoints must omit part_fingerprint"
    );

    verified
        .finish_sidecar_writer(SidecarWriterShutdown::Flush)
        .await
        .unwrap();
    let flushed = load_sidecar(&sidecar_path)
        .await
        .expect("final flush should persist sidecar");
    assert_eq!(flushed.verified_chunks.len(), 2);
    assert!(
        flushed.part_fingerprint.is_some(),
        "final flush after part sync should capture part_fingerprint"
    );
}

#[tokio::test]
async fn chunk_verified_debounces_incremental_checkpoints_until_flush() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(&part_path, vec![0_u8; usize::try_from(file_size).unwrap()])
        .await
        .unwrap();

    let writer = LazySidecarWriter::new_with_checkpoint_interval(
        sidecar_path.clone(),
        part_path.clone(),
        std::time::Duration::from_secs(60),
    )
    .expect("sidecar writer should start");
    let verified = ChunkVerifiedState::new(
        ResumeTracker::new(file_size, [9_u8; 8], &vec![None; boundaries.len()]),
        writer,
    );

    verified.mark_verified(boundaries[0].index, [1_u8; 16]);
    verified.mark_verified(boundaries[1].index, [2_u8; 16]);
    assert!(
        !tokio::fs::try_exists(&sidecar_path).await.unwrap(),
        "rapid chunk marks inside the debounce window must not write per-chunk sidecars"
    );

    verified
        .finish_sidecar_writer(SidecarWriterShutdown::Flush)
        .await
        .unwrap();
    let flushed = load_sidecar(&sidecar_path)
        .await
        .expect("flush should persist all debounced verified chunks immediately");
    assert_eq!(flushed.verified_chunks.len(), 2);
    assert!(flushed.part_fingerprint.is_some());
}

#[tokio::test]
async fn chunk_verified_flush_persists_queued_sidecar_updates() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    let file_size = 300_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(&part_path, vec![0_u8; usize::try_from(file_size).unwrap()])
        .await
        .unwrap();

    let verified = ChunkVerifiedState::new(
        ResumeTracker::new(file_size, [9_u8; 8], &vec![None; boundaries.len()]),
        LazySidecarWriter::new(sidecar_path.clone(), part_path.clone())
            .expect("sidecar writer should start"),
    );

    verified.mark_verified(boundaries[0].index, [1_u8; 16]);
    verified.mark_verified(boundaries[1].index, [2_u8; 16]);
    verified
        .finish_sidecar_writer(SidecarWriterShutdown::Flush)
        .await
        .unwrap();

    let first = load_sidecar(&sidecar_path)
        .await
        .expect("queued verified chunks should persist when the writer flushes");
    assert_eq!(first.verified_chunks[0].index, boundaries[0].index);
    assert_eq!(first.verified_chunks[0].mac, [1_u8; 16]);
    assert_eq!(first.verified_chunks[1].index, boundaries[1].index);
    assert_eq!(first.verified_chunks[1].mac, [2_u8; 16]);
    assert!(first.part_fingerprint.is_some());
}

#[tokio::test]
async fn chunk_verified_replaces_existing_sidecar_record_without_duplication() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    tokio::fs::write(&part_path, vec![0_u8; 300_000])
        .await
        .unwrap();

    let verified = ChunkVerifiedState::new(
        ResumeTracker::new(300_000, [9_u8; 8], &[None; 1]),
        LazySidecarWriter::new(sidecar_path.clone(), part_path)
            .expect("sidecar writer should start"),
    );

    verified.mark_verified(0, [1_u8; 16]);
    verified.mark_verified(0, [7_u8; 16]);
    verified
        .finish_sidecar_writer(SidecarWriterShutdown::Flush)
        .await
        .unwrap();

    let sidecar = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(sidecar.verified_chunks.len(), 1);
    assert_eq!(sidecar.verified_chunks[0].index, 0);
    assert_eq!(sidecar.verified_chunks[0].mac, [7_u8; 16]);
}

#[tokio::test]
async fn chunk_verified_flush_keeps_sidecar_chunks_sorted_after_out_of_order_marks() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file.bin");
    let file_path = file_path.to_string_lossy().into_owned();
    let part_path = part_path(&file_path);
    let sidecar_path = sidecar_path(&file_path);
    let file_size = 3_000_000_u64;
    let boundaries = mega::mega_chunk_boundaries(file_size);
    tokio::fs::write(&part_path, vec![0_u8; usize::try_from(file_size).unwrap()])
        .await
        .unwrap();

    let verified = ChunkVerifiedState::new(
        ResumeTracker::new(file_size, [9_u8; 8], &vec![None; boundaries.len()]),
        LazySidecarWriter::new(sidecar_path.clone(), part_path)
            .expect("sidecar writer should start"),
    );

    verified.mark_verified(boundaries[2].index, [3_u8; 16]);
    verified.mark_verified(boundaries[0].index, [1_u8; 16]);
    verified.mark_verified(boundaries[1].index, [2_u8; 16]);
    verified
        .finish_sidecar_writer(SidecarWriterShutdown::Flush)
        .await
        .unwrap();

    let sidecar = load_sidecar(&sidecar_path).await.unwrap();
    assert_eq!(
        sidecar
            .verified_chunks
            .iter()
            .map(|record| (record.index, record.mac))
            .collect::<Vec<_>>(),
        vec![
            (boundaries[0].index, [1_u8; 16]),
            (boundaries[1].index, [2_u8; 16]),
            (boundaries[2].index, [3_u8; 16]),
        ]
    );
}

mod cumulative_progress_tests {
    use super::super::CumulativeProgress;
    use proptest::{collection::vec, prelude::*};

    #[test]
    fn cumulative_progress_yields_true_deltas() {
        let tracker = CumulativeProgress::with_high_water(0);
        assert_eq!(tracker.delta(100), 100);
        assert_eq!(tracker.delta(350), 250);
        assert_eq!(tracker.delta(700), 350);
        assert_eq!(tracker.delta(1_000), 300);
    }

    #[test]
    fn cumulative_progress_ignores_regressions() {
        let tracker = CumulativeProgress::with_high_water(0);
        assert_eq!(tracker.delta(200), 200);
        assert_eq!(tracker.delta(150), 0);
        assert_eq!(tracker.delta(250), 50);
    }

    #[test]
    fn cumulative_progress_can_start_after_reused_bytes() {
        let tracker = CumulativeProgress::with_high_water(500);
        assert_eq!(tracker.delta(500), 0);
        assert_eq!(tracker.delta(700), 200);
    }

    #[test]
    fn cumulative_progress_ignores_duplicate_or_out_of_order_totals_after_high_water() {
        let tracker = CumulativeProgress::with_high_water(1_024);
        assert_eq!(tracker.delta(1_024), 0);
        assert_eq!(tracker.delta(1_023), 0);
        assert_eq!(tracker.delta(1_280), 256);
        assert_eq!(tracker.delta(1_152), 0);
        assert_eq!(tracker.delta(1_536), 256);
    }

    proptest! {
        #[test]
        fn cumulative_progress_matches_max_tracking_oracle(
            initial_high_water in any::<u64>(),
            cumulatives in vec(any::<u64>(), 0..64),
        ) {
            let tracker = CumulativeProgress::with_high_water(initial_high_water);
            let mut expected_high_water = initial_high_water;

            for cumulative in cumulatives {
                let expected_delta = cumulative.saturating_sub(expected_high_water);
                prop_assert_eq!(tracker.delta(cumulative), expected_delta);
                expected_high_water = expected_high_water.max(cumulative);
            }
        }

        #[test]
        fn cumulative_progress_total_growth_matches_final_high_water(
            initial_high_water in any::<u64>(),
            cumulatives in vec(any::<u64>(), 0..64),
        ) {
            let tracker = CumulativeProgress::with_high_water(initial_high_water);
            let total_delta: u128 = cumulatives
                .iter()
                .map(|&cumulative| u128::from(tracker.delta(cumulative)))
                .sum();
            let final_high_water = cumulatives
                .iter()
                .copied()
                .fold(initial_high_water, u64::max);

            prop_assert_eq!(
                total_delta,
                u128::from(final_high_water.saturating_sub(initial_high_water))
            );
        }
    }
}
