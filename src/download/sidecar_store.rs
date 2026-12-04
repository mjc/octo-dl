#![allow(clippy::option_option)]

use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub(super) fn sidecar_tmp_path(path: &Path) -> PathBuf {
    path.with_extension("postcard.tmp")
}

use crate::fs::FileFingerprint;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::download) struct VerifiedChunkRecord {
    pub(in crate::download) index: u32,
    pub(in crate::download) mac: [u8; 16],
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(in crate::download) struct VerifiedChunks(Vec<VerifiedChunkRecord>);

impl VerifiedChunks {
    pub(in crate::download) fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    pub(in crate::download) fn insert(&mut self, index: usize, record: VerifiedChunkRecord) {
        self.0.insert(index, record);
    }

    pub(in crate::download) fn push(&mut self, record: VerifiedChunkRecord) {
        self.0.push(record);
    }

    pub(in crate::download) fn update_mac(&mut self, position: usize, mac: [u8; 16]) -> bool {
        let Some(record) = self.0.get_mut(position) else {
            return false;
        };
        record.mac = mac;
        true
    }
}

impl std::ops::Deref for VerifiedChunks {
    type Target = [VerifiedChunkRecord];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl From<Vec<VerifiedChunkRecord>> for VerifiedChunks {
    fn from(value: Vec<VerifiedChunkRecord>) -> Self {
        Self(value)
    }
}

impl FromIterator<VerifiedChunkRecord> for VerifiedChunks {
    fn from_iter<T: IntoIterator<Item = VerifiedChunkRecord>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl IntoIterator for VerifiedChunks {
    type Item = VerifiedChunkRecord;
    type IntoIter = std::vec::IntoIter<VerifiedChunkRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a VerifiedChunks {
    type Item = &'a VerifiedChunkRecord;
    type IntoIter = std::slice::Iter<'a, VerifiedChunkRecord>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(in crate::download) struct ResumeSidecar {
    pub(in crate::download) version: u32,
    pub(in crate::download) file_size: u64,
    pub(in crate::download) expected_condensed_mac: [u8; 8],
    pub(in crate::download) verified_chunks: VerifiedChunks,
    #[serde(default)]
    pub(in crate::download) part_fingerprint: Option<FileFingerprint>,
}

pub(super) fn load_sidecar_sync(path: &Path) -> Option<ResumeSidecar> {
    std::fs::read(path)
        .ok()
        .and_then(|data| deserialize_postcard_sidecar(&data))
}

pub(in crate::download) async fn load_sidecar(path: &Path) -> Option<ResumeSidecar> {
    let data = tokio::fs::read(path).await.ok()?;
    deserialize_postcard_sidecar(&data)
}

fn deserialize_postcard_sidecar(data: &[u8]) -> Option<ResumeSidecar> {
    postcard::from_bytes(data).ok()
}

pub(super) fn serialize_sidecar(sidecar: &ResumeSidecar) -> io::Result<Vec<u8>> {
    postcard::to_stdvec(sidecar).map_err(io::Error::other)
}

pub(super) fn reject_symlink(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to overwrite symlink: {}", path.display()),
        ));
    }
    Ok(())
}

pub(super) async fn save_sidecar_atomic(path: &Path, sidecar: &ResumeSidecar) -> io::Result<()> {
    let path = path.to_path_buf();
    let sidecar = sidecar.clone();
    tokio::task::spawn_blocking(move || {
        save_sidecar_atomic_sync(
            &path,
            &sidecar,
            #[cfg(test)]
            None,
            |_| Ok(()),
        )
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SidecarFailurePoint {
    Write,
    FileSync,
    Rename,
    DirectorySync,
    WorkerDisconnect,
}

#[derive(Clone, Copy)]
pub(super) enum SidecarWriteStep {
    Write,
    FileSync,
    Rename,
    DirectorySync,
}

#[cfg(test)]
pub(super) type SidecarFailureInjection = Arc<Mutex<Option<SidecarFailurePoint>>>;

#[cfg(test)]
pub(super) fn inject_failure(
    injection: Option<&SidecarFailureInjection>,
    point: SidecarFailurePoint,
) -> io::Result<()> {
    if let Some(injection) = injection {
        let mut configured = injection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *configured == Some(point) {
            *configured = None;
            drop(configured);
            return Err(io::Error::other(format!("injected {point:?} failure")));
        }
    }
    Ok(())
}

pub(super) fn save_sidecar_atomic_sync(
    path: &Path,
    sidecar: &ResumeSidecar,
    #[cfg(test)] injection: Option<&SidecarFailureInjection>,
    mut before: impl FnMut(SidecarWriteStep) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = sidecar_tmp_path(path);
    match std::fs::symlink_metadata(&tmp) {
        Ok(metadata) => reject_symlink(&tmp, &metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let data = serialize_sidecar(sidecar)?;
    let mut file = std::fs::File::create(&tmp)?;
    #[cfg(test)]
    {
        if let Some(injection) = injection {
            inject_failure(Some(injection), SidecarFailurePoint::Write)?;
        }
    }
    before(SidecarWriteStep::Write)?;
    std::io::Write::write_all(&mut file, &data)?;
    std::io::Write::flush(&mut file)?;
    #[cfg(test)]
    {
        if let Some(injection) = injection {
            inject_failure(Some(injection), SidecarFailurePoint::FileSync)?;
        }
    }
    before(SidecarWriteStep::FileSync)?;
    file.sync_data()?;
    drop(file);
    #[cfg(test)]
    {
        if let Some(injection) = injection {
            inject_failure(Some(injection), SidecarFailurePoint::Rename)?;
        }
    }
    before(SidecarWriteStep::Rename)?;
    std::fs::rename(&tmp, path)?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(test)]
    {
        if let Some(injection) = injection {
            inject_failure(Some(injection), SidecarFailurePoint::DirectorySync)?;
        }
    }
    before(SidecarWriteStep::DirectorySync)?;
    crate::fs::sync_directory(parent)
}

#[cfg(test)]
mod tests;
