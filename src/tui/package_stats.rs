use super::app::App;
use crate::core::{FileState, PackageId, PackageStatus};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CommonFolder<'a> {
    #[default]
    Unset,
    Single(&'a str),
    Multiple,
}

#[derive(Clone, Copy)]
pub(super) struct PackageDisplayStats<'a> {
    pub(super) source_url: &'a str,
    pub(super) present_files: usize,
    pub(super) completed_files: usize,
    pub(super) downloaded_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) speed: u64,
    pub(super) downloading: bool,
    pub(super) verifying: bool,
    pub(super) common_folder: CommonFolder<'a>,
}

impl<'a> PackageDisplayStats<'a> {
    pub(super) const fn empty() -> Self {
        Self {
            source_url: "",
            present_files: 0,
            completed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            speed: 0,
            downloading: false,
            verifying: false,
            common_folder: CommonFolder::Unset,
        }
    }

    #[cfg(test)]
    pub(super) fn new(app: &'a App, package_id: PackageId) -> Self {
        Self::from_files(app, app.core_state.package_files(&package_id))
    }

    pub(super) fn collect_for_packages(
        app: &'a App,
        package_ids: impl IntoIterator<Item = PackageId>,
    ) -> rustc_hash::FxHashMap<PackageId, Self> {
        let mut stats_by_package = rustc_hash::FxHashMap::<PackageId, Self>::default();
        for package_id in package_ids {
            stats_by_package
                .entry(package_id)
                .or_insert_with(Self::empty);
        }
        if !stats_by_package.is_empty() {
            for file in app.core_state.files().values() {
                if let Some(stats) = stats_by_package.get_mut(&file.package_id) {
                    stats.record_file(app, file);
                }
            }
        }
        stats_by_package
    }

    pub(super) fn from_files(app: &'a App, files: impl IntoIterator<Item = &'a FileState>) -> Self {
        #[cfg(test)]
        super::dashboard::record_package_stats_call();

        let mut stats = Self::empty();
        for file in files {
            stats.record_file(app, file);
        }
        stats
    }

    pub(super) fn record_file(&mut self, app: &'a App, file: &'a FileState) {
        if self.source_url.is_empty() {
            self.source_url = &file.source_url;
        }
        self.downloading |= file.lifecycle.is_downloading();
        self.verifying |= app.verification_is_inflight(&file.id);

        if let Some(folder) = file.path.split('/').next().filter(|part| !part.is_empty()) {
            self.common_folder = match self.common_folder {
                CommonFolder::Unset => CommonFolder::Single(folder),
                CommonFolder::Single(existing) if existing == folder => {
                    CommonFolder::Single(existing)
                }
                CommonFolder::Single(_) | CommonFolder::Multiple => CommonFolder::Multiple,
            };
        }

        let complete = file.lifecycle.is_complete();
        let visible = if complete {
            file.size
        } else {
            crate::core::visible_completed_bytes_for_display(file)
        };
        if file.lifecycle.is_downloading() {
            self.speed = self.speed.saturating_add(app.file_speed(&file.id));
        }
        self.present_files += 1;
        self.completed_files += usize::from(complete);
        self.downloaded_bytes = self.downloaded_bytes.saturating_add(visible);
        self.total_bytes = self.total_bytes.saturating_add(file.size);
    }

    pub(super) const fn active(&self) -> bool {
        self.downloading || self.verifying
    }

    pub(super) const fn activity_label(&self, status: PackageStatus) -> &'static str {
        if self.verifying {
            "verify"
        } else if self.downloading || status.is_downloading() {
            "active"
        } else {
            ""
        }
    }

    pub(super) const fn folder_label(&self) -> Option<&'a str> {
        match self.common_folder {
            CommonFolder::Single(label) => Some(label),
            CommonFolder::Unset | CommonFolder::Multiple => None,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_package_stats_starts_empty() {
        let stats = super::PackageDisplayStats::empty();

        assert_eq!(stats.present_files, 0);
    }
}
