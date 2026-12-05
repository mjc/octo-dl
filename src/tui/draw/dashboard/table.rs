use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

use crate::core::PackageStatus;
use crate::tui::dashboard::{FilterTab, tab_hitboxes, tab_label_text};
use crate::tui::package_name::PackageName;

use super::status::{focused_url_input_view, package_status_style, text_width};
use super::view::{
    DashboardFileStatusView, DashboardFileView, DashboardPackageView, DashboardView,
};
use super::{
    DashboardChrome, compact_label, highlight_fill_style, render_clipped_text, render_package_name,
    render_prefixed_truncated_text, render_text, render_truncated_text, selected_style,
};

#[derive(Clone, Copy)]
pub(in crate::tui::draw) struct TableColumns {
    pub(in crate::tui::draw) mode: TableLayoutMode,
    pub(super) item_start: usize,
    pub(in crate::tui::draw) item_width: usize,
    pub(super) src_start: usize,
    pub(in crate::tui::draw) src_width: usize,
    pub(super) bar_start: usize,
    pub(in crate::tui::draw) bar_width: usize,
    pub(super) pct_start: usize,
    pub(super) pct_width: usize,
    pub(super) size_start: usize,
    pub(in crate::tui::draw) size_width: usize,
    pub(super) rate_start: usize,
    pub(super) rate_width: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::tui::draw) enum TableLayoutMode {
    Wide,
    Compact,
    Tiny,
}

impl TableColumns {
    pub(in crate::tui::draw) fn for_width(content_width: usize, narrow: bool) -> Self {
        if !narrow && content_width >= 68 {
            let prefix_width = 6;
            let src_width = 4;
            let bar_width = 12;
            let pct_width = 4;
            let size_width = 11;
            let rate_width = 16;
            // Fixed overhead: prefix(6) + gap(1) + src(4) + gap(2) + bar(12) + sp(1) + pct(4) + gap(2) + size(11) + gap(2) + rate(16) = 61
            let right_block =
                1 + src_width + 2 + bar_width + 1 + pct_width + 2 + size_width + 2 + rate_width;
            let item_width = content_width.saturating_sub(prefix_width + right_block);
            let item_start = prefix_width;
            let src_start = item_start + item_width + 1;
            let bar_start = src_start + src_width + 2;
            let pct_start = bar_start + bar_width + 1;
            let size_start = pct_start + pct_width + 2;
            let rate_start = size_start + size_width + 2;
            return Self {
                mode: TableLayoutMode::Wide,
                item_start,
                item_width,
                src_start,
                src_width,
                bar_start,
                bar_width,
                pct_start,
                pct_width,
                size_start,
                size_width,
                rate_start,
                rate_width,
            };
        }

        if content_width >= 38 {
            let prefix_width = 5;
            let src_width = 1;
            let bar_width = 6;
            let pct_width = 4;
            let rate_width = 14;
            // Fixed overhead: prefix(5) + gap(1) + src(1) + gap(1) + bar(6) + sp(1) + pct(4) + gap(1) + rate(14) = 34
            let right_block = 1 + src_width + 1 + bar_width + 1 + pct_width + 1 + rate_width;
            let item_width = content_width.saturating_sub(prefix_width + right_block);
            let item_start = prefix_width;
            let src_start = item_start + item_width + 1;
            let bar_start = src_start + src_width + 1;
            let pct_start = bar_start + bar_width + 1;
            let rate_start = pct_start + pct_width + 1;
            return Self {
                mode: TableLayoutMode::Compact,
                item_start,
                item_width,
                src_start,
                src_width,
                bar_start,
                bar_width,
                pct_start,
                pct_width,
                size_start: rate_start,
                size_width: 0,
                rate_start,
                rate_width,
            };
        }

        let prefix_width = 5;
        let rate_width = if content_width >= 20 { 8 } else { 0 };
        let gap = usize::from(rate_width > 0);
        let item_width = content_width.saturating_sub(prefix_width + gap + rate_width);
        let item_start = prefix_width;
        let rate_start = item_start + item_width + gap;
        Self {
            mode: TableLayoutMode::Tiny,
            item_start,
            item_width,
            src_start: 0,
            src_width: 0,
            bar_start: 0,
            bar_width: 0,
            pct_start: 0,
            pct_width: 0,
            size_start: 0,
            size_width: 0,
            rate_start,
            rate_width,
        }
    }
}

pub(super) fn render_tabs_bar<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    chrome: &DashboardChrome<'_>,
    area: Rect,
    narrow: bool,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mut tabs_end_x = area.x;
    for (tab, rect) in tab_hitboxes(area, chrome.filter_counts, narrow) {
        if rect.width == 0 {
            continue;
        }
        let label = tab_label_text(tab, chrome.filter_counts, narrow);
        let active = tab == chrome.filter_tab;
        let full = if active {
            format!("[{label}]")
        } else {
            format!(" {label} ")
        };
        let style = tab_style(tab, active);
        let mut cursor = rect.x;
        render_clipped_text(
            frame,
            &mut cursor,
            rect.y,
            &mut usize::from(rect.width),
            &full,
            style,
        );
        tabs_end_x = rect.x.saturating_add(rect.width);
    }

    let right_limit = render_sort_inline(frame, view, area);
    render_filter_input_inline(frame, chrome, tabs_end_x, right_limit, area.y);
}

const fn tab_style(tab: FilterTab, active: bool) -> Style {
    if !active {
        return Style::new().fg(Color::DarkGray);
    }
    let color = match tab {
        FilterTab::All | FilterTab::Active => Color::Cyan,
        FilterTab::Queued => Color::Gray,
        FilterTab::Done => Color::Green,
        FilterTab::Failed => Color::Red,
        FilterTab::Staged => Color::Magenta,
    };
    Style::new().fg(color).add_modifier(Modifier::BOLD)
}

fn render_sort_inline<V: DashboardView + ?Sized>(frame: &mut Frame, view: &V, area: Rect) -> u16 {
    let right_edge = area.x.saturating_add(area.width);
    let Some((key, arrow)) = view.sort_inline() else {
        return right_edge;
    };
    let label = format!("sort: {key} {arrow}");
    let width = u16::try_from(text_width(&label)).unwrap_or(u16::MAX);
    if width.saturating_add(2) > area.width {
        return right_edge;
    }
    let start_x = right_edge.saturating_sub(width);
    let mut cursor = start_x;
    render_text(
        frame,
        &mut cursor,
        area.y,
        "sort: ",
        Style::default().fg(Color::DarkGray),
    );
    render_text(
        frame,
        &mut cursor,
        area.y,
        key,
        Style::default().fg(Color::Gray),
    );
    render_text(
        frame,
        &mut cursor,
        area.y,
        " ",
        Style::default().fg(Color::Gray),
    );
    render_text(
        frame,
        &mut cursor,
        area.y,
        arrow,
        Style::default().fg(Color::Cyan),
    );
    start_x.saturating_sub(2)
}

fn render_filter_input_inline(
    frame: &mut Frame,
    chrome: &DashboardChrome<'_>,
    tabs_end_x: u16,
    right_limit: u16,
    y: u16,
) {
    let start_x = tabs_end_x.saturating_add(2);
    let avail = right_limit.saturating_sub(start_x);
    if avail < 6 {
        return;
    }

    if chrome.filter_editing {
        let mut cursor = start_x;
        render_text(
            frame,
            &mut cursor,
            y,
            "/",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
        let input_width = avail.saturating_sub(1);
        let (visible, cursor_col) =
            focused_url_input_view(chrome.filter_query, chrome.filter_cursor, input_width);
        let mut remaining = usize::from(input_width);
        render_clipped_text(
            frame,
            &mut cursor,
            y,
            &mut remaining,
            visible,
            Style::default().fg(Color::White),
        );
        if let Some(cursor_col) = cursor_col {
            frame.set_cursor_position(Position::new(
                start_x.saturating_add(1).saturating_add(cursor_col),
                y,
            ));
        }
        return;
    }

    if !chrome.filter_query.is_empty() {
        let mut cursor = start_x;
        let mut remaining = usize::from(avail);
        render_clipped_text(
            frame,
            &mut cursor,
            y,
            &mut remaining,
            "/",
            Style::default().fg(Color::Cyan),
        );
        render_clipped_text(
            frame,
            &mut cursor,
            y,
            &mut remaining,
            chrome.filter_query,
            Style::default().fg(Color::Yellow),
        );
        return;
    }

    if avail >= 8 {
        let mut cursor = start_x;
        render_text(
            frame,
            &mut cursor,
            y,
            "/:filter",
            Style::default().fg(Color::DarkGray),
        );
    }
}

pub(super) fn render_table_header(frame: &mut Frame, area: Rect, narrow: bool) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let cols = TableColumns::for_width(usize::from(area.width), narrow);
    if cols.mode == TableLayoutMode::Tiny {
        return;
    }
    let header_style = Style::default()
        .fg(Color::DarkGray)
        .add_modifier(Modifier::BOLD);
    render_col_text(
        frame,
        area.x,
        area.y,
        cols.item_start,
        "ITEM",
        cols.item_width,
        header_style,
    );
    match cols.mode {
        TableLayoutMode::Wide => {
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.src_start,
                "SRC",
                cols.src_width,
                header_style,
            );
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.bar_start,
                "PROGRESS",
                cols.bar_width + 1 + cols.pct_width,
                header_style,
            );
            render_col_right(
                frame,
                area.x,
                area.y,
                cols.size_start,
                cols.size_width,
                "SIZE",
                header_style,
            );
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.rate_start,
                "RATE / STATE",
                cols.rate_width,
                header_style,
            );
        }
        TableLayoutMode::Compact => {
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.src_start,
                "S",
                cols.src_width,
                header_style,
            );
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.bar_start,
                "PROG",
                cols.bar_width + 1 + cols.pct_width,
                header_style,
            );
            render_col_text(
                frame,
                area.x,
                area.y,
                cols.rate_start,
                "RATE / STATE",
                cols.rate_width,
                header_style,
            );
        }
        TableLayoutMode::Tiny => {}
    }
}

fn render_priority_badge(
    frame: &mut Frame,
    priority: crate::core::PackagePriority,
    cursor: &mut u16,
    y: u16,
    available_width: usize,
    selected: bool,
) -> usize {
    match priority {
        crate::core::PackagePriority::High if available_width > 7 => {
            render_text(
                frame,
                cursor,
                y,
                "[HIGH] ",
                selected_style(
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    selected,
                ),
            );
            available_width.saturating_sub(7)
        }
        crate::core::PackagePriority::Low if available_width > 6 => {
            render_text(
                frame,
                cursor,
                y,
                "[LOW] ",
                selected_style(Style::default().fg(Color::DarkGray), selected),
            );
            available_width.saturating_sub(6)
        }
        crate::core::PackagePriority::High
        | crate::core::PackagePriority::Normal
        | crate::core::PackagePriority::Low => available_width,
    }
}

pub(super) fn render_package_row(
    frame: &mut Frame,
    package: &DashboardPackageView<'_>,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
    narrow: bool,
) {
    if content_width < 5 {
        return;
    }
    let cols = TableColumns::for_width(content_width, narrow);
    let (mut icon, mut color) = package_status_style(package.status, package.percent);
    if package.verifying {
        icon = "\u{25d0}";
        color = Color::Yellow;
    } else if package.active {
        icon = "\u{25cf}";
        color = Color::Cyan;
    }
    let marker = if package.present_files > 1 {
        if package.expanded {
            "\u{25be}"
        } else {
            "\u{25b8}"
        }
    } else {
        " "
    };

    render_row_prefix(frame, x, y, cols.mode, selected, marker, icon, color);

    let item_style = selected_style(Style::default().fg(color), selected);
    let name = PackageName::new(package.display_name, package.folder_label);
    let mut name_cursor = x.saturating_add(u16::try_from(cols.item_start).unwrap_or(u16::MAX));
    let name_width = render_priority_badge(
        frame,
        package.priority,
        &mut name_cursor,
        y,
        cols.item_width,
        selected,
    );
    render_package_name(frame, &name, &mut name_cursor, y, name_width, item_style);

    let src = if cols.mode == TableLayoutMode::Compact {
        package.source_kind.compact_badge()
    } else {
        package.source_kind.badge()
    };
    let size_text = format_size_column(
        package.downloaded_bytes,
        package.total_bytes,
        package.percent == 100,
    );
    let state_text = format_package_state(package, narrow);
    let state_color = if package.verifying {
        Color::Yellow
    } else if package.active {
        Color::Cyan
    } else if package.status.is_failed() {
        Color::Red
    } else if package.status.is_staged() {
        Color::Magenta
    } else if package.status == PackageStatus::Complete
        || (package.present_files > 0 && package.completed_files == package.present_files)
    {
        Color::Green
    } else {
        Color::DarkGray
    };

    render_trailing_columns(
        frame,
        x,
        y,
        &cols,
        TrailingRowData {
            src,
            percent: package.percent,
            bar_color: color,
            size_text: &size_text,
            state_text: &state_text,
            state_color,
        },
        selected,
    );
}

pub(super) fn render_file_row(
    frame: &mut Frame,
    file: &DashboardFileView<'_>,
    x: u16,
    y: u16,
    content_width: usize,
    selected: bool,
    narrow: bool,
) {
    if content_width < 5 {
        return;
    }
    let cols = TableColumns::for_width(content_width, narrow);
    let (icon, color) = match file.status {
        DashboardFileStatusView::Downloading => ("\u{25cf}", Color::Cyan),
        DashboardFileStatusView::Verifying => ("\u{25d0}", Color::Yellow),
        DashboardFileStatusView::Queued => ("\u{00b7}", Color::DarkGray),
        DashboardFileStatusView::Staged => ("\u{25c7}", Color::Magenta),
        DashboardFileStatusView::Complete => ("\u{2713}", Color::Green),
        DashboardFileStatusView::Error(_) => ("\u{2717}", Color::Red),
    };

    render_row_prefix(frame, x, y, cols.mode, selected, " ", icon, color);

    let item_style = selected_style(Style::default().fg(color), selected);
    let indent_width = if file.indented && cols.item_width > 4 {
        2
    } else {
        0
    };
    let mut name_cursor = x.saturating_add(u16::try_from(cols.item_start).unwrap_or(u16::MAX));
    if indent_width > 0 {
        render_text(
            frame,
            &mut name_cursor,
            y,
            "  ",
            highlight_fill_style(selected),
        );
    }
    let name_max = cols.item_width.saturating_sub(indent_width);
    let compact_prefix = file
        .include_package
        .then_some(file.package_label)
        .flatten()
        .map(compact_label);
    if let Some(compact) = compact_prefix {
        let natural = 3 + text_width(compact) + text_width(file.name);
        render_prefixed_truncated_text(
            frame,
            &mut name_cursor,
            y,
            compact,
            file.name,
            natural,
            name_max,
            item_style,
        );
    } else {
        render_truncated_text(frame, &mut name_cursor, y, file.name, name_max, item_style);
    }

    let pct = crate::format::percent(file.downloaded, file.size);
    let src = if cols.mode == TableLayoutMode::Compact {
        file.source_kind.compact_badge()
    } else {
        file.source_kind.badge()
    };
    let complete = match file.status {
        DashboardFileStatusView::Complete => true,
        DashboardFileStatusView::Queued
        | DashboardFileStatusView::Staged
        | DashboardFileStatusView::Downloading
        | DashboardFileStatusView::Verifying
        | DashboardFileStatusView::Error(_) => false,
    };
    let size_text = format_size_column(file.downloaded, file.size, complete);
    let state_text = format_file_state(file, narrow);
    let state_color = match file.status {
        DashboardFileStatusView::Downloading => Color::Cyan,
        DashboardFileStatusView::Verifying => Color::Yellow,
        DashboardFileStatusView::Complete => Color::Green,
        DashboardFileStatusView::Error(_) => Color::Red,
        DashboardFileStatusView::Staged => Color::Magenta,
        DashboardFileStatusView::Queued => Color::DarkGray,
    };

    render_trailing_columns(
        frame,
        x,
        y,
        &cols,
        TrailingRowData {
            src,
            percent: pct,
            bar_color: color,
            size_text: &size_text,
            state_text: &state_text,
            state_color,
        },
        selected,
    );
}

#[derive(Clone, Copy)]
struct TrailingRowData<'a> {
    src: &'a str,
    percent: u64,
    bar_color: Color,
    size_text: &'a str,
    state_text: &'a str,
    state_color: Color,
}

fn render_trailing_columns(
    frame: &mut Frame,
    x: u16,
    y: u16,
    cols: &TableColumns,
    data: TrailingRowData<'_>,
    selected: bool,
) {
    let muted = selected_style(Style::default().fg(Color::DarkGray), selected);
    let state_style = selected_style(Style::default().fg(data.state_color), selected);
    let bar_fill = selected_style(Style::default().fg(data.bar_color), selected);

    match cols.mode {
        TableLayoutMode::Wide => {
            render_col_text(frame, x, y, cols.src_start, data.src, cols.src_width, muted);
            render_bar_and_pct(
                frame,
                Position::new(x, y),
                cols,
                data.percent,
                bar_fill,
                muted,
                selected,
            );
            render_col_right(
                frame,
                x,
                y,
                cols.size_start,
                cols.size_width,
                data.size_text,
                muted,
            );
            render_col_text(
                frame,
                x,
                y,
                cols.rate_start,
                data.state_text,
                cols.rate_width,
                state_style,
            );
        }
        TableLayoutMode::Compact => {
            render_col_text(frame, x, y, cols.src_start, data.src, cols.src_width, muted);
            render_bar_and_pct(
                frame,
                Position::new(x, y),
                cols,
                data.percent,
                bar_fill,
                muted,
                selected,
            );
            render_col_text(
                frame,
                x,
                y,
                cols.rate_start,
                data.state_text,
                cols.rate_width,
                state_style,
            );
        }
        TableLayoutMode::Tiny => {
            if cols.rate_width > 0 {
                render_col_text(
                    frame,
                    x,
                    y,
                    cols.rate_start,
                    data.state_text,
                    cols.rate_width,
                    state_style,
                );
            }
        }
    }
}

fn render_bar_and_pct(
    frame: &mut Frame,
    origin: Position,
    cols: &TableColumns,
    percent: u64,
    fill_style: Style,
    pct_style: Style,
    selected: bool,
) {
    let x = origin.x;
    let y = origin.y;
    let filled = usize::try_from(percent.min(100))
        .unwrap_or(100)
        .saturating_mul(cols.bar_width)
        / 100;
    let empty_style = highlight_fill_style(selected).fg(Color::DarkGray);
    let mut cursor = x.saturating_add(u16::try_from(cols.bar_start).unwrap_or(u16::MAX));
    for idx in 0..cols.bar_width {
        if idx < filled {
            render_text(frame, &mut cursor, y, "\u{2588}", fill_style);
        } else {
            render_text(frame, &mut cursor, y, "\u{2591}", empty_style);
        }
    }
    let pct_str = format!("{percent:>3}%");
    render_col_text(
        frame,
        x,
        y,
        cols.pct_start,
        &pct_str,
        cols.pct_width,
        pct_style,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "Row prefix needs buffer coords, compact mode flag, selection, marker, and icon"
)]
fn render_row_prefix(
    frame: &mut Frame,
    x: u16,
    y: u16,
    mode: TableLayoutMode,
    selected: bool,
    marker: &str,
    icon: &str,
    icon_color: Color,
) {
    let accent_style = if selected {
        highlight_fill_style(true).fg(Color::Cyan)
    } else {
        Style::default()
    };
    let fill_style = highlight_fill_style(selected);
    let marker_style = selected_style(Style::default().fg(Color::Gray), selected);
    let icon_style = selected_style(Style::default().fg(icon_color), selected);
    let mut cursor = x;
    render_text(
        frame,
        &mut cursor,
        y,
        if selected { "\u{258c}" } else { " " },
        accent_style,
    );
    match mode {
        TableLayoutMode::Wide => {
            render_text(frame, &mut cursor, y, " ", fill_style);
            render_text(frame, &mut cursor, y, marker, marker_style);
            render_text(frame, &mut cursor, y, " ", fill_style);
            render_text(frame, &mut cursor, y, icon, icon_style);
            render_text(frame, &mut cursor, y, " ", fill_style);
        }
        TableLayoutMode::Compact | TableLayoutMode::Tiny => {
            render_text(frame, &mut cursor, y, marker, marker_style);
            render_text(frame, &mut cursor, y, " ", fill_style);
            render_text(frame, &mut cursor, y, icon, icon_style);
            render_text(frame, &mut cursor, y, " ", fill_style);
        }
    }
}

fn render_col_text(
    frame: &mut Frame,
    base_x: u16,
    y: u16,
    start: usize,
    text: &str,
    width: usize,
    style: Style,
) {
    if width == 0 {
        return;
    }
    let mut cursor = base_x.saturating_add(u16::try_from(start).unwrap_or(u16::MAX));
    render_truncated_text(frame, &mut cursor, y, text, width, style);
}

fn render_col_right(
    frame: &mut Frame,
    base_x: u16,
    y: u16,
    start: usize,
    width: usize,
    text: &str,
    style: Style,
) {
    if width == 0 {
        return;
    }
    let text_w = text_width(text);
    if text_w >= width {
        render_col_text(frame, base_x, y, start, text, width, style);
        return;
    }
    let pad = width - text_w;
    let mut cursor = base_x.saturating_add(u16::try_from(start + pad).unwrap_or(u16::MAX));
    render_text(frame, &mut cursor, y, text, style);
}

fn format_package_state(package: &DashboardPackageView<'_>, narrow: bool) -> String {
    if package.verifying {
        return "verify".to_string();
    }
    if package.active {
        if package.speed > 0 {
            let remaining = package.total_bytes.saturating_sub(package.downloaded_bytes);
            return format_rate_and_eta(package.speed, remaining, narrow);
        }
        return if package.speed_label.is_empty() {
            "active".to_string()
        } else {
            package.speed_label.to_string()
        };
    }
    if package.status.is_failed() {
        return if narrow {
            "failed".to_string()
        } else {
            "failed (e)".to_string()
        };
    }
    if package.status.is_staged() {
        return if narrow {
            "staged".to_string()
        } else if package.present_files > 1 {
            format!("{} staged (S)", package.present_files)
        } else {
            "staged (S)".to_string()
        };
    }
    if package.status == PackageStatus::Complete
        || (package.present_files > 0 && package.completed_files == package.present_files)
    {
        return if package.present_files > 1 {
            format!("{}/{} done", package.completed_files, package.present_files)
        } else {
            "done".to_string()
        };
    }
    if package.present_files > 1 {
        format!("{}/{} q", package.completed_files, package.present_files)
    } else {
        "queued".to_string()
    }
}

fn format_file_state(file: &DashboardFileView<'_>, narrow: bool) -> String {
    match file.status {
        DashboardFileStatusView::Verifying => "verify".to_string(),
        DashboardFileStatusView::Downloading => {
            if file.speed > 0 {
                let remaining = file.size.saturating_sub(file.downloaded);
                format_rate_and_eta(file.speed, remaining, narrow)
            } else {
                "active".to_string()
            }
        }
        DashboardFileStatusView::Queued => "queued".to_string(),
        DashboardFileStatusView::Staged => {
            if narrow {
                "staged".to_string()
            } else {
                "staged (S)".to_string()
            }
        }
        DashboardFileStatusView::Complete => "done".to_string(),
        DashboardFileStatusView::Error(message) => {
            if narrow || message.is_empty() {
                "failed".to_string()
            } else {
                message.to_string()
            }
        }
    }
}

pub(super) fn format_rate_and_eta(speed: u64, remaining_bytes: u64, narrow: bool) -> String {
    let mut out = format!("{}/s", format_compact_bytes(speed));
    if !narrow && remaining_bytes > 0 && speed > 0 {
        let secs = remaining_bytes / speed;
        let _ = write!(out, " {}", format_compact_eta(secs));
    }
    out
}

fn format_size_column(downloaded: u64, total: u64, complete: bool) -> String {
    if complete || (total > 0 && downloaded >= total) || downloaded == 0 {
        return format_compact_bytes(total);
    }
    format!(
        "{}/{}",
        format_compact_bytes(downloaded),
        format_compact_bytes(total)
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Compact dashboard byte columns prioritize readable fixed-width units"
)]
pub(super) fn format_compact_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    const TB: f64 = 1024.0 * GB;

    let value = bytes as f64;
    if value >= TB {
        format!("{:.1}T", value / TB)
    } else if value >= GB {
        format!("{:.1}G", value / GB)
    } else if value >= MB {
        format!("{:.1}M", value / MB)
    } else if value >= KB {
        format!("{:.0}K", value / KB)
    } else {
        format!("{bytes}B")
    }
}

fn format_compact_eta(secs: u64) -> String {
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3600 {
        format!("{}h", secs / 3600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}
