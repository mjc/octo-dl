use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

pub(super) fn sidecar_tmp_path(path: &Path) -> PathBuf {
    path.with_added_extension("tmp")
}

use super::resume_validation::CURRENT_RESUME_SIDECAR_VERSION;
use crate::fs::FileFingerprint;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::download) struct VerifiedChunkRecord {
    pub(in crate::download) index: u32,
    pub(in crate::download) mac: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::download) enum VerifiedChunksError {
    NotStrictlySorted { previous: u32, current: u32 },
}

impl std::fmt::Display for VerifiedChunksError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotStrictlySorted { previous, current } => write!(
                formatter,
                "verified chunks must have strictly increasing indices ({previous} followed by {current})"
            ),
        }
    }
}

impl std::error::Error for VerifiedChunksError {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<VerifiedChunkRecord>")]
pub(in crate::download) struct VerifiedChunks(Vec<VerifiedChunkRecord>);

impl VerifiedChunks {
    #[cfg(test)]
    pub(in crate::download) const fn from_raw_for_test(records: Vec<VerifiedChunkRecord>) -> Self {
        Self(records)
    }

    pub(in crate::download) fn from_map(
        verified: &std::collections::BTreeMap<u32, [u8; 16]>,
    ) -> Self {
        Self(
            verified
                .iter()
                .map(|(&index, &mac)| VerifiedChunkRecord { index, mac })
                .collect(),
        )
    }

    pub(in crate::download) fn from_chunk_macs(chunk_macs: &[Option<[u8; 16]>]) -> Self {
        Self(
            chunk_macs
                .iter()
                .enumerate()
                .filter_map(|(position, mac)| {
                    let mac = (*mac)?;
                    let index = u32::try_from(position).expect("verified chunk index fits in u32");
                    Some(VerifiedChunkRecord { index, mac })
                })
                .collect(),
        )
    }
}

impl std::ops::Deref for VerifiedChunks {
    type Target = [VerifiedChunkRecord];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

impl TryFrom<Vec<VerifiedChunkRecord>> for VerifiedChunks {
    type Error = VerifiedChunksError;

    fn try_from(records: Vec<VerifiedChunkRecord>) -> Result<Self, Self::Error> {
        for window in records.windows(2) {
            if window[0].index >= window[1].index {
                return Err(VerifiedChunksError::NotStrictlySorted {
                    previous: window[0].index,
                    current: window[1].index,
                });
            }
        }
        Ok(Self(records))
    }
}

impl FromIterator<VerifiedChunkRecord> for VerifiedChunks {
    fn from_iter<T: IntoIterator<Item = VerifiedChunkRecord>>(iter: T) -> Self {
        let mut by_index = std::collections::BTreeMap::new();
        for record in iter {
            by_index.insert(record.index, record.mac);
        }
        Self::from_map(&by_index)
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
    let sidecar: ResumeSidecar = postcard::from_bytes(data).ok()?;
    (sidecar.version == CURRENT_RESUME_SIDECAR_VERSION).then_some(sidecar)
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
    let data = serialize_sidecar(sidecar)?;
    tokio::task::spawn_blocking(move || {
        save_sidecar_bytes_atomic_sync(
            &path,
            &data,
            #[cfg(test)]
            None,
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
) -> io::Result<()> {
    let data = serialize_sidecar(sidecar)?;
    save_sidecar_bytes_atomic_sync(
        path,
        &data,
        #[cfg(test)]
        injection,
    )
}

fn save_sidecar_bytes_atomic_sync(
    path: &Path,
    data: &[u8],
    #[cfg(test)] injection: Option<&SidecarFailureInjection>,
) -> io::Result<()> {
    let tmp = sidecar_tmp_path(path);
    match std::fs::symlink_metadata(&tmp) {
        Ok(metadata) => reject_symlink(&tmp, &metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| -> io::Result<()> {
        #[cfg(test)]
        inject_failure(injection, SidecarFailurePoint::Write)?;
        std::io::Write::write_all(&mut file, data)?;
        std::io::Write::flush(&mut file)?;
        #[cfg(test)]
        inject_failure(injection, SidecarFailurePoint::FileSync)?;
        file.sync_data()?;
        drop(file);
        #[cfg(test)]
        inject_failure(injection, SidecarFailurePoint::Rename)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;

    let parent = crate::fs::parent_or_current_dir(path);
    #[cfg(test)]
    inject_failure(injection, SidecarFailurePoint::DirectorySync)?;
    crate::fs::sync_directory(parent)
}

#[cfg(test)]
mod tests;
