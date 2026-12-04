use std::io;
use std::path::{Path, PathBuf};

use super::path::{artifact_path_with_suffix, has_reserved_artifact_name};
use super::sidecar_store::{ResumeSidecar, load_sidecar, load_sidecar_sync, sidecar_tmp_path};

pub(super) fn part_path_for_path(path: &Path) -> PathBuf {
    artifact_path_with_suffix(path, ".part")
}

pub(super) fn sidecar_path_from_part(part_path: &Path) -> PathBuf {
    part_path.with_added_extension("postcard")
}

pub fn part_path(path: &str) -> PathBuf {
    part_path_for_path(Path::new(path))
}

pub fn sidecar_path(path: &str) -> PathBuf {
    sidecar_path_from_part(&part_path(path))
}

pub fn has_resume_sidecar(path: &str) -> bool {
    sidecar_path(path).exists()
}

fn ignore_not_found(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn ignore_not_found_removed(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn ensure_not_reserved_output_path(path: &str) -> io::Result<()> {
    if has_reserved_artifact_name(Path::new(path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved download artifact names cannot be output paths",
        ));
    }
    Ok(())
}

pub(super) async fn remove_file_if_exists(path: &Path) -> io::Result<bool> {
    ignore_not_found_removed(tokio::fs::remove_file(path).await)
}

#[cfg(any(feature = "tui", test))]
fn remove_file_if_exists_sync(path: &Path) -> io::Result<bool> {
    ignore_not_found_removed(std::fs::remove_file(path))
}

#[cfg(any(feature = "tui", test))]
pub fn delete_output_artifact_sync(path: &str) -> io::Result<()> {
    ensure_not_reserved_output_path(path)?;
    remove_file_if_exists_sync(Path::new(path)).map(|_| ())
}

#[cfg(any(feature = "tui", test))]
pub fn delete_resume_artifacts_sync(path: &str) -> io::Result<()> {
    ensure_not_reserved_output_path(path)?;
    let part = part_path(path);
    let sidecar = sidecar_path_from_part(&part);
    let removed_part = remove_file_if_exists_sync(&part)?;
    let removed_sidecar = remove_file_if_exists_sync(&sidecar)?;
    let removed_tmp = remove_file_if_exists_sync(&sidecar_tmp_path(&sidecar))?;
    if !removed_part && !removed_sidecar && !removed_tmp {
        return Ok(());
    }
    let parent = crate::fs::parent_or_current_dir(&sidecar);
    ignore_not_found(crate::fs::sync_directory(parent))
}

pub(super) async fn delete_sidecar(path: &Path) -> io::Result<()> {
    let removed = remove_file_if_exists(path).await?;
    let removed_tmp = remove_file_if_exists(&sidecar_tmp_path(path)).await?;
    if !removed && !removed_tmp {
        return Ok(());
    }
    let parent = crate::fs::parent_or_current_dir(path).to_path_buf();
    let sync_result = tokio::task::spawn_blocking(move || crate::fs::sync_directory(&parent))
        .await
        .map_err(io::Error::other)?;
    ignore_not_found(sync_result)
}

fn verified_bytes_from_sidecar(sidecar: &ResumeSidecar) -> u64 {
    let mut records = sidecar.verified_chunks.iter().peekable();
    let mut total = 0u64;
    for (index, chunk) in mega::mega_chunk_boundaries_iter(sidecar.file_size).enumerate() {
        let Ok(chunk_index) = u32::try_from(index) else {
            break;
        };
        while records
            .peek()
            .is_some_and(|record| record.index < chunk_index)
        {
            records.next();
        }
        if records
            .peek()
            .is_some_and(|record| record.index == chunk_index)
        {
            total = total.saturating_add(chunk.length);
            while records
                .peek()
                .is_some_and(|record| record.index == chunk_index)
            {
                records.next();
            }
        }
        if records.peek().is_none() {
            break;
        }
    }
    total
}

pub fn resume_sidecar_verified_bytes(path: &str) -> Option<u64> {
    let sidecar = load_sidecar_sync(&sidecar_path(path))?;
    Some(verified_bytes_from_sidecar(&sidecar))
}

pub(super) async fn resume_sidecar_verified_bytes_for_sidecar_async(
    sidecar_path: &Path,
) -> Option<u64> {
    let sidecar = load_sidecar(sidecar_path).await?;
    Some(verified_bytes_from_sidecar(&sidecar))
}

/// Deletes resumable download artifacts for a final output path.
///
/// # Errors
///
/// Returns an error when an artifact cannot be removed.
pub async fn delete_resume_artifacts(path: &str) -> io::Result<()> {
    ensure_not_reserved_output_path(path)?;
    let part = part_path(path);
    let sidecar = sidecar_path_from_part(&part);
    remove_file_if_exists(&part).await?;
    delete_sidecar(&sidecar).await
}

/// Deletes the final output and resumable download artifacts for a path.
///
/// # Errors
///
/// Returns an error when an artifact cannot be removed.
pub async fn delete_download_artifacts(path: &str) -> io::Result<()> {
    ensure_not_reserved_output_path(path)?;
    remove_file_if_exists(Path::new(path)).await?;
    delete_resume_artifacts(path).await
}

#[cfg(test)]
mod tests;
