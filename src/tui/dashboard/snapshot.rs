use serde::Serialize;
use serde::ser::{SerializeSeq, SerializeStruct, SerializeStructVariant};

#[cfg(test)]
use super::DownloadDashboardState;
use super::{DashboardMetrics, DashboardTotals, DashboardUiMode, TargetIndex};
use crate::DownloadConfig;
use crate::core::{FileId, PackageId, PackageStatus};
use crate::tui::app::{App, Popup, VisibleFileRef, VisibleFileStatusRef, VisibleRowsSnapshot};
use crate::tui::package_stats::PackageDisplayStats;
use crate::tui::visible::TuiRow;

#[expect(
    clippy::struct_excessive_bools,
    reason = "This borrowed view mirrors the independent public snapshot flags"
)]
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
    rows: VisibleRowsSnapshot<'a>,
}

struct DashboardFileRowRef<'a> {
    app: &'a App,
    file: VisibleFileRef<'a>,
}

struct CorePackageRowRef<'a> {
    app: &'a App,
    package: &'a crate::core::PackageState,
    file_ids: Vec<&'a FileId>,
    stats: PackageDisplayStats<'a>,
}

struct PackageFileIdsRef<'a>(&'a [&'a FileId]);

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
            authenticated: app.is_authenticated(),
            paused: app.paused,
            logging_in: app.is_logging_in(),
            login_error: app.login.error.as_deref(),
            popup: app.popup.clone(),
            ui_mode,
            read_only,
            status: app.status(),
            packages: DashboardPackagesRef(app),
            files: DashboardFilesRef(app),
            rows: DashboardRowsRef {
                rows: app.visible_rows_snapshot(),
            },
            totals: app.dashboard_totals(),
            metrics: DashboardMetrics {
                cpu_usage: app.cpu_usage,
                memory_rss: app.memory_rss,
                api_port: app.active_api_port(),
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
        if app.core_state.packages().is_empty() {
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
        self.app
            .is_package_expanded(&self.package.id, self.package.status().is_failed())
    }

    const fn folder_label(&self) -> Option<&'a str> {
        self.stats.folder_label()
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
            .files()
            .get(file.id())
            .map(|core_file| PackageIdRef::Core(core_file.package_id))
            .or_else(|| {
                self.app
                    .overlay_files
                    .get(file.id())
                    .and_then(|overlay| overlay.source_url().map(PackageIdRef::Overlay))
            })
            .unwrap_or(PackageIdRef::None);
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
            serializer.serialize_some(&DisplayRef(package_id))
        } else {
            serializer.serialize_none()
        }
    }
}

enum PackageIdRef<'a> {
    Core(PackageId),
    Overlay(&'a str),
    None,
}

impl Serialize for PackageIdRef<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Core(package_id) => serializer.serialize_some(&DisplayRef(*package_id)),
            Self::Overlay(package_id) => serializer.serialize_some(package_id),
            Self::None => serializer.serialize_none(),
        }
    }
}

fn file_status_ref<'a>(app: &App, file: VisibleFileRef<'a>) -> DashboardFileStatusRef<'a> {
    if app.is_verification_active(file.id()) {
        return DashboardFileStatusRef::Verifying;
    }
    match file.status_ref() {
        VisibleFileStatusRef::Queued => DashboardFileStatusRef::Queued,
        VisibleFileStatusRef::Downloading => DashboardFileStatusRef::Downloading,
        VisibleFileStatusRef::Complete => DashboardFileStatusRef::Complete,
        VisibleFileStatusRef::Error(message) => DashboardFileStatusRef::Error { message },
    }
}

fn core_package_rows(app: &App) -> Vec<CorePackageRowRef<'_>> {
    app.core_state
        .iter_packages_with_files()
        .into_iter()
        .filter_map(|(package, files)| {
            if files.is_empty() {
                return None;
            }
            let file_ids = files.iter().map(|file| &file.id).collect();
            let stats = PackageDisplayStats::from_files(app, files);
            Some(CorePackageRowRef {
                app,
                package,
                file_ids,
                stats,
            })
        })
        .collect()
}

pub(in crate::tui) fn package_label_for_file_ref<'a>(
    app: &'a App,
    file_id: &FileId,
) -> Option<&'a str> {
    if let Some(core_file) = app.core_state.files().get(file_id) {
        let configured = app
            .core_state
            .packages()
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
    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn dashboard_state(
        &self,
        ui_mode: DashboardUiMode,
        read_only: bool,
    ) -> DownloadDashboardState {
        serde_json::from_str(&self.borrowed_dashboard_json(ui_mode, read_only))
            .expect("borrowed dashboard state should deserialize")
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

    fn dashboard_totals(&self) -> DashboardTotals {
        let (run_total_bytes, run_completed_bytes, run_file_total, run_file_completed) =
            if self.core_state.files().is_empty() {
                (
                    self.total_size,
                    self.total_downloaded,
                    self.files_total,
                    self.files_completed,
                )
            } else {
                (
                    self.core_state.totals().run_total_bytes,
                    self.core_state.totals().run_completed_bytes,
                    self.core_state.totals().run_file_total,
                    self.core_state.totals().run_file_completed,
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
}

const fn percent(downloaded: u64, size: u64) -> u64 {
    crate::format::percent(downloaded, size)
}
