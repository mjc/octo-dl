use rustc_hash::FxHashMap;

use super::inspector::{join_destination, package_state_summary, source_kind_for_display};
use super::table::format_compact_bytes;
use crate::core::{PackagePriority, PackageStatus};
use crate::format::percent;
use crate::tui::app::{App, Popup, VisibleFileRef};
use crate::tui::dashboard::{
    DashboardFileStatus, DashboardMetrics, DashboardRow, DashboardUiMode, DownloadDashboardState,
    SourceKind, package_label_for_file_ref,
};
use crate::tui::package_stats::PackageDisplayStats;
use crate::tui::visible::TuiRow;
use crate::url::redact_mega_url_keys;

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
    Staged,
    Complete,
}

#[derive(Clone, Copy, Default)]
pub(in crate::tui::draw) struct DashboardActivityCounts {
    pub(super) file_count: usize,
    pub(super) error_count: usize,
    pub(super) downloading: usize,
    pub(super) verifying: usize,
    pub(super) queued: usize,
    pub(super) staged: usize,
}

impl DashboardActivityCounts {
    const fn record(&mut self, kind: DashboardActivityKind) {
        self.file_count += 1;
        match kind {
            DashboardActivityKind::Verifying => self.verifying += 1,
            DashboardActivityKind::Error => self.error_count += 1,
            DashboardActivityKind::Downloading => self.downloading += 1,
            DashboardActivityKind::Queued => self.queued += 1,
            DashboardActivityKind::Staged => self.staged += 1,
            DashboardActivityKind::Complete => {}
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::tui::draw) enum DashboardFileStatusView<'a> {
    Queued,
    Staged,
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
    pub(super) source_kind: SourceKind,
    pub(super) indented: bool,
    pub(super) include_package: bool,
    pub(super) package_label: Option<&'a str>,
}

pub(in crate::tui::draw) struct DashboardPackageView<'a> {
    pub(super) display_name: &'a str,
    pub(super) folder_label: Option<&'a str>,
    pub(super) source_kind: SourceKind,
    pub(super) status: PackageStatus,
    pub(super) active: bool,
    pub(super) verifying: bool,
    pub(super) present_files: usize,
    pub(super) completed_files: usize,
    pub(super) downloaded_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) percent: u64,
    pub(super) speed: u64,
    pub(super) expanded: bool,
    pub(super) speed_label: &'a str,
    pub(super) priority: PackagePriority,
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

pub(in crate::tui::draw) struct InspectorSummary {
    pub(super) is_package: bool,
    pub(super) is_staged: bool,
    pub(super) priority: Option<PackagePriority>,
    pub(super) extraction_status: Option<String>,
    pub(super) title: String,
    pub(super) source_kind: SourceKind,
    pub(super) source_url: String,
    pub(super) destination: String,
    pub(super) state_label: String,
    pub(super) downloaded_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) speed: u64,
    pub(super) present_files: usize,
    pub(super) completed_files: usize,
    pub(super) error: Option<String>,
    pub(super) detail_rows: Vec<String>,
}

pub(in crate::tui::draw) trait DashboardView {
    fn authenticated(&self) -> bool;
    fn paused(&self) -> bool;
    fn logging_in(&self) -> bool;
    fn ui_mode(&self) -> DashboardUiMode;
    fn popup(&self) -> &Popup;
    fn sort_inline(&self) -> Option<(&str, &str)>;
    fn status(&self) -> &str;
    fn metrics(&self) -> DashboardMetrics;
    fn totals(&self) -> DashboardTotalsView;
    fn row_count(&self) -> usize;
    fn activity_counts(&self) -> DashboardActivityCounts;
    fn selected_error_message(&self, index: usize) -> Option<&str>;
    fn selected_inspector(&self, selected: Option<usize>) -> Option<InspectorSummary>;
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

    fn ui_mode(&self) -> DashboardUiMode {
        DashboardUiMode::Tui
    }

    fn popup(&self) -> &Popup {
        &self.popup
    }

    fn sort_inline(&self) -> Option<(&str, &str)> {
        Some((self.sort.key.short_label(), self.sort.direction.arrow()))
    }

    fn status(&self) -> &str {
        self.status.as_str()
    }

    fn metrics(&self) -> DashboardMetrics {
        DashboardMetrics {
            cpu_usage: self.cpu_usage,
            memory_rss: self.memory_rss,
            api_port: self.active_api_port(),
            disk_available_bytes: self.disk_available_bytes,
            effective_rate_limit: self
                .bandwidth_limiter
                .rate_bps()
                .map(std::num::NonZeroU64::get),
            low_disk_paused: self.low_disk_paused,
        }
    }

    fn totals(&self) -> DashboardTotalsView {
        DashboardTotalsView {
            total_downloaded: self.total_downloaded(),
            total_size: self.total_size(),
            files_completed: self.files_completed(),
            files_total: self.files_total(),
            current_speed: self.current_speed,
        }
    }

    fn row_count(&self) -> usize {
        self.cached_visible_rows().len()
    }

    fn activity_counts(&self) -> DashboardActivityCounts {
        let mut counts = DashboardActivityCounts::default();
        for file in self.iter_visible_files() {
            let kind = if self.verification_is_inflight(file.id()) {
                DashboardActivityKind::Verifying
            } else if file.is_error() {
                DashboardActivityKind::Error
            } else if file.is_downloading() {
                DashboardActivityKind::Downloading
            } else if file.is_staged() {
                DashboardActivityKind::Staged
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
        self.cached_row_error_message(index)
    }

    fn selected_inspector(&self, selected: Option<usize>) -> Option<InspectorSummary> {
        let index = selected?;
        let row = self.cached_visible_rows().get(index)?;
        let base_dir = self
            .config
            .config
            .path
            .as_ref()
            .map_or("", |path| path.as_str());
        match row {
            TuiRow::Package(package_id) => self.package_inspector(*package_id, index, base_dir),
            TuiRow::File { file_id, .. } => self.file_inspector(file_id, base_dir),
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
    fn package_inspector(
        &self,
        package_id: crate::core::PackageId,
        index: usize,
        base_dir: &str,
    ) -> Option<InspectorSummary> {
        let package = self.core_state.packages().get(&package_id)?;
        let stats =
            PackageDisplayStats::from_files(self, self.core_state.package_files(&package_id));
        let mut detail_rows = Vec::new();
        for file in self.core_state.package_files(&package_id).take(6) {
            let pct = percent(VisibleFileRef::Core(file).downloaded(), file.size);
            detail_rows.push(format!(
                "{}  {}/{} ({pct}%)",
                file.path,
                format_compact_bytes(VisibleFileRef::Core(file).downloaded()),
                format_compact_bytes(file.size),
            ));
        }
        let rel_dest = stats
            .folder_label()
            .unwrap_or(package.display_name.as_str());
        let raw_url = if stats.source_url.is_empty() {
            package.key.as_str()
        } else {
            stats.source_url
        };
        Some(InspectorSummary {
            is_package: true,
            is_staged: package.status().is_staged(),
            priority: Some(package.priority),
            extraction_status: self.package_extraction_status.get(&package_id).cloned(),
            title: package.display_name.clone(),
            source_kind: source_kind_for_display(),
            source_url: redact_mega_url_keys(raw_url).into_owned(),
            destination: join_destination(base_dir, rel_dest),
            state_label: package_state_summary(package.status(), stats.verifying, stats.active())
                .into_owned(),
            downloaded_bytes: stats.downloaded_bytes,
            total_bytes: stats.total_bytes,
            speed: stats.speed,
            present_files: stats.present_files,
            completed_files: stats.completed_files,
            error: self.cached_row_error_message(index).map(str::to_owned),
            detail_rows,
        })
    }

    fn file_inspector(
        &self,
        file_id: &crate::core::FileId,
        base_dir: &str,
    ) -> Option<InspectorSummary> {
        let file = self.visible_file_ref(file_id)?;
        let raw_url = match file {
            VisibleFileRef::Core(core_file) => core_file.source_url.as_str(),
            VisibleFileRef::Overlay(overlay) => overlay.source_url().unwrap_or_default(),
        };
        let status = DashboardFileStatusView::for_app_file(self, file);
        let state_label = match status {
            DashboardFileStatusView::Verifying => "verifying",
            DashboardFileStatusView::Downloading => "downloading",
            DashboardFileStatusView::Complete => "complete",
            DashboardFileStatusView::Error(_) => "failed",
            DashboardFileStatusView::Staged => "staged",
            DashboardFileStatusView::Queued => "queued",
        };
        let speed = self.file_speed(file_id);
        let error = match status {
            DashboardFileStatusView::Error(msg) => Some(msg.to_owned()),
            DashboardFileStatusView::Queued
            | DashboardFileStatusView::Staged
            | DashboardFileStatusView::Downloading
            | DashboardFileStatusView::Verifying
            | DashboardFileStatusView::Complete => None,
        };
        let dest = join_destination(base_dir, file.name());
        Some(InspectorSummary {
            is_package: false,
            is_staged: match status {
                DashboardFileStatusView::Staged => true,
                DashboardFileStatusView::Queued
                | DashboardFileStatusView::Downloading
                | DashboardFileStatusView::Verifying
                | DashboardFileStatusView::Complete
                | DashboardFileStatusView::Error(_) => false,
            },
            priority: None,
            extraction_status: None,
            title: file.name().to_owned(),
            source_kind: source_kind_for_display(),
            source_url: redact_mega_url_keys(raw_url).into_owned(),
            destination: dest.clone(),
            state_label: state_label.to_string(),
            downloaded_bytes: file.downloaded(),
            total_bytes: file.size(),
            speed,
            present_files: 1,
            completed_files: usize::from(match status {
                DashboardFileStatusView::Complete => true,
                DashboardFileStatusView::Queued
                | DashboardFileStatusView::Staged
                | DashboardFileStatusView::Downloading
                | DashboardFileStatusView::Verifying
                | DashboardFileStatusView::Error(_) => false,
            }),
            error,
            detail_rows: file_detail_rows(file.name(), file.downloaded(), file.size(), &dest),
        })
    }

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
            source_kind: SourceKind::Mega,
            status: package_status,
            active: stats.active(),
            verifying: stats.verifying,
            present_files: stats.present_files,
            completed_files: stats.completed_files,
            downloaded_bytes: stats.downloaded_bytes,
            total_bytes: stats.total_bytes,
            percent: percent(stats.downloaded_bytes, stats.total_bytes),
            speed: stats.speed,
            expanded,
            speed_label: stats.activity_label(package_status),
            priority: package.priority,
        }))
    }

    fn dashboard_file_row_view<'a>(
        &'a self,
        package_id: Option<crate::core::PackageId>,
        file_id: &'a crate::core::FileId,
    ) -> Option<DashboardRowView<'a>> {
        let file = self.visible_file_ref(file_id)?;
        let status = DashboardFileStatusView::for_app_file(self, file);
        let has_package = match file {
            crate::tui::app::VisibleFileRef::Core(_) => true,
            crate::tui::app::VisibleFileRef::Overlay(overlay) => overlay.source_url().is_some(),
        };
        let include_package = package_id.is_none() && has_package;
        let package_label = include_package
            .then(|| package_label_for_file_ref(self, file))
            .flatten();
        Some(DashboardRowView::File(DashboardFileView {
            name: file.name(),
            size: file.size(),
            downloaded: file.downloaded(),
            speed: self.file_speed(file_id),
            status,
            source_kind: SourceKind::Mega,
            indented: package_id.is_some(),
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

    fn ui_mode(&self) -> DashboardUiMode {
        self.ui_mode
    }

    fn popup(&self) -> &Popup {
        &self.popup
    }

    fn sort_inline(&self) -> Option<(&str, &str)> {
        None
    }

    fn status(&self) -> &str {
        &self.status
    }

    fn metrics(&self) -> DashboardMetrics {
        self.metrics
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
                DashboardFileStatus::Staged => DashboardActivityKind::Staged,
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
                    | DashboardFileStatus::Staged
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

    fn selected_inspector(&self, selected: Option<usize>) -> Option<InspectorSummary> {
        let row = self.rows.get(selected?)?;
        match row {
            DashboardRow::Package { package_id } => self.snapshot_package_inspector(package_id),
            DashboardRow::File { file_id, .. } => self.snapshot_file_inspector(file_id),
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
                    let package_speed = package.file_ids.iter().fold(0_u64, |acc, file_id| {
                        let speed = files_by_id
                            .get(file_id.as_str())
                            .filter(|file| match file.status {
                                DashboardFileStatus::Downloading => true,
                                DashboardFileStatus::Queued
                                | DashboardFileStatus::Staged
                                | DashboardFileStatus::Verifying
                                | DashboardFileStatus::Complete
                                | DashboardFileStatus::Error { .. } => false,
                            })
                            .map_or(0, |file| file.speed);
                        acc.saturating_add(speed)
                    });
                    let speed_label = if verifying {
                        "verify"
                    } else if package.status.is_downloading() {
                        "active"
                    } else if package.status.is_staged() {
                        "staged"
                    } else {
                        ""
                    };
                    render(
                        row_index,
                        Some(DashboardRowView::Package(DashboardPackageView {
                            display_name: &package.display_name,
                            folder_label: package.folder_label.as_deref(),
                            source_kind: package.source_kind,
                            status: package.status,
                            active: package.status.is_downloading() || verifying,
                            verifying,
                            present_files: package.present_files,
                            completed_files: package.completed_files,
                            downloaded_bytes: package.downloaded_bytes,
                            total_bytes: package.total_bytes,
                            percent: package.percent,
                            speed: package_speed,
                            expanded: package.expanded,
                            speed_label,
                            priority: package.priority,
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
                            source_kind: file.source_kind,
                            indented: package_id.is_some(),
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
    pub(super) fn for_app_file(app: &App, file: crate::tui::app::VisibleFileRef<'a>) -> Self {
        if app.verification_is_inflight(file.id()) {
            return Self::Verifying;
        }
        match file.status_ref() {
            crate::tui::app::VisibleFileStatusRef::Queued => Self::Queued,
            crate::tui::app::VisibleFileStatusRef::Staged => Self::Staged,
            crate::tui::app::VisibleFileStatusRef::Downloading => Self::Downloading,
            crate::tui::app::VisibleFileStatusRef::Complete => Self::Complete,
            crate::tui::app::VisibleFileStatusRef::Error(message) => Self::Error(message),
        }
    }

    pub(super) fn from_snapshot(status: &'a DashboardFileStatus) -> Self {
        match status {
            DashboardFileStatus::Queued => Self::Queued,
            DashboardFileStatus::Staged => Self::Staged,
            DashboardFileStatus::Downloading => Self::Downloading,
            DashboardFileStatus::Verifying => Self::Verifying,
            DashboardFileStatus::Complete => Self::Complete,
            DashboardFileStatus::Error { message } => Self::Error(message),
        }
    }
}

fn file_detail_rows(name: &str, downloaded: u64, size: u64, dest: &str) -> Vec<String> {
    vec![
        format!("File: {name}"),
        format!(
            "Transferred: {} / {} ({}%)",
            format_compact_bytes(downloaded),
            format_compact_bytes(size),
            percent(downloaded, size),
        ),
        format!("Path: {dest}"),
    ]
}

impl DownloadDashboardState {
    fn snapshot_package_inspector(&self, package_id: &str) -> Option<InspectorSummary> {
        let package = self.packages.iter().find(|p| p.id == package_id)?;
        let mut verifying = false;
        let mut speed = 0_u64;
        let mut detail_rows = Vec::new();
        for fid in &package.file_ids {
            if let Some(file) = self.files.iter().find(|f| f.id == *fid) {
                verifying |= file.status.is_verifying();
                if match file.status {
                    DashboardFileStatus::Downloading => true,
                    DashboardFileStatus::Queued
                    | DashboardFileStatus::Staged
                    | DashboardFileStatus::Verifying
                    | DashboardFileStatus::Complete
                    | DashboardFileStatus::Error { .. } => false,
                } {
                    speed = speed.saturating_add(file.speed);
                }
                if detail_rows.len() < 6 {
                    let pct = percent(file.downloaded, file.size);
                    detail_rows.push(format!(
                        "{}  {}/{} ({pct}%)",
                        file.name,
                        format_compact_bytes(file.downloaded),
                        format_compact_bytes(file.size),
                    ));
                }
            }
        }
        let rel_dest = package
            .folder_label
            .as_deref()
            .unwrap_or(package.display_name.as_str());
        let active = package.status.is_downloading() || verifying;
        Some(InspectorSummary {
            is_package: true,
            is_staged: package.status.is_staged(),
            priority: Some(package.priority),
            extraction_status: package.extraction_status.clone(),
            title: package.display_name.clone(),
            source_kind: package.source_kind,
            source_url: package.source_url.clone(),
            destination: join_destination(&self.download_dir, rel_dest),
            state_label: package_state_summary(package.status, verifying, active).into_owned(),
            downloaded_bytes: package.downloaded_bytes,
            total_bytes: package.total_bytes,
            speed,
            present_files: package.present_files,
            completed_files: package.completed_files,
            error: package.error.clone(),
            detail_rows,
        })
    }

    fn snapshot_file_inspector(&self, file_id: &str) -> Option<InspectorSummary> {
        let file = self.files.iter().find(|f| f.id == file_id)?;
        let pkg_url = file
            .package_id
            .as_deref()
            .and_then(|pid| self.packages.iter().find(|p| p.id == pid))
            .map_or("", |pkg| pkg.source_url.as_str());
        let (state_label, error) = match &file.status {
            DashboardFileStatus::Downloading => ("downloading", None),
            DashboardFileStatus::Verifying => ("verifying", None),
            DashboardFileStatus::Complete => ("complete", None),
            DashboardFileStatus::Staged => ("staged", None),
            DashboardFileStatus::Queued => ("queued", None),
            DashboardFileStatus::Error { message } => ("failed", Some(message.clone())),
        };
        let dest = join_destination(
            &self.download_dir,
            file.destination.as_deref().unwrap_or(file.name.as_str()),
        );
        Some(InspectorSummary {
            is_package: false,
            is_staged: match file.status {
                DashboardFileStatus::Staged => true,
                DashboardFileStatus::Queued
                | DashboardFileStatus::Downloading
                | DashboardFileStatus::Verifying
                | DashboardFileStatus::Complete
                | DashboardFileStatus::Error { .. } => false,
            },
            priority: None,
            extraction_status: None,
            title: file.name.clone(),
            source_kind: file.source_kind,
            source_url: pkg_url.to_string(),
            destination: dest.clone(),
            state_label: state_label.to_string(),
            downloaded_bytes: file.downloaded,
            total_bytes: file.size,
            speed: file.speed,
            present_files: 1,
            completed_files: usize::from(match file.status {
                DashboardFileStatus::Complete => true,
                DashboardFileStatus::Queued
                | DashboardFileStatus::Staged
                | DashboardFileStatus::Downloading
                | DashboardFileStatus::Verifying
                | DashboardFileStatus::Error { .. } => false,
            }),
            error,
            detail_rows: file_detail_rows(&file.name, file.downloaded, file.size, &dest),
        })
    }
}
