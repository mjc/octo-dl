use indexmap::IndexMap;
#[cfg(test)]
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::cmp::Ordering;

use crate::core::{DownloadState, FileId, FileLifecycle, FileState, PackageState, PackageStatus};

use super::TuiRow;
use crate::tui::app::{
    ExpansionOverride, FileEntry, FileStatus, FileUiMap, PackageExpansionOverrides, SortDirection,
    SortKey, SortState, TransientRow, VisibleFileRef,
};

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
    order: usize,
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
        .enumerate()
        .filter_map(|(order, (package, files))| {
            if files.is_empty() {
                return None;
            }
            let percent = if compute_percent {
                files_percent(&files)
            } else {
                0
            };
            Some(PackageProjection {
                order,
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
        FileLifecycle::Planned | FileLifecycle::Queued | FileLifecycle::Verifying { .. } => 2,
        FileLifecycle::Complete => 3,
    }
}

const fn visible_file_status_rank(file: VisibleFileRef<'_>) -> u8 {
    match file {
        VisibleFileRef::Core(file) => file_lifecycle_rank(&file.lifecycle),
        VisibleFileRef::Overlay(file) => file_status_rank(&file.status),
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

#[cfg(test)]
enum FileSortProjection<'a> {
    Borrowed(&'a CachedFileSortKey),
    Owned(Box<CachedFileSortKey>),
}

#[cfg(test)]
impl FileSortProjection<'_> {
    fn key(&self) -> &CachedFileSortKey {
        match self {
            Self::Borrowed(key) => key,
            Self::Owned(key) => key,
        }
    }
}

#[cfg(test)]
fn sorted_file_indices_with_keys(
    files: &[FileEntry],
    file_ui: &FileUiMap,
    overlay_files: &IndexMap<FileId, TransientRow>,
    core_state: Option<&DownloadState>,
) -> Vec<usize> {
    let sort_projections = files
        .iter()
        .map(|file| {
            let (package_order, package_label) = core_state
                .and_then(|core| {
                    core.files().get(&file.id).and_then(|core_file| {
                        core.packages()
                            .get_index_of(&core_file.package_id)
                            .map(|order| (order, ""))
                    })
                })
                .unwrap_or_else(|| {
                    (
                        usize::MAX,
                        overlay_files
                            .get(&file.id)
                            .and_then(TransientRow::source_url)
                            .unwrap_or_else(|| core_state.map_or("", |_| file.id.as_str())),
                    )
                });
            let key = file_ui
                .get(&file.id)
                .and_then(|state| state.sort_key.as_ref())
                .map_or_else(
                    || FileSortProjection::Owned(Box::new(build_file_sort_key(&file.name))),
                    FileSortProjection::Borrowed,
                );
            (
                package_order,
                package_label,
                file_status_rank(&file.status),
                key,
            )
        })
        .collect::<Vec<_>>();
    let mut indices: Vec<_> = (0..files.len()).collect();
    indices.sort_unstable_by(|&left, &right| {
        let (left_order, left_pkg, left_rank, left_key) = &sort_projections[left];
        let (right_order, right_pkg, right_rank, right_key) = &sort_projections[right];
        (left_order, left_pkg)
            .cmp(&(right_order, right_pkg))
            .then_with(|| left_rank.cmp(right_rank))
            .then_with(|| {
                cmp_natural_sort_keys(&left_key.key().natural_name, &right_key.key().natural_name)
            })
            .then_with(|| files[left].id.cmp(&files[right].id))
    });
    indices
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
    queue_index: usize,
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
        SortKey::Queue => left.queue_index.cmp(&right.queue_index),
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
    let needs_natural_name = sort.key == SortKey::Name || sort.key == SortKey::Percent;
    let mut entries = files
        .enumerate()
        .map(|(queue_index, file)| {
            let natural_name = needs_natural_name.then(|| {
                file_ui
                    .get(file.id())
                    .and_then(|ui| ui.sort_key.as_ref())
                    .map_or_else(
                        || NaturalNameRef::Owned(Box::new(NaturalSortKey::new(file.name()))),
                        |cached| NaturalNameRef::Borrowed(&cached.natural_name),
                    )
            });
            SortableFileEntry {
                queue_index,
                file,
                natural_name,
            }
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| compare_sortable_entries(left, right, sort));
    entries.into_iter().map(|entry| entry.file).collect()
}

#[cfg(test)]
pub(in crate::tui) fn sorted_file_indices(
    files: &[FileEntry],
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
) -> Vec<usize> {
    let file_ui = files
        .iter()
        .map(|file| {
            (
                file.id.clone(),
                crate::tui::app::FileUiState {
                    speed: 0,
                    rate: crate::core::RateEstimator::default(),
                    sort_key: Some(build_file_sort_key(&file.name)),
                    package_id: core_state
                        .files()
                        .get(&file.id)
                        .map(|core_file| core_file.package_id),
                },
            )
        })
        .collect::<FxHashMap<_, _>>();
    sorted_file_indices_with_keys(files, &file_ui, overlay_files, Some(core_state))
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
        PackageStatus::Queued | PackageStatus::Pending => 2,
        PackageStatus::Partial => 3,
        PackageStatus::Complete => 4,
    }
}

fn package_is_auto_expanded_for(
    expansion_overrides: &PackageExpansionOverrides,
    package: &PackageState,
) -> bool {
    match expansion_overrides.get(&package.id) {
        Some(ExpansionOverride::Expanded) => true,
        Some(ExpansionOverride::Collapsed) => false,
        None => package.status().is_failed(),
    }
}

fn overlay_row_is_hidden_placeholder(file: &FileEntry, overlay: Option<&TransientRow>) -> bool {
    file.status == FileStatus::Queued
        && file.size == 0
        && overlay.is_some_and(|overlay| match overlay {
            TransientRow::UiError { .. } => true,
            TransientRow::PendingUrl { .. } | TransientRow::UrlError { .. } => false,
        })
}

fn visible_overlay_rows(
    file_ui: &FileUiMap,
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
    sort: &SortState,
) -> Vec<TuiRow> {
    let visible_files = overlay_files
        .iter()
        .filter(|(id, overlay)| {
            !core_state.files().contains_key(*id)
                && !overlay_row_is_hidden_placeholder(overlay.file(), Some(overlay))
        })
        .map(|(_, overlay)| VisibleFileRef::Overlay(overlay.file()));
    sort_file_entries(visible_files, file_ui, sort)
        .into_iter()
        .map(|file| TuiRow::File {
            package_id: None,
            file_id: file.id().clone(),
        })
        .collect()
}

pub(super) fn visible_rows_for(
    file_ui: &FileUiMap,
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
    expansion_overrides: &PackageExpansionOverrides,
    sort: &SortState,
) -> Vec<TuiRow> {
    #[cfg(test)]
    VISIBLE_ROWS_FOR_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    if core_state.packages().is_empty() {
        let visible_files = core_state.files().values().map(VisibleFileRef::Core).chain(
            overlay_files
                .iter()
                .filter(|(id, overlay)| {
                    !core_state.files().contains_key(*id)
                        && !overlay_row_is_hidden_placeholder(overlay.file(), Some(overlay))
                })
                .map(|(_, overlay)| VisibleFileRef::Overlay(overlay.file())),
        );
        return sort_file_entries(visible_files, file_ui, sort)
            .into_iter()
            .map(|file| TuiRow::File {
                package_id: None,
                file_id: file.id().clone(),
            })
            .collect();
    }

    let mut packages = package_projections(core_state, sort.key == SortKey::Percent);
    if sort.key == SortKey::Queue {
        if sort.direction == SortDirection::Desc {
            packages.reverse();
        }
    } else {
        packages.sort_by(|left, right| {
            let ordering = match sort.key {
                SortKey::Queue => left.order.cmp(&right.order),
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

    let mut rows = Vec::with_capacity(packages.len());
    for projection in packages {
        let package_id = projection.package.id;
        rows.push(TuiRow::Package(package_id));
        if package_is_auto_expanded_for(expansion_overrides, projection.package) {
            let sorted_files = sort_file_entries(
                projection.files.iter().copied().map(VisibleFileRef::Core),
                file_ui,
                sort,
            );
            rows.extend(sorted_files.into_iter().map(|file| TuiRow::File {
                package_id: Some(package_id),
                file_id: file.id().clone(),
            }));
        }
    }

    rows.extend(visible_overlay_rows(
        file_ui,
        core_state,
        overlay_files,
        sort,
    ));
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

    #[test]
    fn sorted_file_indices_keep_natural_name_order_with_cached_keys() {
        let files = vec![
            FileEntry {
                id: "file-10.mkv".into(),
                name: "file-10.mkv".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Queued,
            },
            FileEntry {
                id: "file-2.mkv".into(),
                name: "file-2.mkv".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Queued,
            },
            FileEntry {
                id: "file-02.mkv".into(),
                name: "file-02.mkv".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Queued,
            },
        ];
        let file_ui = files
            .iter()
            .map(|file| {
                (
                    file.id.clone(),
                    crate::tui::app::FileUiState {
                        speed: 0,
                        rate: crate::core::RateEstimator::default(),
                        sort_key: Some(build_file_sort_key(&file.name)),
                        package_id: None,
                    },
                )
            })
            .collect::<FxHashMap<_, _>>();

        let indices = sorted_file_indices_with_keys(&files, &file_ui, &IndexMap::new(), None);
        let ordered = indices
            .into_iter()
            .map(|index| files[index].name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(ordered, vec!["file-2.mkv", "file-02.mkv", "file-10.mkv"]);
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
            .map(|id| {
                (
                    id.clone(),
                    crate::tui::app::FileUiState {
                        package_id: Some(package_id),
                        ..Default::default()
                    },
                )
            })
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
                        package_id: Some(package_id),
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
        );
        assert_eq!(file_ids(&by_queue_desc), vec!["f02", "f2", "f10"]);
    }
}
