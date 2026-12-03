use std::path::Path;

use crate::fs::FileSystem;

use super::sidecar::{
    legacy_binary_sidecar_path, legacy_json_sidecar_path, legacy_part_path,
    legacy_postcard_sidecar_path, part_path, resume_sidecar_verified_bytes_async, sidecar_path,
};

/// Classification of a file's current state on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    /// File exists with the expected size — fully downloaded.
    Complete,
    /// A `.part` file exists (partial download from a previous run).
    Partial,
    /// Neither the final file nor a `.part` file exists.
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ObservedLocalFile {
    pub final_size: Option<u64>,
    pub part_size: Option<u64>,
    pub part_allocated_bytes: Option<u64>,
    pub has_sidecar: bool,
    pub verified_resume_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectedLocalFile {
    pub status: FileStatus,
    pub existing_partial_bytes: u64,
    pub has_resume_sidecar: bool,
    pub verified_resume_bytes: u64,
}

impl Default for InspectedLocalFile {
    fn default() -> Self {
        Self {
            status: FileStatus::Missing,
            existing_partial_bytes: 0,
            has_resume_sidecar: false,
            verified_resume_bytes: 0,
        }
    }
}

pub fn classify_observed_local_file(
    observed: ObservedLocalFile,
    expected_size: u64,
    force_overwrite: bool,
) -> InspectedLocalFile {
    if force_overwrite {
        return InspectedLocalFile {
            status: FileStatus::Missing,
            ..InspectedLocalFile::default()
        };
    }

    if observed.final_size == Some(expected_size) {
        return InspectedLocalFile {
            status: FileStatus::Complete,
            ..InspectedLocalFile::default()
        };
    }

    if let Some(part_size) = observed.part_size {
        let baseline_partial_bytes = observed.part_allocated_bytes.unwrap_or({
            if observed.has_sidecar {
                observed.verified_resume_bytes
            } else {
                part_size
            }
        });
        let existing_partial_bytes = baseline_partial_bytes
            .max(observed.verified_resume_bytes)
            .min(part_size)
            .min(expected_size);
        return InspectedLocalFile {
            status: FileStatus::Partial,
            existing_partial_bytes,
            has_resume_sidecar: observed.has_sidecar,
            verified_resume_bytes: observed
                .verified_resume_bytes
                .min(part_size)
                .min(expected_size),
        };
    }

    InspectedLocalFile {
        status: FileStatus::Missing,
        ..InspectedLocalFile::default()
    }
}

async fn probe_part_metadata<F: FileSystem>(
    fs: &F,
    part_path: &Path,
    legacy_part_path: &Path,
) -> Option<(u64, Option<u64>)> {
    if let Some(fingerprint) = fs.file_fingerprint(part_path).await {
        return Some((fingerprint.len, fingerprint.allocated_bytes));
    }
    if let Some(fingerprint) = fs.file_fingerprint(legacy_part_path).await {
        return Some((fingerprint.len, fingerprint.allocated_bytes));
    }
    if let Some(size) = fs.file_size(part_path).await {
        return Some((size, None));
    }
    fs.file_size(legacy_part_path)
        .await
        .map(|size| (size, None))
}

pub async fn inspect_local_file<F: FileSystem>(
    fs: &F,
    path: &str,
    expected_size: u64,
    force_overwrite: bool,
) -> InspectedLocalFile {
    if force_overwrite {
        return InspectedLocalFile::default();
    }

    let final_size = fs.file_size(Path::new(path)).await;
    if final_size == Some(expected_size) {
        return InspectedLocalFile {
            status: FileStatus::Complete,
            ..InspectedLocalFile::default()
        };
    }

    let part_path = part_path(path);
    let legacy_part_path = legacy_part_path(path);
    let Some((part_size, part_allocated_bytes)) =
        probe_part_metadata(fs, &part_path, &legacy_part_path).await
    else {
        return InspectedLocalFile::default();
    };

    let binary_sidecar_path = sidecar_path(path);
    let legacy_postcard_sidecar_path = legacy_postcard_sidecar_path(path);
    let legacy_binary_sidecar_path = legacy_binary_sidecar_path(path);
    let legacy_sidecar_path = legacy_json_sidecar_path(path);
    let has_sidecar = fs.file_exists(&binary_sidecar_path).await
        || fs.file_exists(&legacy_postcard_sidecar_path).await
        || fs.file_exists(&legacy_binary_sidecar_path).await
        || fs.file_exists(&legacy_sidecar_path).await;
    let verified_resume_bytes = if has_sidecar {
        resume_sidecar_verified_bytes_async(path).await.unwrap_or(0)
    } else {
        0
    };

    let observed = ObservedLocalFile {
        final_size,
        part_size: Some(part_size),
        part_allocated_bytes,
        has_sidecar,
        verified_resume_bytes,
    };
    classify_observed_local_file(observed, expected_size, false)
}

#[cfg(test)]
mod tests;
