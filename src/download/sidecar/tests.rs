#![allow(clippy::cast_possible_truncation)]

use super::super::sidecar_store::{
    ResumeSidecar, VerifiedChunkRecord, load_sidecar, save_sidecar_atomic,
};
use super::*;
use crate::download::test_support::TestDownloadPaths;

fn binary_sidecar_for_indices(file_size: u64, version: u32, indices: &[u32]) -> ResumeSidecar {
    ResumeSidecar {
        version,
        file_size,
        expected_condensed_mac: [9u8; 8],
        verified_chunks: indices
            .iter()
            .enumerate()
            .map(|(offset, &index)| VerifiedChunkRecord {
                index,
                mac: [offset as u8; 16],
            })
            .collect(),
        part_fingerprint: None,
    }
}

fn write_postcard_sidecar_sync(path: &Path, sidecar: &ResumeSidecar) -> io::Result<()> {
    let data = postcard::to_stdvec(sidecar).map_err(io::Error::other)?;
    std::fs::write(path, data)
}

fn expected_verified_bytes(file_size: u64, indices: &[u32]) -> u64 {
    let boundaries = mega::mega_chunk_boundaries(file_size);
    let mut seen = vec![false; boundaries.len()];
    indices
        .iter()
        .filter_map(|&index| {
            let index = usize::try_from(index).ok()?;
            let boundary = boundaries.get(index)?;
            let seen_slot = seen.get_mut(index)?;
            if *seen_slot {
                return None;
            }
            *seen_slot = true;
            Some(boundary.length)
        })
        .fold(0u64, u64::saturating_add)
}

#[tokio::test]
async fn part_path_appends_extension() {
    assert!(
        part_path("foo/bar.zip")
            .to_string_lossy()
            .ends_with(".part")
    );
    assert!(part_path("file.txt").to_string_lossy().ends_with(".part"));
    assert_ne!(part_path("foo/bar.zip"), PathBuf::from("foo/bar.zip.part"));
}

#[tokio::test]
async fn sidecar_path_uses_postcard_extension_under_artifact_dir() {
    let paths = TestDownloadPaths::new("file.bin");

    assert!(paths.sidecar.to_string_lossy().ends_with(".part.postcard"));
    assert!(
        paths
            .sidecar
            .to_string_lossy()
            .contains(".octo-dl-artifact-")
    );
}

#[tokio::test]
async fn delete_sidecar_removes_postcard_file() {
    let paths = TestDownloadPaths::new("file.bin");
    let binary = binary_sidecar_for_indices(42, CURRENT_RESUME_SIDECAR_VERSION, &[1]);

    save_sidecar_atomic(&paths.sidecar, &binary).await.unwrap();
    delete_sidecar(&paths.sidecar).await.unwrap();

    assert!(!paths.sidecar.exists());
}

mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn resume_sidecar_verified_bytes_matches_binary_chunk_oracle(
            file_size in 1u64..3_000_001,
            indices in proptest::collection::vec(0u32..32, 0..16),
        ) {
            let paths = TestDownloadPaths::new("file.bin");
            let file_path = paths.file_string;
            let sidecar = binary_sidecar_for_indices(file_size, CURRENT_RESUME_SIDECAR_VERSION, &indices);
            write_postcard_sidecar_sync(&sidecar_path(&file_path), &sidecar).unwrap();

            prop_assert_eq!(
                resume_sidecar_verified_bytes(&file_path),
                Some(expected_verified_bytes(file_size, &indices))
            );
        }

        #[test]
        fn resume_sidecar_verified_bytes_returns_none_for_non_current_versions(
            version in any::<u32>(),
            file_size in 1u64..3_000_001,
            indices in proptest::collection::vec(0u32..32, 0..16),
        ) {
            prop_assume!(version != CURRENT_RESUME_SIDECAR_VERSION);
            let paths = TestDownloadPaths::new("file.bin");
            let file_path = paths.file_string;
            let sidecar = binary_sidecar_for_indices(file_size, version, &indices);
            write_postcard_sidecar_sync(&sidecar_path(&file_path), &sidecar).unwrap();

            prop_assert_eq!(resume_sidecar_verified_bytes(&file_path), None);
        }
    }
}

#[tokio::test]
async fn delete_resume_artifacts_removes_new_artifacts_and_preserves_derived_sibling_names() {
    let paths = TestDownloadPaths::new("file.bin");
    let unhashed_part = PathBuf::from(format!("{}.part", paths.file_string));
    let unhashed_sidecar = PathBuf::from(format!("{}.part.postcard", paths.file_string));
    tokio::fs::write(&paths.part, b"partial").await.unwrap();
    tokio::fs::write(&paths.sidecar, b"{}").await.unwrap();
    tokio::fs::write(&unhashed_part, b"{}").await.unwrap();
    tokio::fs::write(&unhashed_sidecar, b"{}").await.unwrap();

    delete_resume_artifacts_for_path(&paths.file_string)
        .await
        .unwrap();

    assert!(!paths.part.exists());
    assert!(!paths.sidecar.exists());
    assert!(unhashed_part.exists());
    assert!(unhashed_sidecar.exists());
}

#[tokio::test]
async fn delete_resume_artifacts_removes_postcard_tmp_leftovers() {
    let paths = TestDownloadPaths::new("file.bin");
    let tmp_path = super::super::sidecar_writer::sidecar_tmp_path(&paths.sidecar);
    tokio::fs::write(&tmp_path, b"tmp").await.unwrap();

    delete_resume_artifacts_for_path(&paths.file_string)
        .await
        .unwrap();

    assert!(!tmp_path.exists());
}

#[tokio::test]
async fn delete_download_artifacts_removes_postcard_tmp_leftovers() {
    let paths = TestDownloadPaths::new("file.bin");
    let tmp_path = super::super::sidecar_writer::sidecar_tmp_path(&paths.sidecar);
    tokio::fs::write(&paths.file, b"final").await.unwrap();
    tokio::fs::write(&tmp_path, b"tmp").await.unwrap();

    delete_download_artifacts_for_path(&paths.file_string)
        .await
        .unwrap();

    assert!(!paths.file.exists());
    assert!(!tmp_path.exists());
}

#[tokio::test]
async fn deleting_resume_artifacts_preserves_completed_output_with_derived_name() {
    let paths = TestDownloadPaths::new("file.bin");
    let suffixes = [
        ".part",
        ".part.postcard",
        ".part.meta.bin",
        ".part.meta.json",
        ".part.postcard.tmp",
    ];
    let completed_siblings = suffixes
        .iter()
        .map(|suffix| PathBuf::from(format!("{}{suffix}", paths.file_string)))
        .collect::<Vec<_>>();
    for sibling in &completed_siblings {
        tokio::fs::write(sibling, b"verified sibling")
            .await
            .unwrap();
    }

    delete_download_artifacts_for_path(&paths.file_string)
        .await
        .unwrap();

    for sibling in completed_siblings {
        assert_eq!(tokio::fs::read(sibling).await.unwrap(), b"verified sibling");
    }
}

#[tokio::test]
async fn delete_sidecar_removes_postcard_tmp_leftovers() {
    let paths = TestDownloadPaths::new("file.bin");
    let tmp_path = super::super::sidecar_writer::sidecar_tmp_path(&paths.sidecar);
    tokio::fs::write(&paths.sidecar, b"{}").await.unwrap();
    tokio::fs::write(&tmp_path, b"tmp").await.unwrap();

    delete_sidecar(&paths.sidecar).await.unwrap();

    assert!(!paths.sidecar.exists());
    assert!(!tmp_path.exists());
}

#[tokio::test]
async fn sidecar_save_and_delete_round_trip() {
    let paths = TestDownloadPaths::new("file.bin");
    let sidecar = binary_sidecar_for_indices(42, CURRENT_RESUME_SIDECAR_VERSION, &[0]);

    save_sidecar_atomic(&paths.sidecar, &sidecar).await.unwrap();
    let loaded = load_sidecar(&paths.sidecar).await.unwrap();
    assert_eq!(loaded.file_size, sidecar.file_size);
    assert_eq!(loaded.verified_chunks.len(), 1);

    delete_sidecar(&paths.sidecar).await.unwrap();
    assert!(load_sidecar(&paths.sidecar).await.is_none());
}

#[tokio::test]
async fn deleting_sidecar_succeeds_when_parent_directory_is_missing() {
    let path = std::env::temp_dir()
        .join(format!("octo-missing-{}", uuid::Uuid::new_v4()))
        .join("nested")
        .join("file.part.postcard");

    delete_sidecar(&path).await.unwrap();
}
