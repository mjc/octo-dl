use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rustc_hash::FxBuildHasher;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(test)]
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::str::FromStr;
use std::sync::Arc;

use crate::config::DownloadConfig;
use crate::core::session::SavedCredentials;

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PackageKey(String);

#[cfg(test)]
thread_local! {
    static PENDING_FILE_IDS_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(all(test, feature = "tui"))]
pub(crate) fn reset_pending_file_ids_call_count() {
    PENDING_FILE_IDS_CALLS.with(|count| count.set(0));
}

#[cfg(all(test, feature = "tui"))]
pub(crate) fn pending_file_ids_call_count() -> usize {
    PENDING_FILE_IDS_CALLS.with(Cell::get)
}

impl PackageKey {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for PackageKey {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for PackageKey {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PackageId(uuid::Uuid);

impl PackageId {
    #[must_use]
    pub fn new_v4() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    #[must_use]
    pub fn for_package_key(package_key: &PackageKey) -> Self {
        Self(uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_OID,
            package_key.as_str().as_bytes(),
        ))
    }

    #[cfg(test)]
    #[must_use]
    pub fn parse_or_key(raw: &str, package_key: &PackageKey) -> Self {
        raw.parse().unwrap_or_else(|_| {
            if raw == package_key.as_str() {
                return Self::for_package_key(package_key);
            }
            let scope = format!("{}\0{raw}", package_key.as_str());
            Self(uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_OID,
                scope.as_bytes(),
            ))
        })
    }
}

impl fmt::Display for PackageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<uuid::Uuid> for PackageId {
    fn from(value: uuid::Uuid) -> Self {
        Self(value)
    }
}

impl From<PackageId> for uuid::Uuid {
    fn from(value: PackageId) -> Self {
        value.0
    }
}

impl FromStr for PackageId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        uuid::Uuid::parse_str(s).map(Self)
    }
}

impl PartialEq<&str> for PackageId {
    fn eq(&self, other: &&str) -> bool {
        uuid::Uuid::parse_str(other).is_ok_and(|other| self.0 == other)
    }
}

impl PartialEq<String> for PackageId {
    fn eq(&self, other: &String) -> bool {
        self == &other.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileId(Arc<str>);

impl FileId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Derives a deterministic, path-independent identity for a remote MEGA
    /// file from its resolved source URL and remote node handle.
    #[must_use]
    pub fn for_remote_file(source_url: &str, remote_handle: &str) -> Self {
        let mut input = Vec::with_capacity(source_url.len() + 1 + remote_handle.len());
        input.extend_from_slice(source_url.as_bytes());
        input.push(0);
        input.extend_from_slice(remote_handle.as_bytes());
        let uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, &input);
        let mut buf = uuid::Uuid::encode_buffer();
        Self::from(uuid.hyphenated().encode_lower(&mut buf) as &str)
    }
}

impl fmt::Display for FileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for FileId {
    fn from(value: String) -> Self {
        Self(Arc::<str>::from(value))
    }
}

impl From<&str> for FileId {
    fn from(value: &str) -> Self {
        Self(Arc::<str>::from(value))
    }
}

impl From<Arc<str>> for FileId {
    fn from(value: Arc<str>) -> Self {
        Self(value)
    }
}

impl AsRef<str> for FileId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for FileId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<&str> for FileId {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<str> for FileId {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<String> for FileId {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Serialize for FileId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for FileId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct FileIdVisitor;

        impl serde::de::Visitor<'_> for FileIdVisitor {
            type Value = FileId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a file identifier string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(FileId::from(value))
            }
        }

        deserializer.deserialize_str(FileIdVisitor)
    }
}
pub type UrlId = String;

#[cfg(test)]
mod tests {
    use super::{
        DownloadState, FileAccounting, FileId, FileLifecycle, FileProgressState, FileState,
        PackageId, PackageKey, PackageProgressState, PackageStatus, SessionMeta,
        visible_completed_bytes_for_display,
    };
    use proptest::{prelude::*, string::string_regex};

    fn package_key_string() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z0-9_./:-]{1,32}").expect("valid package key regex")
    }

    fn file_id_string() -> impl Strategy<Value = String> {
        string_regex("[A-Za-z0-9_./:-]{0,32}").expect("valid file id regex")
    }

    #[test]
    fn package_key_ids_are_stable_across_derivation_paths() {
        let package_key = PackageKey::new("folder/example");
        assert_eq!(
            PackageId::for_package_key(&package_key),
            PackageId::parse_or_key(package_key.as_str(), &package_key)
        );
    }

    #[test]
    fn lifecycle_completion_predicate_does_not_count_failed_files() {
        assert!(FileLifecycle::Complete.is_complete());
        assert!(
            !FileLifecycle::Failed {
                message: "failed".to_string(),
            }
            .is_complete()
        );
    }

    #[test]
    fn download_state_files_support_borrowed_str_lookups() {
        let mut state = DownloadState::new(SessionMeta::new());
        let package_id = PackageId::new_v4();
        let file_id = FileId::from("file.bin");
        state.files.insert(
            file_id.clone(),
            FileState {
                id: file_id,
                package_id,
                source_url: "https://example.invalid/file".to_string(),
                path: "file.bin".to_string(),
                size: 42,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        assert!(state.files.contains_key("file.bin"));
        assert_eq!(
            state.files.get("file.bin").map(|file| file.path.as_str()),
            Some("file.bin")
        );
    }

    #[test]
    fn pending_file_ids_prioritize_high_over_normal_over_low_stably() {
        let mut state = DownloadState::new(SessionMeta::new());
        let low_id = PackageId::new_v4();
        let normal_id = PackageId::new_v4();
        let high_id = PackageId::new_v4();
        for (id, name, priority) in [
            (low_id, "low", super::PackagePriority::Low),
            (normal_id, "normal", super::PackagePriority::Normal),
            (high_id, "high", super::PackagePriority::High),
        ] {
            state.packages.insert(
                id,
                super::PackageState {
                    id,
                    key: PackageKey::new(name),
                    display_name: name.to_string(),
                    progress: PackageProgressState::default(),
                    error: None,
                    priority,
                },
            );
        }
        for (file_id, package_id) in [
            ("low-1", low_id),
            ("norm-1", normal_id),
            ("high-1", high_id),
            ("norm-2", normal_id),
            ("high-2", high_id),
        ] {
            state.files.insert(
                FileId::from(file_id),
                FileState {
                    id: FileId::from(file_id),
                    package_id,
                    source_url: "https://example.invalid/file".to_string(),
                    path: file_id.to_string(),
                    size: 10,
                    lifecycle: FileLifecycle::Queued,
                    progress: FileProgressState::default(),
                    accounting: FileAccounting::CurrentRun,
                },
            );
        }

        let ordered: Vec<_> = state
            .pending_file_ids()
            .into_iter()
            .map(|id| id.as_str().to_string())
            .collect();
        assert_eq!(
            ordered,
            vec!["high-1", "high-2", "norm-1", "norm-2", "low-1"]
        );
    }

    #[test]
    fn package_progress_status_preserves_status_precedence() {
        assert_eq!(
            PackageProgressState::default().status(false),
            PackageStatus::Pending
        );
        assert_eq!(
            PackageProgressState {
                queued: 2,
                ..PackageProgressState::default()
            }
            .status(false),
            PackageStatus::Queued
        );
        assert_eq!(
            PackageProgressState {
                complete: 1,
                queued: 1,
                ..PackageProgressState::default()
            }
            .status(false),
            PackageStatus::Partial
        );
        assert_eq!(
            PackageProgressState {
                complete: 1,
                downloading: 1,
                ..PackageProgressState::default()
            }
            .status(false),
            PackageStatus::Downloading
        );
        assert_eq!(
            PackageProgressState {
                complete: 2,
                ..PackageProgressState::default()
            }
            .status(false),
            PackageStatus::Complete
        );
        assert_eq!(
            PackageProgressState {
                failed: 1,
                ..PackageProgressState::default()
            }
            .status(false),
            PackageStatus::Failed
        );
        assert_eq!(
            PackageProgressState {
                complete: 1,
                ..PackageProgressState::default()
            }
            .status(true),
            PackageStatus::Failed
        );
    }

    proptest! {
        #[test]
        fn package_id_derivation_is_stable_for_package_key(package_key in package_key_string()) {
            let package_key = PackageKey::new(package_key);
            prop_assert_eq!(
                PackageId::for_package_key(&package_key),
                PackageId::parse_or_key(package_key.as_str(), &package_key)
            );
        }

        #[test]
        fn package_id_parse_or_key_prefers_valid_uuid_strings(raw_uuid in any::<[u8; 16]>()) {
            let raw_uuid = uuid::Uuid::from_bytes(raw_uuid);
            let raw = raw_uuid.to_string();
            let package_key = PackageKey::new("folder/example");
            prop_assert_eq!(
                PackageId::parse_or_key(&raw, &package_key),
                PackageId::from(raw_uuid)
            );
        }

        #[test]
        fn file_id_string_and_serde_round_trip(raw in file_id_string()) {
            let file_id = FileId::from(raw.clone());
            let json = serde_json::to_string(&file_id).unwrap();
            let decoded: FileId = serde_json::from_str(&json).unwrap();

            prop_assert_eq!(file_id.as_str(), raw.as_str());
            prop_assert_eq!(decoded.as_str(), file_id.as_str());
        }

        #[test]
        fn package_progress_file_count_matches_sum(
            queued in any::<u16>(),
            downloading in any::<u16>(),
            complete in any::<u16>(),
            failed in any::<u16>(),
        ) {
            let progress = PackageProgressState {
                queued: usize::from(queued),
                downloading: usize::from(downloading),
                complete: usize::from(complete),
                failed: usize::from(failed),
                staged: 0,
            };

            prop_assert_eq!(
                progress.file_count(),
                usize::from(queued)
                    + usize::from(downloading)
                    + usize::from(complete)
                    + usize::from(failed)
            );
        }

        #[test]
        fn package_progress_status_matches_precedence_oracle(
            queued in any::<u16>(),
            downloading in any::<u16>(),
            complete in any::<u16>(),
            failed in any::<u16>(),
            has_error in any::<bool>(),
        ) {
            let progress = PackageProgressState {
                queued: usize::from(queued),
                downloading: usize::from(downloading),
                complete: usize::from(complete),
                failed: usize::from(failed),
                staged: 0,
            };
            let expected = if has_error || failed > 0 {
                PackageStatus::Failed
            } else if downloading > 0 {
                PackageStatus::Downloading
            } else if complete > 0 && queued > 0 {
                PackageStatus::Partial
            } else if complete > 0 && progress.file_count() > 0 {
                PackageStatus::Complete
            } else if queued > 0 {
                PackageStatus::Queued
            } else {
                PackageStatus::Pending
            };

            prop_assert_eq!(progress.status(has_error), expected);
        }

        #[test]
        fn visible_completed_bytes_are_clamped_to_file_size(
            size in any::<u64>(),
            visible_completed_bytes in any::<u64>(),
        ) {
            let file = FileState {
                id: FileId::from("file.bin"),
                package_id: PackageId::new_v4(),
                source_url: "https://example.invalid/file".to_string(),
                path: "file.bin".to_string(),
                size,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState {
                    visible_completed_bytes,
                    ..FileProgressState::default()
                },
                accounting: FileAccounting::CurrentRun,
            };

            prop_assert_eq!(
                visible_completed_bytes_for_display(&file),
                visible_completed_bytes.min(size)
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionRunStatus {
    #[default]
    InProgress,
    Completed,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMeta {
    pub session_id: super::session::SessionId,
    pub created: DateTime<Utc>,
    pub status: SessionRunStatus,
    pub paused: bool,
    pub config: DownloadConfig,
    pub credentials: SavedCredentials,
}

impl SessionMeta {
    #[must_use]
    pub fn new() -> Self {
        Self {
            session_id: super::session::SessionId::new_v4(),
            created: Utc::now(),
            status: SessionRunStatus::InProgress,
            paused: false,
            config: DownloadConfig::default(),
            credentials: SavedCredentials::default(),
        }
    }
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            session_id: super::session::SessionId::default_placeholder(),
            created: DateTime::UNIX_EPOCH,
            status: SessionRunStatus::InProgress,
            paused: false,
            config: DownloadConfig::default(),
            credentials: SavedCredentials::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PackageStatus {
    #[default]
    Pending,
    Queued,
    Downloading,
    Partial,
    Complete,
    Failed,
    Staged,
}

impl PackageStatus {
    #[must_use]
    pub const fn is_downloading(self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Pending
            | Self::Queued
            | Self::Partial
            | Self::Complete
            | Self::Failed
            | Self::Staged => false,
        }
    }

    #[must_use]
    pub const fn is_failed(self) -> bool {
        match self {
            Self::Failed => true,
            Self::Pending
            | Self::Queued
            | Self::Downloading
            | Self::Partial
            | Self::Complete
            | Self::Staged => false,
        }
    }

    #[must_use]
    pub const fn is_staged(self) -> bool {
        match self {
            Self::Staged => true,
            Self::Pending
            | Self::Queued
            | Self::Downloading
            | Self::Partial
            | Self::Complete
            | Self::Failed => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PackageProgressState {
    pub queued: usize,
    pub downloading: usize,
    pub complete: usize,
    pub failed: usize,
    pub staged: usize,
}

impl PackageProgressState {
    #[must_use]
    pub const fn file_count(self) -> usize {
        self.queued + self.downloading + self.complete + self.failed + self.staged
    }

    pub(crate) const fn merge(&mut self, other: Self) {
        self.queued = self.queued.saturating_add(other.queued);
        self.downloading = self.downloading.saturating_add(other.downloading);
        self.complete = self.complete.saturating_add(other.complete);
        self.failed = self.failed.saturating_add(other.failed);
        self.staged = self.staged.saturating_add(other.staged);
    }

    #[must_use]
    pub const fn status(self, has_error: bool) -> PackageStatus {
        if has_error || self.failed > 0 {
            PackageStatus::Failed
        } else if self.downloading > 0 {
            PackageStatus::Downloading
        } else if self.complete > 0 && (self.queued > 0 || self.staged > 0) {
            PackageStatus::Partial
        } else if self.complete > 0 && self.file_count() > 0 {
            PackageStatus::Complete
        } else if self.queued > 0 {
            PackageStatus::Queued
        } else if self.staged > 0 {
            PackageStatus::Staged
        } else {
            PackageStatus::Pending
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileAccounting {
    #[default]
    CurrentRun,
    Preexisting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyOrigin {
    Partial,
    Complete { downloaded_network_bytes: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileLifecycle {
    #[default]
    Planned,
    Queued,
    Downloading,
    Verifying(VerifyOrigin),
    Complete,
    Failed {
        message: String,
    },
    Staged,
}

impl FileLifecycle {
    /// Whether a download-attempt update may still change this file's state.
    /// The reducer and asynchronous event ingress share this rule.
    #[must_use]
    pub const fn accepts_download_attempt_update(&self) -> bool {
        !self.is_terminal() && !self.is_staged()
    }

    #[must_use]
    pub const fn accepts_progress_update(&self) -> bool {
        match self {
            Self::Downloading | Self::Queued | Self::Verifying(VerifyOrigin::Partial) => true,
            Self::Planned
            | Self::Staged
            | Self::Complete
            | Self::Failed { .. }
            | Self::Verifying(VerifyOrigin::Complete { .. }) => false,
        }
    }

    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        match self {
            Self::Complete | Self::Failed { .. } => true,
            Self::Planned
            | Self::Queued
            | Self::Staged
            | Self::Downloading
            | Self::Verifying(_) => false,
        }
    }

    #[must_use]
    pub const fn is_complete(&self) -> bool {
        match self {
            Self::Complete => true,
            Self::Planned
            | Self::Queued
            | Self::Staged
            | Self::Downloading
            | Self::Verifying(_)
            | Self::Failed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_staged(&self) -> bool {
        match self {
            Self::Staged => true,
            Self::Planned
            | Self::Queued
            | Self::Downloading
            | Self::Verifying(_)
            | Self::Complete
            | Self::Failed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        match self {
            Self::Planned | Self::Queued | Self::Verifying(_) => true,
            Self::Staged | Self::Downloading | Self::Complete | Self::Failed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_downloading(&self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Planned
            | Self::Queued
            | Self::Staged
            | Self::Verifying(_)
            | Self::Complete
            | Self::Failed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_verifying(&self) -> bool {
        match self {
            Self::Verifying(_) => true,
            Self::Planned
            | Self::Queued
            | Self::Staged
            | Self::Downloading
            | Self::Complete
            | Self::Failed { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        match self {
            Self::Failed { .. } => true,
            Self::Planned
            | Self::Queued
            | Self::Staged
            | Self::Downloading
            | Self::Verifying(_)
            | Self::Complete => false,
        }
    }

    #[must_use]
    pub fn failure_message(&self) -> Option<&str> {
        match self {
            Self::Failed { message } => Some(message),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct FileProgressState {
    pub verified_existing_bytes: u64,
    pub downloaded_network_bytes: u64,
    pub visible_completed_bytes: u64,
}

#[must_use]
pub fn visible_completed_bytes_for_display(file: &FileState) -> u64 {
    file.progress.visible_completed_bytes.min(file.size)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackagePriority {
    High,
    #[default]
    Normal,
    Low,
}

impl PackagePriority {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::High => 2,
            Self::Normal => 1,
            Self::Low => 0,
        }
    }

    #[must_use]
    pub const fn cycle(self) -> Self {
        match self {
            Self::Normal => Self::High,
            Self::High => Self::Low,
            Self::Low => Self::Normal,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Normal => "NORM",
            Self::Low => "LOW",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageState {
    pub id: PackageId,
    pub key: PackageKey,
    pub display_name: String,
    pub progress: PackageProgressState,
    pub error: Option<String>,
    pub priority: PackagePriority,
}

impl PackageState {
    #[must_use]
    pub const fn status(&self) -> PackageStatus {
        self.progress.status(self.error.is_some())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub id: FileId,
    pub package_id: PackageId,
    pub source_url: UrlId,
    pub path: String,
    pub size: u64,
    pub lifecycle: FileLifecycle,
    pub progress: FileProgressState,
    pub accounting: FileAccounting,
}

pub type PackageStateIndex = IndexMap<PackageId, PackageState, FxBuildHasher>;
pub type FileStateIndex = IndexMap<FileId, FileState, FxBuildHasher>;
pub type UrlStateIndex = IndexMap<UrlId, TrackedUrlState, FxBuildHasher>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackedUrlState {
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TotalsState {
    pub run_total_bytes: u64,
    pub run_completed_bytes: u64,
    pub run_file_total: usize,
    pub run_file_completed: usize,
    pub run_file_downloading: usize,
    pub preexisting_complete_bytes: u64,
    pub preexisting_complete_files: usize,
    pub displayed_network_bytes: u64,
    pub displayed_network_rate_bps: u64,
}

impl TotalsState {
    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.run_total_bytes
            .saturating_add(self.preexisting_complete_bytes)
    }

    #[must_use]
    pub const fn completed_bytes(&self) -> u64 {
        self.run_completed_bytes
            .saturating_add(self.preexisting_complete_bytes)
    }

    #[must_use]
    pub const fn total_files(&self) -> usize {
        self.run_file_total
            .saturating_add(self.preexisting_complete_files)
    }

    #[must_use]
    pub const fn completed_files(&self) -> usize {
        self.run_file_completed
            .saturating_add(self.preexisting_complete_files)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DownloadState {
    pub(in crate::core) packages: PackageStateIndex,
    pub(in crate::core) files: FileStateIndex,
    pub(in crate::core) urls: UrlStateIndex,
    pub(in crate::core) totals: TotalsState,
    pub session_meta: SessionMeta,
}

impl DownloadState {
    #[must_use]
    pub fn new(session_meta: SessionMeta) -> Self {
        Self {
            session_meta,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn packages(&self) -> &PackageStateIndex {
        &self.packages
    }

    #[must_use]
    pub const fn files(&self) -> &FileStateIndex {
        &self.files
    }

    #[must_use]
    pub const fn urls(&self) -> &UrlStateIndex {
        &self.urls
    }

    #[must_use]
    pub fn has_url<Q>(&self, url: &Q) -> bool
    where
        UrlId: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.urls.contains_key(url)
    }

    #[must_use]
    pub const fn totals(&self) -> TotalsState {
        self.totals
    }

    /// Groups every file under its owning package in package order without dropping out-of-order entries.
    #[must_use]
    pub fn iter_packages_with_files(&self) -> Vec<(&PackageState, Vec<&FileState>)> {
        let mut by_package =
            HashMap::<PackageId, Vec<&FileState>, FxBuildHasher>::with_hasher(FxBuildHasher);
        for file in self.files.values() {
            by_package.entry(file.package_id).or_default().push(file);
        }
        self.packages
            .values()
            .map(|package| {
                let files = by_package.remove(&package.id).unwrap_or_default();
                (package, files)
            })
            .collect()
    }

    #[cfg(test)]
    pub fn insert_package_for_test(&mut self, package: PackageState) {
        self.packages.insert(package.id, package);
    }

    #[cfg(test)]
    pub fn insert_file_for_test(&mut self, file: FileState) {
        self.files.insert(file.id.clone(), file);
    }

    pub fn track_url(&mut self, url: UrlId) {
        self.urls.entry(url).or_default();
    }

    pub fn set_url_error(&mut self, url: UrlId, error: String) {
        self.urls.entry(url).or_default().error = Some(error);
    }

    pub fn clear_url_error<Q>(&mut self, url: &Q)
    where
        UrlId: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        if let Some(state) = self.urls.get_mut(url) {
            state.error = None;
        }
    }

    /// Returns whether a tracked URL has files that still need work.
    /// URLs without files remain eligible for discovery or resume.
    #[must_use]
    pub fn url_has_remaining_work(&self, url: &str) -> bool {
        url_has_remaining_work(
            url,
            self.files
                .values()
                .map(|file| (file.source_url.as_str(), file.lifecycle.is_complete())),
        )
    }

    pub fn remove_url<Q>(&mut self, url: &Q) -> Option<TrackedUrlState>
    where
        UrlId: std::borrow::Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        self.urls.shift_remove(url)
    }

    pub fn move_package_by(&mut self, package_id: &PackageId, delta: isize) -> bool {
        let Some(index) = self.packages.get_index_of(package_id) else {
            return false;
        };
        let target = index.saturating_add_signed(delta);
        if target >= self.packages.len() || target == index {
            return false;
        }
        self.packages.swap_indices(index, target);
        self.reorder_files_by_package_order();
        self.reorder_urls_by_package_order();
        true
    }

    pub fn move_file_within_package_by(&mut self, file_id: &FileId, delta: isize) -> bool {
        let Some((from_global, _, file)) = self.files.get_full(file_id) else {
            return false;
        };
        let package_id = file.package_id;
        let index = self
            .files
            .values()
            .take(from_global)
            .filter(|existing| existing.package_id == package_id)
            .count();
        let target = index.saturating_add_signed(delta);
        if target == index {
            return false;
        }
        let Some((to_global, _)) = self
            .files
            .values()
            .enumerate()
            .filter(|(_, existing)| existing.package_id == package_id)
            .nth(target)
        else {
            return false;
        };
        self.files.move_index(from_global, to_global);
        true
    }

    pub fn package_files(&self, package_id: &PackageId) -> impl Iterator<Item = &FileState> + '_ {
        let package_id = *package_id;
        self.files
            .values()
            .filter(move |file| file.package_id == package_id)
    }

    #[must_use]
    pub fn package_has_files(&self, package_id: &PackageId) -> bool {
        self.packages
            .get(package_id)
            .is_some_and(|package| package.progress.file_count() > 0)
    }

    #[cfg(test)]
    #[must_use]
    pub fn package_file_ids(&self, package_id: &PackageId) -> Vec<FileId> {
        self.package_files(package_id)
            .map(|file| file.id.clone())
            .collect()
    }

    #[must_use]
    pub fn pending_file_ids(&self) -> Vec<FileId> {
        #[cfg(test)]
        PENDING_FILE_IDS_CALLS.with(|count| count.set(count.get().saturating_add(1)));
        let mut pending: Vec<(u8, FileId)> = self
            .files
            .values()
            .filter(|file| file.lifecycle.is_pending())
            .map(|file| {
                let rank = self
                    .packages
                    .get(&file.package_id)
                    .map_or(PackagePriority::Normal.rank(), |package| {
                        package.priority.rank()
                    });
                (rank, file.id.clone())
            })
            .collect();
        pending.sort_by(|(a, _), (b, _)| b.cmp(a));
        pending.into_iter().map(|(_, id)| id).collect()
    }

    #[must_use]
    pub fn package_for_key(&self, package_key: &PackageKey) -> Option<&PackageState> {
        self.packages
            .values()
            .find(|package| &package.key == package_key)
    }

    pub(crate) fn package_insert_index(&self, package_id: &PackageId) -> usize {
        if !self.packages.contains_key(package_id) {
            return self.files.len();
        }

        let mut insert_index = 0_usize;
        let mut remaining_files = self.files.values().peekable();
        for current_package_id in self.packages.keys() {
            while remaining_files
                .peek()
                .is_some_and(|file| file.package_id == *current_package_id)
            {
                remaining_files.next();
                insert_index = insert_index.saturating_add(1);
            }
            if current_package_id == package_id {
                return insert_index;
            }
        }

        self.files.len()
    }

    pub(crate) fn reorder_files_by_package_order(&mut self) {
        let file_count = self.files.len();
        let mut grouped =
            HashMap::<PackageId, Vec<(FileId, FileState)>, FxBuildHasher>::with_hasher(
                FxBuildHasher,
            );
        for (file_id, file) in std::mem::take(&mut self.files) {
            grouped
                .entry(file.package_id)
                .or_default()
                .push((file_id, file));
        }

        let mut reordered = FileStateIndex::with_capacity_and_hasher(file_count, FxBuildHasher);
        for package_id in self.packages.keys() {
            if let Some(files) = grouped.remove(package_id) {
                reordered.extend(files);
            }
        }
        debug_assert!(
            grouped.is_empty(),
            "all files should belong to a known package before reordering"
        );
        for files in grouped.into_values() {
            reordered.extend(files);
        }
        self.files = reordered;
    }

    fn reorder_urls_by_package_order(&mut self) {
        let url_count = self.urls.len();
        let mut source_url_package_ids =
            HashMap::<&str, PackageId, FxBuildHasher>::with_hasher(FxBuildHasher);
        for file in self.files.values() {
            source_url_package_ids
                .entry(file.source_url.as_str())
                .or_insert(file.package_id);
        }
        let mut grouped =
            HashMap::<PackageId, Vec<(UrlId, TrackedUrlState)>, FxBuildHasher>::with_hasher(
                FxBuildHasher,
            );
        let mut unresolved = Vec::new();
        for (url, state) in std::mem::take(&mut self.urls) {
            let Some(&package_id) = source_url_package_ids.get(url.as_str()) else {
                unresolved.push((url, state));
                continue;
            };
            grouped.entry(package_id).or_default().push((url, state));
        }

        let mut reordered = UrlStateIndex::with_capacity_and_hasher(url_count, FxBuildHasher);
        for package_id in self.packages.keys() {
            if let Some(urls) = grouped.remove(package_id) {
                reordered.extend(urls);
            }
        }
        for urls in grouped.into_values() {
            reordered.extend(urls);
        }
        reordered.extend(unresolved);
        self.urls = reordered;
    }
}

pub(crate) fn url_has_remaining_work<'a>(
    url: &str,
    files: impl IntoIterator<Item = (&'a str, bool)>,
) -> bool {
    let mut saw_file_for_url = false;
    for (source_url, is_terminal) in files {
        if source_url != url {
            continue;
        }
        saw_file_for_url = true;
        if !is_terminal {
            return true;
        }
    }
    !saw_file_for_url
}
