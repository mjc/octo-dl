use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::Deserialize;

use super::{
    PackageSnapshot, SESSION_FILE_PREFIX, SESSION_POSTCARD_EXTENSION, SESSION_TOML_EXTENSION,
    SavedCredentials, SessionId, SessionSnapshot, SessionUrlSnapshot, validate_snapshot,
};
use crate::config::{DownloadConfig, NonEmptyPath};
use crate::core::model::{FileState, PackageId, PackageKey, PackagePriority, SessionRunStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionEncoding {
    Postcard,
    Toml,
}

fn session_encoding_for_path(path: &Path) -> SessionEncoding {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(SESSION_POSTCARD_EXTENSION) => SessionEncoding::Postcard,
        _ => SessionEncoding::Toml,
    }
}

pub(super) fn is_canonical_session_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension == SESSION_POSTCARD_EXTENSION || extension == SESSION_TOML_EXTENSION
        })
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(SESSION_FILE_PREFIX))
}

fn session_path_preference(path: &Path) -> u8 {
    match session_encoding_for_path(path) {
        SessionEncoding::Postcard => 1,
        SessionEncoding::Toml => 0,
    }
}

pub(super) fn should_replace_session_candidate(
    candidate_path: &Path,
    candidate_modified: Option<SystemTime>,
    existing_path: &Path,
    existing_modified: Option<SystemTime>,
) -> bool {
    let candidate_preference = session_path_preference(candidate_path);
    let existing_preference = session_path_preference(existing_path);
    if candidate_preference != existing_preference {
        return candidate_preference > existing_preference;
    }

    candidate_modified
        .zip(existing_modified)
        .is_some_and(|(candidate, existing)| candidate > existing)
}

pub(super) fn temporary_save_path(path: &Path) -> PathBuf {
    path.with_added_extension("tmp")
}

pub(super) fn encode_snapshot(path: &Path, snapshot: &SessionSnapshot) -> std::io::Result<Vec<u8>> {
    match session_encoding_for_path(path) {
        SessionEncoding::Postcard => postcard::to_stdvec(snapshot)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        SessionEncoding::Toml => toml::to_string(snapshot)
            .map(String::into_bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
    }
}

#[derive(Deserialize)]
struct LegacyDownloadConfigV6 {
    path: Option<NonEmptyPath>,
    chunks_per_file: NonZeroUsize,
    mega_chunks_per_request: NonZeroUsize,
    concurrent_files: NonZeroUsize,
    force_overwrite: bool,
    cleanup_on_error: bool,
}

impl From<LegacyDownloadConfigV6> for DownloadConfig {
    fn from(legacy: LegacyDownloadConfigV6) -> Self {
        Self {
            path: legacy.path,
            chunks_per_file: legacy.chunks_per_file,
            mega_chunks_per_request: legacy.mega_chunks_per_request,
            concurrent_files: legacy.concurrent_files,
            force_overwrite: legacy.force_overwrite,
            cleanup_on_error: legacy.cleanup_on_error,
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
struct LegacyPackageSnapshotV6 {
    id: PackageId,
    key: PackageKey,
    display_name: String,
    files: Vec<FileState>,
    error: Option<String>,
}

impl From<LegacyPackageSnapshotV6> for PackageSnapshot {
    fn from(legacy: LegacyPackageSnapshotV6) -> Self {
        Self {
            id: legacy.id,
            key: legacy.key,
            display_name: legacy.display_name,
            files: legacy.files,
            error: legacy.error,
            priority: PackagePriority::Normal,
        }
    }
}

#[derive(Deserialize)]
struct LegacySessionSnapshotV6WithoutPaused {
    version: u32,
    id: SessionId,
    created: DateTime<Utc>,
    status: SessionRunStatus,
    urls: Vec<SessionUrlSnapshot>,
    packages: Vec<PackageSnapshot>,
    config: DownloadConfig,
    credentials: SavedCredentials,
}

impl LegacySessionSnapshotV6WithoutPaused {
    fn into_current(self) -> std::io::Result<SessionSnapshot> {
        let snapshot = SessionSnapshot {
            version: self.version,
            id: self.id,
            created: self.created,
            status: self.status,
            urls: self.urls,
            packages: self.packages,
            config: self.config,
            credentials: self.credentials,
            paused: false,
        };
        validate_snapshot(&snapshot)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(snapshot)
    }
}

#[derive(Deserialize)]
struct LegacySessionSnapshotV6 {
    version: u32,
    id: SessionId,
    created: DateTime<Utc>,
    status: SessionRunStatus,
    urls: Vec<SessionUrlSnapshot>,
    packages: Vec<LegacyPackageSnapshotV6>,
    config: LegacyDownloadConfigV6,
    credentials: SavedCredentials,
}

impl LegacySessionSnapshotV6 {
    fn into_current(self) -> std::io::Result<SessionSnapshot> {
        let snapshot = SessionSnapshot {
            version: self.version,
            id: self.id,
            created: self.created,
            status: self.status,
            urls: self.urls,
            packages: self.packages.into_iter().map(Into::into).collect(),
            config: self.config.into(),
            credentials: self.credentials,
            paused: false,
        };
        validate_snapshot(&snapshot)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(snapshot)
    }
}

pub(super) fn decode_snapshot(path: &Path) -> std::io::Result<SessionSnapshot> {
    match session_encoding_for_path(path) {
        SessionEncoding::Postcard => {
            let contents = std::fs::read(path)?;
            if let Ok((snapshot, [])) = postcard::take_from_bytes::<SessionSnapshot>(&contents) {
                Ok(snapshot)
            } else if let Ok((legacy, [])) =
                postcard::take_from_bytes::<LegacySessionSnapshotV6WithoutPaused>(&contents)
            {
                legacy.into_current()
            } else if let Ok((legacy, [])) =
                postcard::take_from_bytes::<LegacySessionSnapshotV6>(&contents)
            {
                legacy.into_current()
            } else {
                postcard::from_bytes(&contents)
                    .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
            }
        }
        SessionEncoding::Toml => {
            let contents = std::fs::read_to_string(path)?;
            toml::from_str(&contents)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use serde::Serialize;

    use super::*;
    use crate::config::DownloadConfig;
    use crate::core::model::SessionRunStatus;
    use crate::core::session::{PackageSnapshot, SavedCredentials, SessionUrlSnapshot};

    #[test]
    fn should_replace_session_candidate_prefers_postcard_duplicates() {
        let candidate = Path::new("/tmp/session-v6-demo.postcard");
        let existing = Path::new("/tmp/session-v6-demo.toml");

        assert!(should_replace_session_candidate(
            candidate, None, existing, None
        ));
        assert!(!should_replace_session_candidate(
            existing, None, candidate, None
        ));
    }

    #[test]
    fn temporary_save_path_preserves_primary_extension() {
        assert_eq!(
            temporary_save_path(Path::new("/tmp/session-v6-demo.postcard")),
            PathBuf::from("/tmp/session-v6-demo.postcard.tmp")
        );
        assert_eq!(
            temporary_save_path(Path::new("/tmp/session-v6-demo.toml")),
            PathBuf::from("/tmp/session-v6-demo.toml.tmp")
        );
    }

    #[test]
    fn postcard_session_snapshot_rejects_invalid_session_id() {
        #[derive(Serialize)]
        struct RawSnapshot<'a> {
            version: u32,
            id: &'a str,
            created: DateTime<Utc>,
            status: SessionRunStatus,
            urls: Vec<SessionUrlSnapshot>,
            packages: Vec<PackageSnapshot>,
            config: DownloadConfig,
            credentials: SavedCredentials,
        }

        let bytes = postcard::to_stdvec(&RawSnapshot {
            version: super::super::SESSION_VERSION,
            id: "../escape",
            created: DateTime::UNIX_EPOCH,
            status: SessionRunStatus::InProgress,
            urls: vec![SessionUrlSnapshot {
                url: "https://mega.nz/file/abc#key".to_string(),
                error: None,
            }],
            packages: Vec::new(),
            config: DownloadConfig::default(),
            credentials: SavedCredentials {
                email: "user".into(),
                password: "pw".into(),
                mfa: None,
            },
        })
        .unwrap();

        let error = postcard::from_bytes::<SessionSnapshot>(&bytes)
            .expect_err("postcard decoding should reject path-traversal session IDs");
        assert_eq!(error, postcard::Error::SerdeDeCustom);
    }

    #[test]
    fn decode_snapshot_migrates_legacy_v6_postcard_layout() {
        #[derive(Serialize)]
        struct LegacyConfig {
            path: Option<crate::config::NonEmptyPath>,
            chunks_per_file: std::num::NonZeroUsize,
            mega_chunks_per_request: std::num::NonZeroUsize,
            concurrent_files: std::num::NonZeroUsize,
            force_overwrite: bool,
            cleanup_on_error: bool,
        }

        #[derive(Serialize)]
        struct LegacyPkg {
            id: PackageId,
            key: PackageKey,
            display_name: String,
            files: Vec<FileState>,
            error: Option<String>,
        }

        #[derive(Serialize)]
        struct LegacySnapshot {
            version: u32,
            id: SessionId,
            created: DateTime<Utc>,
            status: SessionRunStatus,
            urls: Vec<SessionUrlSnapshot>,
            packages: Vec<LegacyPkg>,
            config: LegacyConfig,
            credentials: SavedCredentials,
        }

        let pkg_key = PackageKey::new("legacy-pkg");
        let pkg_id = PackageId::for_package_key(&pkg_key);
        let source_url = "https://mega.nz/file/legacy#key".to_string();
        let legacy = LegacySnapshot {
            version: super::super::SESSION_VERSION,
            id: SessionId::new("legacy-v6").unwrap(),
            created: DateTime::UNIX_EPOCH,
            status: SessionRunStatus::Paused,
            urls: vec![SessionUrlSnapshot {
                url: source_url.clone(),
                error: None,
            }],
            packages: vec![LegacyPkg {
                id: pkg_id,
                key: pkg_key,
                display_name: "Legacy Package".to_string(),
                files: vec![crate::core::queued_file_snapshot(
                    "legacy.bin",
                    pkg_id,
                    source_url,
                    "legacy.bin",
                    512,
                )],
                error: None,
            }],
            config: LegacyConfig {
                path: Some(crate::config::NonEmptyPath::new("/tmp/dl").unwrap()),
                chunks_per_file: std::num::NonZeroUsize::new(4).unwrap(),
                mega_chunks_per_request: std::num::NonZeroUsize::new(2).unwrap(),
                concurrent_files: std::num::NonZeroUsize::new(3).unwrap(),
                force_overwrite: true,
                cleanup_on_error: false,
            },
            credentials: SavedCredentials {
                email: "user".into(),
                password: "pw".into(),
                mfa: None,
            },
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-v6-legacy-v6.postcard");
        std::fs::write(&path, postcard::to_stdvec(&legacy).unwrap()).unwrap();

        let decoded = decode_snapshot(&path).expect("legacy v6 postcard snapshot should migrate");
        assert_eq!(decoded.id, "legacy-v6");
        assert_eq!(decoded.packages.len(), 1);
        assert_eq!(decoded.packages[0].priority, PackagePriority::Normal);
        assert_eq!(decoded.config.chunks_per_file.get(), 4);
        assert!(decoded.config.force_overwrite);
        assert_eq!(decoded.config.min_free_bytes, 0);
        assert!(decoded.config.max_download_bytes_per_sec.is_none());
        assert!(!decoded.paused);
    }

    #[test]
    fn decode_snapshot_migrates_v6_postcard_without_paused_flag() {
        #[derive(Serialize)]
        struct PrePausedSnapshot {
            version: u32,
            id: SessionId,
            created: DateTime<Utc>,
            status: SessionRunStatus,
            urls: Vec<SessionUrlSnapshot>,
            packages: Vec<PackageSnapshot>,
            config: DownloadConfig,
            credentials: SavedCredentials,
        }

        let source_url = "https://mega.nz/file/pre-paused#key".to_string();
        let pkg_key = PackageKey::new("pre-paused-pkg");
        let pkg_id = PackageId::for_package_key(&pkg_key);
        let legacy = PrePausedSnapshot {
            version: super::super::SESSION_VERSION,
            id: SessionId::new("pre-paused-v6").unwrap(),
            created: DateTime::UNIX_EPOCH,
            status: SessionRunStatus::Paused,
            urls: vec![SessionUrlSnapshot {
                url: source_url.clone(),
                error: None,
            }],
            packages: vec![PackageSnapshot {
                id: pkg_id,
                key: pkg_key,
                display_name: "Pre-paused Package".to_string(),
                files: vec![crate::core::queued_file_snapshot(
                    "item.bin", pkg_id, source_url, "item.bin", 512,
                )],
                error: None,
                priority: PackagePriority::High,
            }],
            config: DownloadConfig::default(),
            credentials: SavedCredentials {
                email: "user".into(),
                password: "pw".into(),
                mfa: None,
            },
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-v6-pre-paused-v6.postcard");
        std::fs::write(&path, postcard::to_stdvec(&legacy).unwrap()).unwrap();

        let decoded =
            decode_snapshot(&path).expect("pre-paused v6 postcard snapshot should migrate");
        assert_eq!(decoded.id, "pre-paused-v6");
        assert_eq!(decoded.packages[0].priority, PackagePriority::High);
        assert!(!decoded.paused);
    }
}
