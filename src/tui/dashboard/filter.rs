use std::borrow::Cow;

use ratatui::layout::Rect;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::core::PackageStatus;

use super::{
    DashboardFileRow, DashboardFileStatus, DashboardPackageRow, DashboardRow,
    DownloadDashboardState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterTab {
    #[default]
    All,
    Active,
    Queued,
    Done,
    Failed,
    Staged,
}

impl FilterTab {
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Active,
        Self::Queued,
        Self::Done,
        Self::Failed,
        Self::Staged,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Queued => "Queued",
            Self::Done => "Done",
            Self::Failed => "Failed",
            Self::Staged => "Staged",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Act",
            Self::Queued => "Que",
            Self::Done => "Done",
            Self::Failed => "Fail",
            Self::Staged => "Stg",
        }
    }

    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::All => 1,
            Self::Active => 2,
            Self::Queued => 3,
            Self::Done => 4,
            Self::Failed => 5,
            Self::Staged => 6,
        }
    }

    #[must_use]
    pub const fn from_digit(ch: char) -> Option<Self> {
        match ch {
            '1' => Some(Self::All),
            '2' => Some(Self::Active),
            '3' => Some(Self::Queued),
            '4' => Some(Self::Done),
            '5' => Some(Self::Failed),
            '6' => Some(Self::Staged),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    #[default]
    Overview,
    Details,
    Error,
}

impl InspectorTab {
    pub const ALL: [Self; 3] = [Self::Overview, Self::Details, Self::Error];

    #[must_use]
    pub const fn label(self, is_package: bool) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Details => {
                if is_package {
                    "Files"
                } else {
                    "Transfer"
                }
            }
            Self::Error => "Error",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Overview => Self::Details,
            Self::Details => Self::Error,
            Self::Error => Self::Overview,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Error,
            Self::Details => Self::Overview,
            Self::Error => Self::Details,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ItemFilterFlags {
    Active,
    #[default]
    Queued,
    Staged,
    Done,
    Failed,
}

impl ItemFilterFlags {
    #[must_use]
    pub const fn for_package(
        status: PackageStatus,
        active: bool,
        present_files: usize,
        completed_files: usize,
        any_file_failed: bool,
    ) -> Self {
        let is_failed = status.is_failed() || any_file_failed;
        if active || status.is_downloading() {
            Self::Active
        } else if is_failed {
            Self::Failed
        } else if status.is_staged() {
            Self::Staged
        } else if matches_complete_package(status, present_files, completed_files) {
            Self::Done
        } else {
            Self::Queued
        }
    }

    #[must_use]
    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "Maps orthogonal file lifecycle flags into a single filter bucket"
    )]
    pub const fn for_file(active: bool, complete: bool, failed: bool, staged: bool) -> Self {
        if failed {
            Self::Failed
        } else if active {
            Self::Active
        } else if staged {
            Self::Staged
        } else if complete {
            Self::Done
        } else {
            Self::Queued
        }
    }

    #[must_use]
    pub const fn matches_tab(self, tab: FilterTab) -> bool {
        match tab {
            FilterTab::All => true,
            FilterTab::Active => match self {
                Self::Active => true,
                Self::Queued | Self::Staged | Self::Done | Self::Failed => false,
            },
            FilterTab::Queued => match self {
                Self::Queued => true,
                Self::Active | Self::Staged | Self::Done | Self::Failed => false,
            },
            FilterTab::Done => match self {
                Self::Done => true,
                Self::Active | Self::Queued | Self::Staged | Self::Failed => false,
            },
            FilterTab::Failed => match self {
                Self::Failed => true,
                Self::Active | Self::Queued | Self::Staged | Self::Done => false,
            },
            FilterTab::Staged => match self {
                Self::Staged => true,
                Self::Active | Self::Queued | Self::Done | Self::Failed => false,
            },
        }
    }
}

const fn matches_complete_package(
    status: PackageStatus,
    present_files: usize,
    completed_files: usize,
) -> bool {
    match status {
        PackageStatus::Complete => true,
        PackageStatus::Pending
        | PackageStatus::Queued
        | PackageStatus::Staged
        | PackageStatus::Downloading
        | PackageStatus::Partial
        | PackageStatus::Failed => present_files > 0 && completed_files == present_files,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FilterCounts {
    pub all: usize,
    pub active: usize,
    pub queued: usize,
    pub staged: usize,
    pub done: usize,
    pub failed: usize,
}

impl FilterCounts {
    #[must_use]
    pub const fn count(self, tab: FilterTab) -> usize {
        match tab {
            FilterTab::All => self.all,
            FilterTab::Active => self.active,
            FilterTab::Queued => self.queued,
            FilterTab::Staged => self.staged,
            FilterTab::Done => self.done,
            FilterTab::Failed => self.failed,
        }
    }

    pub const fn record(&mut self, flags: ItemFilterFlags) {
        self.all = self.all.saturating_add(1);
        match flags {
            ItemFilterFlags::Active => self.active = self.active.saturating_add(1),
            ItemFilterFlags::Queued => self.queued = self.queued.saturating_add(1),
            ItemFilterFlags::Staged => self.staged = self.staged.saturating_add(1),
            ItemFilterFlags::Done => self.done = self.done.saturating_add(1),
            ItemFilterFlags::Failed => self.failed = self.failed.saturating_add(1),
        }
    }
}

#[must_use]
pub(in crate::tui) fn tab_label_text(tab: FilterTab, counts: FilterCounts, narrow: bool) -> String {
    let label = if narrow {
        tab.short_label()
    } else {
        tab.label()
    };
    format!("{} {} {}", tab.number(), label, counts.count(tab))
}

#[must_use]
pub(in crate::tui) fn tab_hitboxes(
    tabs_area: Rect,
    counts: FilterCounts,
    narrow: bool,
) -> [(FilterTab, Rect); 6] {
    let mut hitboxes = [(FilterTab::All, Rect::default()); 6];
    if tabs_area.width == 0 || tabs_area.height == 0 {
        return hitboxes;
    }

    let right_limit = tabs_area.x.saturating_add(tabs_area.width);
    let mut cursor_x = tabs_area.x;
    for (idx, &tab) in FilterTab::ALL.iter().enumerate() {
        let label_len =
            u16::try_from(tab_label_text(tab, counts, narrow).len()).unwrap_or(u16::MAX);
        let pill_width = label_len.saturating_add(2);
        let remaining = right_limit.saturating_sub(cursor_x);
        if remaining == 0 {
            hitboxes[idx] = (tab, Rect::default());
        } else {
            let clipped_width = pill_width.min(remaining);
            hitboxes[idx] = (tab, Rect::new(cursor_x, tabs_area.y, clipped_width, 1));
        }
        cursor_x = cursor_x.saturating_add(pill_width).saturating_add(1);
    }
    hitboxes
}

#[must_use]
pub(in crate::tui) fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return true;
    }
    let needle_bytes = needle.as_bytes();
    let haystack_bytes = haystack.as_bytes();
    if needle_bytes.len() > haystack_bytes.len() {
        return false;
    }
    haystack_bytes
        .windows(needle_bytes.len())
        .any(|window| window.eq_ignore_ascii_case(needle_bytes))
}

fn snapshot_package_flags(
    package: &DashboardPackageRow,
    files_by_id: &FxHashMap<&str, &DashboardFileRow>,
) -> ItemFilterFlags {
    let mut active = package.status.is_downloading();
    let mut any_failed = false;
    for fid in &package.file_ids {
        if let Some(file) = files_by_id.get(fid.as_str()) {
            match &file.status {
                DashboardFileStatus::Downloading | DashboardFileStatus::Verifying => {
                    active = true;
                }
                DashboardFileStatus::Error { .. } => any_failed = true,
                DashboardFileStatus::Queued
                | DashboardFileStatus::Staged
                | DashboardFileStatus::Complete => {}
            }
        }
    }
    ItemFilterFlags::for_package(
        package.status,
        active,
        package.present_files,
        package.completed_files,
        any_failed,
    )
}

const fn snapshot_file_flags(status: &DashboardFileStatus) -> ItemFilterFlags {
    match status {
        DashboardFileStatus::Downloading | DashboardFileStatus::Verifying => {
            ItemFilterFlags::for_file(true, false, false, false)
        }
        DashboardFileStatus::Complete => ItemFilterFlags::for_file(false, true, false, false),
        DashboardFileStatus::Error { .. } => ItemFilterFlags::for_file(false, false, true, false),
        DashboardFileStatus::Staged => ItemFilterFlags::for_file(false, false, false, true),
        DashboardFileStatus::Queued => ItemFilterFlags::for_file(false, false, false, false),
    }
}

#[must_use]
pub(in crate::tui) fn snapshot_filter_counts(state: &DownloadDashboardState) -> FilterCounts {
    let mut counts = FilterCounts::default();
    let package_ids = state
        .packages
        .iter()
        .map(|package| package.id.as_str())
        .collect::<FxHashSet<_>>();
    let files_by_id = state
        .files
        .iter()
        .map(|file| (file.id.as_str(), file))
        .collect::<FxHashMap<_, _>>();
    for package in &state.packages {
        counts.record(snapshot_package_flags(package, &files_by_id));
    }
    for file in &state.files {
        let belongs_to_package = file
            .package_id
            .as_deref()
            .is_some_and(|pid| package_ids.contains(pid));
        if !belongs_to_package {
            counts.record(snapshot_file_flags(&file.status));
        }
    }
    counts
}

#[must_use]
pub(in crate::tui) fn filtered_snapshot_view<'a>(
    state: &'a DownloadDashboardState,
    tab: FilterTab,
    query: &str,
) -> Cow<'a, DownloadDashboardState> {
    let query = query.trim();
    if tab == FilterTab::All && query.is_empty() {
        return Cow::Borrowed(state);
    }

    let packages_by_id = state
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package))
        .collect::<FxHashMap<_, _>>();
    let files_by_id = state
        .files
        .iter()
        .map(|file| (file.id.as_str(), file))
        .collect::<FxHashMap<_, _>>();

    let mut filtered_rows = Vec::with_capacity(state.rows.len());
    let mut row_idx = 0;
    while row_idx < state.rows.len() {
        match &state.rows[row_idx] {
            DashboardRow::Package { package_id } => {
                let mut child_end = row_idx + 1;
                while child_end < state.rows.len() {
                    if state.rows[child_end].is_file_of(package_id) {
                        child_end += 1;
                    } else {
                        break;
                    }
                }
                if let Some(package) = packages_by_id.get(package_id.as_str()) {
                    append_filtered_snapshot_package(
                        &mut filtered_rows,
                        package,
                        &state.rows[row_idx + 1..child_end],
                        &files_by_id,
                        tab,
                        query,
                    );
                }
                row_idx = child_end;
            }
            DashboardRow::File { file_id, .. } => {
                if let Some(file) = files_by_id.get(file_id.as_str())
                    && snapshot_file_flags(&file.status).matches_tab(tab)
                    && contains_ignore_ascii_case(&file.name, query)
                {
                    filtered_rows.push(state.rows[row_idx].clone());
                }
                row_idx += 1;
            }
        }
    }

    let mut cloned = state.clone();
    cloned.rows = filtered_rows;
    Cow::Owned(cloned)
}

fn append_filtered_snapshot_package(
    out: &mut Vec<DashboardRow>,
    package: &DashboardPackageRow,
    child_rows: &[DashboardRow],
    files_by_id: &FxHashMap<&str, &DashboardFileRow>,
    tab: FilterTab,
    query: &str,
) {
    let pkg_flags = snapshot_package_flags(package, files_by_id);
    let pkg_tab_matches = pkg_flags.matches_tab(tab);
    let pkg_name_matches = contains_ignore_ascii_case(&package.display_name, query);
    let package_file_matches = |fid: &str| {
        let Some(file) = files_by_id.get(fid) else {
            return false;
        };
        let file_tab_matches = snapshot_file_flags(&file.status).matches_tab(tab);
        let file_query_matches = pkg_name_matches || contains_ignore_ascii_case(&file.name, query);
        (pkg_tab_matches || file_tab_matches) && file_query_matches
    };
    let package_visible = if query.is_empty() {
        pkg_tab_matches
    } else {
        (pkg_tab_matches && pkg_name_matches)
            || package.file_ids.iter().any(|fid| package_file_matches(fid))
    };
    if !package_visible {
        return;
    }

    out.push(DashboardRow::Package {
        package_id: package.id.clone(),
    });
    let any_child_tab = child_rows.iter().any(|row| {
        if let DashboardRow::File { file_id, .. } = row {
            files_by_id
                .get(file_id.as_str())
                .is_some_and(|file| snapshot_file_flags(&file.status).matches_tab(tab))
        } else {
            false
        }
    });
    for child in child_rows {
        let DashboardRow::File { file_id, .. } = child else {
            continue;
        };
        let Some(file) = files_by_id.get(file_id.as_str()) else {
            continue;
        };
        let file_tab_matches = snapshot_file_flags(&file.status).matches_tab(tab);
        let keep = if query.is_empty() {
            file_tab_matches || (pkg_tab_matches && !any_child_tab)
        } else {
            (pkg_tab_matches || file_tab_matches)
                && (pkg_name_matches || contains_ignore_ascii_case(&file.name, query))
        };
        if keep {
            out.push(child.clone());
        }
    }
}
