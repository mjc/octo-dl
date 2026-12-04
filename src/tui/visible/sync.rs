use indexmap::IndexMap;
use ratatui::widgets::ListState;

use crate::core::{DownloadState, FileId};

use super::TuiRow;
use super::rows::{build_file_sort_key, cached_file_sort_key_matches, visible_rows_for};
use crate::tui::app::{FileIdSet, FileUiMap, PackageExpansionOverrides, SortState, TransientRow};

pub(super) fn sync_visible_files(
    overlay_files: &mut IndexMap<FileId, TransientRow>,
    file_ui: &mut FileUiMap,
    file_list_state: &mut ListState,
    core_state: &DownloadState,
    expansion_overrides: &PackageExpansionOverrides,
    sort: &SortState,
    selected_row_identity: Option<TuiRow>,
) -> Vec<TuiRow> {
    let selected_row = file_list_state.selected().unwrap_or(0);
    let mut visible_ids = FileIdSet::with_capacity_and_hasher(
        core_state.files().len() + overlay_files.len(),
        rustc_hash::FxBuildHasher,
    );
    for (_package, files) in core_state.iter_packages_with_files() {
        for file in files {
            let reuse_cached_sort_key = file_ui
                .get(&file.id)
                .and_then(|ui| ui.sort_key.as_ref())
                .is_some_and(|sort_key| cached_file_sort_key_matches(sort_key, &file.path));
            let state = file_ui.entry(file.id.clone()).or_default();
            if !reuse_cached_sort_key {
                state.sort_key = Some(build_file_sort_key(&file.path));
            }
            state.package_id = Some(file.package_id);
            if !file.lifecycle.is_downloading() {
                state.speed = 0;
            }
            visible_ids.insert(file.id.clone());
        }
    }

    overlay_files.retain(|id, _| !core_state.files().contains_key(id));
    for (id, entry) in overlay_files.iter() {
        let file = entry.file();
        let reuse_cached_sort_key = file_ui
            .get(id)
            .and_then(|ui| ui.sort_key.as_ref())
            .is_some_and(|sort_key| cached_file_sort_key_matches(sort_key, &file.name));
        let state = file_ui.entry(id.clone()).or_default();
        if !reuse_cached_sort_key {
            state.sort_key = Some(build_file_sort_key(&file.name));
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
        expansion_overrides,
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
