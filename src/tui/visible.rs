mod rows;
mod sync;

use super::app::App;
use crate::core::{FileId, PackageId};

#[cfg(test)]
pub(super) use rows::sorted_file_indices;
pub use rows::{CachedFileSortKey, is_package_expanded};
#[cfg(test)]
pub use rows::{
    build_file_sort_key_call_count, reset_build_file_sort_key_call_count,
    reset_visible_rows_for_call_count, visible_rows_for_call_count,
};
pub(super) use sync::sync_visible_files;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiRow {
    Package(PackageId),
    File {
        package_id: Option<PackageId>,
        file_id: FileId,
    },
}

pub(super) fn visible_rows(app: &App) -> Vec<TuiRow> {
    rows::visible_rows_for(
        &app.file_ui,
        &app.core_state,
        &app.overlay_files,
        app.expansion_overrides(),
        &app.sort,
    )
}
