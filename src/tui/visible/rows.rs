use indexmap::IndexMap;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::cmp::Ordering;

use crate::core::{DownloadState, FileId, FileLifecycle, FileState, PackageId, PackageStatus};

use super::TuiRow;
use crate::tui::app::{
    ExpandedPackages, FileEntry, FileStatus, FileUiMap, SortDirection, SortKey, SortState,
    TransientRow, VisibleFileRef,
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
    display_name: &'a str,
    files: Vec<&'a FileState>,
}

fn package_projections(core_state: &DownloadState) -> IndexMap<PackageId, PackageProjection<'_>> {
    let mut projections = core_state
        .packages
        .iter()
        .enumerate()
        .map(|(order, (package_id, package))| {
            (
                *package_id,
                PackageProjection {
                    order,
                    display_name: package.display_name.as_str(),
                    files: Vec::new(),
                },
            )
        })
        .collect::<IndexMap<_, _>>();

    for file in core_state.files.values() {
        if let Some(package) = projections.get_mut(&file.package_id) {
            package.files.push(file);
        }
    }

    projections
}

pub(super) const fn file_status_rank(status: &FileStatus) -> u8 {
    match status {
        FileStatus::Error(_) => 0,
        FileStatus::Downloading => 1,
        FileStatus::Queued => 2,
        FileStatus::Complete => 3,
    }
}

pub(super) const fn file_lifecycle_rank(lifecycle: &FileLifecycle) -> u8 {
    match lifecycle {
        FileLifecycle::Failed { .. } => 0,
        FileLifecycle::Downloading => 1,
        FileLifecycle::Planned | FileLifecycle::Queued => 2,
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
                value[start..index]
                    .chars()
                    .map(|segment| segment.to_ascii_lowercase())
                    .collect(),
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
    pub(super) package_order: usize,
    pub(super) package_display_name: String,
    pub(super) status_rank: u8,
    name: String,
    natural_name: NaturalSortKey,
}

pub(super) fn cached_file_sort_key_matches(
    cached: &CachedFileSortKey,
    package_order: usize,
    package_display_name: &str,
    name: &str,
    status_rank: u8,
) -> bool {
    cached.package_order == package_order
        && cached.package_display_name == package_display_name
        && cached.status_rank == status_rank
        && cached.name == name
}

pub fn build_file_sort_key(
    name: &str,
    status: &FileStatus,
    package_order: usize,
    package_display_name: &str,
) -> CachedFileSortKey {
    #[cfg(test)]
    BUILD_FILE_SORT_KEY_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    CachedFileSortKey {
        package_order,
        package_display_name: package_display_name.to_string(),
        status_rank: file_status_rank(status),
        name: name.to_string(),
        natural_name: NaturalSortKey::new(name),
    }
}

pub(super) fn build_file_sort_key_for_lifecycle(
    name: &str,
    lifecycle: &FileLifecycle,
    package_order: usize,
    package_display_name: &str,
) -> CachedFileSortKey {
    #[cfg(test)]
    BUILD_FILE_SORT_KEY_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    CachedFileSortKey {
        package_order,
        package_display_name: package_display_name.to_string(),
        status_rank: file_lifecycle_rank(lifecycle),
        name: name.to_string(),
        natural_name: NaturalSortKey::new(name),
    }
}

#[cfg(test)]
#[expect(
    clippy::large_enum_variant,
    reason = "This test-only projection borrows cached sort keys without heap allocation"
)]
enum FileSortProjection<'a> {
    Borrowed(&'a CachedFileSortKey),
    Owned(CachedFileSortKey),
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
) -> Vec<usize> {
    let sort_projections = files
        .iter()
        .map(|file| {
            file_ui
                .get(&file.id)
                .and_then(|state| state.sort_key.as_ref())
                .map_or_else(
                    || {
                        FileSortProjection::Owned(build_file_sort_key(
                            &file.name,
                            &file.status,
                            usize::MAX,
                            overlay_files
                                .get(&file.id)
                                .and_then(TransientRow::source_url)
                                .unwrap_or(file.id.as_str()),
                        ))
                    },
                    FileSortProjection::Borrowed,
                )
        })
        .collect::<Vec<_>>();
    let mut indices: Vec<_> = (0..files.len()).collect();
    indices.sort_unstable_by(|&left, &right| {
        let left_projection = sort_projections[left].key();
        let right_projection = sort_projections[right].key();
        (
            left_projection.package_order,
            left_projection.package_display_name.as_str(),
        )
            .cmp(&(
                right_projection.package_order,
                right_projection.package_display_name.as_str(),
            ))
            .then_with(|| {
                left_projection
                    .status_rank
                    .cmp(&right_projection.status_rank)
            })
            .then_with(|| {
                cmp_natural_sort_keys(
                    &left_projection.natural_name,
                    &right_projection.natural_name,
                )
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
pub(super) fn sorted_file_indices(
    files: &[FileEntry],
    core_state: &DownloadState,
    overlay_files: &IndexMap<FileId, TransientRow>,
) -> Vec<usize> {
    let file_ui = files
        .iter()
        .map(|file| {
            let (package_order, package_label) = core_state
                .files
                .get(&file.id)
                .and_then(|core_file| {
                    core_state
                        .packages
                        .get_index_of(&core_file.package_id)
                        .map(|order| (order, ""))
                })
                .unwrap_or_else(|| {
                    (
                        usize::MAX,
                        overlay_files
                            .get(&file.id)
                            .and_then(TransientRow::source_url)
                            .unwrap_or(file.id.as_str()),
                    )
                });
            (
                file.id.clone(),
                crate::tui::app::FileUiState {
                    speed: 0,
                    rate: crate::core::RateEstimator::default(),
                    sort_key: Some(build_file_sort_key(
                        &file.name,
                        &file.status,
                        package_order,
                        package_label,
                    )),
                    package_id: core_state
                        .files
                        .get(&file.id)
                        .map(|core_file| core_file.package_id),
                },
            )
        })
        .collect::<FxHashMap<_, _>>();
    sorted_file_indices_with_keys(files, &file_ui, overlay_files)
}

fn package_percent(package: &PackageProjection<'_>) -> u64 {
    let (downloaded, size) =
        package
            .files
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
    expanded_packages: &ExpandedPackages,
    collapsed_packages: &FxHashSet<PackageId>,
    core_state: &DownloadState,
    package_id: &PackageId,
) -> bool {
    if collapsed_packages.contains(package_id) {
        return false;
    }
    expanded_packages.contains(package_id)
        || core_state
            .packages
            .get(package_id)
            .is_some_and(|package| package.status().is_failed())
}

fn overlay_row_is_hidden_placeholder(file: &FileEntry, overlay: Option<&TransientRow>) -> bool {
    file.status == FileStatus::Queued
        && file.size == 0
        && overlay.is_some_and(|overlay| match overlay {
            TransientRow::UiError { .. } => true,
            TransientRow::PendingUrl { .. } | TransientRow::UrlError { .. } => false,
        })
}

fn package_has_visible_content(
    package_projections: &IndexMap<PackageId, PackageProjection<'_>>,
    package_id: &PackageId,
) -> bool {
    package_projections
        .get(package_id)
        .is_some_and(|package_projection| !package_projection.files.is_empty())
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
            !core_state.files.contains_key(*id)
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
    expanded_packages: &ExpandedPackages,
    collapsed_packages: &FxHashSet<PackageId>,
    sort: &SortState,
) -> Vec<TuiRow> {
    #[cfg(test)]
    VISIBLE_ROWS_FOR_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    let package_projections = package_projections(core_state);
    if core_state.packages.is_empty() {
        let visible_files = core_state.files.values().map(VisibleFileRef::Core).chain(
            overlay_files
                .iter()
                .filter(|(id, overlay)| {
                    !core_state.files.contains_key(*id)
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
    let package_percents = (sort.key == SortKey::Percent).then(|| {
        package_projections
            .iter()
            .map(|(package_id, package)| (*package_id, package_percent(package)))
            .collect::<FxHashMap<_, _>>()
    });

    let mut package_ids: Vec<_> = core_state.packages.keys().copied().collect();
    package_ids.sort_by(|left, right| {
        let left_projection = &package_projections[left];
        let right_projection = &package_projections[right];
        let left_package = &core_state.packages[left];
        let right_package = &core_state.packages[right];
        let ordering = match sort.key {
            SortKey::Queue => left_projection.order.cmp(&right_projection.order),
            SortKey::Status => package_status_rank(left_package.status())
                .cmp(&package_status_rank(right_package.status())),
            SortKey::Name => left_projection
                .display_name
                .cmp(right_projection.display_name),
            SortKey::Percent => package_percents
                .as_ref()
                .map_or(Ordering::Equal, |percents| {
                    percents.get(left).cmp(&percents.get(right))
                }),
        };

        let ordering = if sort.key == SortKey::Queue {
            ordering
        } else {
            ordering
                .then_with(|| {
                    left_projection
                        .display_name
                        .cmp(right_projection.display_name)
                })
                .then_with(|| left.cmp(right))
        };

        match sort.direction {
            SortDirection::Asc => ordering,
            SortDirection::Desc => ordering.reverse(),
        }
    });

    let mut rows = Vec::new();
    for package_id in package_ids {
        if !package_has_visible_content(&package_projections, &package_id) {
            continue;
        }
        rows.push(TuiRow::Package(package_id));
        // The earlier package_has_visible_content filter should already guarantee
        // children exist; keep this guard to stay resilient to future refactors.
        if package_is_auto_expanded_for(
            expanded_packages,
            collapsed_packages,
            core_state,
            &package_id,
        ) && package_has_visible_content(&package_projections, &package_id)
        {
            let Some(package) = package_projections.get(&package_id) else {
                continue;
            };
            let sorted_files = sort_file_entries(
                package.files.iter().copied().map(VisibleFileRef::Core),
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
                        sort_key: Some(build_file_sort_key(&file.name, &file.status, 0, "package")),
                        package_id: None,
                    },
                )
            })
            .collect::<FxHashMap<_, _>>();

        let indices = sorted_file_indices_with_keys(&files, &file_ui, &IndexMap::new());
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
            &ExpandedPackages::default(),
            &FxHashSet::default(),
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
            &ExpandedPackages::default(),
            &FxHashSet::default(),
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
        core.packages.insert(package_id, package);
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
            core.files.insert(core_file.id.clone(), core_file);
        }
        let file_ui = core
            .files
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
        let mut expanded = ExpandedPackages::default();
        expanded.insert(package_id);
        let rows = visible_rows_for(
            &file_ui,
            &core,
            &IndexMap::new(),
            &expanded,
            &FxHashSet::default(),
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
        core.packages.insert(
            package_id,
            crate::core::PackageState {
                id: package_id,
                key: crate::core::PackageKey::new("https://example.test/package".to_string()),
                display_name: "Package".to_string(),
                progress: crate::core::model::PackageProgressState::default(),
                error: None,
            },
        );
        for core_file in [
            core_file_for_test(package_id, "f10", "file-10.mkv", 100, FileLifecycle::Queued),
            core_file_for_test(package_id, "f2", "file-2.mkv", 100, FileLifecycle::Queued),
            core_file_for_test(package_id, "f02", "file-02.mkv", 100, FileLifecycle::Queued),
        ] {
            core.files.insert(core_file.id.clone(), core_file);
        }
        let file_ui = core
            .files
            .values()
            .map(|entry| {
                (
                    entry.id.clone(),
                    crate::tui::app::FileUiState {
                        package_id: Some(package_id),
                        sort_key: Some(build_file_sort_key_for_lifecycle(
                            &entry.path,
                            &entry.lifecycle,
                            0,
                            "Package",
                        )),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let mut expanded = ExpandedPackages::default();
        expanded.insert(package_id);
        let by_name = visible_rows_for(
            &file_ui,
            &core,
            &IndexMap::new(),
            &expanded,
            &FxHashSet::default(),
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
            &FxHashSet::default(),
            &SortState {
                key: SortKey::Queue,
                direction: SortDirection::Desc,
                active_field: crate::tui::app::SortField::Key(SortKey::Queue),
            },
        );
        assert_eq!(file_ids(&by_queue_desc), vec!["f02", "f2", "f10"]);
    }
}
