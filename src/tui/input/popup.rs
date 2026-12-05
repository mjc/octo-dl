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
            ConfigField::DuplicatePolicy
            | ConfigField::CleanupOnError
            | ConfigField::MaxDownloadRate
            | ConfigField::MinFreeBytes
            | ConfigField::StartStaged
            | ConfigField::AutoExtract
            | ConfigField::DeleteAfterExtract => {
                update_active_config_field(app, app.config.active_field, true);
            }
            ConfigField::ChunksPerFile
            | ConfigField::MegaChunksPerRequest
            | ConfigField::ConcurrentFiles => {}
        },
        KeyCode::Enter | KeyCode::Esc => {
            app.popup = Popup::None;
        }
        _ => {}
    }
}

const RATE_LIMIT_PRESETS_BPS: [u64; 8] = [
    0,
    1024 * 1024,
    2 * 1024 * 1024,
    5 * 1024 * 1024,
    10 * 1024 * 1024,
    25 * 1024 * 1024,
    50 * 1024 * 1024,
    100 * 1024 * 1024,
];

const MIN_FREE_PRESETS_BYTES: [u64; 8] = [
    0,
    512 * 1024 * 1024,
    1024 * 1024 * 1024,
    2 * 1024 * 1024 * 1024,
    5 * 1024 * 1024 * 1024,
    10 * 1024 * 1024 * 1024,
    25 * 1024 * 1024 * 1024,
    50 * 1024 * 1024 * 1024,
];

fn step_preset(current: u64, presets: &[u64], increment: bool) -> u64 {
    if increment {
        presets
            .iter()
            .copied()
            .find(|&candidate| candidate > current)
            .unwrap_or(presets[0])
    } else {
        presets
            .iter()
            .rev()
            .copied()
            .find(|&candidate| candidate < current)
            .unwrap_or(presets[presets.len() - 1])
    }
}

const fn step_duplicate_policy(
    current: crate::config::DuplicatePolicy,
    increment: bool,
) -> crate::config::DuplicatePolicy {
    use crate::config::DuplicatePolicy;
    match (current, increment) {
        (DuplicatePolicy::Skip, true) | (DuplicatePolicy::Overwrite, false) => {
            DuplicatePolicy::Rename
        }
        (DuplicatePolicy::Rename, true) | (DuplicatePolicy::Skip, false) => {
            DuplicatePolicy::Overwrite
        }
        (DuplicatePolicy::Overwrite, true) | (DuplicatePolicy::Rename, false) => {
            DuplicatePolicy::Skip
        }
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
    let mut cleanup_on_error = None;
    let mut duplicate_policy = None;
    let mut min_free_bytes = None;
    let mut max_download_bytes_per_sec = None;
    let mut start_staged = None;
    let mut auto_extract = None;
    let mut delete_after_extract = None;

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
        ConfigField::DuplicatePolicy => {
            duplicate_policy = Some(step_duplicate_policy(
                app.config.config.effective_duplicate_policy(),
                increment,
            ));
        }
        ConfigField::CleanupOnError => {
            cleanup_on_error = Some(!app.config.config.cleanup_on_error);
        }
        ConfigField::MaxDownloadRate => {
            let current = app
                .config
                .config
                .max_download_bytes_per_sec
                .map_or(0, std::num::NonZeroU64::get);
            let next = step_preset(current, &RATE_LIMIT_PRESETS_BPS, increment);
            max_download_bytes_per_sec = Some(crate::download::RateLimitOverride::from_option(
                std::num::NonZeroU64::new(next),
            ));
        }
        ConfigField::MinFreeBytes => {
            let next = step_preset(
                app.config.config.min_free_bytes,
                &MIN_FREE_PRESETS_BYTES,
                increment,
            );
            min_free_bytes = Some(next);
        }
        ConfigField::StartStaged => {
            start_staged = Some(!app.config.config.start_staged);
        }
        ConfigField::AutoExtract => {
            auto_extract = Some(!app.archive_config.auto_extract);
        }
        ConfigField::DeleteAfterExtract => {
            delete_after_extract = Some(!app.archive_config.delete_after_extract);
        }
    }
    app.handle_ui_action(UiAction::UpdateConfig {
        chunks_per_file,
        mega_chunks_per_request,
        concurrent_files,
        force_overwrite: None,
        cleanup_on_error,
        duplicate_policy,
        min_free_bytes,
        max_download_bytes_per_sec,
        start_staged,
        auto_extract,
        delete_after_extract,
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
