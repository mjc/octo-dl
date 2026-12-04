use std::path::Path;

use crate::fs::FileSystem;

use super::path::ResolvedOutputTarget;
use super::sidecar::resume_sidecar_verified_bytes_for_sidecar_async;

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
    pub resume_sidecar_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectedLocalFile {
    #[default]
    Missing,
    Complete,
    Partial {
        existing_partial_bytes: u64,
        resume_sidecar_bytes: Option<u64>,
    },
}

impl InspectedLocalFile {
    #[cfg(test)]
    #[must_use]
    pub const fn status(self) -> FileStatus {
        match self {
            Self::Missing => FileStatus::Missing,
            Self::Complete => FileStatus::Complete,
            Self::Partial { .. } => FileStatus::Partial,
        }
    }
}

pub fn classify_observed_local_file(
    observed: ObservedLocalFile,
    expected_size: u64,
    force_overwrite: bool,
) -> InspectedLocalFile {
    if force_overwrite {
        return InspectedLocalFile::Missing;
    }

    if observed.final_size == Some(expected_size) {
        return InspectedLocalFile::Complete;
    }

    if let Some(part_size) = observed.part_size {
        let verified_resume_bytes = observed.resume_sidecar_bytes.unwrap_or(0);
        let baseline_partial_bytes = observed.part_allocated_bytes.unwrap_or_else(|| {
            if observed.resume_sidecar_bytes.is_some() {
                verified_resume_bytes
            } else {
                part_size
            }
        });
        let existing_partial_bytes = baseline_partial_bytes
            .max(verified_resume_bytes)
            .min(part_size)
            .min(expected_size);
        return InspectedLocalFile::Partial {
            existing_partial_bytes,
            resume_sidecar_bytes: observed
                .resume_sidecar_bytes
                .map(|bytes| bytes.min(part_size).min(expected_size)),
        };
    }

    InspectedLocalFile::Missing
}

async fn probe_part_metadata<F: FileSystem>(
    fs: &F,
    part_path: &Path,
) -> Option<(u64, Option<u64>)> {
    if let Some(fingerprint) = fs.file_fingerprint(part_path).await {
        return Some((fingerprint.len, fingerprint.allocated_bytes));
    }
    fs.file_size(part_path).await.map(|size| (size, None))
}

pub(super) async fn inspect_local_file<F: FileSystem>(
    fs: &F,
    target: &ResolvedOutputTarget,
    expected_size: u64,
    force_overwrite: bool,
) -> InspectedLocalFile {
    if force_overwrite {
        return InspectedLocalFile::default();
    }

    let final_size = fs.file_size(target.direct_path()).await;
    if final_size == Some(expected_size) {
        return InspectedLocalFile::Complete;
    }

    let Some((part_size, part_allocated_bytes)) = probe_part_metadata(fs, target.part_path()).await
    else {
        return InspectedLocalFile::Missing;
    };

    let sidecar_path = target.sidecar_path();
    let resume_sidecar_bytes = if fs.file_exists(sidecar_path).await {
        Some(
            resume_sidecar_verified_bytes_for_sidecar_async(sidecar_path)
                .await
                .unwrap_or(0),
        )
    } else {
        None
    };

    let observed = ObservedLocalFile {
        final_size,
        part_size: Some(part_size),
        part_allocated_bytes,
        resume_sidecar_bytes,
    };
    classify_observed_local_file(observed, expected_size, false)
}

#[cfg(test)]
mod tests;
