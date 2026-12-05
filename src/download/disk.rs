//! Filesystem free-space inspection and preflight storage guards.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::format_bytes;

/// Snapshot of available disk space against a transfer's storage requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpaceStatus {
    pub available_bytes: u64,
    pub required_bytes: u64,
    pub min_free_bytes: u64,
}

impl DiskSpaceStatus {
    /// Returns whether available space satisfies `min_free_bytes + required_bytes`.
    #[must_use]
    pub const fn is_sufficient(self) -> bool {
        self.available_bytes >= self.min_free_bytes.saturating_add(self.required_bytes)
    }

    /// Returns whether available space has already dropped below `min_free_bytes`.
    #[must_use]
    pub const fn is_below_floor(self) -> bool {
        self.min_free_bytes > 0 && self.available_bytes < self.min_free_bytes
    }
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    loop {
        if current.exists() {
            return std::fs::canonicalize(&current).ok().or(Some(current));
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Returns the available bytes on the filesystem containing `path`, if resolvable.
#[must_use]
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let resolved = nearest_existing_ancestor(path)?;
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let mut best: Option<(usize, u64)> = None;
    for disk in disks.list() {
        let mount = disk.mount_point();
        if resolved.starts_with(mount) {
            let len = mount.as_os_str().len();
            if best.is_none_or(|(best_len, _)| len >= best_len) {
                best = Some((len, disk.available_space()));
            }
        }
    }
    best.map(|(_, available)| available)
}

/// Checks available disk space against `required_bytes` and `min_free_bytes`.
///
/// When `min_free_bytes == 0`, preflight checks are disabled.
///
/// # Errors
///
/// Returns [`Error::Download`] when available space is known and falls short of
/// `min_free_bytes + required_bytes`.
pub fn ensure_disk_space(
    path: &Path,
    required_bytes: u64,
    min_free_bytes: u64,
) -> Result<Option<DiskSpaceStatus>> {
    if min_free_bytes == 0 {
        return Ok(None);
    }
    let Some(available_bytes) = available_disk_bytes(path) else {
        return Ok(None);
    };
    let status = DiskSpaceStatus {
        available_bytes,
        required_bytes,
        min_free_bytes,
    };
    if !status.is_sufficient() {
        return Err(Error::Download(format!(
            "insufficient disk space: {} available, need {} plus {} free floor",
            format_bytes(available_bytes),
            format_bytes(required_bytes),
            format_bytes(min_free_bytes),
        )));
    }
    Ok(Some(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_space_status_checks_floor_and_required_bytes() {
        let ok = DiskSpaceStatus {
            available_bytes: 500,
            required_bytes: 200,
            min_free_bytes: 300,
        };
        assert!(ok.is_sufficient());
        assert!(!ok.is_below_floor());

        let short = DiskSpaceStatus {
            available_bytes: 499,
            required_bytes: 200,
            min_free_bytes: 300,
        };
        assert!(!short.is_sufficient());
        assert!(!short.is_below_floor());

        let below_floor = DiskSpaceStatus {
            available_bytes: 299,
            required_bytes: 0,
            min_free_bytes: 300,
        };
        assert!(!below_floor.is_sufficient());
        assert!(below_floor.is_below_floor());
    }

    #[test]
    fn ensure_disk_space_allows_disabled_floor_and_rejects_unreasonable_requirement() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nonexistent/subdir/file.bin");

        assert!(ensure_disk_space(&nested, u64::MAX, 0).unwrap().is_none());

        let available = available_disk_bytes(&nested).expect("tempdir mount must resolve");
        assert!(available > 0);

        let err = ensure_disk_space(&nested, u64::MAX / 2, 1024).unwrap_err();
        assert!(err.to_string().contains("insufficient disk space"));
    }
}
