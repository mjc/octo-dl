#![allow(
    clippy::assigning_clones,
    clippy::debug_assert_with_mut_call,
    clippy::needless_pass_by_ref_mut,
    clippy::reserve_after_initialization,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::unnecessary_wraps
)]

use indexmap::IndexMap;
use ratatui::widgets::ListState;

use crate::core::{DownloadState, FileId};

use super::TuiRow;
use super::rows::{
    build_file_sort_key_for_lifecycle, cached_file_sort_key_matches, file_lifecycle_rank,
    file_status_rank, visible_rows_for,
};
use crate::tui::app::{ExpandedPackages, FileIdSet, FileUiMap, SortState, TransientRow};

pub(super) fn sync_visible_files(
    overlay_files: &mut IndexMap<FileId, TransientRow>,
    file_ui: &mut FileUiMap,
    file_list_state: &mut ListState,
    core_state: &DownloadState,
    expanded_packages: &ExpandedPackages,
    collapsed_packages: &rustc_hash::FxHashSet<crate::core::PackageId>,
    sort: &SortState,
    selected_row_identity: Option<TuiRow>,
) -> Vec<TuiRow> {
    let selected_row = file_list_state.selected().unwrap_or(0);
    let mut visible_ids = FileIdSet::with_capacity_and_hasher(
        core_state.files.len() + overlay_files.len(),
        rustc_hash::FxBuildHasher,
    );
    let mut remaining_files = core_state.files.values().peekable();
    for (package_order, package) in core_state.packages.values().enumerate() {
        while remaining_files
            .peek()
            .is_some_and(|file| file.package_id == package.id)
        {
            let file = remaining_files
                .next()
                .expect("peeked file should remain available");
            let status_rank = file_lifecycle_rank(&file.lifecycle);
            let reuse_cached_sort_key = file_ui
                .get(&file.id)
                .and_then(|ui| ui.sort_key.as_ref())
                .is_some_and(|sort_key| {
                    cached_file_sort_key_matches(
                        sort_key,
                        package_order,
                        "",
                        &file.path,
                        status_rank,
                    )
                });
            let state = file_ui.entry(file.id.clone()).or_default();
            if !reuse_cached_sort_key {
                state.sort_key = Some(build_file_sort_key_for_lifecycle(
                    &file.path,
                    &file.lifecycle,
                    package_order,
                    "",
                ));
            }
            state.package_id = Some(file.package_id);
            if !file.lifecycle.is_downloading() {
                state.speed = 0;
            }
            visible_ids.insert(file.id.clone());
        }
    }
    debug_assert!(
        remaining_files.next().is_none(),
        "visible sync expects files grouped in package order"
    );

    overlay_files.retain(|id, _| !core_state.files.contains_key(id));
    for (id, entry) in overlay_files.iter() {
        let source_url = entry.source_url().unwrap_or(id.as_str());
        let file = entry.file();
        let status_rank = file_status_rank(&file.status);
        let reuse_cached_sort_key = file_ui
            .get(id)
            .and_then(|ui| ui.sort_key.as_ref())
            .is_some_and(|sort_key| {
                cached_file_sort_key_matches(
                    sort_key,
                    usize::MAX,
                    source_url,
                    &file.name,
                    status_rank,
                )
            });
        let state = file_ui.entry(id.clone()).or_default();
        if !reuse_cached_sort_key {
            state.sort_key = Some(super::rows::build_file_sort_key(
                &file.name,
                &file.status,
                usize::MAX,
                source_url,
            ));
        }
        state.package_id = None;
        if !file.status.is_downloading() {
            state.speed = 0;
        }
        visible_ids.insert(id.clone());
    }

    file_ui.retain(|file_id, _| visible_ids.contains(file_id));
    let visible_rows = visible_rows_for(
        file_ui,
        core_state,
        overlay_files,
        expanded_packages,
        collapsed_packages,
        sort,
    );
    if let Some(selected_row_identity) = selected_row_identity {
        if let Some(display_row) = visible_rows
            .iter()
            .position(|row| *row == selected_row_identity)
        {
            file_list_state.select(Some(display_row));
            return visible_rows;
        }

        if let Some(display_row) = fallback_selection_row(&selected_row_identity, &visible_rows) {
            file_list_state.select(Some(display_row));
            return visible_rows;
        }
    }

    if visible_rows.is_empty() {
        file_list_state.select(None);
    } else {
        file_list_state.select(Some(selected_row.min(visible_rows.len().saturating_sub(1))));
    }
    visible_rows
}

fn fallback_selection_row(
    selected_row_identity: &TuiRow,
    visible_rows: &[TuiRow],
) -> Option<usize> {
    let TuiRow::File {
        package_id: Some(package_id),
        ..
    } = selected_row_identity
    else {
        return None;
    };

    visible_rows.iter().position(|row| match row {
        TuiRow::Package(id) => id == package_id,
        TuiRow::File { .. } => false,
    })
}
