use crate::tui::{
    app::{App, ConfirmAction, Popup, QueueTarget, UiAction},
    visible::TuiRow,
};

pub(super) fn retry_selected(app: &mut App) {
    match app.selected_row() {
        Some(TuiRow::Package(package_id)) => {
            app.handle_ui_action(UiAction::Retry(QueueTarget::Package(package_id)));
        }
        Some(TuiRow::File { file_id, .. }) => match app.retry_target(&file_id) {
            Some(super::super::app::RetryTarget::Url(url)) => {
                app.handle_ui_action(UiAction::RetryUrl(url));
            }
            Some(super::super::app::RetryTarget::File(file_id)) => {
                app.handle_ui_action(UiAction::Retry(QueueTarget::File(file_id)));
            }
            None => {}
        },
        None => {}
    }
}

pub(super) fn reverify_selected(app: &mut App) {
    if let Some(row) = app.selected_row() {
        app.handle_ui_action(UiAction::Reverify(row.into_target()));
    }
}

pub(super) fn select_previous_file(app: &mut App) {
    let len = app.visible_row_count();
    if len > 0 {
        let i = app.file_list_state.selected().unwrap_or(0);
        app.file_list_state
            .select(Some(if i == 0 { len - 1 } else { i - 1 }));
    }
}

pub(super) fn select_next_file(app: &mut App) {
    let len = app.visible_row_count();
    if len > 0 {
        let i = app.file_list_state.selected().unwrap_or(0);
        app.file_list_state.select(Some((i + 1) % len));
    }
}

pub(super) fn move_file_selection(app: &mut App, delta: isize) {
    let len = app.visible_row_count();
    crate::tui::dashboard::select_delta(&mut app.file_list_state, len, delta);
}

pub(super) fn select_first_file(app: &mut App) {
    if app.visible_row_count() > 0 {
        app.file_list_state.select(Some(0));
    }
}

pub(super) fn select_last_file(app: &mut App) {
    let len = app.visible_row_count();
    if len > 0 {
        app.file_list_state.select(Some(len - 1));
    }
}

pub(super) fn reset_selected(app: &mut App) {
    if let Some(row) = app.selected_row() {
        app.popup = Popup::Confirm(ConfirmAction::Reset(row.into_target()));
    }
}

pub(super) fn delete_selected(app: &mut App) {
    if let Some(row) = app.selected_row() {
        app.popup = Popup::Confirm(ConfirmAction::Delete(row.into_target()));
    }
}

pub(super) fn delete_selected_immediately(app: &mut App) {
    if let Some(row) = app.selected_row() {
        app.handle_ui_action(UiAction::Delete(row.into_target()));
    }
}

pub(super) fn toggle_selected_package(app: &mut App) {
    if let Some(TuiRow::Package(package_id)) = app.selected_row() {
        app.toggle_package_expanded(package_id);
        app.sync_visible_files();
    }
}

pub(super) fn set_selected_package_expanded(app: &mut App, expand: bool) {
    match app.selected_row() {
        Some(TuiRow::Package(package_id)) => {
            let is_failed = app
                .core_state
                .packages()
                .get(&package_id)
                .is_some_and(|package| package.status().is_failed());
            let currently_expanded = app.is_package_expanded(&package_id, is_failed);
            if currently_expanded != expand {
                app.toggle_package_expanded(package_id);
                app.sync_visible_files();
            }
        }
        Some(TuiRow::File {
            package_id: Some(package_id),
            ..
        }) if !expand => {
            app.toggle_package_expanded(package_id);
            app.sync_visible_files_preserving(Some(TuiRow::Package(package_id)));
        }
        Some(TuiRow::File { .. }) | None => {}
    }
}

pub(super) fn move_selected_queue_item(app: &mut App, delta: isize) {
    let Some(selected) = app.selected_row() else {
        return;
    };
    if app.sort.key != crate::tui::app::SortKey::Queue {
        app.sort.key = crate::tui::app::SortKey::Queue;
        app.sort.direction = crate::tui::app::SortDirection::Asc;
        app.sync_visible_files_preserving(Some(selected.clone()));
    }
    app.handle_ui_action(UiAction::Move {
        target: selected.into_target(),
        delta,
    });
    app.set_status(if delta < 0 {
        "Moved selection toward the start of the queue"
    } else {
        "Moved selection toward the end of the queue"
    });
}

pub(super) fn start_selected_staged(app: &mut App) {
    if let Some(row) = app.selected_row() {
        app.handle_ui_action(UiAction::Start(row.into_target()));
    }
}

pub(super) fn cycle_selected_package_priority(app: &mut App) {
    let package_id = match app.selected_row() {
        Some(TuiRow::Package(package_id)) => Some(package_id),
        Some(TuiRow::File { package_id, .. }) => package_id,
        None => None,
    };
    let Some(package_id) = package_id else {
        return;
    };
    let Some(next_priority) = app
        .core_state
        .packages()
        .get(&package_id)
        .map(|package| package.priority.cycle())
    else {
        return;
    };
    app.handle_ui_action(UiAction::SetPackagePriority {
        package_id,
        priority: next_priority,
    });
}
