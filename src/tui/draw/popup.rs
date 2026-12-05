use std::borrow::Cow;

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};

use crate::extract_urls;
use crate::tui::app::{App, ConfigField, ConfirmAction, LoginField, Popup, SortField, SortKey};
use crate::url::DownloadSource;

use super::dashboard::focused_url_input_view;
use super::truncate_end;

pub(super) fn draw_login_popup(frame: &mut ratatui::Frame, app: &App) {
    let area = centered_rect(64, 16, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Login to MEGA ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(2),
            Constraint::Length(1),
        ])
        .split(inner);

    let fields = [
        (" Email ", app.login.email(), false),
        (" Password ", app.login.password(), true),
        (" MFA (optional) ", app.login.mfa(), false),
    ];

    for (index, (title, value, masked)) in fields.iter().enumerate() {
        let is_active = app.login.active_field == LoginField::ALL[index];
        let style = if is_active {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::White)
        };

        let display_value = if *masked && !value.is_empty() {
            Cow::Owned(mask_password(value))
        } else {
            Cow::Borrowed(*value)
        };

        let cursor = if is_active {
            app.login.active_cursor()
        } else {
            0
        };
        let visible_width = usize::from(chunks[index].width.saturating_sub(2)).max(1);
        let horizontal_offset = cursor.saturating_sub(visible_width.saturating_sub(1));
        let input = Paragraph::new(display_value)
            .block(
                Block::default()
                    .title(*title)
                    .borders(Borders::ALL)
                    .border_style(style),
            )
            .style(Style::default().fg(Color::White))
            .scroll((0, u16::try_from(horizontal_offset).unwrap_or(u16::MAX)));
        frame.render_widget(input, chunks[index]);
    }

    if app.is_logging_in() {
        let spinner = Paragraph::new(" Logging in...").style(Style::default().fg(Color::Yellow));
        frame.render_widget(spinner, chunks[3]);
    } else if let Some(ref err) = app.login.error {
        let error = Paragraph::new(format!(" Login failed: {err}"))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: true });
        frame.render_widget(error, chunks[3]);
    }
    let help = Paragraph::new(" Tab/↑↓: field  Enter: login  Esc: close")
        .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(help, chunks[4]);
}

pub(in crate::tui) fn draw_help_popup(frame: &mut ratatui::Frame) {
    let area = centered_rect(76, 23, frame.area());
    frame.render_widget(Clear, area);
    let help = Paragraph::new(vec![
        Line::from("a / paste   Add URL(s) or .dlc path (Ctrl+S: stage, Ctrl+P: paused)"),
        Line::from("/           Incremental search filter"),
        Line::from("1-6         Status filter tabs (All/Active/Queued/Done/Failed/Staged)"),
        Line::from("Esc         Clear active filter or close drawer / modal"),
        Line::from("↑ / ↓       Move selection (also j / k, PgUp / PgDn, g / G)"),
        Line::from("Enter/←/→   Expand or collapse package files"),
        Line::from("Space / p   Pause or resume downloads"),
        Line::from("S           Start selected staged file or package"),
        Line::from("P           Cycle selected package priority (Normal / High / Low)"),
        Line::from("i           Toggle inspector drawer (Tab switches tabs)"),
        Line::from("+ / -       Move item earlier or later in queue"),
        Line::from("d / D       Delete / delete immediately"),
        Line::from("r / R       Retry failed / reset progress"),
        Line::from("Alt+r       Verify completed/partial selection"),
        Line::from("s / c       Sort order / Config (attached: cycle duplicate policy)"),
        Line::from("e           Full scrollable error details"),
        Line::from("?           Toggle this help"),
        Line::from("q / Ctrl+c  Quit"),
    ])
    .block(
        Block::default()
            .title(" Keyboard help ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    )
    .style(Style::default().fg(Color::White));
    frame.render_widget(help, area);
}

pub(super) fn draw_error_detail_popup(frame: &mut ratatui::Frame, message: &str) {
    let desired_height = (frame.area().height.saturating_mul(3) / 5).max(12);
    let area = centered_rect(80, desired_height, frame.area());
    frame.render_widget(Clear, area);
    let details = Paragraph::new(message)
        .block(
            Block::default()
                .title(" Error details (Esc/e to close) ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Red)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(details, area);
}

pub(in crate::tui) fn draw_add_download_popup(
    frame: &mut ratatui::Frame,
    value: &str,
    cursor: usize,
    download_dir: &str,
) {
    let area = centered_rect(72, 10, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Add Download ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(3),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(" URL(s) or .dlc path — MEGA links / containers")
            .style(Style::default().fg(Color::Gray)),
        chunks[0],
    );

    let input_block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let input_inner = input_block.inner(chunks[1]);
    let (visible_url, cursor_col) = focused_url_input_view(value, cursor, input_inner.width);
    frame.render_widget(
        Paragraph::new(visible_url)
            .block(input_block)
            .style(Style::default().fg(Color::White)),
        chunks[1],
    );
    if let Some(cursor_col) = cursor_col
        && input_inner.height > 0
    {
        frame.set_cursor_position(Position::new(input_inner.x + cursor_col, input_inner.y));
    }

    let mut mega_count = 0usize;
    let mut dlc_count = 0usize;
    for candidate in extract_urls(value.trim()) {
        match DownloadSource::parse(&candidate) {
            Ok(DownloadSource::Mega(_)) => mega_count += 1,
            Ok(DownloadSource::Dlc(_)) => dlc_count += 1,
            Err(_) => {}
        }
    }
    let valid_count = mega_count + dlc_count;
    let detect_line = if value.trim().is_empty() {
        Line::from(Span::styled(
            " Source: waiting for MEGA URL, .dlc path, or paste",
            Style::default().fg(Color::DarkGray),
        ))
    } else if valid_count > 0 {
        let badge = match (mega_count > 0, dlc_count > 0) {
            (true, true) => "[MEGA + DLC] ",
            (false, true) => "[DLC] ",
            (true | false, false) => "[MEGA] ",
        };
        Line::from(vec![
            Span::styled(" Detected: ", Style::default().fg(Color::DarkGray)),
            Span::styled(badge, Style::default().fg(Color::Cyan)),
            Span::styled(
                format!(
                    "{valid_count} valid target{}",
                    if valid_count == 1 { "" } else { "s" }
                ),
                Style::default().fg(Color::Green),
            ),
        ])
    } else {
        Line::from(Span::styled(
            " Source: no valid MEGA URLs or .dlc paths detected yet",
            Style::default().fg(Color::Yellow),
        ))
    };
    frame.render_widget(Paragraph::new(detect_line), chunks[2]);

    let dest = if download_dir.is_empty() {
        "."
    } else {
        download_dir
    };
    let save_text = truncate_end(&format!(" Save to: {dest}"), usize::from(chunks[3].width));
    frame.render_widget(
        Paragraph::new(save_text).style(Style::default().fg(Color::Gray)),
        chunks[3],
    );

    let hint = truncate_end(
        " Enter: add   Ctrl+S: stage   Ctrl+P: add paused   Esc: cancel",
        usize::from(chunks[4].width),
    );
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(Color::DarkGray)),
        chunks[4],
    );
}

fn mask_password(value: &str) -> String {
    value.chars().map(|_| '*').collect()
}

pub(super) fn draw_config_popup(frame: &mut ratatui::Frame, app: &App) {
    let area = centered_rect(64, 18, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Config ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(3)])
        .split(inner);

    let rows = ConfigField::ALL.iter().map(|field| {
        let is_active = app.config.active_field == *field;
        let style = if is_active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        let value: Cow<'static, str> = match field {
            ConfigField::ChunksPerFile => Cow::Owned(app.config.config.chunks_per_file.to_string()),
            ConfigField::MegaChunksPerRequest => {
                Cow::Owned(app.config.config.mega_chunks_per_request.to_string())
            }
            ConfigField::ConcurrentFiles => {
                Cow::Owned(app.config.config.concurrent_files.to_string())
            }
            ConfigField::DuplicatePolicy => match app.config.config.effective_duplicate_policy() {
                crate::config::DuplicatePolicy::Skip => Cow::Borrowed("Skip"),
                crate::config::DuplicatePolicy::Rename => Cow::Borrowed("Rename"),
                crate::config::DuplicatePolicy::Overwrite => Cow::Borrowed("Overwrite"),
            },
            ConfigField::CleanupOnError => Cow::Borrowed(if app.config.config.cleanup_on_error {
                "Yes"
            } else {
                "No"
            }),
            ConfigField::MaxDownloadRate => app
                .config
                .config
                .max_download_bytes_per_sec
                .map_or(Cow::Borrowed("Unlimited"), |bps| {
                    Cow::Owned(format!("{}/s", crate::format_bytes(bps.get())))
                }),
            ConfigField::MinFreeBytes => {
                if app.config.config.min_free_bytes == 0 {
                    Cow::Borrowed("Disabled")
                } else {
                    Cow::Owned(crate::format_bytes(app.config.config.min_free_bytes).to_string())
                }
            }
            ConfigField::StartStaged => Cow::Borrowed(if app.config.config.start_staged {
                "Yes"
            } else {
                "No"
            }),
            ConfigField::AutoExtract => Cow::Borrowed(if app.archive_config.auto_extract {
                "Yes"
            } else {
                "No"
            }),
            ConfigField::DeleteAfterExtract => {
                Cow::Borrowed(if app.archive_config.delete_after_extract {
                    "Yes"
                } else {
                    "No"
                })
            }
        };

        let marker = if is_active { ">" } else { " " };
        Row::new([
            Cell::from(marker),
            Cell::from(field.label()),
            Cell::from(value),
        ])
        .style(style)
    });

    let table = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Length(22),
            Constraint::Min(14),
        ],
    );
    frame.render_widget(table, chunks[0]);

    let help = Paragraph::new(vec![
        Line::from("j/k: move  +/-: change  Space: toggle  Enter/Esc: close"),
        Line::from("Speed cap, staging, and archives apply now; concurrency on next task"),
    ])
    .wrap(Wrap { trim: true })
    .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(help, chunks[1]);
}

pub(super) fn draw_sort_popup(frame: &mut ratatui::Frame, app: &App) {
    let area = centered_rect(46, 10, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Sort ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(1)])
        .split(inner);

    let direction_active = app.sort.active_field == SortField::Direction;
    let rows = SortKey::ALL
        .iter()
        .map(|key| {
            let active = app.sort.active_field == SortField::Key(*key);
            let selected = app.sort.key == *key;
            let style = if active {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Row::new([
                Cell::from(if active { ">" } else { " " }),
                Cell::from(if selected { "*" } else { " " }),
                Cell::from(key.label()),
            ])
            .style(style)
        })
        .chain(std::iter::once(
            Row::new([
                Cell::from(if direction_active { ">" } else { " " }),
                Cell::from(" "),
                Cell::from(format!("Direction: {}", app.sort.direction.label())),
            ])
            .style(if direction_active {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            }),
        ));

    let table = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Length(2),
            Constraint::Min(20),
        ],
    );
    frame.render_widget(table, chunks[0]);

    let help = Paragraph::new(" j/k: move | Space/←/→: select | Enter: apply | Esc: close")
        .style(Style::default().fg(Color::DarkGray));
    frame.render_widget(help, chunks[1]);
}

pub(in crate::tui) fn draw_confirm_dialog(frame: &mut ratatui::Frame, prompt: String) {
    let area = centered_rect(58, 7, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Confirm ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = vec![
        Line::from(Span::styled(
            prompt,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "y/Enter: confirm   n/Esc: cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ];
    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        inner,
    );
}

fn confirm_file_name<'a>(app: &'a App, id: &'a crate::core::FileId) -> &'a str {
    app.visible_file_ref(id)
        .map_or(id.as_str(), |file| file.name())
}

fn confirm_package_name<'a>(app: &'a App, id: &crate::core::PackageId) -> Cow<'a, str> {
    app.core_state.packages().get(id).map_or_else(
        || Cow::Owned(id.to_string()),
        |package| Cow::Borrowed(package.display_name.as_str()),
    )
}

pub(super) fn draw_confirm_popup(frame: &mut ratatui::Frame, app: &App) {
    let (action, target, name): (&str, &str, Cow<'_, str>) = match &app.popup {
        Popup::Confirm(confirm) => {
            let (action, queue_target) = match confirm {
                ConfirmAction::Delete(target) => ("Delete", target),
                ConfirmAction::Reset(target) => ("Reset", target),
            };
            match queue_target {
                crate::tui::app::QueueTarget::File(id) => {
                    (action, "file", Cow::Borrowed(confirm_file_name(app, id)))
                }
                crate::tui::app::QueueTarget::Package(id) => {
                    (action, "package", confirm_package_name(app, id))
                }
            }
        }
        _ => ("Confirm", "item", Cow::Borrowed("")),
    };

    draw_confirm_dialog(
        frame,
        format!("{action} {target}: {}", truncate_end(&name, 36)),
    );
}

pub(super) fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width.min(area.width), height.min(area.height))
}
