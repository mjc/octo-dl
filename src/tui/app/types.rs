use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tui_input::{Input, InputRequest};

use crate::DownloadConfig;
use crate::core::{FileId, PackageId};
use crate::tui::dashboard::SharedDashboardSnapshot;

const STATUS_ALERT_TTL: std::time::Duration = std::time::Duration::from_secs(4);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBanner {
    Persistent(String),
    Alert {
        message: String,
        expires_at: std::time::Instant,
    },
}

impl Default for StatusBanner {
    fn default() -> Self {
        Self::Persistent(String::new())
    }
}

impl StatusBanner {
    pub fn alert(message: impl Into<String>) -> Self {
        Self::Alert {
            message: message.into(),
            expires_at: std::time::Instant::now() + STATUS_ALERT_TTL,
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Persistent(message) | Self::Alert { message, .. } => message,
        }
    }

    pub const fn alert_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Alert { expires_at, .. } => Some(*expires_at),
            Self::Persistent(_) => None,
        }
    }

    pub fn active_alert_at(&self, now: std::time::Instant) -> Option<&str> {
        match self {
            Self::Alert {
                message,
                expires_at,
            } if now < *expires_at => Some(message),
            Self::Persistent(_) | Self::Alert { .. } => None,
        }
    }

    pub fn clear_expired_alert_at(&mut self, now: std::time::Instant) -> Option<&str> {
        if let Self::Alert { expires_at, .. } = self
            && now >= *expires_at
        {
            self.clear();
        }
        self.active_alert_at(now)
    }

    pub fn expire_alert(&mut self, now: std::time::Instant) -> bool {
        if let Self::Alert { expires_at, .. } = self
            && now < *expires_at
        {
            return false;
        }
        if let Self::Alert { message, .. } = self {
            *self = Self::Persistent(std::mem::take(message));
        }
        true
    }

    pub fn clear(&mut self) {
        *self = Self::Persistent(String::new());
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Popup {
    None,
    Login,
    Config,
    Confirm(ConfirmAction),
    Sort,
    Help,
    ErrorDetail(String),
    Inspector,
    AddDownload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpansionOverride {
    Expanded,
    Collapsed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueTarget {
    Package(PackageId),
    File(FileId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfirmAction {
    Delete(QueueTarget),
    Reset(QueueTarget),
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
    fields: [Input; 3],
    pub active_field: LoginField,
    pub error: Option<String>,
}

#[derive(Default)]
pub enum AuthState {
    #[default]
    Unauthenticated,
    Deferred {
        fallback: NoCredentialsFallback,
        deadline: std::time::Instant,
    },
    LoggingIn {
        client_rx: tokio::sync::oneshot::Receiver<crate::tui::event::AuthenticatedClient>,
    },
    Authenticated {
        pending_client_rx:
            Option<tokio::sync::oneshot::Receiver<crate::tui::event::AuthenticatedClient>>,
    },
}

impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthenticated => f.write_str("Unauthenticated"),
            Self::Deferred { fallback, deadline } => f
                .debug_struct("Deferred")
                .field("fallback", fallback)
                .field("deadline", deadline)
                .finish(),
            Self::LoggingIn { .. } => f.write_str("LoggingIn { .. }"),
            Self::Authenticated { pending_client_rx } => f
                .debug_struct("Authenticated")
                .field("has_pending_client_rx", &pending_client_rx.is_some())
                .finish(),
        }
    }
}

impl AuthState {
    pub(crate) const fn is_authenticated(&self) -> bool {
        match self {
            Self::Authenticated { .. } => true,
            Self::Unauthenticated | Self::Deferred { .. } | Self::LoggingIn { .. } => false,
        }
    }

    pub(crate) const fn is_logging_in(&self) -> bool {
        match self {
            Self::LoggingIn { .. } => true,
            Self::Unauthenticated | Self::Deferred { .. } | Self::Authenticated { .. } => false,
        }
    }

    pub(crate) const fn is_deferred(&self) -> bool {
        match self {
            Self::Deferred { .. } => true,
            Self::Unauthenticated | Self::LoggingIn { .. } | Self::Authenticated { .. } => false,
        }
    }

    pub(crate) const fn has_pending_client_rx(&self) -> bool {
        match self {
            Self::LoggingIn { .. } => true,
            Self::Authenticated { pending_client_rx } => pending_client_rx.is_some(),
            Self::Unauthenticated | Self::Deferred { .. } => false,
        }
    }

    pub(crate) fn take_client_rx(
        &mut self,
    ) -> Option<tokio::sync::oneshot::Receiver<crate::tui::event::AuthenticatedClient>> {
        match self {
            Self::Authenticated { pending_client_rx } => pending_client_rx.take(),
            Self::LoggingIn { .. } => {
                let Self::LoggingIn { client_rx } = std::mem::take(self) else {
                    unreachable!();
                };
                Some(client_rx)
            }
            Self::Unauthenticated | Self::Deferred { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiMode {
    Disabled {
        configured_port: u16,
    },
    Active {
        configured_port: u16,
        active_port: u16,
    },
}

impl ApiMode {
    pub(crate) const fn from_configured_port(port: u16) -> Self {
        if port == 0 {
            Self::Disabled { configured_port: 0 }
        } else {
            Self::Active {
                configured_port: port,
                active_port: port,
            }
        }
    }

    pub(crate) const fn configured_port(self) -> u16 {
        match self {
            Self::Disabled { configured_port }
            | Self::Active {
                configured_port, ..
            } => configured_port,
        }
    }

    pub(crate) const fn active_port(self) -> Option<u16> {
        match self {
            Self::Disabled { .. } => None,
            Self::Active { active_port, .. } => Some(active_port),
        }
    }

    pub(crate) const fn set_active_port(&mut self, active_port: Option<u16>) {
        let configured_port = self.configured_port();
        *self = match active_port {
            Some(active_port) => Self::Active {
                configured_port,
                active_port,
            },
            None => Self::Disabled { configured_port },
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginField {
    Email,
    Password,
    Mfa,
}

impl LoginField {
    pub const ALL: [Self; 3] = [Self::Email, Self::Password, Self::Mfa];

    pub const fn next(self) -> Self {
        match self {
            Self::Email => Self::Password,
            Self::Password => Self::Mfa,
            Self::Mfa => Self::Email,
        }
    }

    pub const fn previous(self) -> Self {
        match self {
            Self::Email => Self::Mfa,
            Self::Password => Self::Email,
            Self::Mfa => Self::Password,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Email => 0,
            Self::Password => 1,
            Self::Mfa => 2,
        }
    }
}

impl LoginState {
    pub fn new() -> Self {
        Self {
            fields: std::array::from_fn(|_| Input::default()),
            active_field: LoginField::Email,
            error: None,
        }
    }

    pub fn set_credentials(&mut self, email: String, password: String, mfa: String) -> bool {
        if email.is_empty() || password.is_empty() {
            return false;
        }
        self.fields[0] = Input::from(email);
        self.fields[1] = Input::from(password);
        self.fields[2] = Input::from(mfa);
        true
    }

    pub fn set_credentials_if_missing(&mut self, email: &str, password: &str, mfa: &str) {
        if self.fields[0].value().is_empty() && !email.is_empty() {
            self.fields[0] = Input::from(email);
        }
        if self.fields[1].value().is_empty() && !password.is_empty() {
            self.fields[1] = Input::from(password);
        }
        if self.fields[2].value().is_empty() && !mfa.is_empty() {
            self.fields[2] = Input::from(mfa);
        }
    }

    pub fn has_credentials(&self) -> bool {
        !self.email().is_empty() && !self.password().is_empty()
    }

    pub fn email(&self) -> &str {
        self.fields[0].value()
    }

    pub fn password(&self) -> &str {
        self.fields[1].value()
    }

    pub fn mfa(&self) -> &str {
        self.fields[2].value()
    }

    pub fn mfa_option(&self) -> Option<&str> {
        let mfa = self.mfa();
        if mfa.is_empty() { None } else { Some(mfa) }
    }

    pub fn active_cursor(&self) -> usize {
        self.fields[self.active_field.index()].cursor()
    }

    pub fn handle_active_input_request(&mut self, request: InputRequest) -> bool {
        let changed = self.fields[self.active_field.index()]
            .handle(request)
            .is_some();
        if changed {
            self.error = None;
        }
        changed
    }

    pub fn paste_into_active(&mut self, text: &str) {
        let input = &mut self.fields[self.active_field.index()];
        super::super::input::paste_single_line(input, text.trim());
        self.error = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigField {
    ChunksPerFile,
    MegaChunksPerRequest,
    ConcurrentFiles,
    DuplicatePolicy,
    CleanupOnError,
    MaxDownloadRate,
    MinFreeBytes,
    StartStaged,
    AutoExtract,
    DeleteAfterExtract,
}

impl ConfigField {
    pub const ALL: [Self; 10] = [
        Self::ChunksPerFile,
        Self::MegaChunksPerRequest,
        Self::ConcurrentFiles,
        Self::DuplicatePolicy,
        Self::CleanupOnError,
        Self::MaxDownloadRate,
        Self::MinFreeBytes,
        Self::StartStaged,
        Self::AutoExtract,
        Self::DeleteAfterExtract,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::ChunksPerFile => "Chunks per file",
            Self::MegaChunksPerRequest => "MEGA chunks/request",
            Self::ConcurrentFiles => "Concurrent files",
            Self::DuplicatePolicy => "Duplicate policy",
            Self::CleanupOnError => "Cleanup on error",
            Self::MaxDownloadRate => "Speed cap",
            Self::MinFreeBytes => "Min free disk",
            Self::StartStaged => "Start staged",
            Self::AutoExtract => "Auto-extract",
            Self::DeleteAfterExtract => "Delete archives",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::ChunksPerFile => Self::MegaChunksPerRequest,
            Self::MegaChunksPerRequest => Self::ConcurrentFiles,
            Self::ConcurrentFiles => Self::DuplicatePolicy,
            Self::DuplicatePolicy => Self::CleanupOnError,
            Self::CleanupOnError => Self::MaxDownloadRate,
            Self::MaxDownloadRate => Self::MinFreeBytes,
            Self::MinFreeBytes => Self::StartStaged,
            Self::StartStaged => Self::AutoExtract,
            Self::AutoExtract => Self::DeleteAfterExtract,
            Self::DeleteAfterExtract => Self::ChunksPerFile,
        }
    }

    pub const fn previous(self) -> Self {
        match self {
            Self::ChunksPerFile => Self::DeleteAfterExtract,
            Self::MegaChunksPerRequest => Self::ChunksPerFile,
            Self::ConcurrentFiles => Self::MegaChunksPerRequest,
            Self::DuplicatePolicy => Self::ConcurrentFiles,
            Self::CleanupOnError => Self::DuplicatePolicy,
            Self::MaxDownloadRate => Self::CleanupOnError,
            Self::MinFreeBytes => Self::MaxDownloadRate,
            Self::StartStaged => Self::MinFreeBytes,
            Self::AutoExtract => Self::StartStaged,
            Self::DeleteAfterExtract => Self::AutoExtract,
        }
    }
}

pub struct ConfigState {
    pub config: DownloadConfig,
    pub active_field: ConfigField,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Key(SortKey),
    Direction,
}

impl SortField {
    pub const fn next(self) -> Self {
        match self {
            Self::Key(SortKey::Queue) => Self::Key(SortKey::Status),
            Self::Key(SortKey::Status) => Self::Key(SortKey::Name),
            Self::Key(SortKey::Name) => Self::Key(SortKey::Percent),
            Self::Key(SortKey::Percent) => Self::Direction,
            Self::Direction => Self::Key(SortKey::Queue),
        }
    }

    pub const fn previous(self) -> Self {
        match self {
            Self::Key(SortKey::Queue) => Self::Direction,
            Self::Key(SortKey::Status) => Self::Key(SortKey::Queue),
            Self::Key(SortKey::Name) => Self::Key(SortKey::Status),
            Self::Key(SortKey::Percent) => Self::Key(SortKey::Name),
            Self::Direction => Self::Key(SortKey::Percent),
        }
    }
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

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Status => "status",
            Self::Name => "name",
            Self::Percent => "pct",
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

    pub const fn arrow(self) -> &'static str {
        match self {
            Self::Asc => "\u{25b2}",
            Self::Desc => "\u{25bc}",
        }
    }

    pub const fn toggled(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

pub struct FilterState {
    pub tab: crate::tui::dashboard::FilterTab,
    pub input: tui_input::Input,
    pub editing: bool,
    pub revision: u64,
}

impl Default for FilterState {
    fn default() -> Self {
        Self::new()
    }
}

impl FilterState {
    pub fn new() -> Self {
        Self {
            tab: crate::tui::dashboard::FilterTab::All,
            input: tui_input::Input::default(),
            editing: false,
            revision: 0,
        }
    }

    pub const fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn is_active(&self) -> bool {
        match self.tab {
            crate::tui::dashboard::FilterTab::All => !self.input.value().is_empty(),
            crate::tui::dashboard::FilterTab::Active
            | crate::tui::dashboard::FilterTab::Queued
            | crate::tui::dashboard::FilterTab::Staged
            | crate::tui::dashboard::FilterTab::Done
            | crate::tui::dashboard::FilterTab::Failed => true,
        }
    }
}

pub struct SortState {
    pub key: SortKey,
    pub direction: SortDirection,
    pub active_field: SortField,
}

impl SortState {
    pub const fn new() -> Self {
        Self {
            key: SortKey::Queue,
            direction: SortDirection::Asc,
            active_field: SortField::Key(SortKey::Queue),
        }
    }
}

impl ConfigState {
    pub fn new() -> Self {
        Self {
            config: DownloadConfig::default(),
            active_field: ConfigField::ChunksPerFile,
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

    pub(crate) fn into_file(self) -> FileEntry {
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

pub enum UiAction {
    AddUrls(Vec<String>),
    AddLocalUrls(Vec<String>),
    AddStagedUrls(Vec<String>),
    Login {
        email: String,
        password: String,
        mfa: String,
    },
    TogglePause,
    Start(QueueTarget),
    Delete(QueueTarget),
    Retry(QueueTarget),
    RetryUrl(String),
    Reverify(QueueTarget),
    Reset(QueueTarget),
    Move {
        target: QueueTarget,
        delta: isize,
    },
    SetPackagePriority {
        package_id: PackageId,
        priority: crate::core::PackagePriority,
    },
    UpdateConfig {
        chunks_per_file: Option<std::num::NonZeroUsize>,
        mega_chunks_per_request: Option<std::num::NonZeroUsize>,
        concurrent_files: Option<std::num::NonZeroUsize>,
        force_overwrite: Option<bool>,
        cleanup_on_error: Option<bool>,
        duplicate_policy: Option<crate::config::DuplicatePolicy>,
        min_free_bytes: Option<u64>,
        max_download_bytes_per_sec: Option<crate::download::RateLimitOverride>,
        start_staged: Option<bool>,
        auto_extract: Option<bool>,
        delete_after_extract: Option<bool>,
    },
}

impl std::fmt::Debug for UiAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AddUrls(urls) => formatter.debug_tuple("AddUrls").field(urls).finish(),
            Self::AddLocalUrls(urls) => formatter.debug_tuple("AddLocalUrls").field(urls).finish(),
            Self::AddStagedUrls(urls) => {
                formatter.debug_tuple("AddStagedUrls").field(urls).finish()
            }
            Self::Login { .. } => formatter.debug_tuple("Login").field(&"[REDACTED]").finish(),
            Self::TogglePause => formatter.write_str("TogglePause"),
            Self::Start(target) => formatter.debug_tuple("Start").field(target).finish(),
            Self::Delete(target) => formatter.debug_tuple("Delete").field(target).finish(),
            Self::Retry(target) => formatter.debug_tuple("Retry").field(target).finish(),
            Self::RetryUrl(url) => formatter.debug_tuple("RetryUrl").field(url).finish(),
            Self::Reverify(target) => formatter.debug_tuple("Reverify").field(target).finish(),
            Self::Reset(target) => formatter.debug_tuple("Reset").field(target).finish(),
            Self::Move { target, delta } => formatter
                .debug_struct("Move")
                .field("target", target)
                .field("delta", delta)
                .finish(),
            Self::SetPackagePriority {
                package_id,
                priority,
            } => formatter
                .debug_struct("SetPackagePriority")
                .field("package_id", package_id)
                .field("priority", priority)
                .finish(),
            Self::UpdateConfig {
                chunks_per_file,
                mega_chunks_per_request,
                concurrent_files,
                force_overwrite,
                cleanup_on_error,
                duplicate_policy,
                min_free_bytes,
                max_download_bytes_per_sec,
                start_staged,
                auto_extract,
                delete_after_extract,
            } => formatter
                .debug_struct("UpdateConfig")
                .field("chunks_per_file", chunks_per_file)
                .field("mega_chunks_per_request", mega_chunks_per_request)
                .field("concurrent_files", concurrent_files)
                .field("force_overwrite", force_overwrite)
                .field("cleanup_on_error", cleanup_on_error)
                .field("duplicate_policy", duplicate_policy)
                .field("min_free_bytes", min_free_bytes)
                .field("max_download_bytes_per_sec", max_download_bytes_per_sec)
                .field("start_staged", start_staged)
                .field("auto_extract", auto_extract)
                .field("delete_after_extract", delete_after_extract)
                .finish(),
        }
    }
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
