mod filter;
mod snapshot;
#[cfg(test)]
mod tests;

use std::str::FromStr;
use std::sync::Arc;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::widgets::ListState;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::DownloadConfig;
use crate::core::{FileId, PackageId, PackagePriority, PackageStatus};

use super::app::{ExpansionOverride, FileStatus, Popup, QueueTarget, StatusBanner};

pub(in crate::tui) use filter::{
    FilterCounts, FilterTab, InspectorTab, ItemFilterFlags, contains_ignore_ascii_case,
    filtered_snapshot_view, snapshot_filter_counts, tab_hitboxes, tab_label_text,
};
pub(in crate::tui) use snapshot::package_label_for_file_ref;
#[cfg(test)]
pub(in crate::tui) use snapshot::record_package_stats_call;
#[cfg(test)]
use snapshot::{core_package_stats_call_count, reset_core_package_stats_call_count};

pub(in crate::tui) const NARROW_WIDTH_THRESHOLD: u16 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DashboardLayout {
    pub(super) header: Rect,
    pub(super) header_rule: Rect,
    pub(super) progress: Rect,
    pub(super) tabs: Rect,
    pub(super) tabs_rule: Rect,
    pub(super) table_header: Rect,
    pub(super) list: Rect,
    pub(super) inspector_rule: Rect,
    pub(super) inspector: Rect,
    pub(super) footer_rule: Rect,
    pub(super) status: Rect,
    pub(super) controls: Rect,
    pub(super) narrow: bool,
}

impl DashboardLayout {
    pub(super) fn list_row_at(
        &self,
        column: u16,
        row: u16,
        offset: usize,
        row_count: usize,
    ) -> Option<usize> {
        if row_count == 0
            || column < self.list.x
            || column >= self.list.x.saturating_add(self.list.width)
            || row < self.list.y
            || row >= self.list.y.saturating_add(self.list.height)
        {
            return None;
        }
        let index = offset.saturating_add(usize::from(row - self.list.y));
        (index < row_count).then_some(index)
    }
}

#[cfg(test)]
pub(super) fn dashboard_layout(area: Rect) -> DashboardLayout {
    dashboard_layout_with_options(area, false)
}

pub(super) fn dashboard_layout_with_options(area: Rect, inspector_open: bool) -> DashboardLayout {
    let narrow = area.width <= NARROW_WIDTH_THRESHOLD;
    if area.width == 0 || area.height == 0 {
        return DashboardLayout {
            header: Rect::default(),
            header_rule: Rect::default(),
            progress: Rect::default(),
            tabs: Rect::default(),
            tabs_rule: Rect::default(),
            table_header: Rect::default(),
            list: Rect::default(),
            inspector_rule: Rect::default(),
            inspector: Rect::default(),
            footer_rule: Rect::default(),
            status: Rect::default(),
            controls: Rect::default(),
            narrow,
        };
    }

    let progress_height = u16::from(area.height >= 4);
    let header_rule_height = u16::from(area.height >= 7);
    let tabs_height = u16::from(area.height >= 9);
    let tabs_rule_height = u16::from(area.height >= 11);
    let table_header_height = u16::from(area.height >= 12);
    let show_inspector_drawer = inspector_open && !narrow && area.height >= 18;
    let inspector_rule_height = u16::from(show_inspector_drawer);
    let inspector_height = if show_inspector_drawer { 4 } else { 0 };
    let footer_rule_height = u16::from(area.height >= 8);
    let status_height = u16::from(area.height >= 5);
    let panels = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(header_rule_height),
            Constraint::Length(progress_height),
            Constraint::Length(tabs_height),
            Constraint::Length(tabs_rule_height),
            Constraint::Length(table_header_height),
            Constraint::Min(1),
            Constraint::Length(inspector_rule_height),
            Constraint::Length(inspector_height),
            Constraint::Length(footer_rule_height),
            Constraint::Length(status_height),
            Constraint::Length(1),
        ])
        .split(area);
    DashboardLayout {
        header: panels[0],
        header_rule: panels[1],
        progress: panels[2],
        tabs: panels[3],
        tabs_rule: panels[4],
        table_header: panels[5],
        list: panels[6],
        inspector_rule: panels[7],
        inspector: panels[8],
        footer_rule: panels[9],
        status: panels[10],
        controls: panels[11],
        narrow,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    #[default]
    Mega,
}

impl SourceKind {
    #[must_use]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Mega => "MEGA",
        }
    }

    #[must_use]
    pub const fn compact_badge(self) -> &'static str {
        match self {
            Self::Mega => "M",
        }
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
    Package {
        package_id: String,
    },
    File {
        package_id: Option<String>,
        file_id: String,
    },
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
            Self::File { package_id, .. } => package_id.as_deref() == Some(target_id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DashboardFileStatus {
    #[default]
    Queued,
    Downloading,
    Verifying,
    Complete,
    Error {
        message: String,
    },
    Staged,
}

impl DashboardFileStatus {
    #[must_use]
    pub const fn is_verifying(&self) -> bool {
        match self {
            Self::Verifying => true,
            Self::Queued
            | Self::Staged
            | Self::Downloading
            | Self::Complete
            | Self::Error { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub source_kind: SourceKind,
    #[serde(default)]
    pub priority: PackagePriority,
    #[serde(default)]
    pub extraction_status: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardFileRow {
    pub id: String,
    pub package_id: Option<String>,
    pub name: String,
    pub size: u64,
    pub downloaded: u64,
    pub speed: u64,
    pub status: DashboardFileStatus,
    #[serde(default)]
    pub package_label: Option<String>,
    #[serde(default)]
    pub source_kind: SourceKind,
    #[serde(default)]
    pub destination: Option<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DashboardMetrics {
    pub cpu_usage: f32,
    pub memory_rss: u64,
    pub api_port: Option<u16>,
    #[serde(default)]
    pub disk_available_bytes: Option<u64>,
    #[serde(default)]
    pub effective_rate_limit: Option<u64>,
    #[serde(default)]
    pub low_disk_paused: bool,
}

impl DashboardMetrics {
    #[must_use]
    pub const fn empty(api_port: Option<u16>) -> Self {
        Self {
            cpu_usage: 0.0,
            memory_rss: 0,
            api_port,
            disk_available_bytes: None,
            effective_rate_limit: None,
            low_disk_paused: false,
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
    pub status: String,
    pub packages: Vec<DashboardPackageRow>,
    pub files: Vec<DashboardFileRow>,
    pub rows: Vec<DashboardRow>,
    pub totals: DashboardTotals,
    pub metrics: DashboardMetrics,
    pub config: DownloadConfig,
    #[serde(default)]
    pub download_dir: String,
}

impl DownloadDashboardState {
    #[must_use]
    pub fn empty(
        ui_mode: DashboardUiMode,
        status: impl Into<String>,
        api_port: Option<u16>,
    ) -> Self {
        Self {
            authenticated: false,
            paused: false,
            logging_in: false,
            login_error: None,
            popup: Popup::None,
            ui_mode,
            status: status.into(),
            packages: Vec::new(),
            files: Vec::new(),
            rows: Vec::new(),
            totals: DashboardTotals::empty(),
            metrics: DashboardMetrics::empty(api_port),
            config: DownloadConfig::default(),
            download_dir: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetLookupResult {
    Found(QueueTarget),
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
        let mut found: Option<QueueTarget> = None;
        let mut record = |candidate: QueueTarget| -> bool {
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
                && !record(QueueTarget::Package(package_id))
            {
                return TargetLookupResult::Ambiguous;
            }
            if let Some(file_id) = self.files.get(id)
                && !record(QueueTarget::File(file_id.clone()))
            {
                return TargetLookupResult::Ambiguous;
            }
        }

        if let Some(name) = name {
            if let Some(package_ids) = self.package_ids_by_name.get(name) {
                for &package_id in package_ids {
                    if !record(QueueTarget::Package(package_id)) {
                        return TargetLookupResult::Ambiguous;
                    }
                }
            }
            if let Some(file_ids) = self.file_ids_by_name.get(name) {
                for file_id in file_ids {
                    if !record(QueueTarget::File(file_id.clone())) {
                        return TargetLookupResult::Ambiguous;
                    }
                }
            }
        }

        found.map_or(TargetLookupResult::NotFound, TargetLookupResult::Found)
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
    pub status_override: Option<&'a str>,
    pub filter_tab: FilterTab,
    pub filter_counts: FilterCounts,
    pub filter_query: &'a str,
    pub filter_editing: bool,
    pub filter_cursor: usize,
    pub inspector_open: bool,
    pub inspector_tab: InspectorTab,
}

impl DashboardChrome<'_> {
    #[must_use]
    pub const fn browsing() -> Self {
        Self {
            status_override: None,
            filter_tab: FilterTab::All,
            filter_counts: FilterCounts {
                all: 0,
                active: 0,
                queued: 0,
                staged: 0,
                done: 0,
                failed: 0,
            },
            filter_query: "",
            filter_editing: false,
            filter_cursor: 0,
            inspector_open: false,
            inspector_tab: InspectorTab::Overview,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum AttachedMode {
    #[default]
    Browsing,
    AddingUrls(tui_input::Input),
    Confirming(AttachedConfirmation),
    Inspector,
    Help,
}

impl AttachedMode {
    #[must_use]
    pub const fn blocks_mouse(&self) -> bool {
        match self {
            Self::Browsing => false,
            Self::AddingUrls(_) | Self::Confirming(_) | Self::Inspector | Self::Help => true,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn is_browsing(&self) -> bool {
        match self {
            Self::Browsing => true,
            Self::AddingUrls(_) | Self::Confirming(_) | Self::Inspector | Self::Help => false,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn url_input_value(&self) -> Option<&str> {
        match self {
            Self::AddingUrls(input) => Some(input.value()),
            Self::Browsing | Self::Confirming(_) | Self::Inspector | Self::Help => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub const fn confirmation(&self) -> Option<&AttachedConfirmation> {
        match self {
            Self::Confirming(confirmation) => Some(confirmation),
            Self::Browsing | Self::AddingUrls(_) | Self::Inspector | Self::Help => None,
        }
    }
}

#[derive(Default)]
pub struct AttachedDashboard {
    pub state: Option<Arc<DownloadDashboardState>>,
    pub list_state: ListState,
    pub should_quit: bool,
    pub status: StatusBanner,
    pub mode: AttachedMode,
    pub filter: crate::tui::app::FilterState,
    pub inspector_open: bool,
    pub inspector_tab: InspectorTab,
    pub(crate) terminal_area: ratatui::layout::Rect,
    /// Client overrides for server package expansion state.
    pub(crate) package_expansion_overrides: FxHashMap<String, ExpansionOverride>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedConfirmationKind {
    Delete,
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedConfirmation {
    pub kind: AttachedConfirmationKind,
    pub target_id: String,
    pub target_label: String,
}

impl AttachedDashboard {
    #[must_use]
    pub fn visible_state(&self) -> Option<std::borrow::Cow<'_, DownloadDashboardState>> {
        let state = self.state.as_deref()?;
        Some(filtered_snapshot_view(
            state,
            self.filter.tab,
            self.filter.input.value(),
        ))
    }

    pub fn replace_state(&mut self, mut state: Arc<DownloadDashboardState>) {
        let selected_row = self.selected_visible_row();
        let previous_index = self.list_state.selected();
        if !self.package_expansion_overrides.is_empty() {
            apply_attached_package_expansion(
                Arc::make_mut(&mut state),
                &self.package_expansion_overrides,
            );
        }
        self.state = Some(state);
        self.restore_visible_selection(selected_row, previous_index);
    }

    fn selected_visible_row(&self) -> Option<DashboardRow> {
        let index = self.list_state.selected()?;
        self.visible_state()?.rows.get(index).cloned()
    }

    pub fn restore_visible_selection(
        &mut self,
        selected_row: Option<DashboardRow>,
        previous_index: Option<usize>,
    ) {
        let Some((matched_index, row_len)) = self.visible_state().map(|visible| {
            let matched = selected_row
                .and_then(|selected| visible.rows.iter().position(|row| *row == selected));
            (matched, visible.rows.len())
        }) else {
            return;
        };
        if let Some(index) = matched_index {
            self.list_state.select(Some(index));
        } else {
            if let Some(index) = previous_index {
                self.list_state.select(Some(index));
            }
            clamp_selection(&mut self.list_state, row_len);
        }
    }

    pub fn apply_filter_preserving_selection<F>(&mut self, update: F)
    where
        F: FnOnce(&mut crate::tui::app::FilterState),
    {
        let selected_row = self.selected_visible_row();
        let previous_index = self.list_state.selected();
        update(&mut self.filter);
        self.filter.mark_dirty();
        self.restore_visible_selection(selected_row, previous_index);
    }

    pub fn select_delta(&mut self, delta: isize) {
        let len = self.visible_state().map_or(0, |state| state.rows.len());
        select_delta(&mut self.list_state, len, delta);
    }

    pub fn toggle_selected_package(&mut self) {
        let Some(package_id) = self.selected_package_id() else {
            return;
        };
        let override_state = if self.package_row_is_open(&package_id) {
            ExpansionOverride::Collapsed
        } else {
            ExpansionOverride::Expanded
        };
        self.set_package_expansion_override(package_id, override_state);
    }

    pub fn set_selected_package_expanded(&mut self, expand: bool) {
        let Some(row) = self.selected_visible_row() else {
            return;
        };
        match row {
            DashboardRow::Package { package_id } => {
                if self.package_row_is_open(&package_id) != expand {
                    self.set_package_expansion_override(
                        package_id,
                        if expand {
                            ExpansionOverride::Expanded
                        } else {
                            ExpansionOverride::Collapsed
                        },
                    );
                }
            }
            DashboardRow::File {
                package_id: Some(package_id),
                ..
            } if !expand => {
                let target = Some(DashboardRow::Package {
                    package_id: package_id.clone(),
                });
                self.set_package_expansion_override(package_id, ExpansionOverride::Collapsed);
                self.restore_visible_selection(target, self.list_state.selected());
            }
            DashboardRow::File { .. } => {}
        }
    }

    fn set_package_expansion_override(
        &mut self,
        package_id: String,
        override_state: ExpansionOverride,
    ) {
        self.package_expansion_overrides
            .insert(package_id, override_state);
        if let Some(state) = self.state.as_mut() {
            apply_attached_package_expansion(
                Arc::make_mut(state),
                &self.package_expansion_overrides,
            );
        }
    }

    fn selected_package_id(&self) -> Option<String> {
        let visible = self.visible_state()?;
        let row = visible.rows.get(self.list_state.selected()?)?;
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
    overrides: &FxHashMap<String, ExpansionOverride>,
) {
    if overrides.is_empty() {
        return;
    }

    let package_indices = state
        .packages
        .iter()
        .enumerate()
        .map(|(index, package)| (package.id.clone(), index))
        .collect::<FxHashMap<_, _>>();
    let existing_rows = std::mem::take(&mut state.rows);
    let mut rows = Vec::with_capacity(existing_rows.len().saturating_add(state.files.len()));
    let mut existing = existing_rows.into_iter().peekable();
    while let Some(row) = existing.next() {
        match row {
            DashboardRow::Package { package_id } => {
                let override_state = overrides.get(&package_id).copied();
                let mut package = package_indices
                    .get(&package_id)
                    .copied()
                    .and_then(|index| state.packages.get_mut(index));
                let has_package_files = package
                    .as_ref()
                    .is_some_and(|package| !package.file_ids.is_empty());
                let mut has_server_children = false;
                let mut server_children = Vec::new();
                while let Some(DashboardRow::File {
                    package_id: Some(child_id),
                    ..
                }) = existing.peek()
                    && child_id == &package_id
                {
                    if let Some(DashboardRow::File { file_id, .. }) = existing.next() {
                        has_server_children = true;
                        if override_state != Some(ExpansionOverride::Collapsed)
                            && !has_package_files
                        {
                            server_children.push(file_id);
                        }
                    }
                }
                let open = match override_state {
                    Some(ExpansionOverride::Expanded) => true,
                    Some(ExpansionOverride::Collapsed) => false,
                    None => has_server_children,
                };
                if let Some(package) = package.as_deref_mut() {
                    package.expanded = open;
                }
                if !open {
                    rows.push(DashboardRow::Package { package_id });
                    continue;
                }
                rows.push(DashboardRow::Package {
                    package_id: package_id.clone(),
                });
                if let Some(package) = package.filter(|package| !package.file_ids.is_empty()) {
                    rows.extend(package.file_ids.iter().map(|file_id| DashboardRow::File {
                        package_id: Some(package_id.clone()),
                        file_id: file_id.clone(),
                    }));
                } else {
                    rows.extend(
                        server_children
                            .into_iter()
                            .map(|file_id| DashboardRow::File {
                                package_id: Some(package_id.clone()),
                                file_id,
                            }),
                    );
                }
            }
            file_row @ DashboardRow::File { .. } => {
                rows.push(file_row);
            }
        }
    }
    state.rows = rows;
}

pub fn select_delta(list_state: &mut ListState, row_count: usize, delta: isize) {
    if row_count == 0 {
        list_state.select(None);
        return;
    }
    let current = list_state.selected().unwrap_or(0);
    let next = current
        .saturating_add_signed(delta)
        .min(row_count.saturating_sub(1));
    list_state.select(Some(next));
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
