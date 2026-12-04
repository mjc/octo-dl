use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::{
    SESSION_FILE_PREFIX, SESSION_POSTCARD_EXTENSION, SESSION_TOML_EXTENSION, SessionSnapshot,
};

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

pub(super) fn decode_snapshot(path: &Path) -> std::io::Result<SessionSnapshot> {
    match session_encoding_for_path(path) {
        SessionEncoding::Postcard => {
            let contents = std::fs::read(path)?;
            postcard::from_bytes(&contents)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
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
}
