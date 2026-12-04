#![allow(
    clippy::debug_assert_with_mut_call,
    clippy::needless_lifetimes,
    clippy::option_if_let_else,
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    clippy::too_many_lines
)]

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::widgets::{Block, Borders, ListState};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::ser::{SerializeSeq, SerializeStruct, SerializeStructVariant};
use serde::{Deserialize, Serialize};

#[cfg(test)]
use std::cell::Cell;

use crate::DownloadConfig;
use crate::core::{FileId, PackageId, PackageStatus};

use super::app::{App, FileStatus, Popup};
use super::package_stats::PackageDisplayStats;
use super::visible::TuiRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DashboardLayout {
    pub(super) progress: Rect,
    pub(super) list: Rect,
    pub(super) list_inner: Rect,
    pub(super) status: Rect,
    pub(super) controls: Rect,
}

pub(super) fn dashboard_layout(area: Rect) -> DashboardLayout {
    let inner = Block::default().borders(Borders::ALL).inner(area);
    let panels = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);
    DashboardLayout {
        progress: panels[0],
        list: panels[1],
        list_inner: Block::default().borders(Borders::ALL).inner(panels[1]),
        status: panels[2],
        controls: panels[3],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DashboardUiMode {
    Headless,
    Tui,
    Attached,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DashboardRow {
    Package { package_id: String },
    File { package_id: String, file_id: String },
}

impl DashboardRow {
    fn is_package(&self, target_id: &str) -> bool {
        match self {
            Self::Package { package_id } => package_id == target_id,
            Self::File { .. } => false,
        }
    }

    fn is_file_of(&self, target_id: &str) -> bool {
        match self {
            Self::Package { .. } => false,
            Self::File { package_id, .. } => package_id == target_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DashboardFileStatus {
    Queued,
    Downloading,
    Verifying,
    Complete,
    Error { message: String },
}

impl DashboardFileStatus {
    #[must_use]
    pub const fn is_downloading(&self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Queued | Self::Verifying | Self::Complete | Self::Error { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.is_downloading() || self.is_verifying()
    }

    #[must_use]
    pub const fn is_queued(&self) -> bool {
        match self {
            Self::Queued => true,
            Self::Downloading | Self::Verifying | Self::Complete | Self::Error { .. } => false,
        }
    }

    #[must_use]
    pub const fn is_error(&self) -> bool {
        match self {
            Self::Error { .. } => true,
            Self::Queued | Self::Downloading | Self::Verifying | Self::Complete => false,
        }
    }

    #[must_use]
    pub const fn is_verifying(&self) -> bool {
        match self {
            Self::Verifying => true,
            Self::Queued | Self::Downloading | Self::Complete | Self::Error { .. } => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardPackageRow {
    pub id: String,
    pub source_url: String,
    pub display_name: String,
    pub status: PackageStatus,
    pub file_ids: Vec<String>,
    pub present_files: usize,
    pub completed_files: usize,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u64,
    pub expanded: bool,
    #[serde(default)]
    pub folder_label: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardFileRow {
    pub id: String,
    pub package_id: String,
    pub name: String,
    pub size: u64,
    pub downloaded: u64,
    pub speed: u64,
    pub status: DashboardFileStatus,
    #[serde(default)]
    pub package_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardTotals {
    pub total_downloaded: u64,
    pub total_size: u64,
    pub files_completed: usize,
    pub files_total: usize,
    pub current_speed: u64,
    pub run_total_bytes: u64,
    pub run_completed_bytes: u64,
    pub run_file_total: usize,
    pub run_file_completed: usize,
}

impl DashboardTotals {
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            total_downloaded: 0,
            total_size: 0,
            files_completed: 0,
            files_total: 0,
            current_speed: 0,
            run_total_bytes: 0,
            run_completed_bytes: 0,
            run_file_total: 0,
            run_file_completed: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardMetrics {
    pub cpu_usage: f32,
    pub memory_rss: u64,
    pub api_port: u16,
}

impl DashboardMetrics {
    #[must_use]
    pub const fn empty(api_port: u16) -> Self {
        Self {
            cpu_usage: 0.0,
            memory_rss: 0,
            api_port,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadDashboardState {
    pub authenticated: bool,
    pub paused: bool,
    pub logging_in: bool,
    #[serde(default)]
    pub login_error: Option<String>,
    pub popup: Popup,
    pub ui_mode: DashboardUiMode,
    pub read_only: bool,
    pub status: String,
    pub packages: Vec<DashboardPackageRow>,
    pub files: Vec<DashboardFileRow>,
    pub rows: Vec<DashboardRow>,
    pub totals: DashboardTotals,
    pub metrics: DashboardMetrics,
    pub config: DownloadConfig,
}

impl DownloadDashboardState {
    #[must_use]
    pub fn empty(
        ui_mode: DashboardUiMode,
        read_only: bool,
        status: impl Into<String>,
        api_port: u16,
    ) -> Self {
        Self {
            authenticated: false,
            paused: false,
            logging_in: false,
            login_error: None,
            popup: Popup::None,
            ui_mode,
            read_only,
            status: status.into(),
            packages: Vec::new(),
            files: Vec::new(),
            rows: Vec::new(),
            totals: DashboardTotals::empty(),
            metrics: DashboardMetrics::empty(api_port),
            config: DownloadConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetMatch {
    Package(PackageId),
    File(FileId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetLookupResult {
    Found(TargetMatch),
    NotFound,
    Ambiguous,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TargetIndex {
    packages: FxHashSet<PackageId>,
    package_ids_by_name: FxHashMap<String, Vec<PackageId>>,
    files: FxHashSet<FileId>,
    file_ids_by_name: FxHashMap<String, Vec<FileId>>,
}

impl TargetIndex {
    #[must_use]
    pub fn resolve(&self, id: Option<&str>, name: Option<&str>) -> TargetLookupResult {
        let mut found: Option<TargetMatch> = None;
        let mut record = |candidate: TargetMatch| -> bool {
            match &found {
                None => {
                    found = Some(candidate);
                    true
                }
                Some(existing) if existing == &candidate => true,
                Some(_) => false,
            }
        };

        if let Some(id) = id {
            if let Ok(package_id) = PackageId::from_str(id)
                && self.packages.contains(&package_id)
                && !record(TargetMatch::Package(package_id))
            {
                return TargetLookupResult::Ambiguous;
            }
            if let Some(file_id) = self.files.get(id)
                && !record(TargetMatch::File(file_id.clone()))
            {
                return TargetLookupResult::Ambiguous;
            }
        }

        if let Some(name) = name {
            if let Some(package_ids) = self.package_ids_by_name.get(name) {
                for &package_id in package_ids {
                    if !record(TargetMatch::Package(package_id)) {
                        return TargetLookupResult::Ambiguous;
                    }
                }
            }
            if let Some(file_ids) = self.file_ids_by_name.get(name) {
                for file_id in file_ids {
                    if !record(TargetMatch::File(file_id.clone())) {
                        return TargetLookupResult::Ambiguous;
                    }
                }
            }
        }

        match found {
            Some(target) => TargetLookupResult::Found(target),
            None => TargetLookupResult::NotFound,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn from_dashboard(state: &DownloadDashboardState) -> Self {
        let mut index = Self::default();
        for package in &state.packages {
            if let Ok(package_id) = PackageId::from_str(&package.id) {
                index.packages.insert(package_id);
                index
                    .package_ids_by_name
                    .entry(package.display_name.clone())
                    .or_default()
                    .push(package_id);
            }
        }
        for file in &state.files {
            let file_id = FileId::from(file.id.as_str());
            index.files.insert(file_id.clone());
            index
                .file_ids_by_name
                .entry(file.name.clone())
                .or_default()
                .push(file_id);
        }
        index
    }
}

#[derive(Clone, Debug, Default)]
pub struct SharedDashboardSnapshot {
    pub binary: bytes::Bytes,
    pub targets: Arc<TargetIndex>,
}

pub fn dashboard_state_from_postcard(
    bytes: &[u8],
) -> Result<DownloadDashboardState, postcard::Error> {
    postcard::from_bytes(bytes)
}

#[cfg(test)]
pub fn dashboard_state_to_postcard(
    state: &DownloadDashboardState,
) -> Result<Vec<u8>, postcard::Error> {
    postcard::to_stdvec(state)
}

pub struct DashboardChrome<'a> {
    pub url_input: &'a str,
    pub url_input_cursor: usize,
    pub url_input_active: bool,
}

impl DashboardChrome<'_> {
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            url_input: "",
            url_input_cursor: 0,
            url_input_active: false,
        }
    }
}

#[derive(Default)]
pub struct AttachedDashboard {
    pub state: Option<DownloadDashboardState>,
    pub list_state: ListState,
    pub should_quit: bool,
    pub status: String,
    pub(crate) status_expires_at: Option<std::time::Instant>,
    pub(crate) pending_confirmation: Option<AttachedConfirmation>,
    pub(crate) url_input: String,
    pub(crate) url_input_active: bool,
    pub(crate) terminal_area: ratatui::layout::Rect,
    /// Packages the attached user opened. The service snapshot stays collapsed
    /// until this client inserts their files.
    pub(crate) expanded_packages: HashSet<String>,
    /// Packages the attached user closed after the service had them open.
    pub(crate) collapsed_packages: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedConfirmation {
    Delete,
    Reset,
}

impl AttachedDashboard {
    pub fn replace_state(&mut self, mut state: DownloadDashboardState) {
        let selected_row = self
            .state
            .as_ref()
            .and_then(|state| self.list_state.selected().and_then(|i| state.rows.get(i)))
            .cloned();
        let previous_index = self.list_state.selected();
        apply_attached_package_expansion(
            &mut state,
            &self.expanded_packages,
            &self.collapsed_packages,
        );
        self.state = Some(state);
        if let Some(state) = &self.state {
            if let Some(index) =
                selected_row.and_then(|selected| state.rows.iter().position(|row| *row == selected))
            {
                self.list_state.select(Some(index));
            } else if let Some(index) = previous_index {
                self.list_state.select(Some(index));
                clamp_selection(&mut self.list_state, state.rows.len());
            } else {
                clamp_selection(&mut self.list_state, state.rows.len());
            }
        }
    }

    pub fn select_delta(&mut self, delta: isize) {
        let len = self.state.as_ref().map_or(0, |state| state.rows.len());
        if len == 0 {
            self.list_state.select(None);
            return;
        }
        let current = self.list_state.selected().unwrap_or(0);
        let next = current
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
        self.list_state.select(Some(next));
    }

    pub fn toggle_selected_package(&mut self) {
        let Some(package_id) = self.selected_package_id() else {
            return;
        };
        if self.package_row_is_open(&package_id) {
            self.expanded_packages.remove(&package_id);
            self.collapsed_packages.insert(package_id);
        } else {
            self.collapsed_packages.remove(&package_id);
            self.expanded_packages.insert(package_id);
        }
        if let Some(state) = self.state.as_mut() {
            apply_attached_package_expansion(
                state,
                &self.expanded_packages,
                &self.collapsed_packages,
            );
        }
    }

    fn selected_package_id(&self) -> Option<String> {
        let state = self.state.as_ref()?;
        let row = state.rows.get(self.list_state.selected()?)?;
        match row {
            DashboardRow::Package { package_id } => Some(package_id.clone()),
            DashboardRow::File { .. } => None,
        }
    }

    fn package_row_is_open(&self, package_id: &str) -> bool {
        let Some(state) = &self.state else {
            return false;
        };
        let Some(index) = state.rows.iter().position(|row| row.is_package(package_id)) else {
            return false;
        };
        state
            .rows
            .get(index.saturating_add(1))
            .is_some_and(|row| row.is_file_of(package_id))
    }
}

fn apply_attached_package_expansion(
    state: &mut DownloadDashboardState,
    expanded: &HashSet<String>,
    collapsed: &HashSet<String>,
) {
    if expanded.is_empty() && collapsed.is_empty() {
        return;
    }

    let mut rows = Vec::with_capacity(state.rows.len().saturating_add(state.files.len()));
    let mut index = 0;
    while index < state.rows.len() {
        match &state.rows[index] {
            DashboardRow::Package { package_id } => {
                let package_id = package_id.clone();
                index += 1;
                let mut server_children = Vec::new();
                while let Some(DashboardRow::File {
                    package_id: child_id,
                    file_id,
                }) = state.rows.get(index)
                    && child_id == &package_id
                {
                    server_children.push(file_id.clone());
                    index += 1;
                }
                let open = if expanded.contains(&package_id) {
                    true
                } else if collapsed.contains(&package_id) {
                    false
                } else {
                    !server_children.is_empty()
                };
                if let Some(package) = state
                    .packages
                    .iter_mut()
                    .find(|package| package.id == package_id)
                {
                    package.expanded = open;
                }
                rows.push(DashboardRow::Package {
                    package_id: package_id.clone(),
                });
                if !open {
                    continue;
                }
                let file_ids = state
                    .packages
                    .iter()
                    .find(|package| package.id == package_id)
                    .filter(|package| !package.file_ids.is_empty())
                    .map(|package| package.file_ids.clone());
                let file_ids = file_ids.unwrap_or(server_children);
                rows.extend(file_ids.into_iter().map(|file_id| DashboardRow::File {
                    package_id: package_id.clone(),
                    file_id,
                }));
            }
            DashboardRow::File { .. } => {
                rows.push(state.rows[index].clone());
                index += 1;
            }
        }
    }
    state.rows = rows;
}

pub const fn clamp_selection(list_state: &mut ListState, row_count: usize) {
    if row_count == 0 {
        list_state.select(None);
    } else if list_state.selected().is_none() {
        list_state.select(Some(0));
    } else if let Some(selected) = list_state.selected()
        && selected >= row_count
    {
        list_state.select(Some(row_count.saturating_sub(1)));
    }
}

impl From<&FileStatus> for DashboardFileStatus {
    fn from(status: &FileStatus) -> Self {
        match status {
            FileStatus::Queued => Self::Queued,
            FileStatus::Downloading => Self::Downloading,
            FileStatus::Complete => Self::Complete,
            FileStatus::Error(message) => Self::Error {
                message: message.clone(),
            },
        }
    }
}

#[derive(Serialize)]
struct DashboardStateRef<'a> {
    authenticated: bool,
    paused: bool,
    logging_in: bool,
    login_error: Option<&'a str>,
    popup: Popup,
    ui_mode: DashboardUiMode,
    read_only: bool,
    status: &'a str,
    packages: DashboardPackagesRef<'a>,
    files: DashboardFilesRef<'a>,
    rows: DashboardRowsRef<'a>,
    totals: DashboardTotals,
    metrics: DashboardMetrics,
    config: &'a DownloadConfig,
}

struct DashboardPackagesRef<'a>(&'a App);

struct DashboardFilesRef<'a>(&'a App);

struct DashboardRowsRef<'a> {
    rows: super::app::VisibleRowsSnapshot<'a>,
}

struct DashboardFileRowRef<'a> {
    app: &'a App,
    file: super::app::VisibleFileRef<'a>,
}

struct CorePackageRowRef<'a> {
    app: &'a App,
    package: &'a crate::core::PackageState,
    file_ids: Vec<&'a FileId>,
    stats: PackageDisplayStats<'a>,
}

struct CorePackageRowBuilder<'a> {
    package: &'a crate::core::PackageState,
    file_ids: Vec<&'a FileId>,
    stats: PackageDisplayStats<'a>,
}

struct PackageFileIdsRef<'a>(&'a [&'a FileId]);

#[cfg(test)]
thread_local! {
    static CORE_PACKAGE_STATS_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
fn reset_core_package_stats_call_count() {
    CORE_PACKAGE_STATS_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
fn core_package_stats_call_count() -> usize {
    CORE_PACKAGE_STATS_CALLS.with(Cell::get)
}

#[cfg(test)]
pub(super) fn record_package_stats_call() {
    CORE_PACKAGE_STATS_CALLS.with(|count| count.set(count.get().saturating_add(1)));
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum DashboardFileStatusRef<'a> {
    Queued,
    Downloading,
    Verifying,
    Complete,
    Error { message: &'a str },
}

impl<'a> DashboardStateRef<'a> {
    fn new(app: &'a App, ui_mode: DashboardUiMode, read_only: bool) -> Self {
        Self {
            authenticated: app.authenticated,
            paused: app.paused,
            logging_in: app.login.logging_in,
            login_error: app.login.error.as_deref(),
            popup: app.popup.clone(),
            ui_mode,
            read_only,
            status: &app.status,
            packages: DashboardPackagesRef(app),
            files: DashboardFilesRef(app),
            rows: DashboardRowsRef {
                rows: app.visible_rows_snapshot(),
            },
            totals: app.dashboard_totals(),
            metrics: DashboardMetrics {
                cpu_usage: app.cpu_usage,
                memory_rss: app.memory_rss,
                api_port: app.api_port,
            },
            config: &app.config.config,
        }
    }
}

impl Serialize for DashboardPackagesRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let app = self.0;
        if app.core_state.packages.is_empty() {
            let seq = serializer.serialize_seq(Some(0))?;
            return seq.end();
        }
        let package_rows = core_package_rows(app);
        let mut seq = serializer.serialize_seq(Some(package_rows.len()))?;
        for row in package_rows {
            seq.serialize_element(&row)?;
        }
        seq.end()
    }
}

impl Serialize for DashboardFilesRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.visible_file_count()))?;
        for file in self.0.iter_visible_files() {
            seq.serialize_element(&DashboardFileRowRef { app: self.0, file })?;
        }
        seq.end()
    }
}

impl Serialize for DashboardRowsRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let rows = self.rows.as_slice();
        let mut seq = serializer.serialize_seq(Some(rows.len()))?;
        for row in rows {
            seq.serialize_element(&DashboardRowRef(row))?;
        }
        seq.end()
    }
}

impl<'a> CorePackageRowRef<'a> {
    const fn resolved_status(&self) -> PackageStatus {
        if self.stats.downloading || self.stats.verifying {
            PackageStatus::Downloading
        } else {
            self.package.status()
        }
    }

    fn is_expanded(&self) -> bool {
        self.app.expanded_packages().contains(&self.package.id) || self.package.status().is_failed()
    }

    const fn folder_label(&self) -> Option<&'a str> {
        if self.stats.folder_conflict {
            None
        } else {
            self.stats.folder_label
        }
    }
}

impl Serialize for CorePackageRowRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let status = self.resolved_status();
        let expanded = self.is_expanded();
        let folder_label = self.folder_label();
        let mut row = serializer.serialize_struct("DashboardPackageRow", 13)?;
        row.serialize_field("id", &DisplayRef(self.package.id))?;
        row.serialize_field("source_url", self.stats.source_url)?;
        row.serialize_field("display_name", &self.package.display_name)?;
        row.serialize_field("status", &status)?;
        row.serialize_field("file_ids", &PackageFileIdsRef(&self.file_ids))?;
        row.serialize_field("present_files", &self.stats.present_files)?;
        row.serialize_field("completed_files", &self.stats.completed_files)?;
        row.serialize_field("downloaded_bytes", &self.stats.downloaded_bytes)?;
        row.serialize_field("total_bytes", &self.stats.total_bytes)?;
        row.serialize_field(
            "percent",
            &percent(self.stats.downloaded_bytes, self.stats.total_bytes),
        )?;
        row.serialize_field("expanded", &expanded)?;
        row.serialize_field("folder_label", &folder_label)?;
        row.serialize_field("error", &self.package.error.as_deref())?;
        row.end()
    }
}

impl Serialize for DashboardFileRowRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let file = self.file;
        let package_id = self
            .app
            .core_state
            .files
            .get(file.id())
            .map(|core_file| PackageIdRef::Core(core_file.package_id))
            .or_else(|| {
                self.app
                    .overlay_files
                    .get(file.id())
                    .and_then(|overlay| overlay.source_url().map(PackageIdRef::Overlay))
            })
            .unwrap_or(PackageIdRef::Empty);
        let status = file_status_ref(self.app, file);
        let package_label = package_label_for_file_ref(self.app, file.id());
        let mut row = serializer.serialize_struct("DashboardFileRow", 8)?;
        row.serialize_field("id", file.id().as_str())?;
        row.serialize_field("package_id", &package_id)?;
        row.serialize_field("name", file.name())?;
        row.serialize_field("size", &file.size())?;
        row.serialize_field("downloaded", &file.downloaded())?;
        row.serialize_field("speed", &self.app.file_speed(file.id()))?;
        row.serialize_field("status", &status)?;
        row.serialize_field("package_label", &package_label)?;
        row.end()
    }
}

impl Serialize for PackageFileIdsRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for file_id in self.0 {
            seq.serialize_element(file_id.as_str())?;
        }
        seq.end()
    }
}

struct DashboardRowRef<'a>(&'a TuiRow);

impl Serialize for DashboardRowRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0 {
            TuiRow::Package(package_id) => {
                let mut row =
                    serializer.serialize_struct_variant("DashboardRow", 0, "package", 1)?;
                row.serialize_field("package_id", &DisplayRef(*package_id))?;
                row.end()
            }
            TuiRow::File {
                package_id,
                file_id,
            } => {
                let mut row = serializer.serialize_struct_variant("DashboardRow", 1, "file", 2)?;
                row.serialize_field("package_id", &OptionalPackageIdRef(*package_id))?;
                row.serialize_field("file_id", file_id.as_str())?;
                row.end()
            }
        }
    }
}

struct DisplayRef<T>(T);

impl<T> Serialize for DisplayRef<T>
where
    T: std::fmt::Display,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(&self.0)
    }
}

struct OptionalPackageIdRef(Option<PackageId>);

impl Serialize for OptionalPackageIdRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if let Some(package_id) = self.0 {
            serializer.collect_str(&package_id)
        } else {
            serializer.serialize_str("")
        }
    }
}

enum PackageIdRef<'a> {
    Core(PackageId),
    Overlay(&'a str),
    Empty,
}

impl Serialize for PackageIdRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Core(package_id) => serializer.collect_str(package_id),
            Self::Overlay(package_id) => serializer.serialize_str(package_id),
            Self::Empty => serializer.serialize_str(""),
        }
    }
}

fn file_status_ref<'a>(
    app: &App,
    file: super::app::VisibleFileRef<'a>,
) -> DashboardFileStatusRef<'a> {
    if app.is_verification_active(file.id()) {
        return DashboardFileStatusRef::Verifying;
    }
    match file.status_ref() {
        super::app::VisibleFileStatusRef::Queued => DashboardFileStatusRef::Queued,
        super::app::VisibleFileStatusRef::Downloading => DashboardFileStatusRef::Downloading,
        super::app::VisibleFileStatusRef::Complete => DashboardFileStatusRef::Complete,
        super::app::VisibleFileStatusRef::Error(message) => {
            DashboardFileStatusRef::Error { message }
        }
    }
}

fn core_package_rows(app: &App) -> Vec<CorePackageRowRef<'_>> {
    let mut package_rows = app
        .core_state
        .packages
        .values()
        .map(|package| {
            #[cfg(test)]
            record_package_stats_call();
            CorePackageRowBuilder {
                package,
                file_ids: Vec::with_capacity(package.progress.file_count()),
                stats: PackageDisplayStats::empty(),
            }
        })
        .collect::<Vec<_>>();
    let mut remaining_files = app.core_state.files.values().peekable();
    for package_row in &mut package_rows {
        while remaining_files
            .peek()
            .is_some_and(|file| file.package_id == package_row.package.id)
        {
            let Some(file) = remaining_files.next() else {
                break;
            };
            package_row.file_ids.push(&file.id);
            package_row.stats.record_file(app, file);
        }
    }
    debug_assert!(
        remaining_files.next().is_none(),
        "dashboard package rows expect files grouped in package order"
    );
    package_rows
        .into_iter()
        .filter_map(|row| {
            (row.stats.present_files > 0).then_some(CorePackageRowRef {
                app,
                package: row.package,
                file_ids: row.file_ids,
                stats: row.stats,
            })
        })
        .collect()
}

pub(super) fn package_label_for_file_ref<'a>(app: &'a App, file_id: &FileId) -> Option<&'a str> {
    if let Some(core_file) = app.core_state.files.get(file_id) {
        let configured = app
            .core_state
            .packages
            .get(&core_file.package_id)
            .map(|package| package.display_name.as_str());
        if configured
            .is_some_and(|label| !label.starts_with("http://") && !label.starts_with("https://"))
        {
            return configured;
        }
        return Some(folder_label_from_path_ref(&core_file.path));
    }

    app.overlay_files.get(file_id).and_then(|file| {
        file.source_url()
            .filter(|label| !label.starts_with("http://") && !label.starts_with("https://"))
            .or_else(|| Some(folder_label_from_path_ref(&file.file().name)))
    })
}

fn folder_label_from_path_ref(path: &str) -> &str {
    path.split('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

impl App {
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn dashboard_state(
        &self,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> DownloadDashboardState {
        let packages = self.dashboard_packages();
        let files = self
            .iter_visible_files()
            .map(|file| {
                let package_id = self
                    .core_state
                    .files
                    .get(file.id())
                    .map(|core_file| core_file.package_id.to_string())
                    .or_else(|| {
                        self.overlay_files
                            .get(file.id())
                            .and_then(|overlay| overlay.source_url().map(str::to_string))
                    })
                    .unwrap_or_default();
                let status = if self.is_verification_active(file.id()) {
                    DashboardFileStatus::Verifying
                } else {
                    match file.status_ref() {
                        super::app::VisibleFileStatusRef::Queued => DashboardFileStatus::Queued,
                        super::app::VisibleFileStatusRef::Downloading => {
                            DashboardFileStatus::Downloading
                        }
                        super::app::VisibleFileStatusRef::Complete => DashboardFileStatus::Complete,
                        super::app::VisibleFileStatusRef::Error(message) => {
                            DashboardFileStatus::Error {
                                message: message.to_string(),
                            }
                        }
                    }
                };
                DashboardFileRow {
                    id: file.id().to_string(),
                    package_id,
                    name: file.name().to_string(),
                    size: file.size(),
                    downloaded: file.downloaded(),
                    speed: self.file_speed(file.id()),
                    status,
                    package_label: self.package_label_for_file(file.id()),
                }
            })
            .collect();
        let totals = self.dashboard_totals();
        let metrics = DashboardMetrics {
            cpu_usage: self.cpu_usage,
            memory_rss: self.memory_rss,
            api_port: self.api_port,
        };
        DownloadDashboardState {
            authenticated: self.authenticated,
            paused: self.paused,
            logging_in: self.login.logging_in,
            login_error: self.login.error.clone(),
            popup: self.popup.clone(),
            ui_mode,
            read_only,
            status: self.status.clone(),
            packages,
            files,
            rows: self
                .visible_rows()
                .into_iter()
                .map(|row| match row {
                    TuiRow::Package(package_id) => DashboardRow::Package {
                        package_id: package_id.to_string(),
                    },
                    TuiRow::File {
                        package_id,
                        file_id,
                    } => DashboardRow::File {
                        package_id: package_id.map_or_else(String::new, |id| id.to_string()),
                        file_id: file_id.to_string(),
                    },
                })
                .collect(),
            totals,
            metrics,
            config: self.config.config.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn borrowed_dashboard_json(
        &self,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> String {
        serde_json::to_string(&DashboardStateRef::new(self, ui_mode, read_only))
            .expect("dashboard state should serialize")
    }

    pub(crate) fn borrowed_dashboard_postcard(
        &self,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_stdvec(&DashboardStateRef::new(self, ui_mode, read_only))
    }

    pub(crate) fn target_index(&self) -> TargetIndex {
        let mut index = TargetIndex::default();
        index.packages.reserve(self.core_state.packages.len());
        index
            .package_ids_by_name
            .reserve(self.core_state.packages.len());
        for (&package_id, package) in &self.core_state.packages {
            index.packages.insert(package_id);
            index
                .package_ids_by_name
                .entry(package.display_name.clone())
                .or_default()
                .push(package_id);
        }
        for file in self.iter_visible_files() {
            let file_id = file.id().clone();
            index.files.insert(file_id.clone());
            index
                .file_ids_by_name
                .entry(file.name().to_owned())
                .or_default()
                .push(file_id);
        }
        index
    }

    fn dashboard_totals(&self) -> DashboardTotals {
        let (run_total_bytes, run_completed_bytes, run_file_total, run_file_completed) =
            if self.core_state.files.is_empty() {
                (
                    self.total_size,
                    self.total_downloaded,
                    self.files_total,
                    self.files_completed,
                )
            } else {
                (
                    self.core_state.totals.run_total_bytes,
                    self.core_state.totals.run_completed_bytes,
                    self.core_state.totals.run_file_total,
                    self.core_state.totals.run_file_completed,
                )
            };
        DashboardTotals {
            total_downloaded: self.total_downloaded,
            total_size: self.total_size,
            files_completed: self.files_completed,
            files_total: self.files_total,
            current_speed: self.current_speed,
            run_total_bytes,
            run_completed_bytes,
            run_file_total,
            run_file_completed,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn dashboard_packages(&self) -> Vec<DashboardPackageRow> {
        if self.core_state.packages.is_empty() {
            return Vec::new();
        }
        core_package_rows(self)
            .into_iter()
            .map(|row| {
                let status = row.resolved_status();
                let expanded = row.is_expanded();
                let folder_label = row.folder_label().map(str::to_string);
                DashboardPackageRow {
                    id: row.package.id.to_string(),
                    source_url: row.stats.source_url.to_string(),
                    display_name: row.package.display_name.clone(),
                    status,
                    file_ids: row.file_ids.iter().map(ToString::to_string).collect(),
                    present_files: row.stats.present_files,
                    completed_files: row.stats.completed_files,
                    downloaded_bytes: row.stats.downloaded_bytes,
                    total_bytes: row.stats.total_bytes,
                    percent: percent(row.stats.downloaded_bytes, row.stats.total_bytes),
                    expanded,
                    folder_label,
                    error: row.package.error.clone(),
                }
            })
            .collect()
    }
}

fn percent(downloaded: u64, size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        downloaded.saturating_mul(100).saturating_div(size).min(100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attached_selection_follows_row_identity_when_snapshot_inserts_rows() {
        let mut dashboard = AttachedDashboard::default();
        let mut first = DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723);
        first.rows = vec![
            DashboardRow::Package {
                package_id: "package-a".to_string(),
            },
            DashboardRow::Package {
                package_id: "package-b".to_string(),
            },
        ];
        dashboard.replace_state(first);
        dashboard.list_state.select(Some(1));

        let mut updated = DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723);
        updated.rows = vec![
            DashboardRow::Package {
                package_id: "package-a".to_string(),
            },
            DashboardRow::File {
                package_id: "package-a".to_string(),
                file_id: "file-a".to_string(),
            },
            DashboardRow::Package {
                package_id: "package-b".to_string(),
            },
        ];
        dashboard.replace_state(updated);

        assert_eq!(dashboard.list_state.selected(), Some(2));
        assert_eq!(
            dashboard.state.as_ref().unwrap().rows[2],
            DashboardRow::Package {
                package_id: "package-b".to_string(),
            }
        );
    }
    use crate::core::{CoreEvent, ResolvedFile, ResolvedPackage};
    use crate::test_support::package_id;
    use tokio::sync::mpsc;

    fn assert_borrowed_json_matches_owned_state(
        app: &App,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) {
        let borrowed: serde_json::Value =
            serde_json::from_str(&app.dashboard_json(ui_mode, read_only)).unwrap();
        let owned = serde_json::to_value(app.dashboard_state(ui_mode, read_only)).unwrap();
        assert_eq!(borrowed, owned);
    }

    fn assert_borrowed_postcard_matches_owned_state(
        app: &App,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) {
        let borrowed: DownloadDashboardState = dashboard_state_from_postcard(
            &app.borrowed_dashboard_postcard(ui_mode, read_only).unwrap(),
        )
        .unwrap();
        let owned = app.dashboard_state(ui_mode, read_only);
        assert_eq!(borrowed, owned);
    }

    #[test]
    fn borrowed_dashboard_postcard_computes_package_stats_once_per_package() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        resolve_test_package(
            &mut app,
            "Package",
            vec![
                ("one.bin", "folder/one.bin", 100),
                ("two.bin", "folder/two.bin", 300),
            ],
        );
        reset_core_package_stats_call_count();

        let _: DownloadDashboardState = dashboard_state_from_postcard(
            &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
                .unwrap(),
        )
        .unwrap();

        assert_eq!(core_package_stats_call_count(), 1);
    }

    #[test]
    fn borrowed_dashboard_postcard_preserves_package_file_id_order() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        let package_id = package_id("pkg", "https://mega.nz/folder/pkg");
        resolve_test_package(
            &mut app,
            "Package",
            vec![
                ("one.bin", "folder/one.bin", 100),
                ("two.bin", "folder/two.bin", 200),
                ("three.bin", "folder/three.bin", 300),
            ],
        );
        app.apply_core_event(CoreEvent::FileMoveRequested {
            file_id: "three.bin".into(),
            delta: -2,
        });

        let state = dashboard_state_from_postcard(
            &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
                .unwrap(),
        )
        .unwrap();

        assert_eq!(state.packages.len(), 1);
        assert_eq!(state.packages[0].id, package_id.to_string());
        assert_eq!(
            state.packages[0].file_ids,
            vec![
                "three.bin".to_string(),
                "one.bin".to_string(),
                "two.bin".to_string()
            ]
        );
    }

    #[test]
    fn borrowed_dashboard_postcard_preserves_text_and_empty_package_ids() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.upsert_overlay_file(
            crate::tui::app::FileEntry {
                id: "overlay/with-source.bin".into(),
                name: "with-source.bin".to_string(),
                size: 10,
                downloaded: 3,
                status: FileStatus::Queued,
            },
            Some("https://mega.nz/folder/text-id".to_string()),
        );
        app.upsert_overlay_file(
            crate::tui::app::FileEntry {
                id: "overlay/no-source.bin".into(),
                name: "no-source.bin".to_string(),
                size: 20,
                downloaded: 0,
                status: FileStatus::Queued,
            },
            None,
        );

        let state = dashboard_state_from_postcard(
            &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
                .unwrap(),
        )
        .unwrap();

        assert!(
            state
                .files
                .iter()
                .any(|file| file.id == "overlay/with-source.bin"
                    && file.package_id == "https://mega.nz/folder/text-id")
        );
        assert!(
            state
                .files
                .iter()
                .any(|file| file.id == "overlay/no-source.bin" && file.package_id.is_empty())
        );
        assert!(state.rows.iter().any(|row| matches!(
            row,
            DashboardRow::File {
                package_id,
                file_id
            } if file_id == "overlay/no-source.bin" && package_id.is_empty()
        )));
    }

    fn resolve_test_package(app: &mut App, display_name: &str, files: Vec<(&str, &str, u64)>) {
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: display_name.to_string(),
                files: files
                    .into_iter()
                    .map(|(file_id, path, size)| ResolvedFile {
                        file_id: file_id.into(),
                        path: path.to_string(),
                        size,
                    })
                    .collect(),
                collision: None,
            },
        });
    }

    #[test]
    fn borrowed_dashboard_json_matches_owned_core_package_projection() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.status = "busy".to_string();
        app.paused = true;
        app.login.error = Some("bad credentials".to_string());
        resolve_test_package(
            &mut app,
            "Package",
            vec![
                ("one.bin", "folder/one.bin", 100),
                ("two.bin", "folder/two.bin", 300),
            ],
        );
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "one.bin".into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "one.bin".into(),
            total_bytes_delta: 40,
            network_bytes_delta: 40,
        });

        assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Headless, true);
        assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Headless, true);
    }

    #[test]
    fn borrowed_dashboard_json_matches_owned_legacy_overlay_error_projection() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.show_overlay_error(&"overlay.bin".into(), "folder/overlay.bin", "boom");
        app.status = "failed".to_string();

        assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
        assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
    }

    #[test]
    fn borrowed_dashboard_json_matches_owned_verification_projection() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        resolve_test_package(
            &mut app,
            "https://mega.nz/folder/pkg",
            vec![("file.bin", "folder/file.bin", 100)],
        );
        let file_id: FileId = "file.bin".into();
        app.verifying_files.insert(file_id.clone());
        app.verification_inflight_files.insert(file_id.clone());
        app.verification_targets
            .insert(file_id, crate::tui::app::VerificationTarget::Resume);

        assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Attached, true);
        assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Attached, true);
    }

    #[test]
    fn borrowed_dashboard_json_matches_owned_expanded_row_projection() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        let package_id = package_id("pkg", "https://mega.nz/folder/pkg");
        resolve_test_package(
            &mut app,
            "Package",
            vec![("file.bin", "folder/file.bin", 100)],
        );
        app.expand_package(package_id);
        app.sync_visible_files();

        assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
        assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
    }

    #[test]
    fn borrowed_dashboard_json_matches_owned_without_visible_row_cache() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(super::super::app::FileEntry {
            id: "loose.bin".into(),
            name: "loose.bin".to_string(),
            size: 42,
            downloaded: 7,
            status: FileStatus::Downloading,
        });

        assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
        assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
    }

    #[test]
    fn dashboard_projection_uses_core_package_totals() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 40,
            network_bytes_delta: 40,
        });

        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.packages.len(), 1);
        assert_eq!(state.packages[0].present_files, 1);
        assert_eq!(state.packages[0].downloaded_bytes, 40);
        assert_eq!(state.packages[0].percent, 40);
        assert_eq!(state.files[0].status, DashboardFileStatus::Downloading);
    }

    #[test]
    fn dashboard_projection_allows_full_progress_before_complete_status() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.handle_download_event(crate::tui::event::DownloadEvent::FileStart {
            id: "file.bin".to_string().into(),
            size: 100,
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });
        app.handle_download_event(crate::tui::event::DownloadEvent::Progress {
            id: "file.bin".to_string().into(),
            delta: crate::core::ProgressDelta {
                total_bytes_delta: 100,
                network_bytes_delta: 100,
            },
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });

        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.packages[0].downloaded_bytes, 100);
        assert_eq!(state.packages[0].percent, 100);
        assert_eq!(state.files[0].downloaded, 100);
        assert_eq!(state.files[0].status, DashboardFileStatus::Downloading);
    }

    #[test]
    fn dashboard_projection_uses_inflight_verification_for_verify_status() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(super::super::app::FileEntry {
            id: "file.bin".to_string().into(),
            name: "file.bin".to_string(),
            size: 100,
            downloaded: 0,
            status: FileStatus::Queued,
        });
        app.verifying_files.insert("file.bin".to_string().into());

        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.files[0].status, DashboardFileStatus::Queued);

        app.verification_inflight_files
            .insert("file.bin".to_string().into());
        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.files[0].status, DashboardFileStatus::Queued);

        app.verification_targets.insert(
            "file.bin".to_string().into(),
            crate::tui::app::VerificationTarget::Resume,
        );
        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.files[0].status, DashboardFileStatus::Verifying);
    }

    #[test]
    fn dashboard_package_ignores_stale_inflight_without_target() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "file.bin".to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        app.verifying_files.insert("file.bin".to_string().into());
        app.verification_inflight_files
            .insert("file.bin".to_string().into());

        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert_eq!(state.packages[0].status, PackageStatus::Queued);
        assert_eq!(state.files[0].status, DashboardFileStatus::Queued);
    }

    #[test]
    fn dashboard_projection_hides_empty_failed_packages() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        let package_id = package_id("failed", "https://mega.nz/folder/failed");
        app.core_state.packages.insert(
            package_id,
            crate::core::PackageState {
                id: package_id,
                key: crate::core::PackageKey::new("https://mega.nz/folder/failed".to_string()),
                display_name: "Failed".to_string(),
                progress: crate::core::model::PackageProgressState::default(),
                error: Some("boom".to_string()),
            },
        );

        let state = app.dashboard_state(DashboardUiMode::Tui, false);

        assert!(state.packages.is_empty());
        assert!(state.rows.is_empty());
    }

    #[test]
    fn dashboard_snapshot_serializes_error_file_status() {
        let (tx, _rx) = mpsc::channel(64);
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(super::super::app::FileEntry {
            id: "file.bin".to_string().into(),
            name: "file.bin".to_string(),
            size: 100,
            downloaded: 0,
            status: FileStatus::Error("network failed".to_string()),
        });
        app.recompute_totals();

        let state = app.dashboard_state(DashboardUiMode::Tui, false);
        let json = serde_json::to_string(&state).expect("error snapshots should serialize");
        assert!(json.contains(r#""error":{"message":"network failed"}"#));
        assert!(json.contains(r#""message":"network failed""#));

        let decoded: DownloadDashboardState =
            serde_json::from_str(&json).expect("error snapshots should deserialize");
        assert!(matches!(
            decoded.files[0].status,
            DashboardFileStatus::Error { .. }
        ));
    }

    #[test]
    fn dashboard_snapshot_round_trips_for_remote_attach() {
        let state = DownloadDashboardState::empty(DashboardUiMode::Headless, true, "ready", 9723);

        let json = serde_json::to_string(&state).expect("dashboard should serialize");
        let decoded: DownloadDashboardState =
            serde_json::from_str(&json).expect("dashboard should deserialize");
        assert_eq!(decoded.status, "ready");
        assert!(decoded.read_only);
    }
}
