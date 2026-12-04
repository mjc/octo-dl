#[cfg(test)]
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::LazyLock;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::DownloadConfig;
use crate::core::model::{
    FileAccounting, FileId, FileLifecycle, FileProgressState, PackageId, PackageKey,
    SessionRunStatus, UrlId,
};

const SESSION_VERSION: u32 = 6;
const SESSION_FILE_PREFIX: &str = "session-v6-";
const SESSION_POSTCARD_EXTENSION: &str = "postcard";
const SESSION_TOML_EXTENSION: &str = "toml";

mod codec;
mod credentials;

use codec::{
    decode_snapshot, encode_snapshot, is_canonical_session_path, should_replace_session_candidate,
    temporary_save_path,
};
pub use credentials::{
    SavedCredentials, SavedMegaSession, decode_credential_key, decrypt_credential_with_key,
    encrypt_credential_with_key,
};

#[cfg(test)]
thread_local! {
    static TEST_STATE_DIRECTORY: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct StateDirectoryTestGuard {
    previous: Option<PathBuf>,
}

#[cfg(test)]
impl Drop for StateDirectoryTestGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_STATE_DIRECTORY.with(|state_dir| {
            *state_dir.borrow_mut() = previous;
        });
    }
}

#[cfg(test)]
pub(crate) fn set_state_directory_for_test(path: &Path) -> StateDirectoryTestGuard {
    TEST_STATE_DIRECTORY.with(|state_dir| {
        let previous = state_dir.replace(Some(path.to_path_buf()));
        StateDirectoryTestGuard { previous }
    })
}

#[cfg(test)]
fn test_state_dir() -> Option<PathBuf> {
    TEST_STATE_DIRECTORY.with(|state_dir| state_dir.borrow().clone())
}

#[cfg(test)]
fn default_test_state_dir() -> PathBuf {
    static DEFAULT_TEST_STATE_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
        let path = std::env::temp_dir().join(format!("octo-dl-tests-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&path);
        path
    });
    DEFAULT_TEST_STATE_DIRECTORY.clone()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageSnapshot {
    pub id: PackageId,
    pub key: PackageKey,
    pub display_name: String,
    #[serde(default)]
    pub files: Vec<FileSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionUrlSnapshot {
    pub url: UrlId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionCompletionFacts {
    has_files: bool,
    all_files_complete: bool,
    all_sources_resolved: bool,
}

impl SessionCompletionFacts {
    #[must_use]
    pub(crate) fn from_parts<'file, 'url, FI, UI>(files: FI, urls: UI) -> Self
    where
        FI: IntoIterator<Item = (&'file str, bool)>,
        UI: IntoIterator<Item = (&'url str, bool)>,
    {
        let mut file_sources =
            std::collections::HashSet::<&'file str, rustc_hash::FxBuildHasher>::with_hasher(
                rustc_hash::FxBuildHasher,
            );
        let mut all_files_complete = true;
        for (source_url, is_complete) in files {
            file_sources.insert(source_url);
            all_files_complete &= is_complete;
        }
        let all_sources_resolved = urls
            .into_iter()
            .all(|(url, has_error)| !has_error && file_sources.contains(url));
        Self {
            has_files: !file_sources.is_empty(),
            all_files_complete,
            all_sources_resolved,
        }
    }

    #[must_use]
    pub(crate) const fn is_complete(self) -> bool {
        self.has_files && self.all_files_complete && self.all_sources_resolved
    }

    #[must_use]
    pub(crate) const fn status_for_persistence(
        self,
        current: SessionRunStatus,
    ) -> SessionRunStatus {
        if self.is_complete() {
            SessionRunStatus::Completed
        } else {
            match current {
                SessionRunStatus::Paused => SessionRunStatus::Paused,
                SessionRunStatus::InProgress | SessionRunStatus::Completed => {
                    SessionRunStatus::InProgress
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSnapshot {
    pub id: FileId,
    pub package_id: PackageId,
    pub source_url: UrlId,
    pub path: String,
    pub size: u64,
    pub lifecycle: FileLifecycle,
    pub progress: FileProgressState,
    pub accounting: FileAccounting,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    /// Creates a validated session identifier, rejecting empty or path-traversal IDs.
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotValidationError::InvalidSessionId`] when `id` is empty, `.` / `..`, or contains path separators.
    pub fn new(id: impl Into<String>) -> Result<Self, SnapshotValidationError> {
        let id = id.into();
        if is_valid_session_id(&id) {
            Ok(Self(id))
        } else {
            Err(SnapshotValidationError::InvalidSessionId(id))
        }
    }

    #[must_use]
    pub fn new_v4() -> Self {
        Self(uuid::Uuid::new_v4().to_string())
    }

    #[must_use]
    pub fn default_placeholder() -> Self {
        Self("default-session".to_string())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for SessionId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for SessionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl PartialEq<str> for SessionId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for SessionId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UnvalidatedSessionSnapshot")]
pub struct SessionSnapshot {
    pub version: u32,
    pub id: SessionId,
    pub created: DateTime<Utc>,
    pub status: SessionRunStatus,
    #[serde(default)]
    pub urls: Vec<SessionUrlSnapshot>,
    pub packages: Vec<PackageSnapshot>,
    pub config: DownloadConfig,
    pub credentials: SavedCredentials,
}

#[derive(Deserialize)]
struct UnvalidatedSessionSnapshot {
    version: u32,
    id: SessionId,
    created: DateTime<Utc>,
    status: SessionRunStatus,
    #[serde(default)]
    urls: Vec<SessionUrlSnapshot>,
    packages: Vec<PackageSnapshot>,
    config: DownloadConfig,
    credentials: SavedCredentials,
}

impl TryFrom<UnvalidatedSessionSnapshot> for SessionSnapshot {
    type Error = SnapshotValidationError;

    fn try_from(snapshot: UnvalidatedSessionSnapshot) -> Result<Self, Self::Error> {
        let snapshot = Self {
            version: snapshot.version,
            id: snapshot.id,
            created: snapshot.created,
            status: snapshot.status,
            urls: snapshot.urls,
            packages: snapshot.packages,
            config: snapshot.config,
            credentials: snapshot.credentials,
        };
        validate_snapshot(&snapshot)?;
        Ok(snapshot)
    }
}

fn resolve_state_dir_with_env(state_directory: Option<&str>, data_dir: Option<PathBuf>) -> PathBuf {
    state_directory
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || {
                data_dir
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("octo-dl")
                    .join("sessions")
            },
            |state_dir| PathBuf::from(state_dir).join("sessions"),
        )
}

impl SessionSnapshot {
    fn canonical_state_path(id: &str) -> PathBuf {
        Self::state_dir().join(format!(
            "{SESSION_FILE_PREFIX}{id}.{SESSION_POSTCARD_EXTENSION}"
        ))
    }

    #[cfg(test)]
    fn legacy_state_path_for(id: &str) -> PathBuf {
        Self::state_dir().join(format!(
            "{SESSION_FILE_PREFIX}{id}.{SESSION_TOML_EXTENSION}"
        ))
    }

    #[must_use]
    pub fn new(config: DownloadConfig, credentials: SavedCredentials) -> Self {
        Self {
            version: SESSION_VERSION,
            id: SessionId::new_v4(),
            created: Utc::now(),
            status: SessionRunStatus::InProgress,
            urls: Vec::new(),
            packages: Vec::new(),
            config,
            credentials,
        }
    }

    #[must_use]
    pub fn state_dir() -> PathBuf {
        #[cfg(test)]
        {
            if let Some(state_dir) = test_state_dir() {
                return state_dir.join("sessions");
            }
            default_test_state_dir().join("sessions")
        }

        #[cfg(not(test))]
        {
            let state_directory = std::env::var("STATE_DIRECTORY").ok();
            resolve_state_dir_with_env(state_directory.as_deref(), dirs::data_dir())
        }
    }

    #[must_use]
    pub fn app_state_dir() -> PathBuf {
        Self::state_dir()
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    }

    #[cfg(any(feature = "tui", test))]
    #[must_use]
    pub(crate) fn url_has_remaining_work(&self, url: &str) -> bool {
        super::model::url_has_remaining_work(
            url,
            self.iter_files()
                .map(|file| (file.source_url.as_str(), file.lifecycle.is_complete())),
        )
    }

    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        Self::canonical_state_path(&self.id)
    }

    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot cannot be serialized or written.
    pub fn save(&self) -> std::io::Result<()> {
        self.save_to_path(&self.state_path())
    }

    pub(crate) fn save_to_path(&self, path: &Path) -> std::io::Result<()> {
        let snapshot = ValidatedSessionSnapshot::new(self)?;
        let destination = SessionSavePath::new(path)?;
        snapshot.write_durably(&destination)
    }

    ///
    /// # Errors
    ///
    /// Returns an error if the snapshot cannot be read, decoded, or validated.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        decode_snapshot(path)
    }

    pub fn latest() -> Option<Self> {
        let dir = Self::state_dir();
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            return None;
        };

        let mut canonical_sessions =
            HashMap::<SessionId, (PathBuf, Self, Option<SystemTime>)>::new();
        for entry in read_dir.filter_map(Result::ok) {
            let path = entry.path();
            if !is_canonical_session_path(&path) {
                continue;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok());
            match Self::load(&path) {
                Ok(snapshot) => match canonical_sessions.entry(snapshot.id.clone()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert((path, snapshot, modified));
                    }
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let (existing_path, _, existing_modified) = entry.get();
                        if should_replace_session_candidate(
                            &path,
                            modified,
                            existing_path,
                            *existing_modified,
                        ) {
                            entry.insert((path, snapshot, modified));
                        }
                    }
                },
                Err(error) => {
                    log::error!(
                        "Rejecting session {} during latest() scan: {error}",
                        path.display()
                    );
                }
            }
        }

        canonical_sessions
            .into_values()
            .map(|(_, session, _)| session)
            .max_by(|a, b| {
                session_resume_priority(a)
                    .cmp(&session_resume_priority(b))
                    .then_with(|| a.created.cmp(&b.created))
            })
    }

    pub fn mark_file_complete(&mut self, file_id: &str) {
        if let Some(file) = self.find_file_mut(file_id) {
            mark_snapshot_file_complete(file);
        }
    }

    pub fn mark_file_error(&mut self, file_id: &str, error: &str) {
        if let Some(file) = self.find_file_mut(file_id) {
            mark_snapshot_file_error(file, error);
        }
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn mark_file_complete_by_id_or_path(&mut self, file_id: &str, path: &str) {
        if let Some(file) = self.find_file_or_legacy_path_mut(file_id, path) {
            mark_snapshot_file_complete(file);
        }
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn mark_file_error_by_id_or_path(&mut self, file_id: &str, path: &str, error: &str) {
        if let Some(file) = self.find_file_or_legacy_path_mut(file_id, path) {
            mark_snapshot_file_error(file, error);
        }
    }

    #[must_use]
    pub fn completed_count(&self) -> usize {
        self.iter_files()
            .filter(|file| file.lifecycle.is_complete())
            .count()
    }

    #[must_use]
    pub fn file_count(&self) -> usize {
        self.iter_files().count()
    }

    #[must_use]
    pub fn remaining_count(&self) -> usize {
        self.iter_files()
            .filter(|file| !file.lifecycle.is_complete())
            .count()
    }

    #[must_use]
    pub fn find_file(&self, file_id: &str) -> Option<&FileSnapshot> {
        self.iter_files().find(|file| file.id == file_id)
    }

    pub fn find_file_mut(&mut self, file_id: &str) -> Option<&mut FileSnapshot> {
        self.packages
            .iter_mut()
            .find_map(|package| package.files.iter_mut().find(|file| file.id == file_id))
    }

    #[cfg(any(feature = "cli", test))]
    pub(crate) fn find_file_or_legacy_path_mut(
        &mut self,
        file_id: &str,
        path: &str,
    ) -> Option<&mut FileSnapshot> {
        let mut legacy_match = None;
        for (pkg_idx, package) in self.packages.iter().enumerate() {
            for (file_idx, file) in package.files.iter().enumerate() {
                if file.id == file_id {
                    return Some(&mut self.packages[pkg_idx].files[file_idx]);
                }
                if legacy_match.is_none() && file.id.as_str() == file.path && file.path == path {
                    legacy_match = Some((pkg_idx, file_idx));
                }
            }
        }
        legacy_match.map(|(pkg_idx, file_idx)| &mut self.packages[pkg_idx].files[file_idx])
    }

    pub fn iter_files(&self) -> impl Iterator<Item = &FileSnapshot> {
        self.packages
            .iter()
            .flat_map(|package| package.files.iter())
    }

    pub fn prune_empty_packages(&mut self) {
        self.packages.retain(|package| !package.files.is_empty());
    }
}

struct ValidatedSessionSnapshot<'a>(&'a SessionSnapshot);

impl<'a> ValidatedSessionSnapshot<'a> {
    fn new(snapshot: &'a SessionSnapshot) -> std::io::Result<Self> {
        validate_snapshot(snapshot)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(Self(snapshot))
    }

    fn write_durably(self, destination: &SessionSavePath<'_>) -> std::io::Result<()> {
        fs::create_dir_all(destination.parent)?;
        #[cfg(unix)]
        if !destination.parent.as_os_str().is_empty() && destination.parent != Path::new(".") {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(destination.parent, fs::Permissions::from_mode(0o700))?;
        }
        let bytes = encode_snapshot(destination.target, self.0)?;
        let result = (|| {
            crate::fs::write_durable_temp_file(
                &destination.temporary,
                &bytes,
                "temporary session snapshot",
                crate::fs::DurableTempFileMode::Truncate,
            )?;
            fs::rename(&destination.temporary, destination.target)?;
            crate::fs::sync_directory(destination.parent)?;
            Ok(())
        })();
        if result.is_err() && destination.temporary.exists() {
            let _ = fs::remove_file(&destination.temporary);
        }
        result
    }
}

fn mark_snapshot_file_complete(file: &mut FileSnapshot) {
    file.lifecycle = FileLifecycle::Complete;
    file.progress.visible_completed_bytes = file.size;
    file.accounting = FileAccounting::Preexisting;
}

fn mark_snapshot_file_error(file: &mut FileSnapshot, error: &str) {
    file.lifecycle = FileLifecycle::Failed {
        message: error.to_string(),
    };
}

struct SessionSavePath<'a> {
    target: &'a Path,
    parent: &'a Path,
    temporary: PathBuf,
}

impl<'a> SessionSavePath<'a> {
    fn new(path: &'a Path) -> std::io::Result<Self> {
        if path.file_name().is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "session save path must name a file",
            ));
        }
        let parent = crate::fs::parent_or_current_dir(path);
        Ok(Self {
            target: path,
            parent,
            temporary: temporary_save_path(path),
        })
    }
}

#[must_use]
pub fn queued_file_snapshot(
    file_id: impl Into<FileId>,
    package_id: PackageId,
    source_url: UrlId,
    path: impl Into<String>,
    size: u64,
) -> FileSnapshot {
    let file_id = file_id.into();
    let path = path.into();
    FileSnapshot {
        id: file_id,
        package_id,
        source_url,
        path,
        size,
        lifecycle: FileLifecycle::Queued,
        progress: FileProgressState::default(),
        accounting: FileAccounting::CurrentRun,
    }
}

const fn session_resume_priority(snapshot: &SessionSnapshot) -> u8 {
    match snapshot.status {
        SessionRunStatus::Paused => 2,
        SessionRunStatus::InProgress => 1,
        SessionRunStatus::Completed => 0,
    }
}
///
/// # Errors
///
/// Returns an error when the snapshot version, URL set, package set, or file
/// relationships are invalid.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotValidationError {
    #[error("invalid session id {0:?}")]
    InvalidSessionId(String),
    #[error("unsupported session version {0}")]
    UnsupportedVersion(u32),
    #[error("empty sessions cannot be persisted")]
    Empty,
    #[error("duplicate tracked url {0}")]
    DuplicateUrl(String),
    #[error("duplicate package id {0}")]
    DuplicatePackageId(crate::core::PackageId),
    #[error("duplicate package key {0}")]
    DuplicatePackageKey(crate::core::PackageKey),
    #[error("empty package {0} is unsupported")]
    EmptyPackage(crate::core::PackageId),
    #[error("duplicate file id {0}")]
    DuplicateFileId(crate::core::FileId),
    #[error("file {file_id} package_id {actual} does not match package {expected}")]
    PackageMismatch {
        file_id: crate::core::FileId,
        actual: crate::core::PackageId,
        expected: crate::core::PackageId,
    },
    #[error("file {file_id} references untracked source_url {source_url}")]
    UntrackedSourceUrl {
        file_id: crate::core::FileId,
        source_url: String,
    },
}

#[must_use]
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && !id.contains(['/', '\\', '\0'])
        && !id.contains("..")
}

/// Checks that a persisted session snapshot satisfies its invariants.
///
/// # Errors
/// Returns the first invariant violation found in the snapshot.
pub fn validate_snapshot(snapshot: &SessionSnapshot) -> Result<(), SnapshotValidationError> {
    if !is_valid_session_id(&snapshot.id) {
        return Err(SnapshotValidationError::InvalidSessionId(
            snapshot.id.to_string(),
        ));
    }
    if snapshot.version != SESSION_VERSION {
        return Err(SnapshotValidationError::UnsupportedVersion(
            snapshot.version,
        ));
    }
    if snapshot.urls.is_empty() && snapshot.packages.is_empty() {
        return Err(SnapshotValidationError::Empty);
    }

    let mut packages_by_id = std::collections::HashSet::with_capacity_and_hasher(
        snapshot.packages.len(),
        rustc_hash::FxBuildHasher,
    );
    let mut tracked_urls = std::collections::HashSet::with_capacity_and_hasher(
        snapshot.urls.len(),
        rustc_hash::FxBuildHasher,
    );
    for url in &snapshot.urls {
        if !tracked_urls.insert(url.url.as_str()) {
            return Err(SnapshotValidationError::DuplicateUrl(url.url.clone()));
        }
    }

    let mut package_keys = std::collections::HashSet::with_capacity_and_hasher(
        snapshot.packages.len(),
        rustc_hash::FxBuildHasher,
    );
    for package in &snapshot.packages {
        if !packages_by_id.insert(package.id) {
            return Err(SnapshotValidationError::DuplicatePackageId(package.id));
        }
        if !package_keys.insert(&package.key) {
            return Err(SnapshotValidationError::DuplicatePackageKey(
                package.key.clone(),
            ));
        }
    }

    let mut file_ids = std::collections::HashSet::with_hasher(rustc_hash::FxBuildHasher);
    for package in &snapshot.packages {
        if package.files.is_empty() {
            return Err(SnapshotValidationError::EmptyPackage(package.id));
        }
        for file in &package.files {
            if !file_ids.insert(&file.id) {
                return Err(SnapshotValidationError::DuplicateFileId(file.id.clone()));
            }
            if file.package_id != package.id {
                return Err(SnapshotValidationError::PackageMismatch {
                    file_id: file.id.clone(),
                    actual: file.package_id,
                    expected: package.id,
                });
            }
            if !tracked_urls.contains(file.source_url.as_str()) {
                return Err(SnapshotValidationError::UntrackedSourceUrl {
                    file_id: file.id.clone(),
                    source_url: file.source_url.clone(),
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{StateDirectoryGuard, test_credentials};

    #[test]
    fn bare_session_filename_uses_current_directory_as_parent() {
        let destination = SessionSavePath::new(Path::new("session.postcard")).unwrap();

        assert_eq!(destination.parent, Path::new("."));
        assert_eq!(destination.target, Path::new("session.postcard"));
    }

    #[test]
    fn session_save_path_rejects_paths_without_a_filename() {
        assert!(SessionSavePath::new(Path::new(".")).is_err());
    }

    #[test]
    fn durable_save_acknowledges_create_and_replace_on_supported_platforms() {
        let directory = tempfile::tempdir().unwrap();
        let _cwd = crate::test_support::CurrentDirGuard::set(directory.path());
        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/file/test".into(),
            error: None,
        });
        let path = Path::new("session.postcard");
        session.save_to_path(path).unwrap();
        assert_eq!(SessionSnapshot::load(path).unwrap(), session);
        session.status = SessionRunStatus::Paused;
        session.save_to_path(path).unwrap();
        assert_eq!(SessionSnapshot::load(path).unwrap(), session);
        assert!(!temporary_save_path(path).exists());
    }

    #[test]
    fn latest_ignores_non_v6_sessions_without_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let old_path = SessionSnapshot::state_dir().join("legacy.toml");
        std::fs::create_dir_all(SessionSnapshot::state_dir()).unwrap();
        std::fs::write(&old_path, "id = 'legacy'\n").unwrap();

        assert!(SessionSnapshot::latest().is_none());
        assert!(old_path.exists());
    }

    #[test]
    fn latest_prefers_newest_canonical_session() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let mut first = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        first.created = Utc::now() - chrono::TimeDelta::minutes(5);
        first.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/first".to_string(),
            error: None,
        });
        first.save().unwrap();

        let mut second = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        second.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/second".to_string(),
            error: None,
        });
        let second_id = second.id.clone();
        second.save().unwrap();

        let latest = SessionSnapshot::latest().unwrap();
        assert_eq!(latest.id, second_id);
    }

    #[test]
    fn latest_prefers_paused_session_over_newer_completed_stub() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());

        let mut paused = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        paused.created = Utc::now() - chrono::TimeDelta::minutes(5);
        paused.status = SessionRunStatus::Paused;
        paused.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/root".to_string(),
            error: None,
        });
        paused.packages.push(PackageSnapshot {
            id: PackageId::for_package_key(&PackageKey::new("Folder")),
            key: PackageKey::new("Folder"),
            display_name: "Folder".to_string(),
            files: Vec::new(),
            error: None,
        });
        paused.packages[0].files.push(FileSnapshot {
            id: "folder/file.bin".to_string().into(),
            package_id: PackageId::for_package_key(&PackageKey::new("Folder")),
            source_url: "https://mega.nz/folder/root".to_string(),
            path: "folder/file.bin".to_string(),
            size: 10,
            lifecycle: FileLifecycle::Queued,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        });
        paused.save().unwrap();

        let mut completed = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        completed.status = SessionRunStatus::Completed;
        completed.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/newer".to_string(),
            error: None,
        });
        completed.save().unwrap();

        let latest = SessionSnapshot::latest().unwrap();
        assert_eq!(latest.status, SessionRunStatus::Paused);
        assert_eq!(latest.file_count(), 1);
        assert!(completed.state_path().exists());
        assert!(paused.state_path().exists());
    }

    #[test]
    fn load_supports_legacy_toml_session_paths() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/legacy".to_string(),
            error: None,
        });
        let legacy_path = SessionSnapshot::legacy_state_path_for(&session.id);

        session.save_to_path(&legacy_path).unwrap();

        let loaded = SessionSnapshot::load(&legacy_path).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.urls, session.urls);
    }

    #[test]
    fn deserialization_rejects_invalid_session_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let invalid = SessionSnapshot::new(DownloadConfig::default(), test_credentials());

        let toml_path = directory.path().join("invalid.toml");
        std::fs::write(&toml_path, toml::to_string(&invalid).unwrap()).unwrap();
        let error = SessionSnapshot::load(&toml_path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);

        let postcard_path = directory.path().join("invalid.postcard");
        let bytes = encode_snapshot(&postcard_path, &invalid).unwrap();
        std::fs::write(&postcard_path, bytes).unwrap();
        let error = SessionSnapshot::load(&postcard_path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn latest_prefers_postcard_snapshot_over_legacy_toml_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/root".to_string(),
            error: None,
        });
        let legacy_path = SessionSnapshot::legacy_state_path_for(&session.id);
        session.save_to_path(&legacy_path).unwrap();

        session.status = SessionRunStatus::Paused;
        session.save().unwrap();
        assert_eq!(
            SessionSnapshot::load(&session.state_path()).unwrap().status,
            SessionRunStatus::Paused
        );

        let latest = SessionSnapshot::latest().unwrap();
        assert_eq!(latest.id, session.id);
        assert_eq!(latest.status, SessionRunStatus::Paused);
    }

    #[test]
    fn latest_loads_canonical_multi_source_package_session() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());

        let package_key = PackageKey::new("Folder");
        let package_id = PackageId::for_package_key(&package_key);
        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        session.urls = vec![
            SessionUrlSnapshot {
                url: "https://mega.nz/folder/one".to_string(),
                error: None,
            },
            SessionUrlSnapshot {
                url: "https://mega.nz/folder/two".to_string(),
                error: None,
            },
        ];
        session.packages.push(PackageSnapshot {
            id: package_id,
            key: package_key,
            display_name: "Folder".to_string(),
            files: Vec::new(),
            error: None,
        });
        session.packages[0].files = vec![
            FileSnapshot {
                id: "folder/a.bin".to_string().into(),
                package_id,
                source_url: "https://mega.nz/folder/one".to_string(),
                path: "folder/a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
            FileSnapshot {
                id: "folder/b.bin".to_string().into(),
                package_id,
                source_url: "https://mega.nz/folder/two".to_string(),
                path: "folder/b.bin".to_string(),
                size: 20,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        ];
        session.save().unwrap();

        let latest = SessionSnapshot::latest().unwrap();
        assert_eq!(latest.packages.len(), 1);
        assert_eq!(latest.file_count(), 2);
        assert_eq!(latest.packages[0].display_name, "Folder");
    }

    #[test]
    fn old_and_empty_sessions_are_ignored_without_legacy_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());

        let path = SessionSnapshot::state_dir().join("session-v5-empty.toml");
        std::fs::create_dir_all(SessionSnapshot::state_dir()).unwrap();
        std::fs::write(
            &path,
            r#"version = 5
id = "empty"
created = "2024-01-01T00:00:00Z"
status = "completed"
urls = []
packages = []
"#,
        )
        .unwrap();

        assert!(SessionSnapshot::latest().is_none());
        assert!(path.exists());
    }

    #[test]
    fn save_to_path_cleans_up_temp_file_when_rename_fails() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        let mut session = session;
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/test".to_string(),
            error: None,
        });
        let target_dir = dir.path().join("existing-target.postcard");
        std::fs::create_dir(&target_dir).unwrap();
        let tmp_path = temporary_save_path(&target_dir);

        let error = session
            .save_to_path(&target_dir)
            .expect_err("renaming over a directory should fail");

        assert_eq!(error.kind(), std::io::ErrorKind::IsADirectory);
        assert!(
            !tmp_path.exists(),
            "temporary snapshot should be removed after rename failure"
        );
    }

    #[test]
    fn save_to_path_replaces_a_preexisting_temporary_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        let mut session = session;
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/folder/test".to_string(),
            error: None,
        });
        let target = dir.path().join("session.postcard");
        let temporary = temporary_save_path(&target);
        std::fs::write(&temporary, b"stale temporary bytes").unwrap();

        session
            .save_to_path(&target)
            .expect("a stale temporary file must be replaced");

        assert!(!temporary.exists());
        assert!(SessionSnapshot::load(&target).is_ok());
    }

    #[test]
    fn completion_facts_require_files_and_resolved_sources() {
        let facts = SessionCompletionFacts::from_parts(
            [("source", true), ("other", true)],
            [("source", false), ("other", false)],
        );

        assert!(facts.has_files);
        assert!(facts.all_files_complete);
        assert!(facts.all_sources_resolved);
        assert!(facts.is_complete());
        assert_eq!(
            facts.status_for_persistence(SessionRunStatus::Paused),
            SessionRunStatus::Completed
        );

        let unfinished =
            SessionCompletionFacts::from_parts([("source", false)], [("source", false)]);
        assert_eq!(
            unfinished.status_for_persistence(SessionRunStatus::Paused),
            SessionRunStatus::Paused
        );
        assert_eq!(
            unfinished.status_for_persistence(SessionRunStatus::InProgress),
            SessionRunStatus::InProgress
        );
    }

    #[test]
    fn find_file_or_legacy_path_supports_remote_and_v6_path_ids() {
        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        let package_id = PackageId::for_package_key(&PackageKey::new("pkg"));
        let source_url = "https://mega.nz/folder/root".to_string();
        session.urls.push(SessionUrlSnapshot {
            url: source_url.clone(),
            error: None,
        });
        let remote_id = FileId::for_remote_file(&source_url, "node-1");
        session.packages.push(PackageSnapshot {
            id: package_id,
            key: PackageKey::new("pkg"),
            display_name: "pkg".to_string(),
            files: vec![
                queued_file_snapshot(
                    remote_id.clone(),
                    package_id,
                    source_url.clone(),
                    "pkg/renamed (2).bin",
                    64,
                ),
                queued_file_snapshot(
                    "pkg/legacy.bin",
                    package_id,
                    source_url,
                    "pkg/legacy.bin",
                    32,
                ),
            ],
            error: None,
        });

        session.mark_file_complete_by_id_or_path(remote_id.as_str(), "pkg/renamed (2).bin");
        assert!(
            session
                .find_file(remote_id.as_str())
                .unwrap()
                .lifecycle
                .is_complete()
        );

        let legacy_remote_id =
            FileId::for_remote_file("https://mega.nz/folder/root", "node-legacy");
        session.mark_file_complete_by_id_or_path(legacy_remote_id.as_str(), "pkg/legacy.bin");
        assert!(
            session
                .find_file("pkg/legacy.bin")
                .unwrap()
                .lifecycle
                .is_complete()
        );
    }

    #[test]
    fn session_id_rejects_unsafe_values() {
        for bad_id in ["", ".", "..", "../escape", "a/b", "a\\b", "bad\0id"] {
            assert!(matches!(
                SessionId::new(bad_id),
                Err(SnapshotValidationError::InvalidSessionId(ref id)) if id == bad_id
            ));
        }
    }

    #[test]
    fn empty_state_directory_env_falls_back_to_data_dir() {
        let fallback = Some(PathBuf::from("/var/lib/xdg-data"));
        assert_eq!(
            resolve_state_dir_with_env(Some(""), fallback.clone()),
            PathBuf::from("/var/lib/xdg-data/octo-dl/sessions")
        );
        assert_eq!(
            resolve_state_dir_with_env(Some("   "), fallback.clone()),
            PathBuf::from("/var/lib/xdg-data/octo-dl/sessions")
        );
        assert_eq!(
            resolve_state_dir_with_env(Some("/srv/octo-state"), fallback),
            PathBuf::from("/srv/octo-state/sessions")
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_save_creates_sessions_directory_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let _guard = StateDirectoryGuard::set(dir.path());
        let sessions_dir = SessionSnapshot::state_dir();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::set_permissions(&sessions_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut session = SessionSnapshot::new(DownloadConfig::default(), test_credentials());
        session.urls.push(SessionUrlSnapshot {
            url: "https://mega.nz/file/test".to_string(),
            error: None,
        });
        session.save().unwrap();

        let mode = std::fs::metadata(&sessions_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }
}
