use indexmap::IndexMap;
use ratatui::widgets::ListState;

use crate::core::{DownloadState, FileId};

use super::TuiRow;
use super::rows::{
    VisibleFilter, build_file_sort_key, cached_file_sort_key_matches, visible_rows_for,
};
use crate::tui::app::{FileUiMap, FilterState, PackageExpansionOverrides, SortState, TransientRow};

fn apply_file_ui_sync(state: &mut crate::tui::app::FileUiState, name: &str, is_downloading: bool) {
    if !state
        .sort_key
        .as_ref()
        .is_some_and(|sort_key| cached_file_sort_key_matches(sort_key, name))
    {
        state.sort_key = Some(build_file_sort_key(name));
    }
    if !is_downloading {
        state.speed = 0;
    }
}

fn sync_file_ui_entry(file_ui: &mut FileUiMap, id: &FileId, name: &str, is_downloading: bool) {
    if let Some(state) = file_ui.get_mut(id) {
        apply_file_ui_sync(state, name, is_downloading);
        return;
    }
    apply_file_ui_sync(file_ui.entry(id.clone()).or_default(), name, is_downloading);
}

#[expect(
    clippy::too_many_arguments,
    reason = "Syncing visible rows needs state, overrides, sort, and filter inputs"
)]
pub(in crate::tui) fn sync_visible_files(
    overlay_files: &mut IndexMap<FileId, TransientRow>,
    file_ui: &mut FileUiMap,
    file_list_state: &mut ListState,
    core_state: &DownloadState,
    expansion_overrides: &PackageExpansionOverrides,
    sort: &SortState,
    filter: &FilterState,
    selected_row_identity: Option<TuiRow>,
) -> Vec<TuiRow> {
    let selected_row = file_list_state.selected().unwrap_or(0);
    for file in core_state.files().values() {
        sync_file_ui_entry(
            file_ui,
            &file.id,
            &file.path,
            file.lifecycle.is_downloading(),
        );
    }

    overlay_files.retain(|id, _| !core_state.files().contains_key(id));
    for (id, entry) in overlay_files.iter() {
        let file = entry.file();
        sync_file_ui_entry(file_ui, id, &file.name, file.status.is_downloading());
    }

    file_ui.retain(|file_id, _| {
        core_state.files().contains_key(file_id) || overlay_files.contains_key(file_id)
    });
    let visible_rows = visible_rows_for(
        file_ui,
        core_state,
        overlay_files,
        expansion_overrides,
        sort,
        VisibleFilter {
            tab: filter.tab,
            query: filter.input.value(),
        },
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
