use super::*;
use crate::download::test_support::{TestDownloadPaths, sidecar_for_chunk};

#[tokio::test]
async fn load_sidecar_ignores_corrupt_or_legacy_files() {
    let paths = TestDownloadPaths::new("file.bin");
    tokio::fs::write(&paths.sidecar, b"not-postcard")
        .await
        .unwrap();
    tokio::fs::write(
        format!("{}.part.meta.bin", paths.file_string),
        b"legacy-bin",
    )
    .await
    .unwrap();
    tokio::fs::write(format!("{}.part.meta.json", paths.file_string), b"{}")
        .await
        .unwrap();

    assert!(load_sidecar(&paths.sidecar).await.is_none());
}

#[tokio::test]
async fn load_sidecar_rejects_wrong_version_and_unsorted_or_duplicate_chunks() {
    let paths = TestDownloadPaths::new("file.bin");

    let mut wrong_version = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    wrong_version.version = super::CURRENT_RESUME_SIDECAR_VERSION + 1;
    let bytes = serialize_sidecar(&wrong_version).unwrap();
    tokio::fs::write(&paths.sidecar, bytes).await.unwrap();
    assert!(load_sidecar(&paths.sidecar).await.is_none());

    let unsorted = ResumeSidecar {
        version: super::CURRENT_RESUME_SIDECAR_VERSION,
        file_size: 42,
        expected_condensed_mac: [9u8; 8],
        verified_chunks: VerifiedChunks::from_raw_for_test(vec![
            VerifiedChunkRecord {
                index: 2,
                mac: [2u8; 16],
            },
            VerifiedChunkRecord {
                index: 1,
                mac: [1u8; 16],
            },
        ]),
        part_fingerprint: None,
    };
    tokio::fs::write(&paths.sidecar, serialize_sidecar(&unsorted).unwrap())
        .await
        .unwrap();
    assert!(load_sidecar(&paths.sidecar).await.is_none());

    let duplicate = ResumeSidecar {
        verified_chunks: VerifiedChunks::from_raw_for_test(vec![
            VerifiedChunkRecord {
                index: 1,
                mac: [1u8; 16],
            },
            VerifiedChunkRecord {
                index: 1,
                mac: [2u8; 16],
            },
        ]),
        ..unsorted
    };
    tokio::fs::write(&paths.sidecar, serialize_sidecar(&duplicate).unwrap())
        .await
        .unwrap();
    assert!(load_sidecar(&paths.sidecar).await.is_none());
}

#[tokio::test]
async fn sidecar_save_round_trips_postcard_bytes() {
    let paths = TestDownloadPaths::new("file.bin");
    let sidecar = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);

    save_sidecar_atomic(&paths.sidecar, &sidecar).await.unwrap();
    let loaded = load_sidecar(&paths.sidecar).await.unwrap();
    let data = tokio::fs::read(&paths.sidecar).await.unwrap();

    assert_eq!(loaded.expected_condensed_mac, [9u8; 8]);
    assert_eq!(loaded.verified_chunks[0].index, 0);
    assert_eq!(loaded.verified_chunks[0].mac, [1u8; 16]);
    assert!(postcard::from_bytes::<ResumeSidecar>(&data).is_ok());
}

#[test]
fn serialize_sidecar_uses_the_persisted_postcard_format() {
    let sidecar = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);

    let data = serialize_sidecar(&sidecar).expect("sidecar should serialize");

    assert_eq!(data, postcard::to_stdvec(&sidecar).unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn sidecar_save_rejects_preexisting_temp_symlink() {
    use std::os::unix::fs::symlink;

    let paths = TestDownloadPaths::new("file.bin");
    let temp_path = sidecar_tmp_path(&paths.sidecar);
    let target_path = paths.file.with_file_name("target");
    let sidecar = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);
    tokio::fs::write(&target_path, b"keep target")
        .await
        .unwrap();
    symlink(&target_path, &temp_path).unwrap();

    let error = save_sidecar_atomic(&paths.sidecar, &sidecar)
        .await
        .expect_err("a pre-existing sidecar temp symlink must be rejected");

    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(tokio::fs::read(&target_path).await.unwrap(), b"keep target");
}

#[test]
fn sidecar_save_cleans_up_temp_file_on_write_failure() {
    let paths = TestDownloadPaths::new("file.bin");
    std::fs::create_dir_all(paths.sidecar.parent().unwrap()).unwrap();
    let temp_path = sidecar_tmp_path(&paths.sidecar);
    let sidecar = sidecar_for_chunk(42, [9u8; 8], 0, [1u8; 16]);

    let error = save_sidecar_atomic_sync(&paths.sidecar, &sidecar, None, |step| {
        if matches!(step, SidecarWriteStep::Write) {
            return Err(std::io::Error::other("injected write step failure"));
        }
        Ok(())
    })
    .expect_err("injected write failure must surface");

    assert!(error.to_string().contains("injected write step failure"));
    assert!(
        !temp_path.exists(),
        "temporary sidecar must be removed on failure"
    );
}
