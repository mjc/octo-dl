use super::{
    DashboardFileRow, DashboardFileStatus, DashboardMetrics, DashboardPackageRow, DashboardRow,
    DashboardTotals, DashboardUiMode, DownloadDashboardState, SourceKind, TargetIndex,
};
use crate::core::PackageStatus;
use crate::format::percent;
use crate::tui::app::{App, VisibleFileRef, VisibleFileStatusRef};
use crate::tui::package_stats::PackageDisplayStats;
use crate::tui::visible::TuiRow;
use crate::url::redact_mega_url_keys;

#[cfg(test)]
thread_local! {
    static CORE_PACKAGE_STATS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_core_package_stats_call_count() {
    CORE_PACKAGE_STATS_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub(super) fn core_package_stats_call_count() -> usize {
    CORE_PACKAGE_STATS_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(in crate::tui) fn record_package_stats_call() {
    CORE_PACKAGE_STATS_CALLS.with(|count| count.set(count.get().saturating_add(1)));
}

fn file_status(app: &App, file: VisibleFileRef<'_>) -> DashboardFileStatus {
    if app.verification_is_inflight(file.id()) {
        return DashboardFileStatus::Verifying;
    }
    match file.status_ref() {
        VisibleFileStatusRef::Queued => DashboardFileStatus::Queued,
        VisibleFileStatusRef::Staged => DashboardFileStatus::Staged,
        VisibleFileStatusRef::Downloading => DashboardFileStatus::Downloading,
        VisibleFileStatusRef::Complete => DashboardFileStatus::Complete,
        VisibleFileStatusRef::Error(message) => DashboardFileStatus::Error {
            message: message.to_owned(),
        },
    }
}

fn build_package_rows(app: &App) -> Vec<DashboardPackageRow> {
    if app.core_state.packages().is_empty() {
        return Vec::new();
    }
    app.core_state
        .iter_packages_with_files()
        .into_iter()
        .filter_map(|(package, files)| {
            if files.is_empty() {
                return None;
            }
            let stats = PackageDisplayStats::from_files(app, files.iter().copied());
            let package_status = if stats.downloading || stats.verifying {
                PackageStatus::Downloading
            } else {
                package.status()
            };
            let expanded = app.is_package_expanded(&package.id, package.status().is_failed());
            Some(DashboardPackageRow {
                id: package.id.to_string(),
                source_url: redact_mega_url_keys(stats.source_url).into_owned(),
                display_name: package.display_name.clone(),
                status: package_status,
                file_ids: files
                    .iter()
                    .map(|file| file.id.as_str().to_owned())
                    .collect(),
                present_files: stats.present_files,
                completed_files: stats.completed_files,
                downloaded_bytes: stats.downloaded_bytes,
                total_bytes: stats.total_bytes,
                percent: percent(stats.downloaded_bytes, stats.total_bytes),
                expanded,
                folder_label: stats.folder_label().map(str::to_owned),
                error: package.error.clone(),
                source_kind: SourceKind::Mega,
                priority: package.priority,
                extraction_status: app.package_extraction_status.get(&package.id).cloned(),
            })
        })
        .collect()
}

pub(in crate::tui) fn package_label_for_file_ref<'a>(
    app: &'a App,
    file: VisibleFileRef<'a>,
) -> Option<&'a str> {
    match file {
        VisibleFileRef::Core(core_file) => {
            let configured = app
                .core_state
                .packages()
                .get(&core_file.package_id)
                .map(|package| package.display_name.as_str());
            if configured.is_some_and(|label| {
                !label.starts_with("http://") && !label.starts_with("https://")
            }) {
                return configured;
            }
            Some(folder_label_from_path_ref(&core_file.path))
        }
        VisibleFileRef::Overlay(row) => row
            .source_url()
            .filter(|label| !label.starts_with("http://") && !label.starts_with("https://"))
            .or_else(|| Some(folder_label_from_path_ref(&row.file().name))),
    }
}

fn folder_label_from_path_ref(path: &str) -> &str {
    path.split('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
}

impl App {
    #[must_use]
    pub(in crate::tui) fn dashboard_state(
        &self,
        ui_mode: DashboardUiMode,
    ) -> DownloadDashboardState {
        let packages = build_package_rows(self);
        let download_dir = self
            .config
            .config
            .path
            .as_ref()
            .map_or_else(|| ".".to_string(), |path| path.as_str().to_owned());
        let mut files = Vec::with_capacity(self.visible_file_count());
        for file in self.iter_visible_files() {
            let (package_id, destination) = match file {
                VisibleFileRef::Core(core_file) => (
                    Some(core_file.package_id.to_string()),
                    Some(core_file.path.clone()),
                ),
                VisibleFileRef::Overlay(overlay) => (
                    overlay.source_url().map(str::to_owned),
                    Some(overlay.file().name.clone()),
                ),
            };
            files.push(DashboardFileRow {
                id: file.id().as_str().to_owned(),
                package_id,
                name: file.name().to_owned(),
                size: file.size(),
                downloaded: file.downloaded(),
                speed: self.file_speed(file.id()),
                status: file_status(self, file),
                package_label: package_label_for_file_ref(self, file).map(str::to_owned),
                source_kind: SourceKind::Mega,
                destination,
            });
        }
        let rows = self
            .unfiltered_visible_rows_snapshot()
            .iter()
            .map(|row| match row {
                TuiRow::Package(package_id) => DashboardRow::Package {
                    package_id: package_id.to_string(),
                },
                TuiRow::File {
                    package_id,
                    file_id,
                } => DashboardRow::File {
                    package_id: package_id.map(|id| id.to_string()),
                    file_id: file_id.as_str().to_owned(),
                },
            })
            .collect();

        DownloadDashboardState {
            authenticated: self.is_authenticated(),
            paused: self.paused,
            logging_in: self.is_logging_in(),
            login_error: self.login.error.clone(),
            popup: self.popup.clone(),
            ui_mode,
            status: self.status().to_owned(),
            packages,
            files,
            rows,
            totals: self.dashboard_totals(),
            metrics: DashboardMetrics {
                cpu_usage: self.cpu_usage,
                memory_rss: self.memory_rss,
                api_port: self.active_api_port(),
                disk_available_bytes: self.disk_available_bytes,
                effective_rate_limit: self
                    .bandwidth_limiter
                    .rate_bps()
                    .map(std::num::NonZeroU64::get),
                low_disk_paused: self.low_disk_paused,
            },
            config: self.config.config.clone(),
            download_dir,
        }
    }

    pub(crate) fn dashboard_postcard(
        &self,
        ui_mode: DashboardUiMode,
    ) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_stdvec(&self.dashboard_state(ui_mode))
    }

    pub(crate) fn target_index(&self) -> TargetIndex {
        let mut index = TargetIndex::default();
        index.packages.reserve(self.core_state.packages().len());
        index
            .package_ids_by_name
            .reserve(self.core_state.packages().len());
        for (&package_id, package) in self.core_state.packages() {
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

    const fn dashboard_totals(&self) -> DashboardTotals {
        let totals = self.core_state.totals();
        DashboardTotals {
            total_downloaded: totals.completed_bytes(),
            total_size: totals.total_bytes(),
            files_completed: totals.completed_files(),
            files_total: totals.total_files(),
            current_speed: self.current_speed,
            run_total_bytes: totals.run_total_bytes,
            run_completed_bytes: totals.run_completed_bytes,
            run_file_total: totals.run_file_total,
            run_file_completed: totals.run_file_completed,
        }
    }
}
