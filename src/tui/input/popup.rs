use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use tui_input::Input;
use tui_input::backend::crossterm::to_input_request;

use crate::tui::app::{App, ConfigField, ConfirmAction, Popup, SortField, UiAction};

pub(super) fn handle_popup_input(app: &mut App, key: KeyEvent) -> bool {
    if app.popup == Popup::None {
        return false;
    }
    if app.popup != Popup::Login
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
        Popup::ErrorDetail => {
            if key.code == KeyCode::Esc
                || key.code == KeyCode::Char('e')
                || key.code == KeyCode::Char('E')
            {
                app.error_detail = None;
                app.popup = Popup::None;
            }
            true
        }
        Popup::None => false,
    }
}

fn handle_login_input(app: &mut App, key: KeyEvent) {
    if app.login.logging_in {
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
            let mut input = {
                let (value, cursor) = app.login.active_value_and_cursor_mut();
                Input::new(value.clone()).with_cursor(*cursor)
            };
            if let Some(request) = to_input_request(&Event::Key(key)) {
                input.handle(request);
                let (value, cursor) = app.login.active_value_and_cursor_mut();
                input.value().clone_into(value);
                *cursor = input.cursor();
                app.login.error = None;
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
    let action = match field {
        ConfigField::ChunksPerFile => UiAction::UpdateConfig {
            chunks_per_file: Some(if increment {
                app.config.config.chunks_per_file.get().saturating_add(1)
            } else {
                app.config
                    .config
                    .chunks_per_file
                    .get()
                    .saturating_sub(1)
                    .max(1)
            }),
            mega_chunks_per_request: None,
            concurrent_files: None,
            force_overwrite: None,
            cleanup_on_error: None,
        },
        ConfigField::MegaChunksPerRequest => UiAction::UpdateConfig {
            chunks_per_file: None,
            mega_chunks_per_request: Some(if increment {
                app.config
                    .config
                    .mega_chunks_per_request
                    .get()
                    .saturating_add(1)
            } else {
                app.config
                    .config
                    .mega_chunks_per_request
                    .get()
                    .saturating_sub(1)
                    .max(1)
            }),
            concurrent_files: None,
            force_overwrite: None,
            cleanup_on_error: None,
        },
        ConfigField::ConcurrentFiles => UiAction::UpdateConfig {
            chunks_per_file: None,
            mega_chunks_per_request: None,
            concurrent_files: Some(if increment {
                app.config.config.concurrent_files.get().saturating_add(1)
            } else {
                app.config
                    .config
                    .concurrent_files
                    .get()
                    .saturating_sub(1)
                    .max(1)
            }),
            force_overwrite: None,
            cleanup_on_error: None,
        },
        ConfigField::ForceOverwrite => UiAction::UpdateConfig {
            chunks_per_file: None,
            mega_chunks_per_request: None,
            concurrent_files: None,
            force_overwrite: Some(!app.config.config.force_overwrite),
            cleanup_on_error: None,
        },
        ConfigField::CleanupOnError => UiAction::UpdateConfig {
            chunks_per_file: None,
            mega_chunks_per_request: None,
            concurrent_files: None,
            force_overwrite: None,
            cleanup_on_error: Some(!app.config.config.cleanup_on_error),
        },
    };
    app.handle_ui_action(action);
}

fn handle_confirm_input(app: &mut App, key: KeyEvent) {
    let Popup::Confirm(action) = app.popup.clone() else {
        return;
    };
    match key.code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
            app.popup = Popup::None;
            match action {
                ConfirmAction::DeleteFile(id) => {
                    app.handle_ui_action(UiAction::DeleteFile(id));
                }
                ConfirmAction::DeletePackage(id) => {
                    app.handle_ui_action(UiAction::DeletePackage(id));
                }
                ConfirmAction::ResetFile(id) => {
                    app.handle_ui_action(UiAction::ResetFile(id));
                }
                ConfirmAction::ResetPackage(id) => {
                    app.handle_ui_action(UiAction::ResetPackage(id));
                }
            }
        }
        KeyCode::Char('n' | 'N') | KeyCode::Esc => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}

fn handle_sort_input(app: &mut App, key: KeyEvent) {
    let mut sort_changed = false;
    let selected_row_identity = app.selected_row();

    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.sort.active_field = app.sort.active_field.previous();
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.sort.active_field = app.sort.active_field.next();
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            match app.sort.active_field {
                SortField::Direction => app.sort.direction = app.sort.direction.toggled(),
                SortField::Key(key) => app.sort.key = key,
            }
            sort_changed = true;
        }
        KeyCode::Enter if app.sort.active_field == SortField::Direction => {
            app.sort.direction = app.sort.direction.toggled();
            sort_changed = true;
            app.popup = Popup::None;
        }
        KeyCode::Enter => {
            if let SortField::Key(key) = app.sort.active_field {
                app.sort.key = key;
                sort_changed = true;
            }
            app.popup = Popup::None;
        }
        KeyCode::Esc | KeyCode::Char('s') => {
            app.popup = Popup::None;
        }
        _ => {}
    }

    if sort_changed {
        app.sync_visible_files_preserving(selected_row_identity);
    }
}
