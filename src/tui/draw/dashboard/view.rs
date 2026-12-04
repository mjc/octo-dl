use rustc_hash::FxHashMap;

use crate::core::PackageStatus;
use crate::format::percent;
use crate::tui::app::{App, Popup};
use crate::tui::dashboard::{
    DashboardFileStatus, DashboardMetrics, DashboardRow, DashboardUiMode, DownloadDashboardState,
    package_label_for_file_ref,
};
use crate::tui::package_stats::PackageDisplayStats;
use crate::tui::visible::TuiRow;

#[derive(Clone, Copy)]
pub(super) struct ListViewport {
    pub(super) selected: Option<usize>,
    pub(super) offset: usize,
}

#[derive(Clone, Copy)]
enum DashboardActivityKind {
    Verifying,
    Error,
    Downloading,
    Queued,
    Complete,
}

#[derive(Clone, Copy, Default)]
pub(in crate::tui::draw) struct DashboardActivityCounts {
    pub(super) file_count: usize,
    pub(super) error_count: usize,
    pub(super) downloading: usize,
    pub(super) verifying: usize,
    pub(super) queued: usize,
}

impl DashboardActivityCounts {
    const fn record(&mut self, kind: DashboardActivityKind) {
        self.file_count += 1;
        match kind {
            DashboardActivityKind::Verifying => self.verifying += 1,
            DashboardActivityKind::Error => self.error_count += 1,
            DashboardActivityKind::Downloading => self.downloading += 1,
            DashboardActivityKind::Queued => self.queued += 1,
            DashboardActivityKind::Complete => {}
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::tui::draw) enum DashboardFileStatusView<'a> {
    Queued,
    Downloading,
    Verifying,
    Complete,
    Error(&'a str),
}

pub(in crate::tui::draw) struct DashboardFileView<'a> {
    pub(super) name: &'a str,
    pub(super) size: u64,
    pub(super) downloaded: u64,
    pub(super) speed: u64,
    pub(super) status: DashboardFileStatusView<'a>,
    pub(super) include_package: bool,
    pub(super) package_label: Option<&'a str>,
}

pub(in crate::tui::draw) struct DashboardPackageView<'a> {
    pub(super) display_name: &'a str,
    pub(super) folder_label: Option<&'a str>,
    pub(super) status: PackageStatus,
    pub(super) active: bool,
    pub(super) present_files: usize,
    pub(super) completed_files: usize,
    pub(super) downloaded_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) percent: u64,
    pub(super) expanded: bool,
    pub(super) speed_label: &'a str,
}

pub(in crate::tui::draw) enum DashboardRowView<'a> {
    Package(DashboardPackageView<'a>),
    File(DashboardFileView<'a>),
}

#[derive(Clone, Copy)]
pub(in crate::tui::draw) struct DashboardTotalsView {
    pub(super) total_downloaded: u64,
    pub(super) total_size: u64,
    pub(super) files_completed: usize,
    pub(super) files_total: usize,
    pub(super) current_speed: u64,
}

pub(in crate::tui::draw) trait DashboardView {
    fn authenticated(&self) -> bool;
    fn paused(&self) -> bool;
    fn logging_in(&self) -> bool;
    fn read_only(&self) -> bool;
    fn ui_mode(&self) -> DashboardUiMode;
    fn popup(&self) -> Popup;
    fn sort_label(&self) -> Option<&str>;
    fn status(&self) -> &str;
    fn metrics(&self) -> DashboardMetrics;
    fn totals(&self) -> DashboardTotalsView;
    fn row_count(&self) -> usize;
    fn activity_counts(&self) -> DashboardActivityCounts;
    fn selected_error_message(&self, index: usize) -> Option<&str>;
    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    );
}

impl DashboardView for App {
    fn authenticated(&self) -> bool {
        self.is_authenticated()
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn logging_in(&self) -> bool {
        self.is_logging_in()
    }

    fn read_only(&self) -> bool {
        false
    }

    fn ui_mode(&self) -> DashboardUiMode {
        DashboardUiMode::Tui
    }

    fn popup(&self) -> Popup {
        self.popup.clone()
    }

    fn sort_label(&self) -> Option<&str> {
        Some(self.sort.key.label())
    }

    fn status(&self) -> &str {
        self.status.as_str()
    }

    fn metrics(&self) -> DashboardMetrics {
        DashboardMetrics {
            cpu_usage: self.cpu_usage,
            memory_rss: self.memory_rss,
            api_port: self.active_api_port(),
        }
    }

    fn totals(&self) -> DashboardTotalsView {
        DashboardTotalsView {
            total_downloaded: self.total_downloaded,
            total_size: self.total_size,
            files_completed: self.files_completed,
            files_total: self.files_total,
            current_speed: self.current_speed,
        }
    }

    fn row_count(&self) -> usize {
        self.cached_visible_rows().len()
    }

    fn activity_counts(&self) -> DashboardActivityCounts {
        let mut counts = DashboardActivityCounts::default();
        for file in self.iter_visible_files() {
            let kind = if self.is_verification_active(file.id()) {
                DashboardActivityKind::Verifying
            } else if file.is_error() {
                DashboardActivityKind::Error
            } else if file.is_downloading() {
                DashboardActivityKind::Downloading
            } else if file.is_queued() {
                DashboardActivityKind::Queued
            } else {
                DashboardActivityKind::Complete
            };
            counts.record(kind);
        }
        counts
    }

    fn selected_error_message(&self, index: usize) -> Option<&str> {
        match self.cached_visible_rows().get(index)? {
            TuiRow::File { file_id, .. } => self
                .visible_file_ref(file_id)
                .and_then(|file| file.error_message()),
            TuiRow::Package(package_id) => self
                .core_state
                .packages()
                .get(package_id)
                .and_then(|package| package.error.as_deref()),
        }
    }

    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    ) {
        let visible_package_stats = PackageDisplayStats::collect_for_packages(
            self,
            self.cached_visible_rows()
                .iter()
                .skip(offset)
                .take(limit)
                .filter_map(|row| match row {
                    TuiRow::Package(package_id)
                        if self.core_state.packages().contains_key(package_id) =>
                    {
                        Some(*package_id)
                    }
                    _ => None,
                }),
        );

        for (row_index, row) in self
            .cached_visible_rows()
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
        {
            let row_view = match row {
                TuiRow::Package(package_id) => {
                    self.dashboard_package_row_view(*package_id, &visible_package_stats)
                }
                TuiRow::File {
                    package_id,
                    file_id,
                } => self.dashboard_file_row_view(*package_id, file_id),
            };
            render(row_index, row_view);
        }
    }
}

impl App {
    fn dashboard_package_row_view<'a>(
        &'a self,
        package_id: crate::core::PackageId,
        visible_package_stats: &rustc_hash::FxHashMap<
            crate::core::PackageId,
            PackageDisplayStats<'a>,
        >,
    ) -> Option<DashboardRowView<'a>> {
        let package = self.core_state.packages().get(&package_id)?;
        let stats = visible_package_stats
            .get(&package_id)
            .copied()
            .unwrap_or_else(PackageDisplayStats::empty);
        let package_status = package.status();
        let expanded = self.is_package_expanded(&package_id, package_status.is_failed());
        Some(DashboardRowView::Package(DashboardPackageView {
            display_name: &package.display_name,
            folder_label: stats.folder_label(),
            status: package_status,
            active: stats.active(),
            present_files: stats.present_files,
            completed_files: stats.completed_files,
            downloaded_bytes: stats.downloaded_bytes,
            total_bytes: stats.total_bytes,
            percent: percent(stats.downloaded_bytes, stats.total_bytes),
            expanded,
            speed_label: stats.activity_label(package_status),
        }))
    }

    fn dashboard_file_row_view<'a>(
        &'a self,
        package_id: Option<crate::core::PackageId>,
        file_id: &'a crate::core::FileId,
    ) -> Option<DashboardRowView<'a>> {
        let file = self.visible_file_ref(file_id)?;
        let status = if self.is_verification_active(file.id()) {
            DashboardFileStatusView::Verifying
        } else {
            match file.status_ref() {
                crate::tui::app::VisibleFileStatusRef::Queued => DashboardFileStatusView::Queued,
                crate::tui::app::VisibleFileStatusRef::Downloading => {
                    DashboardFileStatusView::Downloading
                }
                crate::tui::app::VisibleFileStatusRef::Complete => {
                    DashboardFileStatusView::Complete
                }
                crate::tui::app::VisibleFileStatusRef::Error(message) => {
                    DashboardFileStatusView::Error(message)
                }
            }
        };
        let has_package = self.core_state.files().contains_key(file_id)
            || self
                .overlay_files
                .get(file_id)
                .and_then(|overlay| overlay.source_url())
                .is_some();
        let include_package = package_id.is_none() && has_package;
        let package_label = include_package
            .then(|| package_label_for_file_ref(self, file_id))
            .flatten();
        Some(DashboardRowView::File(DashboardFileView {
            name: file.name(),
            size: file.size(),
            downloaded: file.downloaded(),
            speed: self.file_speed(file_id),
            status,
            include_package,
            package_label,
        }))
    }
}

impl DashboardView for DownloadDashboardState {
    fn authenticated(&self) -> bool {
        self.authenticated
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn logging_in(&self) -> bool {
        self.logging_in
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn ui_mode(&self) -> DashboardUiMode {
        self.ui_mode
    }

    fn popup(&self) -> Popup {
        self.popup.clone()
    }

    fn sort_label(&self) -> Option<&str> {
        None
    }

    fn status(&self) -> &str {
        &self.status
    }

    fn metrics(&self) -> DashboardMetrics {
        self.metrics.clone()
    }

    fn totals(&self) -> DashboardTotalsView {
        DashboardTotalsView {
            total_downloaded: self.totals.total_downloaded,
            total_size: self.totals.total_size,
            files_completed: self.totals.files_completed,
            files_total: self.totals.files_total,
            current_speed: self.totals.current_speed,
        }
    }

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn activity_counts(&self) -> DashboardActivityCounts {
        let mut counts = DashboardActivityCounts::default();
        for file in &self.files {
            let kind = match &file.status {
                DashboardFileStatus::Verifying => DashboardActivityKind::Verifying,
                DashboardFileStatus::Error { .. } => DashboardActivityKind::Error,
                DashboardFileStatus::Downloading => DashboardActivityKind::Downloading,
                DashboardFileStatus::Queued => DashboardActivityKind::Queued,
                DashboardFileStatus::Complete => DashboardActivityKind::Complete,
            };
            counts.record(kind);
        }
        counts
    }

    fn selected_error_message(&self, index: usize) -> Option<&str> {
        let row = self.rows.get(index)?;
        match row {
            DashboardRow::File { file_id, .. } => self
                .files
                .iter()
                .find(|file| file.id == *file_id)
                .and_then(|file| match &file.status {
                    DashboardFileStatus::Error { message } => Some(message.as_str()),
                    DashboardFileStatus::Queued
                    | DashboardFileStatus::Downloading
                    | DashboardFileStatus::Verifying
                    | DashboardFileStatus::Complete => None,
                }),
            DashboardRow::Package { package_id } => self
                .packages
                .iter()
                .find(|package| package.id == *package_id)
                .and_then(|package| package.error.as_deref()),
        }
    }

    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    ) {
        let packages_by_id = self
            .packages
            .iter()
            .map(|package| (package.id.as_str(), package))
            .collect::<FxHashMap<_, _>>();
        let files_by_id = self
            .files
            .iter()
            .map(|file| (file.id.as_str(), file))
            .collect::<FxHashMap<_, _>>();
        for (row_index, row) in self.rows.iter().enumerate().skip(offset).take(limit) {
            match row {
                DashboardRow::Package { package_id } => {
                    let Some(package) = packages_by_id.get(package_id.as_str()) else {
                        render(row_index, None);
                        continue;
                    };
                    let verifying = package.file_ids.iter().any(|file_id| {
                        files_by_id
                            .get(file_id.as_str())
                            .is_some_and(|file| file.status.is_verifying())
                    });
                    let speed_label = if verifying {
                        "verify"
                    } else if package.status.is_downloading() {
                        "active"
                    } else {
                        ""
                    };
                    render(
                        row_index,
                        Some(DashboardRowView::Package(DashboardPackageView {
                            display_name: &package.display_name,
                            folder_label: package.folder_label.as_deref(),
                            status: package.status,
                            active: package.status.is_downloading() || verifying,
                            present_files: package.present_files,
                            completed_files: package.completed_files,
                            downloaded_bytes: package.downloaded_bytes,
                            total_bytes: package.total_bytes,
                            percent: package.percent,
                            expanded: package.expanded,
                            speed_label,
                        })),
                    );
                }
                DashboardRow::File {
                    package_id,
                    file_id,
                } => {
                    let Some(file) = files_by_id.get(file_id.as_str()) else {
                        render(row_index, None);
                        continue;
                    };
                    let include_package = package_id.is_none() && file.package_id.is_some();
                    render(
                        row_index,
                        Some(DashboardRowView::File(DashboardFileView {
                            name: &file.name,
                            size: file.size,
                            downloaded: file.downloaded,
                            speed: file.speed,
                            status: DashboardFileStatusView::from_snapshot(&file.status),
                            include_package,
                            package_label: file.package_label.as_deref(),
                        })),
                    );
                }
            }
        }
    }
}

impl<'a> DashboardFileStatusView<'a> {
    pub(super) fn from_snapshot(status: &'a DashboardFileStatus) -> Self {
        match status {
            DashboardFileStatus::Queued => Self::Queued,
            DashboardFileStatus::Downloading => Self::Downloading,
            DashboardFileStatus::Verifying => Self::Verifying,
            DashboardFileStatus::Complete => Self::Complete,
            DashboardFileStatus::Error { message } => Self::Error(message),
        }
    }

    pub(super) const fn is_verifying(self) -> bool {
        match self {
            Self::Verifying => true,
            Self::Queued | Self::Downloading | Self::Complete | Self::Error(_) => false,
        }
    }

    pub(super) const fn is_downloading(self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Queued | Self::Verifying | Self::Complete | Self::Error(_) => false,
        }
    }
}
