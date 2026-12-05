use indexmap::IndexMap;
use smallvec::SmallVec;
use std::cmp::Ordering;

use crate::core::{
    DownloadState, FileId, FileLifecycle, FileState, PackageId, PackageState, PackageStatus,
};

use super::TuiRow;
#[cfg(test)]
use crate::tui::app::FileEntry;
use crate::tui::app::{
    ExpansionOverride, FileStatus, FileUiMap, PackageExpansionOverrides, SortDirection, SortKey,
    SortState, TransientRow, VisibleFileRef,
};
use crate::tui::dashboard::{FilterCounts, FilterTab, ItemFilterFlags, contains_ignore_ascii_case};

#[derive(Clone, Copy)]
pub(super) struct VisibleFilter<'a> {
    pub(super) tab: FilterTab,
    pub(super) query: &'a str,
}

impl VisibleFilter<'_> {
    pub(super) const ALL: Self = VisibleFilter {
        tab: FilterTab::All,
        query: "",
    };

    const fn is_active(self) -> bool {
        match self.tab {
            FilterTab::All => !self.query.is_empty(),
            FilterTab::Active
            | FilterTab::Queued
            | FilterTab::Staged
            | FilterTab::Done
            | FilterTab::Failed => true,
        }
    }
}

#[cfg(test)]
use std::cell::Cell;

#[cfg(test)]
thread_local! {
    static VISIBLE_ROWS_FOR_CALLS: Cell<usize> = const { Cell::new(0) };
    static BUILD_FILE_SORT_KEY_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[cfg(test)]
pub fn reset_visible_rows_for_call_count() {
    VISIBLE_ROWS_FOR_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub fn visible_rows_for_call_count() -> usize {
    VISIBLE_ROWS_FOR_CALLS.with(Cell::get)
}

#[cfg(test)]
pub fn reset_build_file_sort_key_call_count() {
    BUILD_FILE_SORT_KEY_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
pub fn build_file_sort_key_call_count() -> usize {
    BUILD_FILE_SORT_KEY_CALLS.with(Cell::get)
}

struct PackageProjection<'a> {
    package: &'a PackageState,
    files: Vec<&'a FileState>,
    percent: u64,
}

fn package_projections(
    core_state: &DownloadState,
    compute_percent: bool,
) -> Vec<PackageProjection<'_>> {
    core_state
        .iter_packages_with_files()
        .into_iter()
        .filter_map(|(package, files)| {
            if files.is_empty() {
                return None;
            }
            let percent = if compute_percent {
                files_percent(&files)
            } else {
                0
            };
            Some(PackageProjection {
                package,
                files,
                percent,
            })
        })
        .collect()
}

const fn file_status_rank(status: &FileStatus) -> u8 {
    match status {
        FileStatus::Error(_) => 0,
        FileStatus::Downloading => 1,
        FileStatus::Queued => 2,
        FileStatus::Complete => 3,
    }
}

const fn file_lifecycle_rank(lifecycle: &FileLifecycle) -> u8 {
    match lifecycle {
        FileLifecycle::Failed { .. } => 0,
        FileLifecycle::Downloading => 1,
        FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Verifying(_) => 2,
        FileLifecycle::Staged => 3,
        FileLifecycle::Complete => 4,
    }
}

const fn visible_file_status_rank(file: VisibleFileRef<'_>) -> u8 {
    match file {
        VisibleFileRef::Core(file) => file_lifecycle_rank(&file.lifecycle),
        VisibleFileRef::Overlay(row) => file_status_rank(&row.file().status),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NaturalSortChunk {
    Text(String),
    Number { raw_len: usize, normalized: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NaturalSortKey(SmallVec<[NaturalSortChunk; 8]>);

impl NaturalSortKey {
    fn new(value: &str) -> Self {
        let mut chunks = SmallVec::new();
        let mut index = 0;
        while index < value.len() {
            let rest = &value[index..];
            let Some(ch) = rest.chars().next() else {
                break;
            };
            if ch.is_ascii_digit() {
                let raw = digit_run(value, index);
                let trimmed = raw.trim_start_matches('0');
                let normalized = if trimmed.is_empty() { "0" } else { trimmed };
                chunks.push(NaturalSortChunk::Number {
                    raw_len: raw.len(),
                    normalized: normalized.to_string(),
                });
                index += raw.len();
                continue;
            }

            let start = index;
            index += ch.len_utf8();
            while index < value.len() {
                let Some(next) = value[index..].chars().next() else {
                    break;
                };
                if next.is_ascii_digit() {
                    break;
                }
                index += next.len_utf8();
            }
            chunks.push(NaturalSortChunk::Text(
                value[start..index].to_ascii_lowercase(),
            ));
        }
        Self(chunks)
    }
}

fn cmp_natural_sort_keys(left: &NaturalSortKey, right: &NaturalSortKey) -> Ordering {
    for (left_chunk, right_chunk) in left.0.iter().zip(right.0.iter()) {
        let ordering = match (left_chunk, right_chunk) {
            (NaturalSortChunk::Text(left), NaturalSortChunk::Text(right)) => left.cmp(right),
            (
                NaturalSortChunk::Number {
                    normalized: left,
                    raw_len: left_raw_len,
                },
                NaturalSortChunk::Number {
                    normalized: right,
                    raw_len: right_raw_len,
                },
            ) => compare_digit_runs(left, *left_raw_len, right, *right_raw_len),
            (NaturalSortChunk::Text(left), NaturalSortChunk::Number { normalized, .. }) => {
                left.as_str().cmp(normalized.as_str())
            }
            (NaturalSortChunk::Number { normalized, .. }, NaturalSortChunk::Text(right)) => {
                normalized.as_str().cmp(right.as_str())
            }
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }

    left.0.len().cmp(&right.0.len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedFileSortKey {
    name: String,
    natural_name: NaturalSortKey,
}

pub(super) fn cached_file_sort_key_matches(cached: &CachedFileSortKey, name: &str) -> bool {
    cached.name == name
}

pub fn build_file_sort_key(name: &str) -> CachedFileSortKey {
    #[cfg(test)]
    BUILD_FILE_SORT_KEY_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    CachedFileSortKey {
        name: name.to_string(),
        natural_name: NaturalSortKey::new(name),
    }
}

fn file_percent(file: VisibleFileRef<'_>) -> u64 {
    let size = file.size();
    if size == 0 {
        0
    } else {
        file.downloaded()
            .min(size)
            .saturating_mul(100)
            .saturating_div(size)
    }
}

enum NaturalNameRef<'a> {
    Borrowed(&'a NaturalSortKey),
    Owned(Box<NaturalSortKey>),
}

impl NaturalNameRef<'_> {
    fn as_key(&self) -> &NaturalSortKey {
        match self {
            Self::Borrowed(key) => key,
            Self::Owned(key) => key,
        }
    }
}

struct SortableFileEntry<'a> {
    file: VisibleFileRef<'a>,
    natural_name: Option<NaturalNameRef<'a>>,
}

fn compare_sortable_entries(
    left: &SortableFileEntry<'_>,
    right: &SortableFileEntry<'_>,
    sort: &SortState,
) -> Ordering {
    let cmp_names = || {
        match (&left.natural_name, &right.natural_name) {
            (Some(left_key), Some(right_key)) => {
                cmp_natural_sort_keys(left_key.as_key(), right_key.as_key())
            }
            _ => cmp_natural_sort_keys(
                &NaturalSortKey::new(left.file.name()),
                &NaturalSortKey::new(right.file.name()),
            ),
        }
        .then_with(|| left.file.id().cmp(right.file.id()))
    };

    let ordering = match sort.key {
        SortKey::Queue => Ordering::Equal,
        SortKey::Status => {
            visible_file_status_rank(left.file).cmp(&visible_file_status_rank(right.file))
        }
        SortKey::Name => cmp_names(),
        SortKey::Percent => file_percent(left.file)
            .cmp(&file_percent(right.file))
            .then_with(cmp_names),
    };
    match sort.direction {
        SortDirection::Asc => ordering,
        SortDirection::Desc => ordering.reverse(),
    }
}

fn sort_file_entries<'a>(
    files: impl Iterator<Item = VisibleFileRef<'a>>,
    file_ui: &'a FileUiMap,
    sort: &SortState,
) -> Vec<VisibleFileRef<'a>> {
    if sort.key == SortKey::Queue {
        let mut entries: Vec<_> = files.collect();
        if sort.direction == SortDirection::Desc {
            entries.reverse();
        }
        return entries;
    }
    if sort.key == SortKey::Status {
        let mut entries: Vec<_> = files.collect();
        entries.sort_by(|left, right| {
            let ordering = visible_file_status_rank(*left).cmp(&visible_file_status_rank(*right));
            match sort.direction {
                SortDirection::Asc => ordering,
                SortDirection::Desc => ordering.reverse(),
            }
        });
        return entries;
    }
    let mut entries = files
        .map(|file| {
            let natural_name = Some(
                file_ui
                    .get(file.id())
                    .and_then(|ui| ui.sort_key.as_ref())
                    .map_or_else(
                        || NaturalNameRef::Owned(Box::new(NaturalSortKey::new(file.name()))),
                        |cached| NaturalNameRef::Borrowed(&cached.natural_name),
                    ),
            );
            SortableFileEntry { file, natural_name }
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| compare_sortable_entries(left, right, sort));
    entries.into_iter().map(|entry| entry.file).collect()
}

fn files_percent(files: &[&FileState]) -> u64 {
    let (downloaded, size) = files
        .iter()
        .fold((0_u64, 0_u64), |(downloaded, size), file| {
            let visible = VisibleFileRef::Core(file);
            (
                downloaded.saturating_add(visible.downloaded().min(file.size)),
                size.saturating_add(file.size),
            )
        });
    if size == 0 {
        0
    } else {
        downloaded.saturating_mul(100).saturating_div(size).min(100)
    }
}

const fn package_status_rank(status: PackageStatus) -> u8 {
    match status {
        PackageStatus::Downloading => 0,
        PackageStatus::Failed => 1,
        PackageStatus::Queued | PackageStatus::Pending | PackageStatus::Staged => 2,
        PackageStatus::Partial => 3,
        PackageStatus::Complete => 4,
    }
}

pub fn is_package_expanded(
    expansion_overrides: &PackageExpansionOverrides,
    package_id: &PackageId,
    is_failed: bool,
) -> bool {
    match expansion_overrides.get(package_id) {
        Some(ExpansionOverride::Expanded) => true,
        Some(ExpansionOverride::Collapsed) => false,
        None => is_failed,
    }
}

fn overlay_row_is_hidden_placeholder(overlay: &TransientRow) -> bool {
    let TransientRow::UiError { file } = overlay else {
        return false;
    };
    file.status == FileStatus::Queued && file.size == 0
}

fn visible_overlay_files<'a>(
    core_state: &'a DownloadState,
    overlay_files: &'a IndexMap<FileId, TransientRow>,
) -> impl Iterator<Item = VisibleFileRef<'a>> {
    overlay_files
        .iter()
        .filter(|(id, overlay)| {
            !core_state.files().contains_key(*id) && !overlay_row_is_hidden_placeholder(overlay)
        })
        .map(|(_, overlay)| VisibleFileRef::Overlay(overlay))
}

const fn core_file_filter_flags(file: &FileState) -> ItemFilterFlags {
    ItemFilterFlags::for_file(
        file.lifecycle.is_downloading() || file.lifecycle.is_verifying(),
        file.lifecycle.is_complete(),
        file.lifecycle.is_failed(),
        file.lifecycle.is_staged(),
    )
}

const fn visible_file_filter_flags(file: VisibleFileRef<'_>) -> ItemFilterFlags {
    match file {
        VisibleFileRef::Core(core_file) => core_file_filter_flags(core_file),
        VisibleFileRef::Overlay(overlay) => {
            let status = &overlay.file().status;
            ItemFilterFlags::for_file(
                status.is_downloading(),
                match status {
                    FileStatus::Complete => true,
                    FileStatus::Queued | FileStatus::Downloading | FileStatus::Error(_) => false,
                },
                status.is_error(),
                false,
            )
        }
    }
}

fn package_filter_flags(package: &PackageState, files: &[&FileState]) -> ItemFilterFlags {
    let present_files = files.len();
    let completed_files = files.iter().filter(|f| f.lifecycle.is_complete()).count();
    let active = files
        .iter()
        .any(|f| f.lifecycle.is_downloading() || f.lifecycle.is_verifying())
        || package.status().is_downloading();
    let any_file_failed = files.iter().any(|f| f.lifecycle.is_failed());
    ItemFilterFlags::for_package(
        package.status(),
        active,
        present_files,
        completed_files,
        any_file_failed,
    )
}

pub(super) fn filter_counts_for(
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
) -> FilterCounts {
    let mut counts = FilterCounts::default();
    if core_state.packages().is_empty() {
        for file in core_state.files().values() {
            counts.record(core_file_filter_flags(file));
        }
    } else {
        let mut files_by_package: IndexMap<PackageId, Vec<&FileState>> = IndexMap::new();
        for file in core_state.files().values() {
            files_by_package
                .entry(file.package_id)
                .or_default()
                .push(file);
        }
        for package in core_state.packages().values() {
            let files = files_by_package
                .get(&package.id)
                .map_or(&[][..], Vec::as_slice);
            counts.record(package_filter_flags(package, files));
        }
    }
    for overlay in visible_overlay_files(core_state, overlay_files) {
        counts.record(visible_file_filter_flags(overlay));
    }
    counts
}

fn file_matches_standalone_filter(file: VisibleFileRef<'_>, filter: VisibleFilter<'_>) -> bool {
    visible_file_filter_flags(file).matches_tab(filter.tab)
        && contains_ignore_ascii_case(file.name(), filter.query)
}

fn sort_package_projections(packages: &mut [PackageProjection<'_>], sort: &SortState) {
    if sort.key == SortKey::Queue {
        if sort.direction == SortDirection::Desc {
            packages.reverse();
        }
        return;
    }
    packages.sort_by(|left, right| {
        let ordering = match sort.key {
            SortKey::Queue => Ordering::Equal,
            SortKey::Status => package_status_rank(left.package.status())
                .cmp(&package_status_rank(right.package.status())),
            SortKey::Name => left.package.display_name.cmp(&right.package.display_name),
            SortKey::Percent => left.percent.cmp(&right.percent),
        }
        .then_with(|| left.package.display_name.cmp(&right.package.display_name))
        .then_with(|| left.package.id.cmp(&right.package.id));

        match sort.direction {
            SortDirection::Asc => ordering,
            SortDirection::Desc => ordering.reverse(),
        }
    });
}

fn append_filtered_package_rows(
    rows: &mut Vec<TuiRow>,
    projection: &PackageProjection<'_>,
    file_ui: &FileUiMap,
    expansion_overrides: &PackageExpansionOverrides,
    sort: &SortState,
    filter: VisibleFilter<'_>,
) {
    let package_id = projection.package.id;
    let pkg_flags = package_filter_flags(projection.package, &projection.files);
    let pkg_name_matches =
        contains_ignore_ascii_case(&projection.package.display_name, filter.query);
    let pkg_tab_matches = pkg_flags.matches_tab(filter.tab);
    let matching_file = |file: &&FileState| {
        let file_tab_matches = core_file_filter_flags(file).matches_tab(filter.tab);
        let file_query_matches =
            pkg_name_matches || contains_ignore_ascii_case(&file.path, filter.query);
        (pkg_tab_matches || file_tab_matches) && file_query_matches
    };
    if filter.is_active() {
        let package_matches = if filter.query.is_empty() {
            pkg_tab_matches
        } else {
            (pkg_tab_matches && pkg_name_matches) || projection.files.iter().any(matching_file)
        };
        if !package_matches {
            return;
        }
    }
    rows.push(TuiRow::Package(package_id));
    if !is_package_expanded(
        expansion_overrides,
        &package_id,
        projection.package.status().is_failed(),
    ) {
        return;
    }

    let any_child_matches_tab = projection
        .files
        .iter()
        .any(|candidate| core_file_filter_flags(candidate).matches_tab(filter.tab));
    let filtered_files = projection
        .files
        .iter()
        .copied()
        .filter(|file| {
            if !filter.is_active() {
                return true;
            }
            let file_tab_matches = core_file_filter_flags(file).matches_tab(filter.tab);
            if filter.query.is_empty() {
                file_tab_matches || (pkg_tab_matches && !any_child_matches_tab)
            } else {
                (pkg_tab_matches || file_tab_matches)
                    && (pkg_name_matches || contains_ignore_ascii_case(&file.path, filter.query))
            }
        })
        .map(VisibleFileRef::Core);
    let sorted_files = sort_file_entries(filtered_files, file_ui, sort);
    rows.extend(sorted_files.into_iter().map(|file| TuiRow::File {
        package_id: Some(package_id),
        file_id: file.id().clone(),
    }));
}

pub(super) fn visible_rows_for(
    file_ui: &FileUiMap,
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
    expansion_overrides: &PackageExpansionOverrides,
    sort: &SortState,
    filter: VisibleFilter<'_>,
) -> Vec<TuiRow> {
    #[cfg(test)]
    VISIBLE_ROWS_FOR_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    let query = filter.query.trim();
    let filter = VisibleFilter {
        tab: filter.tab,
        query,
    };
    if core_state.packages().is_empty() {
        let visible_files = core_state
            .files()
            .values()
            .map(VisibleFileRef::Core)
            .chain(visible_overlay_files(core_state, overlay_files))
            .filter(|file| !filter.is_active() || file_matches_standalone_filter(*file, filter));
        return sort_file_entries(visible_files, file_ui, sort)
            .into_iter()
            .map(|file| TuiRow::File {
                package_id: None,
                file_id: file.id().clone(),
            })
            .collect();
    }

    let mut packages = package_projections(core_state, sort.key == SortKey::Percent);
    sort_package_projections(&mut packages, sort);

    let mut rows = Vec::with_capacity(packages.len());
    for projection in &packages {
        append_filtered_package_rows(
            &mut rows,
            projection,
            file_ui,
            expansion_overrides,
            sort,
            filter,
        );
    }

    rows.extend(
        sort_file_entries(
            visible_overlay_files(core_state, overlay_files).filter(|file| {
                !filter.is_active() || file_matches_standalone_filter(*file, filter)
            }),
            file_ui,
            sort,
        )
        .into_iter()
        .map(|file| TuiRow::File {
            package_id: None,
            file_id: file.id().clone(),
        }),
    );
    rows
}

#[cfg(test)]
fn natural_cmp(left: &str, right: &str) -> Ordering {
    cmp_natural_sort_keys(&NaturalSortKey::new(left), &NaturalSortKey::new(right))
}

fn digit_run(value: &str, start: usize) -> &str {
    let mut end = start;
    for ch in value[start..].chars() {
        if !ch.is_ascii_digit() {
            break;
        }
        end += ch.len_utf8();
    }
    &value[start..end]
}

fn compare_digit_runs(
    left_normalized: &str,
    left_len: usize,
    right_normalized: &str,
    right_len: usize,
) -> Ordering {
    left_normalized
        .len()
        .cmp(&right_normalized.len())
        .then_with(|| left_normalized.cmp(right_normalized))
        .then_with(|| left_len.cmp(&right_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::PackageId;
    use indexmap::IndexMap;

    #[test]
    fn natural_cmp_orders_digit_runs_without_lexical_surprises() {
        assert_eq!(natural_cmp("file-2.mkv", "file-10.mkv"), Ordering::Less);
        assert_eq!(natural_cmp("file-02.mkv", "file-2.mkv"), Ordering::Greater);
        assert_eq!(natural_cmp("File-2.mkv", "file-2.mkv"), Ordering::Equal);
    }

    #[test]
    fn natural_cmp_handles_text_digit_boundaries() {
        assert_eq!(natural_cmp("a2", "aa"), Ordering::Less);
        assert_eq!(natural_cmp("002", "0a"), Ordering::Greater);
        assert_eq!(natural_cmp("z9", "z10"), Ordering::Less);
    }

    fn file(id: &str, name: &str, size: u64, downloaded: u64, status: FileStatus) -> FileEntry {
        FileEntry {
            id: id.into(),
            name: name.to_string(),
            size,
            downloaded,
            status,
        }
    }

    fn file_ids(rows: &[TuiRow]) -> Vec<&str> {
        rows.iter()
            .filter_map(|row| match row {
                TuiRow::File { file_id, .. } => Some(file_id.as_str()),
                TuiRow::Package(_) => None,
            })
            .collect()
    }

    fn core_file_for_test(
        package_id: PackageId,
        id: &str,
        name: &str,
        size: u64,
        lifecycle: FileLifecycle,
    ) -> FileState {
        let visible_completed_bytes = if lifecycle.is_complete() { size } else { 0 };
        FileState {
            id: id.into(),
            package_id,
            source_url: "https://example.test/package".to_string(),
            path: name.to_string(),
            size,
            lifecycle,
            progress: crate::core::FileProgressState {
                visible_completed_bytes,
                ..Default::default()
            },
            accounting: crate::core::FileAccounting::CurrentRun,
        }
    }

    #[test]
    fn ungrouped_files_honor_name_and_direction_sorting() {
        let core = DownloadState::default();
        let file_ui = FileUiMap::default();
        let mut overlays = IndexMap::new();
        for entry in [
            file("z", "z-complete", 100, 100, FileStatus::Complete),
            file("a", "a-queued", 100, 0, FileStatus::Queued),
        ] {
            overlays.insert(
                entry.id.clone(),
                TransientRow::PendingUrl {
                    source_url: entry.id.to_string(),
                    file: entry,
                },
            );
        }

        let ascending = visible_rows_for(
            &file_ui,
            &core,
            &overlays,
            &PackageExpansionOverrides::default(),
            &SortState {
                key: SortKey::Name,
                direction: SortDirection::Asc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
            VisibleFilter::ALL,
        );
        let descending = visible_rows_for(
            &file_ui,
            &core,
            &overlays,
            &PackageExpansionOverrides::default(),
            &SortState {
                key: SortKey::Name,
                direction: SortDirection::Desc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
            VisibleFilter::ALL,
        );

        assert_eq!(file_ids(&ascending), vec!["a", "z"]);
        assert_eq!(file_ids(&descending), vec!["z", "a"]);
    }

    #[test]
    fn expanded_children_honor_name_sorting_instead_of_fixed_status_order() {
        let package_id = crate::test_support::package_id("pkg", "https://example.test/package");
        let mut core = DownloadState::default();
        let package = crate::core::PackageState {
            id: package_id,
            key: crate::core::PackageKey::new("https://example.test/package".to_string()),
            display_name: "Package".to_string(),
            progress: crate::core::model::PackageProgressState::default(),
            error: None,
            priority: crate::core::PackagePriority::Normal,
        };
        core.insert_package_for_test(package);
        for core_file in [
            core_file_for_test(
                package_id,
                "complete",
                "a-complete",
                100,
                FileLifecycle::Complete,
            ),
            core_file_for_test(package_id, "queued", "z-queued", 100, FileLifecycle::Queued),
        ] {
            core.insert_file_for_test(core_file);
        }
        let file_ui = core
            .files()
            .keys()
            .map(|id| (id.clone(), crate::tui::app::FileUiState::default()))
            .collect();
        let mut expanded = PackageExpansionOverrides::default();
        expanded.insert(package_id, ExpansionOverride::Expanded);
        let rows = visible_rows_for(
            &file_ui,
            &core,
            &IndexMap::new(),
            &expanded,
            &SortState {
                key: SortKey::Name,
                direction: SortDirection::Asc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
            VisibleFilter::ALL,
        );

        assert_eq!(file_ids(&rows), vec!["complete", "queued"]);
    }

    #[test]
    fn visible_rows_for_uses_cached_file_sort_keys_during_name_sorting() {
        let package_id = crate::test_support::package_id("pkg", "https://example.test/package");
        let mut core = DownloadState::default();
        core.insert_package_for_test(crate::core::PackageState {
            id: package_id,
            key: crate::core::PackageKey::new("https://example.test/package".to_string()),
            display_name: "Package".to_string(),
            progress: crate::core::model::PackageProgressState::default(),
            error: None,
            priority: crate::core::PackagePriority::Normal,
        });
        for core_file in [
            core_file_for_test(package_id, "f10", "file-10.mkv", 100, FileLifecycle::Queued),
            core_file_for_test(package_id, "f2", "file-2.mkv", 100, FileLifecycle::Queued),
            core_file_for_test(package_id, "f02", "file-02.mkv", 100, FileLifecycle::Queued),
        ] {
            core.insert_file_for_test(core_file);
        }
        let file_ui = core
            .files()
            .values()
            .map(|entry| {
                (
                    entry.id.clone(),
                    crate::tui::app::FileUiState {
                        sort_key: Some(build_file_sort_key(&entry.path)),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut expanded = PackageExpansionOverrides::default();
        expanded.insert(package_id, ExpansionOverride::Expanded);
        let by_name = visible_rows_for(
            &file_ui,
            &core,
            &IndexMap::new(),
            &expanded,
            &SortState {
                key: SortKey::Name,
                direction: SortDirection::Asc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
            VisibleFilter::ALL,
        );
        assert_eq!(file_ids(&by_name), vec!["f2", "f02", "f10"]);

        let by_queue_desc = visible_rows_for(
            &file_ui,
            &core,
            &IndexMap::new(),
            &expanded,
            &SortState {
                key: SortKey::Queue,
                direction: SortDirection::Desc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
            VisibleFilter::ALL,
        );
        assert_eq!(file_ids(&by_queue_desc), vec!["f02", "f2", "f10"]);
    }

    #[test]
    fn visible_rows_filter_tabs_and_query_narrow_packages_and_children() {
        let active_pkg = crate::test_support::package_id("act", "https://example.test/act");
        let done_pkg = crate::test_support::package_id("done", "https://example.test/done");
        let mut core = DownloadState::default();
        for (id, name, path, lifecycle) in [
            (
                active_pkg,
                "Ubuntu ISO",
                "ubuntu-24.04.iso",
                FileLifecycle::Downloading,
            ),
            (
                done_pkg,
                "Debian ISO",
                "debian-12.iso",
                FileLifecycle::Complete,
            ),
        ] {
            core.insert_package_for_test(crate::core::PackageState {
                id,
                key: crate::core::PackageKey::new(format!("https://example.test/{name}")),
                display_name: name.to_string(),
                progress: crate::core::model::PackageProgressState::default(),
                error: None,
                priority: crate::core::PackagePriority::Normal,
            });
            core.insert_file_for_test(core_file_for_test(id, name, path, 100, lifecycle));
        }
        core.insert_file_for_test(core_file_for_test(
            active_pkg,
            "checksum",
            "SHA256SUMS",
            10,
            FileLifecycle::Queued,
        ));
        let counts = filter_counts_for(&core, &IndexMap::new());
        assert_eq!(counts.all, 2);
        assert_eq!(counts.active, 1);
        assert_eq!(counts.done, 1);

        let mut expanded = PackageExpansionOverrides::default();
        expanded.insert(active_pkg, ExpansionOverride::Expanded);
        expanded.insert(done_pkg, ExpansionOverride::Expanded);

        let active_rows = visible_rows_for(
            &FileUiMap::default(),
            &core,
            &IndexMap::new(),
            &expanded,
            &SortState::new(),
            VisibleFilter {
                tab: FilterTab::Active,
                query: "24.04",
            },
        );
        assert_eq!(
            active_rows,
            vec![
                TuiRow::Package(active_pkg),
                TuiRow::File {
                    package_id: Some(active_pkg),
                    file_id: "Ubuntu ISO".into(),
                }
            ]
        );
    }
}
