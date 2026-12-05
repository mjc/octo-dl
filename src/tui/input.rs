//! Keyboard and paste input handling.

mod popup;
mod selection;

#[cfg(test)]
mod tests;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use tui_input::InputRequest;
use tui_input::backend::crossterm::to_input_request;

use crate::{extract_urls, url::DownloadSource};

use self::popup::handle_popup_input;
use self::selection::{
    cycle_selected_package_priority, delete_selected, delete_selected_immediately,
    move_file_selection, move_selected_queue_item, reset_selected, retry_selected,
    reverify_selected, select_first_file, select_last_file, select_next_file, select_previous_file,
    set_selected_package_expanded, start_selected_staged, toggle_selected_package,
};
use super::app::{App, Popup, UiAction};
#[cfg(test)]
use super::dashboard::dashboard_layout;
use super::dashboard::{
    FilterTab, NARROW_WIDTH_THRESHOLD, dashboard_layout_with_options, tab_hitboxes,
};
use super::visible::TuiRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InputOutcome {
    Ignored,
    RedrawOnly,
    StateChanged,
}

pub fn handle_input(app: &mut App, key: KeyEvent) {
    if key.kind == KeyEventKind::Release {
        return;
    }

    // Global quit
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        request_quit(app);
        return;
    }

    if handle_popup_input(app, key) {
        return;
    }

    handle_main_input(app, key);
}

pub(super) fn handle_event(app: &mut App, event: Event, terminal_area: Rect) -> InputOutcome {
    app.last_terminal_width = terminal_area.width;
    match event {
        Event::Key(key) => {
            if key.kind == KeyEventKind::Release {
                return InputOutcome::Ignored;
            }
            handle_input(app, key);
            InputOutcome::StateChanged
        }
        Event::Paste(text) => {
            handle_paste(app, &text);
            InputOutcome::StateChanged
        }
        Event::Mouse(mouse) => {
            if handle_mouse(app, mouse, terminal_area) {
                InputOutcome::StateChanged
            } else {
                InputOutcome::Ignored
            }
        }
        Event::Resize(_, _) => InputOutcome::RedrawOnly,
        Event::FocusGained | Event::FocusLost => InputOutcome::Ignored,
    }
}

fn handle_mouse(app: &mut App, mouse: MouseEvent, terminal_area: Rect) -> bool {
    // Popups have their own keyboard-only interaction model.
    // Ignoring mouse input here avoids accidentally applying a main-dashboard
    // action to a control that is visually covered by a popup.
    if app.popup != Popup::None {
        return false;
    }

    let layout = dashboard_layout_with_options(terminal_area, app.inspector_open);
    let list_area = layout.list;
    let pointer = ratatui::layout::Position::new(mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::ScrollUp if list_area.contains(pointer) => {
            move_file_selection(app, -1);
            true
        }
        MouseEventKind::ScrollDown if list_area.contains(pointer) => {
            move_file_selection(app, 1);
            true
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if layout.tabs.contains(pointer) {
                let counts = app.filter_counts();
                for (tab, rect) in tab_hitboxes(layout.tabs, counts, layout.narrow) {
                    if rect.contains(pointer) {
                        select_filter_tab(app, tab);
                        return true;
                    }
                }
            }
            if let Some(row) = layout.list_row_at(
                mouse.column,
                mouse.row,
                app.file_list_state.offset(),
                app.visible_row_count(),
            ) {
                app.file_list_state.select(Some(row));
                let is_package =
                    mouse.column >= list_area.x.saturating_add(1)
                        && mouse.column <= list_area.x.saturating_add(3)
                        && app.visible_rows_snapshot().as_ref().get(row).is_some_and(
                            |row| match row {
                                TuiRow::Package(_) => true,
                                TuiRow::File { .. } => false,
                            },
                        );
                if is_package {
                    toggle_selected_package(app);
                }
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn select_filter_tab(app: &mut App, tab: FilterTab) {
    if app.filter.tab != tab {
        app.filter.tab = tab;
        app.filter.mark_dirty();
        app.sync_visible_files();
    }
}

pub(super) const fn request_quit(app: &mut App) {
    if app.quit_policy.is_enabled() {
        app.should_quit = true;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DownloadKeyCommand {
    Retry,
    Reset,
    Reverify,
}

pub(super) const fn decode_download_key(
    code: KeyCode,
    modifiers: KeyModifiers,
) -> Option<DownloadKeyCommand> {
    if modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match (code, modifiers.contains(KeyModifiers::ALT)) {
        (KeyCode::Char('r' | 'R'), true) => Some(DownloadKeyCommand::Reverify),
        (KeyCode::Char('r'), false) => Some(DownloadKeyCommand::Retry),
        (KeyCode::Char('R'), false) => Some(DownloadKeyCommand::Reset),
        _ => None,
    }
}

fn handle_main_input(app: &mut App, key: KeyEvent) {
    if app.filter.editing {
        handle_filter_input(app, key);
        return;
    }

    if let Some(command) = decode_download_key(key.code, key.modifiers) {
        match command {
            DownloadKeyCommand::Retry => retry_selected(app),
            DownloadKeyCommand::Reset => reset_selected(app),
            DownloadKeyCommand::Reverify => reverify_selected(app),
        }
        return;
    }

    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return;
    }

    match key.code {
        KeyCode::Char('a') => {
            app.popup = Popup::AddDownload;
            app.url_input.handle(InputRequest::GoToEnd);
        }
        KeyCode::Char('/') => {
            app.filter.editing = true;
            app.filter.input.handle(InputRequest::GoToEnd);
        }
        KeyCode::Char(digit @ '1'..='5') => {
            if let Some(tab) = FilterTab::from_digit(digit) {
                select_filter_tab(app, tab);
            }
        }
        KeyCode::Char('i') => {
            if app.last_terminal_width <= NARROW_WIDTH_THRESHOLD {
                app.popup = Popup::Inspector;
            } else {
                app.inspector_open = !app.inspector_open;
            }
        }
        KeyCode::Tab if app.inspector_open => {
            app.inspector_tab = app.inspector_tab.next();
        }
        KeyCode::BackTab if app.inspector_open => {
            app.inspector_tab = app.inspector_tab.previous();
        }
        KeyCode::Esc if app.filter.is_active() => {
            app.filter.tab = FilterTab::All;
            app.filter.input.reset();
            app.filter.mark_dirty();
            app.sync_visible_files();
        }
        KeyCode::Esc if app.inspector_open => {
            app.inspector_open = false;
        }
        KeyCode::Char('p' | ' ') => {
            app.handle_ui_action(UiAction::TogglePause);
        }
        KeyCode::Char('P') => cycle_selected_package_priority(app),
        KeyCode::Char('D') => delete_selected_immediately(app),
        KeyCode::Char('d') | KeyCode::Delete => delete_selected(app),
        KeyCode::Char('c') => {
            app.popup = Popup::Config;
        }
        KeyCode::Char('s') => {
            app.popup = Popup::Sort;
        }
        KeyCode::Char('S') => start_selected_staged(app),
        KeyCode::Char('+' | '=') => move_selected_queue_item(app, -1),
        KeyCode::Char('-') => move_selected_queue_item(app, 1),
        KeyCode::Enter => toggle_selected_package(app),
        KeyCode::Right => set_selected_package_expanded(app, true),
        KeyCode::Left => set_selected_package_expanded(app, false),
        KeyCode::Up | KeyCode::Char('k') => select_previous_file(app),
        KeyCode::Down | KeyCode::Char('j') => select_next_file(app),
        KeyCode::PageUp => move_file_selection(app, -10),
        KeyCode::PageDown => move_file_selection(app, 10),
        KeyCode::Home | KeyCode::Char('g') => select_first_file(app),
        KeyCode::End | KeyCode::Char('G') => select_last_file(app),
        KeyCode::Char('q') => request_quit(app),
        KeyCode::Char('?') => app.popup = Popup::Help,
        KeyCode::Char('e' | 'E') => {
            if let Some(error) = app.selected_error_detail() {
                app.popup = Popup::ErrorDetail(error);
            }
        }
        _ => {}
    }
}

fn handle_filter_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Enter => {
            app.filter.editing = false;
        }
        KeyCode::Esc => {
            let had_query = !app.filter.input.value().is_empty();
            app.filter.input.reset();
            app.filter.editing = false;
            if had_query {
                app.filter.mark_dirty();
                app.sync_visible_files();
            }
        }
        _ => {
            if let Some(request) = text_edit_request(key)
                && app.filter.input.handle(request).is_some()
            {
                app.filter.mark_dirty();
                app.sync_visible_files();
            }
        }
    }
}

pub(super) fn handle_url_input(app: &mut App, key: KeyEvent) {
    let add_paused = key.modifiers.contains(KeyModifiers::CONTROL)
        && (key.code == KeyCode::Char('p') || key.code == KeyCode::Char('P'));
    let add_staged = key.modifiers.contains(KeyModifiers::CONTROL)
        && (key.code == KeyCode::Char('s') || key.code == KeyCode::Char('S'));
    if key.code == KeyCode::Enter || add_paused || add_staged {
        let trimmed = app.url_input.value().trim();
        let extracted = extract_urls(trimmed)
            .into_iter()
            .filter_map(|candidate| {
                DownloadSource::parse(&candidate)
                    .ok()
                    .map(DownloadSource::into_string)
            })
            .collect::<Vec<_>>();
        if !extracted.is_empty() {
            if add_paused && !app.paused {
                app.handle_ui_action(UiAction::TogglePause);
            }
            if add_staged {
                app.handle_ui_action(UiAction::AddStagedUrls(extracted));
            } else {
                app.handle_ui_action(UiAction::AddLocalUrls(extracted));
            }
            app.url_input.reset();
            app.popup = Popup::None;
        } else if trimmed.is_empty() {
            app.set_status("Enter a URL or press Esc to cancel");
        } else {
            app.set_status("No valid URLs found in input");
        }
        return;
    }
    match key.code {
        KeyCode::Esc => {
            app.url_input.reset();
            app.popup = Popup::None;
        }
        _ => handle_url_edit_key(app, key),
    }
}

pub(super) fn paste_single_line(input: &mut tui_input::Input, text: &str) {
    for ch in text.chars() {
        let ch = if ch == '\n' || ch == '\r' { ' ' } else { ch };
        input.handle(InputRequest::InsertChar(ch));
    }
}

pub fn handle_paste(app: &mut App, text: &str) {
    match app.popup {
        Popup::Login => {
            if !app.is_logging_in() {
                app.login.paste_into_active(text);
            }
        }
        Popup::Config
        | Popup::Confirm(_)
        | Popup::Sort
        | Popup::Help
        | Popup::ErrorDetail(_)
        | Popup::Inspector => {}
        Popup::AddDownload => {
            paste_single_line(&mut app.url_input, text);
        }
        Popup::None => {
            if app.filter.editing {
                paste_single_line(&mut app.filter.input, text);
                app.filter.mark_dirty();
                app.sync_visible_files();
                return;
            }
            app.popup = Popup::AddDownload;
            app.url_input.handle(InputRequest::GoToEnd);
            paste_single_line(&mut app.url_input, text);
        }
    }
}

pub(super) fn text_edit_request(key: KeyEvent) -> Option<InputRequest> {
    match (key.code, key.modifiers) {
        (KeyCode::Left, modifiers) if modifiers.contains(KeyModifiers::ALT) => {
            Some(InputRequest::GoToPrevWord)
        }
        (KeyCode::Right, modifiers) if modifiers.contains(KeyModifiers::ALT) => {
            Some(InputRequest::GoToNextWord)
        }
        _ => to_input_request(&Event::Key(key)),
    }
}

fn handle_url_edit_key(app: &mut App, key: KeyEvent) {
    if let Some(request) = text_edit_request(key) {
        app.url_input.handle(request);
    }
}
