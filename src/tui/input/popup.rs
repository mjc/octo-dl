use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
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
        Popup::ErrorDetail(_) => {
            if key.code == KeyCode::Esc
                || key.code == KeyCode::Char('e')
                || key.code == KeyCode::Char('E')
            {
                app.popup = Popup::None;
            }
            true
        }
        Popup::None => false,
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
    });
}

fn handle_confirm_input(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
            let Popup::Confirm(action) = std::mem::replace(&mut app.popup, Popup::None) else {
                return;
            };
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
    let mut selected_row_identity = None;
    let mut apply_sort = |app: &mut App, update: &mut dyn FnMut(&mut App)| {
        selected_row_identity = app.selected_row();
        update(app);
        app.sync_visible_files_preserving(selected_row_identity.take());
    };

    match key.code {
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            app.sort.active_field = app.sort.active_field.previous();
        }
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
            app.sort.active_field = app.sort.active_field.next();
        }
        KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
            apply_sort(app, &mut |app| match app.sort.active_field {
                SortField::Direction => app.sort.direction = app.sort.direction.toggled(),
                SortField::Key(key) => app.sort.key = key,
            });
        }
        KeyCode::Enter if app.sort.active_field == SortField::Direction => {
            apply_sort(app, &mut |app| {
                app.sort.direction = app.sort.direction.toggled();
            });
            app.popup = Popup::None;
        }
        KeyCode::Enter => {
            if let SortField::Key(key) = app.sort.active_field {
                apply_sort(app, &mut |app| {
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
