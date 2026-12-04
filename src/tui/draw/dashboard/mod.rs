use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, ListState, Paragraph};

use crate::format::{decimal_len, decimal_str};
use crate::tui::app::{App, Popup};
use crate::tui::dashboard::{
    DashboardChrome, DashboardLayout, DashboardUiMode, DownloadDashboardState, clamp_selection,
    dashboard_layout_with_prompt,
};
#[cfg(test)]
use crate::tui::dashboard::{DashboardFileRow, package_label_for_file_ref};
use crate::tui::package_name::{PackageName, compact_label};

mod status;
#[cfg(test)]
mod tests;
mod view;

#[cfg(test)]
pub(in crate::tui::draw) use status::dashboard_status_line_view;
#[cfg(test)]
use status::{StatusSegmentKind, fit_status_segments, status_line_policy};
use status::{
    aggregate_progress_label_view, controls_label_view,
    dashboard_status_line_view_with_counts_and_override, focused_url_input_view,
    package_status_style, truncate_prefix_by_width,
};
pub(in crate::tui::draw) use status::{text_width, truncate_end};
use view::{
    DashboardActivityCounts, DashboardFileStatusView, DashboardFileView, DashboardPackageView,
    DashboardRowView, DashboardView, ListViewport,
};

pub(in crate::tui::draw) fn draw_interactive_dashboard(frame: &mut Frame, app: &mut App) {
    app.ensure_visible_rows_cache();
    let url_input_active = app.popup == Popup::None && app.url_input_active;
    let layout = dashboard_layout_with_prompt(frame.area(), url_input_active);
    let row_count = app.cached_visible_rows().len();
    let viewport = sync_list_viewport(
        &mut app.file_list_state,
        row_count,
        usize::from(layout.list.height),
    );
    let chrome = DashboardChrome {
        url_input: app.url_input.value(),
        url_input_cursor: app.url_input.cursor(),
        url_input_active: app.url_input_active,
        status_override: None,
    };
    draw_dashboard_view(frame, app, &chrome, &layout, viewport);
}

pub fn draw_dashboard(
    frame: &mut Frame,
    state: &DownloadDashboardState,
    chrome: &DashboardChrome<'_>,
    list_state: &mut ListState,
) {
    let url_input_active = state.popup == Popup::None && chrome.url_input_active;
    let layout = dashboard_layout_with_prompt(frame.area(), url_input_active);
    let viewport = sync_list_viewport(
        list_state,
        state.rows.len(),
        usize::from(layout.list.height),
    );
    draw_dashboard_view(frame, state, chrome, &layout, viewport);
}

fn sync_list_viewport(
    list_state: &mut ListState,
    row_count: usize,
    visible_height: usize,
) -> ListViewport {
    clamp_selection(list_state, row_count);
    let selected = list_state.selected();
    if row_count == 0 || visible_height == 0 {
        return ListViewport {
            selected,
            offset: 0,
        };
    }
    if let Some(selected) = selected {
        let offset = list_state.offset_mut();
        if selected < *offset {
            *offset = selected;
        } else if selected >= offset.saturating_add(visible_height) {
            *offset = selected.saturating_sub(visible_height.saturating_sub(1));
        }
    }
    let offset = list_state.offset().min(row_count.saturating_sub(1));
    *list_state.offset_mut() = offset;
    ListViewport { selected, offset }
}

fn draw_dashboard_view<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    chrome: &DashboardChrome<'_>,
    layout: &DashboardLayout,
    viewport: ListViewport,
) {
    let activity_counts = view.activity_counts();
    render_header(frame, view, activity_counts, layout.header, layout.narrow);
    render_hairline(frame, layout.header_rule);

    let show_url_input = *view.popup() == Popup::None && chrome.url_input_active;
    if show_url_input {
        render_dashboard_url_input(frame, chrome, layout.progress);
    } else {
        render_aggregate_progress(frame, view, activity_counts, layout.progress, layout.narrow);
    }

    draw_dashboard_list_view(frame, view, viewport, layout.list);
    render_hairline(frame, layout.footer_rule);

    if layout.status.height > 0 {
        let status_line = Paragraph::new(Line::from(
            dashboard_status_line_view_with_counts_and_override(
                view,
                activity_counts,
                layout.status.width,
                viewport.selected,
                chrome.status_override,
            ),
        ))
        .style(Style::default().fg(Color::White));
        frame.render_widget(status_line, layout.status);
    }

    if layout.controls.height > 0 {
        let controls = controls_label_view(view, chrome, layout.controls.width);
        let controls_bar = Paragraph::new(controls)
            .style(Style::default().fg(Color::DarkGray))
            .alignment(Alignment::Center);
        frame.render_widget(controls_bar, layout.controls);
    }
}

fn render_hairline(frame: &mut Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rule = "\u{2500}".repeat(usize::from(area.width));
    let style = Style::default().fg(Color::DarkGray);
    frame.buffer_mut().set_string(area.x, area.y, rule, style);
}

fn header_left_spans<V: DashboardView + ?Sized>(
    view: &V,
    api_port: Option<u16>,
    width: usize,
    narrow: bool,
) -> (Vec<Span<'static>>, usize) {
    let accent = if view.paused() {
        Color::Yellow
    } else {
        Color::Cyan
    };
    let title = match view.ui_mode() {
        DashboardUiMode::Headless => " octo-dl headless",
        DashboardUiMode::Tui => " octo-dl",
        DashboardUiMode::Attached => " octo-dl attached",
    };

    let mut spans = vec![Span::styled(
        title,
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )];
    let mut left_width = text_width(title);

    if let Some(port) = api_port {
        let api_label = format!("  api :{port}");
        let label_width = text_width(&api_label);
        if left_width + label_width + 4 <= width {
            left_width += label_width;
            spans.push(Span::styled(
                api_label,
                Style::default().fg(Color::DarkGray),
            ));
        }
    }

    if !narrow {
        let (auth_text, auth_color) = if view.authenticated() {
            (" · mega \u{2713}", Color::Green)
        } else if view.logging_in() {
            (" · mega ...", Color::Yellow)
        } else {
            (" · mega unauth", Color::DarkGray)
        };
        let auth_width = text_width(auth_text);
        if left_width + auth_width + 12 <= width {
            left_width += auth_width;
            spans.push(Span::styled(auth_text, Style::default().fg(auth_color)));
        }
    }
    (spans, left_width)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "CPU usage is a display-only percentage capped to the header range"
)]
fn header_right_parts<V: DashboardView + ?Sized>(
    view: &V,
    counts: DashboardActivityCounts,
    width: usize,
    narrow: bool,
) -> Vec<(String, Color)> {
    let totals = view.totals();
    let metrics = view.metrics();
    let mut parts = Vec::new();
    if view.paused() {
        parts.push(("PAUSED".to_string(), Color::Yellow));
    }
    if totals.current_speed > 0 {
        let mut speed = String::with_capacity(20);
        speed.push_str("\u{2193} ");
        push_byte_label(&mut speed, totals.current_speed);
        speed.push_str("/s");
        parts.push((speed, Color::Cyan));
    }

    let active = counts.downloading + counts.verifying;
    if active > 0 || counts.queued > 0 || counts.error_count > 0 {
        let mut summary = Vec::new();
        if active > 0 {
            summary.push(format!("{active} active"));
        }
        if counts.queued > 0 {
            summary.push(format!("{queued} queued", queued = counts.queued));
        }
        if counts.error_count > 0 {
            summary.push(format!("{failed} failed", failed = counts.error_count));
        }
        let color = if counts.error_count > 0 {
            Color::Red
        } else {
            Color::Gray
        };
        parts.push((summary.join(" · "), color));
    } else if !narrow {
        parts.push(("idle".to_string(), Color::DarkGray));
    }

    if let Some(sort_label) = view.sort_label()
        && !narrow
    {
        parts.push((format!("sort: {sort_label}"), Color::DarkGray));
    }

    if !narrow && width >= 100 {
        let mut sys_label = String::with_capacity(24);
        let _ = write!(sys_label, "{}% cpu · ", (metrics.cpu_usage as u16).min(999));
        push_byte_label(&mut sys_label, metrics.memory_rss);
        parts.push((sys_label, Color::DarkGray));
    }
    parts
}

fn render_header<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    counts: DashboardActivityCounts,
    area: Rect,
    narrow: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let metrics = view.metrics();
    let (left_spans, left_width) = header_left_spans(view, metrics.api_port, width, narrow);
    let right_parts = header_right_parts(view, counts, width, narrow);

    let mut right_spans: Vec<Span<'_>> = Vec::new();
    let mut right_width = 0usize;
    let available_for_right = width.saturating_sub(left_width + 2);
    for (text, color) in right_parts {
        let sep_width = usize::from(!right_spans.is_empty()) * 3;
        let part_width = text_width(&text);
        if right_width + sep_width + part_width > available_for_right {
            continue;
        }
        if !right_spans.is_empty() {
            right_spans.push(Span::styled("   ", Style::default()));
            right_width += 3;
        }
        right_width += part_width;
        right_spans.push(Span::styled(text, Style::default().fg(color)));
    }

    frame.render_widget(Paragraph::new(Line::from(left_spans)), area);
    if !right_spans.is_empty() {
        let right_x = area
            .x
            .saturating_add(area.width)
            .saturating_sub(u16::try_from(right_width + 1).unwrap_or(u16::MAX));
        if right_x
            > area
                .x
                .saturating_add(u16::try_from(left_width).unwrap_or(u16::MAX))
        {
            frame.render_widget(
                Paragraph::new(Line::from(right_spans)),
                Rect::new(
                    right_x,
                    area.y,
                    u16::try_from(right_width).unwrap_or(u16::MAX),
                    1,
                ),
            );
        }
    }
}

#[cfg(test)]
pub(super) fn draw_dashboard_file_list(
    frame: &mut Frame,
    state: &DownloadDashboardState,
    list_state: &mut ListState,
    area: Rect,
) {
    let block = Block::default().borders(Borders::ALL);
    let inner = block.inner(area);
    let visible_height = usize::from(inner.height);
    let viewport = sync_list_viewport(list_state, state.rows.len(), visible_height);
    draw_dashboard_list_view(frame, state, viewport, area);
}

fn render_dashboard_url_input(frame: &mut Frame, chrome: &DashboardChrome<'_>, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let url_block = Block::default()
        .title(" Add URL(s): editing ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let url_inner = url_block.inner(area);
    let (url_value, cursor_col) =
        focused_url_input_view(chrome.url_input, chrome.url_input_cursor, url_inner.width);
    frame.render_widget(
        Paragraph::new(url_value)
            .block(url_block)
            .style(Style::default().fg(Color::White)),
        area,
    );
    if let Some(cursor_col) = cursor_col
        && url_inner.height > 0
    {
        frame.set_cursor_position(Position::new(url_inner.x + cursor_col, url_inner.y));
    }
}

fn draw_dashboard_list_view<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    viewport: ListViewport,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rows_len = view.row_count();
    if rows_len == 0 {
        frame.render_widget(
            Paragraph::new("No files queued. Press a to add download URLs.")
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center),
            area,
        );
        return;
    }

    let visible_height = usize::from(area.height);
    let content_width = usize::from(area.width);
    view.render_rows(viewport.offset, visible_height, &mut |row_index, row| {
        let line = row_index.saturating_sub(viewport.offset);
        let y = area.y + u16::try_from(line).unwrap_or(0);
        let selected_row = viewport.selected == Some(row_index);
        let fill_style = highlight_fill_style(selected_row);
        let buf = frame.buffer_mut();
        for col in area.x..area.x.saturating_add(area.width) {
            if let Some(cell) = buf.cell_mut((col, y)) {
                cell.set_char(' ').set_style(fill_style);
            }
        }
        match row {
            Some(DashboardRowView::Package(package)) => {
                render_package_row(frame, &package, area.x, y, content_width, selected_row);
            }
            Some(DashboardRowView::File(file)) => {
                render_file_row(frame, &file, area.x, y, content_width, selected_row);
            }
            None => {}
        }
    });
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "A floating-point ratio keeps the bar fill and percent label consistent"
)]
fn render_aggregate_progress<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    counts: DashboardActivityCounts,
    area: Rect,
    narrow: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let totals = view.totals();
    let ratio = if totals.total_size > 0 {
        (totals.total_downloaded as f64 / totals.total_size as f64).min(1.0)
    } else {
        0.0
    };
    let pct = (ratio * 100.0) as u16;
    let width = usize::from(area.width);
    let label = aggregate_progress_label_view(view, counts, pct, area.width);
    let label_width = text_width(&label);

    let bar_width = if !narrow && width >= label_width + 16 {
        12
    } else if width >= label_width + 10 {
        6
    } else {
        0
    };

    let mut cursor = area.x;
    render_text(frame, &mut cursor, area.y, " ", Style::default());
    let mut remaining = width.saturating_sub(2);
    if bar_width > 0 && remaining > bar_width + 2 {
        let filled = ((ratio * bar_width as f64) as usize).min(bar_width);
        let fill_color = if view.paused() {
            Color::Yellow
        } else if pct == 100 && totals.files_total > 0 {
            Color::Green
        } else {
            Color::Cyan
        };
        for idx in 0..bar_width {
            let (glyph, color) = if idx < filled {
                ("\u{2588}", fill_color)
            } else {
                ("\u{2591}", Color::DarkGray)
            };
            render_clipped_text(
                frame,
                &mut cursor,
                area.y,
                &mut remaining,
                glyph,
                Style::default().fg(color),
            );
        }
        render_clipped_text(
            frame,
            &mut cursor,
            area.y,
            &mut remaining,
            "  ",
            Style::default(),
        );
    }
    render_clipped_text(
        frame,
        &mut cursor,
        area.y,
        &mut remaining,
        &label,
        Style::default().fg(Color::White),
    );
}

fn render_file_row(
    frame: &mut Frame,
    file: &DashboardFileView<'_>,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
) {
    if content_width < 5 {
        return;
    }
    let (icon, color) = match file.status {
        DashboardFileStatusView::Downloading => ("\u{25cf}", Color::Yellow),
        DashboardFileStatusView::Verifying => ("\u{25cf}", Color::Blue),
        DashboardFileStatusView::Queued => ("\u{25cb}", Color::DarkGray),
        DashboardFileStatusView::Complete => ("\u{2713}", Color::Green),
        DashboardFileStatusView::Error(_) => ("\u{2717}", Color::Red),
    };
    let detail_color = if file.status.is_verifying() {
        Color::Blue
    } else if file.status.is_downloading() {
        Color::Yellow
    } else {
        Color::DarkGray
    };
    let detail = FileDetail::from_view(file);
    let prefix_width = 5;
    let detail_width = detail
        .width()
        .min(content_width / 2)
        .min(content_width.saturating_sub(prefix_width));
    let compact_prefix = file
        .include_package
        .then_some(file.package_label)
        .flatten()
        .map(compact_label);
    let natural_name_width = compact_prefix.map_or_else(
        || text_width(file.name),
        |compact| 3 + text_width(compact) + text_width(file.name),
    );
    let slots = RowSlots::new(
        content_width,
        prefix_width,
        detail_width,
        natural_name_width,
    );
    let row_style = selected_style(Style::default().fg(color), selected);
    let detail_style = selected_style(Style::default().fg(detail_color), selected);
    let mut cursor = x;
    render_text(frame, &mut cursor, y, "   ", row_style);
    render_text(frame, &mut cursor, y, icon, row_style);
    render_text(frame, &mut cursor, y, " ", row_style);
    if let Some(compact) = compact_prefix {
        render_prefixed_truncated_text(
            frame,
            &mut cursor,
            y,
            compact,
            file.name,
            natural_name_width,
            slots.name_width,
            row_style,
        );
    } else {
        render_truncated_text(
            frame,
            &mut cursor,
            y,
            file.name,
            slots.name_width,
            row_style,
        );
    }
    cursor = cursor.saturating_add(u16::try_from(slots.filler_width).unwrap_or(u16::MAX));
    detail.render(frame, &mut cursor, y, slots.detail_width, detail_style);
}

#[cfg(test)]
fn render_dashboard_file_row(
    frame: &mut Frame,
    file: &DashboardFileRow,
    include_package: bool,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
) {
    let view = DashboardFileView {
        name: &file.name,
        size: file.size,
        downloaded: file.downloaded,
        speed: file.speed,
        status: DashboardFileStatusView::from_snapshot(&file.status),
        include_package,
        package_label: file.package_label.as_deref(),
    };
    render_file_row(frame, &view, x, y, content_width, selected);
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "The test adapter forwards the full dashboard row geometry"
)]
pub(super) fn render_app_file_row(
    frame: &mut Frame,
    app: &App,
    include_package: bool,
    file_id: &crate::core::FileId,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
) {
    let Some(file) = app.visible_file_ref(file_id) else {
        return;
    };
    let view = DashboardFileView {
        name: file.name(),
        size: file.size(),
        downloaded: file.downloaded(),
        speed: app.file_speed(file_id),
        status: DashboardFileStatusView::for_app_file(app, file),
        include_package,
        package_label: include_package
            .then(|| package_label_for_file_ref(app, file))
            .flatten(),
    };
    render_file_row(frame, &view, x, y, content_width, selected);
}

#[expect(
    clippy::too_many_arguments,
    reason = "The helper renders a prefixed file label directly into the frame buffer without allocation"
)]
fn render_prefixed_truncated_text(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    compact_prefix: &str,
    file_name: &str,
    natural_width: usize,
    max_width: usize,
    style: Style,
) {
    if max_width == 0 {
        return;
    }
    let parts = ["[", compact_prefix, "] ", file_name];
    if natural_width <= max_width {
        for part in parts {
            render_text(frame, x, y, part, style);
        }
        return;
    }
    if max_width <= 1 {
        render_text(frame, x, y, "\u{2026}", style);
        return;
    }
    let mut remaining = max_width - 1;
    for part in parts {
        if remaining == 0 {
            break;
        }
        let width = text_width(part);
        if width <= remaining {
            render_text(frame, x, y, part, style);
            remaining -= width;
        } else {
            let prefix = truncate_prefix_by_width(part, remaining);
            if !prefix.is_empty() {
                render_text(frame, x, y, prefix, style);
            }
            break;
        }
    }
    render_text(frame, x, y, "\u{2026}", style);
}

fn render_package_row(
    frame: &mut Frame,
    package: &DashboardPackageView<'_>,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
) {
    if content_width < 5 {
        return;
    }
    let (icon, mut color) = package_status_style(package.status, package.percent);
    if package.active {
        color = Color::Blue;
    }
    let marker = if package.present_files > 1 {
        if package.expanded { "-" } else { "+" }
    } else {
        " "
    };
    let detail = PackageDetail {
        completed: package.completed_files,
        present: package.present_files,
        downloaded: package.downloaded_bytes,
        total_bytes: package.total_bytes,
        percent: package.percent,
        speed_label: package.speed_label,
    };
    let prefix_width = 5;
    let detail_width = detail
        .width(content_width / 2)
        .min(content_width.saturating_sub(prefix_width));
    let name = PackageName::new(package.display_name, package.folder_label);
    let slots = RowSlots::new(content_width, prefix_width, detail_width, name.width());
    let row_style = selected_style(Style::default().fg(color), selected);
    let detail_style = selected_style(Style::default().fg(Color::DarkGray), selected);
    let mut cursor = x;
    render_text(frame, &mut cursor, y, " ", row_style);
    render_text(frame, &mut cursor, y, marker, row_style);
    render_text(frame, &mut cursor, y, " ", row_style);
    render_text(frame, &mut cursor, y, icon, row_style);
    render_text(frame, &mut cursor, y, " ", row_style);
    render_package_name(frame, &name, &mut cursor, y, slots.name_width, row_style);
    cursor = cursor.saturating_add(u16::try_from(slots.filler_width).unwrap_or(u16::MAX));
    detail.render(frame, &mut cursor, y, slots.detail_width, detail_style);
}

#[expect(
    clippy::struct_field_names,
    reason = "Each field is a distinct terminal column width"
)]
pub(super) struct RowSlots {
    pub(super) name_width: usize,
    pub(super) detail_width: usize,
    pub(super) filler_width: usize,
}

impl RowSlots {
    pub(super) fn new(
        content_width: usize,
        prefix_width: usize,
        detail_width: usize,
        natural_name_width: usize,
    ) -> Self {
        let name_limit = content_width
            .saturating_sub(prefix_width)
            .saturating_sub(detail_width)
            .saturating_sub(1);
        let name_width = natural_name_width.min(name_limit);
        let detail_width = detail_width.min(content_width.saturating_sub(prefix_width));
        let filler_width = content_width
            .saturating_sub(prefix_width)
            .saturating_sub(name_width)
            .saturating_sub(detail_width);
        Self {
            name_width,
            detail_width,
            filler_width,
        }
    }
}

fn highlight_fill_style(selected: bool) -> Style {
    if selected {
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    }
}

fn selected_style(style: Style, selected: bool) -> Style {
    if selected {
        let style = if style.fg == Some(Color::DarkGray) {
            style.fg(Color::White)
        } else {
            style
        };
        style.bg(Color::DarkGray).add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

fn render_text(frame: &mut Frame, x: &mut u16, y: u16, text: &str, style: Style) {
    frame.buffer_mut().set_string(*x, y, text, style);
    *x = x.saturating_add(u16::try_from(text_width(text)).unwrap_or(u16::MAX));
}

pub(super) fn render_truncated_text(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    value: &str,
    max_width: usize,
    style: Style,
) {
    if max_width == 0 {
        return;
    }
    if text_width(value) <= max_width {
        render_text(frame, x, y, value, style);
        return;
    }
    if max_width <= 1 {
        render_text(frame, x, y, "\u{2026}", style);
        return;
    }

    let prefix = truncate_prefix_by_width(value, max_width - 1);
    if !prefix.is_empty() {
        render_text(frame, x, y, prefix, style);
    }
    render_text(frame, x, y, "\u{2026}", style);
}

fn render_clipped_text(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    remaining: &mut usize,
    text: &str,
    style: Style,
) {
    if *remaining == 0 {
        return;
    }
    let width = text_width(text);
    if width <= *remaining {
        render_text(frame, x, y, text, style);
        *remaining -= width;
        return;
    }
    render_truncated_text(frame, x, y, text, *remaining, style);
    *remaining = 0;
}

pub(super) enum FileDetail<'a> {
    Borrowed(&'a str),
    Complete {
        size: u64,
    },
    Active {
        downloaded: u64,
        size: u64,
        pct: u64,
        suffix: ActiveDetailSuffix,
    },
}

pub(super) enum ActiveDetailSuffix {
    Active,
    Verify,
    Speed { bytes_per_sec: u64 },
}

impl<'a> FileDetail<'a> {
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "The active row displays a clamped approximate percent"
    )]
    fn from_view(file: &DashboardFileView<'a>) -> Self {
        let verifying = file.status.is_verifying();
        let size = file.size;
        let downloaded = file.downloaded;
        if verifying || file.status.is_downloading() {
            let pct = if size > 0 {
                ((downloaded as f64 / size as f64 * 100.0) as u64).min(100)
            } else {
                0
            };
            let suffix = if verifying {
                ActiveDetailSuffix::Verify
            } else if file.speed > 0 {
                ActiveDetailSuffix::Speed {
                    bytes_per_sec: file.speed,
                }
            } else {
                ActiveDetailSuffix::Active
            };
            return Self::Active {
                downloaded,
                size,
                pct,
                suffix,
            };
        }
        match file.status {
            DashboardFileStatusView::Queued => Self::Borrowed("queued"),
            DashboardFileStatusView::Complete => Self::Complete { size },
            DashboardFileStatusView::Error(message) => Self::Borrowed(message),
            DashboardFileStatusView::Downloading | DashboardFileStatusView::Verifying => {
                unreachable!("active status handled above")
            }
        }
    }

    pub(super) fn width(&self) -> usize {
        match self {
            Self::Borrowed(value) => text_width(value),
            Self::Complete { size } => byte_label_width(*size) + "  done".len(),
            Self::Active { pct, suffix, .. } => 1 + 10 + 2 + decimal_len(*pct) + 1 + suffix.width(),
        }
    }

    pub(super) fn render(
        &self,
        frame: &mut Frame,
        x: &mut u16,
        y: u16,
        max_width: usize,
        style: Style,
    ) {
        match self {
            Self::Borrowed(value) => render_truncated_text(frame, x, y, value, max_width, style),
            Self::Complete { size } => {
                let mut remaining = max_width;
                render_byte_label(frame, x, y, &mut remaining, *size, style);
                render_clipped_text(frame, x, y, &mut remaining, "  done", style);
            }
            Self::Active {
                downloaded,
                size,
                pct,
                suffix,
            } => render_active_file_detail(
                frame,
                x,
                y,
                max_width,
                *downloaded,
                *size,
                *pct,
                suffix,
                style,
            ),
        }
    }
}

impl ActiveDetailSuffix {
    fn width(&self) -> usize {
        match self {
            Self::Active | Self::Verify => 8,
            Self::Speed { bytes_per_sec } => 2 + byte_label_width(*bytes_per_sec) + 2,
        }
    }

    fn render(&self, frame: &mut Frame, x: &mut u16, y: u16, remaining: &mut usize, style: Style) {
        match self {
            Self::Active => render_clipped_text(frame, x, y, remaining, "  active", style),
            Self::Verify => render_clipped_text(frame, x, y, remaining, "  verify", style),
            Self::Speed { bytes_per_sec } => {
                render_clipped_text(frame, x, y, remaining, "  ", style);
                render_byte_label(frame, x, y, remaining, *bytes_per_sec, style);
                render_clipped_text(frame, x, y, remaining, "/s", style);
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "The renderer receives the current frame, cursor, geometry, and style explicitly"
)]
fn render_active_file_detail(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    max_width: usize,
    downloaded: u64,
    size: u64,
    pct: u64,
    suffix: &ActiveDetailSuffix,
    style: Style,
) {
    let mut remaining = max_width;
    render_clipped_text(frame, x, y, &mut remaining, "[", style);
    render_progress_bar_clipped(frame, x, y, &mut remaining, downloaded, size, 10, style);
    render_clipped_text(frame, x, y, &mut remaining, "] ", style);
    let mut pct_buf = [0_u8; 20];
    let pct_text = decimal_str(pct, &mut pct_buf);
    render_clipped_text(frame, x, y, &mut remaining, pct_text, style);
    render_clipped_text(frame, x, y, &mut remaining, "%", style);
    suffix.render(frame, x, y, &mut remaining, style);
}

#[expect(
    clippy::too_many_arguments,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "The helper maps a byte ratio to bounded terminal cells"
)]
fn render_progress_bar_clipped(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    remaining: &mut usize,
    downloaded: u64,
    total: u64,
    width: usize,
    style: Style,
) {
    if *remaining == 0 {
        return;
    }
    let filled = if total == 0 {
        0
    } else {
        (((downloaded as f64 / total as f64) * width as f64) as usize).min(width)
    };
    for index in 0..width {
        if *remaining == 0 {
            return;
        }
        let text = if index < filled {
            "\u{2588}"
        } else {
            "\u{2591}"
        };
        render_clipped_text(frame, x, y, remaining, text, style);
    }
}

pub(super) struct PackageDetail<'a> {
    pub(super) completed: usize,
    pub(super) present: usize,
    pub(super) downloaded: u64,
    pub(super) total_bytes: u64,
    pub(super) percent: u64,
    pub(super) speed_label: &'a str,
}

impl PackageDetail<'_> {
    fn width(&self, max_width: usize) -> usize {
        let full = self.full_width();
        if full <= max_width {
            full
        } else {
            self.compact_width().min(max_width)
        }
    }

    pub(super) fn full_width(&self) -> usize {
        decimal_len(self.completed as u64)
            + 1
            + decimal_len(self.present as u64)
            + " files  ".len()
            + byte_label_width(self.downloaded)
            + " / ".len()
            + byte_label_width(self.total_bytes)
            + "  ".len()
            + 3
            + "%  ".len()
            + text_width(self.speed_label)
    }

    pub(super) fn compact_width(&self) -> usize {
        decimal_len(self.completed as u64)
            + 1
            + decimal_len(self.present as u64)
            + "  ".len()
            + byte_label_width(self.total_bytes)
            + "  ".len()
            + 3
            + "%  ".len()
            + text_width(self.speed_label)
    }

    pub(super) fn render(
        &self,
        frame: &mut Frame,
        x: &mut u16,
        y: u16,
        max_width: usize,
        style: Style,
    ) {
        let mut remaining = max_width;
        self.render_count(frame, x, y, &mut remaining, style);
        if self.full_width() <= max_width {
            render_clipped_text(frame, x, y, &mut remaining, " files  ", style);
            render_byte_label(frame, x, y, &mut remaining, self.downloaded, style);
            render_clipped_text(frame, x, y, &mut remaining, " / ", style);
        } else {
            render_clipped_text(frame, x, y, &mut remaining, "  ", style);
        }
        render_byte_label(frame, x, y, &mut remaining, self.total_bytes, style);
        render_clipped_text(frame, x, y, &mut remaining, "  ", style);
        render_padded_percent(frame, x, y, &mut remaining, self.percent, style);
        render_clipped_text(frame, x, y, &mut remaining, "%  ", style);
        render_clipped_text(frame, x, y, &mut remaining, self.speed_label, style);
    }

    fn render_count(
        &self,
        frame: &mut Frame,
        x: &mut u16,
        y: u16,
        remaining: &mut usize,
        style: Style,
    ) {
        let mut completed = [0_u8; 20];
        let mut present = [0_u8; 20];
        render_clipped_text(
            frame,
            x,
            y,
            remaining,
            decimal_str(self.completed as u64, &mut completed),
            style,
        );
        render_clipped_text(frame, x, y, remaining, "/", style);
        render_clipped_text(
            frame,
            x,
            y,
            remaining,
            decimal_str(self.present as u64, &mut present),
            style,
        );
    }
}

pub(super) fn render_package_name(
    frame: &mut Frame,
    name: &PackageName<'_>,
    x: &mut u16,
    y: u16,
    max_width: usize,
    style: Style,
) {
    let (prefix, value) = name.parts();
    if prefix.is_empty() {
        render_truncated_text(frame, x, y, value, max_width, style);
    } else {
        let mut remaining = max_width;
        render_clipped_text(frame, x, y, &mut remaining, prefix, style);
        render_clipped_text(frame, x, y, &mut remaining, value, style);
    }
}

pub(super) fn byte_label_width(bytes: u64) -> usize {
    crate::format::ByteParts::new(bytes).width()
}

fn push_byte_label(out: &mut String, bytes: u64) {
    crate::format::ByteParts::new(bytes).push_to(out);
}

pub(super) fn render_byte_label(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    remaining: &mut usize,
    bytes: u64,
    style: Style,
) {
    let label = crate::format::ByteParts::new(bytes);
    let mut whole = [0_u8; 20];
    render_clipped_text(
        frame,
        x,
        y,
        remaining,
        decimal_str(label.whole, &mut whole),
        style,
    );
    if let Some(frac) = label.fraction_digits() {
        render_clipped_text(frame, x, y, remaining, ".", style);
        let frac = std::str::from_utf8(&frac).expect("decimal digits are valid UTF-8");
        render_clipped_text(frame, x, y, remaining, frac, style);
    }
    render_clipped_text(frame, x, y, remaining, " ", style);
    render_clipped_text(frame, x, y, remaining, label.unit, style);
}

fn render_padded_percent(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    remaining: &mut usize,
    percent: u64,
    style: Style,
) {
    let percent_width = decimal_len(percent);
    for _ in percent_width..3 {
        render_clipped_text(frame, x, y, remaining, " ", style);
    }
    let mut pct = [0_u8; 20];
    render_clipped_text(
        frame,
        x,
        y,
        remaining,
        decimal_str(percent, &mut pct),
        style,
    );
}
