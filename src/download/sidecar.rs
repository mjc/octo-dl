use std::io;
use std::path::{Path, PathBuf};

use super::path::{artifact_path_for_path, has_reserved_artifact_name};
use super::resume_validation::CURRENT_RESUME_SIDECAR_VERSION;
use super::sidecar_store::{ResumeSidecar, load_sidecar, load_sidecar_sync};
use super::sidecar_writer::sidecar_tmp_path;

pub(super) fn part_path_for_path(path: &Path) -> PathBuf {
    let mut part = artifact_path_for_path(path).into_os_string();
    part.push(".part");
    PathBuf::from(part)
}

pub(super) fn sidecar_path_from_part(part_path: &Path) -> PathBuf {
    let mut sidecar = part_path.as_os_str().to_os_string();
    sidecar.push(".postcard");
    PathBuf::from(sidecar)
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

pub(super) async fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn remove_file_if_exists_sync(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn delete_output_artifact_sync(path: &str) -> io::Result<()> {
    if has_reserved_artifact_name(Path::new(path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved download artifact names cannot be output paths",
        ));
    }
    remove_file_if_exists_sync(Path::new(path))
}

pub fn delete_resume_artifacts_sync(path: &str) -> io::Result<()> {
    if has_reserved_artifact_name(Path::new(path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved download artifact names cannot be output paths",
        ));
    }
    let sidecar = sidecar_path(path);
    remove_file_if_exists_sync(&part_path(path))?;
    remove_file_if_exists_sync(&sidecar)?;
    remove_file_if_exists_sync(&sidecar_tmp_path(&sidecar))?;
    let parent = crate::fs::parent_or_current_dir(&sidecar);
    match crate::fs::sync_directory(parent) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(super) async fn delete_sidecar(path: &Path) -> io::Result<()> {
    remove_file_if_exists(path).await?;
    remove_file_if_exists(&sidecar_tmp_path(path)).await?;
    let parent = crate::fs::parent_or_current_dir(path).to_path_buf();
    let sync_result = tokio::task::spawn_blocking(move || crate::fs::sync_directory(&parent))
        .await
        .map_err(io::Error::other)?;
    match sync_result {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn verified_bytes_from_sidecar(sidecar: &ResumeSidecar) -> Option<u64> {
    if sidecar.version != CURRENT_RESUME_SIDECAR_VERSION {
        return None;
    }
    let boundaries = mega::mega_chunk_boundaries(sidecar.file_size);
    let mut seen = vec![false; boundaries.len()];
    Some(
        sidecar
            .verified_chunks
            .iter()
            .filter_map(|record| {
                let index = usize::try_from(record.index).ok()?;
                let boundary = boundaries.get(index)?;
                let seen_slot = seen.get_mut(index)?;
                if *seen_slot {
                    return None;
                }
                *seen_slot = true;
                Some(boundary)
            })
            .fold(0u64, |sum, chunk| sum.saturating_add(chunk.length)),
    )
}

pub fn resume_sidecar_verified_bytes(path: &str) -> Option<u64> {
    let sidecar = load_sidecar_sync(&sidecar_path(path))?;
    verified_bytes_from_sidecar(&sidecar)
}

pub(super) async fn resume_sidecar_verified_bytes_for_sidecar_async(
    sidecar_path: &Path,
) -> Option<u64> {
    let sidecar = load_sidecar(sidecar_path).await?;
    verified_bytes_from_sidecar(&sidecar)
}

pub(super) async fn delete_resume_artifacts_for_path(path: &str) -> io::Result<()> {
    if has_reserved_artifact_name(Path::new(path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved download artifact names cannot be output paths",
        ));
    }
    remove_file_if_exists(&part_path(path)).await?;
    delete_sidecar(&sidecar_path(path)).await
}

pub(super) async fn delete_download_artifacts_for_path(path: &str) -> io::Result<()> {
    if has_reserved_artifact_name(Path::new(path)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "reserved download artifact names cannot be output paths",
        ));
    }
    remove_file_if_exists(Path::new(path)).await?;
    delete_resume_artifacts_for_path(path).await
}

#[cfg(test)]
mod tests;
