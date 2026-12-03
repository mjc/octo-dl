use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

use crate::DownloadConfig;
use crate::core::{FileId, PackageId};
use crate::tui::dashboard::SharedDashboardSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Popup {
    None,
    Login,
    Config,
    Confirm,
    Sort,
    Help,
    ErrorDetail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteFile(FileId),
    DeletePackage(PackageId),
    ResetFile(FileId),
    ResetPackage(PackageId),
}

/// What to do when `auto_login` finds no credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCredentialsFallback {
    /// Open the login popup so the user can type them in.
    ShowPopup,
    /// Do nothing — used by headless API mode.
    Silent,
}

pub struct LoginState {
    email: String,
    password: String,
    mfa: String,
    cursors: [usize; 3],
    pub active_field: usize,
    pub error: Option<String>,
    pub logging_in: bool,
}

impl LoginState {
    pub const fn new() -> Self {
        Self {
            email: String::new(),
            password: String::new(),
            mfa: String::new(),
            cursors: [0; 3],
            active_field: 0,
            error: None,
            logging_in: false,
        }
    }

    pub fn set_credentials(&mut self, email: String, password: String, mfa: String) -> bool {
        if email.is_empty() || password.is_empty() {
            return false;
        }
        self.email = email;
        self.password = password;
        self.mfa = mfa;
        true
    }

    pub fn set_credentials_if_missing(&mut self, email: &str, password: &str, mfa: &str) {
        if self.email.is_empty() && !email.is_empty() {
            email.clone_into(&mut self.email);
        }
        if self.password.is_empty() && !password.is_empty() {
            password.clone_into(&mut self.password);
        }
        if self.mfa.is_empty() && !mfa.is_empty() {
            mfa.clone_into(&mut self.mfa);
        }
    }

    pub const fn has_credentials(&self) -> bool {
        !self.email.is_empty() && !self.password.is_empty()
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn mfa(&self) -> &str {
        &self.mfa
    }

    pub fn mfa_option(&self) -> Option<&str> {
        if self.mfa.is_empty() {
            None
        } else {
            Some(&self.mfa)
        }
    }

    pub fn active_cursor(&self) -> usize {
        self.cursors[self.active_field.min(2)]
    }

    pub const fn active_value_and_cursor_mut(&mut self) -> (&mut String, &mut usize) {
        match self.active_field {
            0 => (&mut self.email, &mut self.cursors[0]),
            1 => (&mut self.password, &mut self.cursors[1]),
            _ => (&mut self.mfa, &mut self.cursors[2]),
        }
    }

    pub const fn field_count() -> usize {
        3
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigField {
    ChunksPerFile,
    MegaChunksPerRequest,
    ConcurrentFiles,
    ForceOverwrite,
    CleanupOnError,
}

impl ConfigField {
    pub const ALL: [Self; 5] = [
        Self::ChunksPerFile,
        Self::MegaChunksPerRequest,
        Self::ConcurrentFiles,
        Self::ForceOverwrite,
        Self::CleanupOnError,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::ChunksPerFile => "Chunks per file",
            Self::MegaChunksPerRequest => "MEGA chunks/request",
            Self::ConcurrentFiles => "Concurrent files",
            Self::ForceOverwrite => "Force overwrite",
            Self::CleanupOnError => "Cleanup on error",
        }
    }
}

pub struct ConfigState {
    pub config: DownloadConfig,
    pub active_field: usize,
}

/// The point at which an accepted configuration update takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigActivation {
    /// The running downloader keeps its immutable startup configuration.
    NextRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPersistence {
    SessionAndConfigFile,
    SessionOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigUpdateRejection {
    ConfigFile(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigUpdateOutcome {
    Accepted {
        activation: ConfigActivation,
        persistence: ConfigPersistence,
    },
    Rejected(ConfigUpdateRejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Queue,
    Status,
    Name,
    Percent,
}

impl SortKey {
    pub const ALL: [Self; 4] = [Self::Queue, Self::Status, Self::Name, Self::Percent];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Queue => "Queue order",
            Self::Status => "Status priority",
            Self::Name => "Name",
            Self::Percent => "Percent downloaded",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Asc => "Ascending",
            Self::Desc => "Descending",
        }
    }

    pub const fn toggled(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

pub struct SortState {
    pub key: SortKey,
    pub direction: SortDirection,
    pub active_field: usize,
}

impl SortState {
    pub const fn new() -> Self {
        Self {
            key: SortKey::Queue,
            direction: SortDirection::Asc,
            active_field: 0,
        }
    }
}

impl ConfigState {
    pub fn new() -> Self {
        Self {
            config: DownloadConfig::default(),
            active_field: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Queued,
    Downloading,
    Complete,
    Error(String),
}

impl FileStatus {
    pub(crate) const fn is_downloading(&self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Queued | Self::Complete | Self::Error(_) => false,
        }
    }

    pub(crate) const fn is_error(&self) -> bool {
        match self {
            Self::Error(_) => true,
            Self::Queued | Self::Downloading | Self::Complete => false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    pub id: FileId,
    pub name: String,
    pub size: u64,
    pub downloaded: u64,
    pub status: FileStatus,
}

#[derive(Debug, Clone)]
pub enum TransientRow {
    PendingUrl { file: FileEntry, source_url: String },
    UrlError { file: FileEntry, source_url: String },
    UiError { file: FileEntry },
}

impl TransientRow {
    pub(crate) const fn file(&self) -> &FileEntry {
        match self {
            Self::PendingUrl { file, .. }
            | Self::UrlError { file, .. }
            | Self::UiError { file } => file,
        }
    }

    pub(crate) const fn file_mut(&mut self) -> &mut FileEntry {
        match self {
            Self::PendingUrl { file, .. }
            | Self::UrlError { file, .. }
            | Self::UiError { file } => file,
        }
    }

    pub(crate) fn source_url(&self) -> Option<&str> {
        match self {
            Self::PendingUrl { source_url, .. } | Self::UrlError { source_url, .. } => {
                Some(source_url)
            }
            Self::UiError { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VisibleFileContext {
    pub id: FileId,
    pub status: FileStatus,
    pub source_url: Option<String>,
    pub artifact_path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitPolicy {
    Enabled,
    Disabled,
}

impl QuitPolicy {
    pub const fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    pub const fn is_enabled(self) -> bool {
        match self {
            Self::Enabled => true,
            Self::Disabled => false,
        }
    }
}

#[derive(Debug)]
pub enum UiAction {
    AddUrls(Vec<String>),
    AddLocalUrls(Vec<String>),
    Login {
        email: String,
        password: String,
        mfa: String,
    },
    TogglePause,
    DeleteFile(FileId),
    DeletePackage(PackageId),
    RetryFile(FileId),
    RetryUrl(String),
    RetryPackage(PackageId),
    ReverifyFile(FileId),
    ReverifyPackage(PackageId),
    ResetFile(FileId),
    ResetPackage(PackageId),
    MoveFile {
        file_id: FileId,
        delta: isize,
    },
    MovePackage {
        package_id: PackageId,
        delta: isize,
    },
    UpdateConfig {
        chunks_per_file: Option<usize>,
        mega_chunks_per_request: Option<usize>,
        concurrent_files: Option<usize>,
        force_overwrite: Option<bool>,
        cleanup_on_error: Option<bool>,
    },
}

#[derive(Clone)]
pub struct SharedAppState {
    pub action_tx: mpsc::Sender<UiAction>,
    pub state_rx: watch::Receiver<SharedDashboardSnapshot>,
}

pub struct SharedStateChannels {
    pub action_rx: mpsc::Receiver<UiAction>,
    pub state_tx: watch::Sender<SharedDashboardSnapshot>,
    pub shared_state: Option<SharedAppState>,
}
