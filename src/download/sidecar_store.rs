#![allow(clippy::option_option)]

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use super::sidecar_writer::sidecar_tmp_path;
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
    let tmp = sidecar_tmp_path(path);
    match tokio::fs::symlink_metadata(&tmp).await {
        Ok(metadata) => reject_symlink(&tmp, &metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let data = serialize_sidecar(sidecar)?;
    let mut file = tokio::fs::File::create(&tmp).await?;
    file.write_all(&data).await?;
    file.flush().await?;
    file.sync_data().await?;
    drop(file);
    tokio::fs::rename(&tmp, path).await?;

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    tokio::task::spawn_blocking(move || crate::fs::sync_directory(&parent))
        .await
        .map_err(io::Error::other)??;

    Ok(())
}

#[cfg(test)]
mod tests;
