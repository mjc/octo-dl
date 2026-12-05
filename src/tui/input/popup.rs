use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use tui_input::backend::crossterm::to_input_request;

use crate::tui::app::{App, ConfigField, ConfirmAction, Popup, SortField, UiAction};
use crate::tui::dashboard::InspectorTab;

pub(super) fn handle_popup_input(app: &mut App, key: KeyEvent) -> bool {
    if app.popup == Popup::None {
        return false;
    }
    if app.popup != Popup::Login
        && app.popup != Popup::AddDownload
        && key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return true;
    }
    match app.popup {
        Popup::Login => {
            handle_login_input(app, key);
            true
        }
        Popup::Config => {
            handle_config_input(app, key);
            true
        }
        Popup::Confirm(_) => {
            handle_confirm_input(app, key);
            true
        }
        Popup::Sort => {
            handle_sort_input(app, key);
            true
        }
        Popup::Help => {
            if key.code == KeyCode::Esc || key.code == KeyCode::Char('?') {
                app.popup = Popup::None;
            }
            true
        }
        Popup::ErrorDetail(_) => {
            if key.code == KeyCode::Esc
                || key.code == KeyCode::Char('e')
                || key.code == KeyCode::Char('E')
            {
                app.popup = Popup::None;
            }
            true
        }
        Popup::Inspector => {
            handle_inspector_popup_input(app, key);
            true
        }
        Popup::AddDownload => {
            super::handle_url_input(app, key);
            true
        }
        Popup::None => false,
    }
}

fn handle_inspector_popup_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc | KeyCode::Char('i' | 'q') => app.popup = Popup::None,
        KeyCode::Tab | KeyCode::Right => app.inspector_tab = app.inspector_tab.next(),
        KeyCode::BackTab | KeyCode::Left => app.inspector_tab = app.inspector_tab.previous(),
        KeyCode::Char('1') => app.inspector_tab = InspectorTab::Overview,
        KeyCode::Char('2') => app.inspector_tab = InspectorTab::Details,
        KeyCode::Char('3') => app.inspector_tab = InspectorTab::Error,
        _ => {}
    }
}

fn handle_login_input(app: &mut App, key: KeyEvent) {
    if app.is_logging_in() {
        if key.code == KeyCode::Esc {
            app.popup = Popup::None;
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
        KeyCode::Tab | KeyCode::Down => {
            app.login.active_field = app.login.active_field.next();
            app.login.error = None;
        }
        KeyCode::BackTab | KeyCode::Up => {
            app.login.active_field = app.login.active_field.previous();
            app.login.error = None;
        }
        KeyCode::Enter => {
            if app.login.has_credentials() {
                app.handle_ui_action(UiAction::Login {
                    email: app.login.email().to_string(),
                    password: app.login.password().to_string(),
                    mfa: app.login.mfa().to_string(),
                });
            } else {
                app.login.error = Some("Email and password are required".to_string());
            }
        }
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::Backspace
        | KeyCode::Delete
        | KeyCode::Char(_) => {
            if let Some(request) = to_input_request(&Event::Key(key)) {
                app.login.handle_active_input_request(request);
            }
        }
        KeyCode::Esc => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}

fn handle_config_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.config.active_field = app.config.active_field.previous();
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.config.active_field = app.config.active_field.next();
        }
        KeyCode::Char('+' | '=') | KeyCode::Right => {
            update_active_config_field(app, app.config.active_field, true);
        }
        KeyCode::Char('-') | KeyCode::Left => {
            update_active_config_field(app, app.config.active_field, false);
        }
        KeyCode::Char(' ') => match app.config.active_field {
            ConfigField::ForceOverwrite | ConfigField::CleanupOnError => {
                update_active_config_field(app, app.config.active_field, true);
            }
            _ => {}
        },
        KeyCode::Enter | KeyCode::Esc => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}

fn update_active_config_field(app: &mut App, field: ConfigField, increment: bool) {
    let next_positive = |current: std::num::NonZeroUsize| -> Option<std::num::NonZeroUsize> {
        let value = if increment {
            current.get().saturating_add(1)
        } else {
            current.get().saturating_sub(1).max(1)
        };
        std::num::NonZeroUsize::new(value)
    };
    let mut chunks_per_file = None;
    let mut mega_chunks_per_request = None;
    let mut concurrent_files = None;
    let mut force_overwrite = None;
    let mut cleanup_on_error = None;
    match field {
        ConfigField::ChunksPerFile => {
            chunks_per_file = next_positive(app.config.config.chunks_per_file);
        }
        ConfigField::MegaChunksPerRequest => {
            mega_chunks_per_request = next_positive(app.config.config.mega_chunks_per_request);
        }
        ConfigField::ConcurrentFiles => {
            concurrent_files = next_positive(app.config.config.concurrent_files);
        }
        ConfigField::ForceOverwrite => {
            force_overwrite = Some(!app.config.config.force_overwrite);
        }
        ConfigField::CleanupOnError => {
            cleanup_on_error = Some(!app.config.config.cleanup_on_error);
        }
    }
    app.handle_ui_action(UiAction::UpdateConfig {
        chunks_per_file,
        mega_chunks_per_request,
        concurrent_files,
        force_overwrite,
        cleanup_on_error,
        duplicate_policy: None,
        min_free_bytes: None,
        max_download_bytes_per_sec: None,
        start_staged: None,
    });
}

fn handle_confirm_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
            let Popup::Confirm(action) = std::mem::replace(&mut app.popup, Popup::None) else {
                return;
            };
            match action {
                ConfirmAction::Delete(target) => app.handle_ui_action(UiAction::Delete(target)),
                ConfirmAction::Reset(target) => app.handle_ui_action(UiAction::Reset(target)),
            }
        }
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}

fn apply_sort_change(app: &mut App, update: impl FnOnce(&mut App)) {
    let selected_row_identity = app.selected_row();
    update(app);
    app.sync_visible_files_preserving(selected_row_identity);
}

fn handle_sort_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.sort.active_field = app.sort.active_field.previous();
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.sort.active_field = app.sort.active_field.next();
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            apply_sort_change(app, |app| match app.sort.active_field {
                SortField::Direction => app.sort.direction = app.sort.direction.toggled(),
                SortField::Key(key) => app.sort.key = key,
            });
        }
        KeyCode::Enter if app.sort.active_field == SortField::Direction => {
            apply_sort_change(app, |app| {
                app.sort.direction = app.sort.direction.toggled();
            });
            app.popup = Popup::None;
        }
        KeyCode::Enter => {
            if let SortField::Key(key) = app.sort.active_field {
                apply_sort_change(app, |app| {
                    app.sort.key = key;
                });
            }
            app.popup = Popup::None;
        }
        KeyCode::Esc | KeyCode::Char('s') => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}
