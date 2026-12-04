use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, ListState, Paragraph};
use rustc_hash::FxHashMap;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::core::PackageStatus;
use crate::tui::app::{App, Popup};
#[cfg(test)]
use crate::tui::dashboard::DashboardFileRow;
use crate::tui::dashboard::{
    DashboardChrome, DashboardFileStatus, DashboardLayout, DashboardMetrics, DashboardRow,
    DashboardUiMode, DownloadDashboardState, clamp_selection, dashboard_layout,
    package_label_for_file_ref,
};
use crate::tui::package_name::{PackageName, compact_label};
use crate::tui::package_stats::PackageDisplayStats;
use crate::tui::visible::TuiRow;

#[derive(Clone, Copy)]
struct ListViewport {
    selected: Option<usize>,
    offset: usize,
}

#[derive(Clone, Copy)]
pub(super) struct DashboardActivityCounts {
    file_count: usize,
    error_count: usize,
    downloading: usize,
    verifying: usize,
    queued: usize,
}

#[derive(Clone, Copy)]
pub(super) enum DashboardFileStatusView<'a> {
    Queued,
    Downloading,
    Verifying,
    Complete,
    Error(&'a str),
}

pub(super) struct DashboardFileView<'a> {
    name: &'a str,
    size: u64,
    downloaded: u64,
    speed: u64,
    status: DashboardFileStatusView<'a>,
    include_package: bool,
    package_label: Option<&'a str>,
}

pub(super) struct DashboardPackageView<'a> {
    display_name: &'a str,
    folder_label: Option<&'a str>,
    status: PackageStatus,
    active: bool,
    present_files: usize,
    completed_files: usize,
    downloaded_bytes: u64,
    total_bytes: u64,
    percent: u64,
    expanded: bool,
    speed_label: &'a str,
}

pub(super) enum DashboardRowView<'a> {
    Package(DashboardPackageView<'a>),
    File(DashboardFileView<'a>),
}

#[derive(Clone, Copy)]
pub(super) struct DashboardTotalsView {
    total_downloaded: u64,
    total_size: u64,
    files_completed: usize,
    files_total: usize,
    current_speed: u64,
}

pub(super) trait DashboardView {
    fn authenticated(&self) -> bool;
    fn paused(&self) -> bool;
    fn logging_in(&self) -> bool;
    fn read_only(&self) -> bool;
    fn ui_mode(&self) -> DashboardUiMode;
    fn popup(&self) -> Popup;
    fn sort_label(&self) -> Option<&str>;
    fn status(&self) -> &str;
    fn metrics(&self) -> DashboardMetrics;
    fn totals(&self) -> DashboardTotalsView;
    fn row_count(&self) -> usize;
    fn activity_counts(&self) -> DashboardActivityCounts;
    fn selected_error_message(&self, index: usize) -> Option<&str>;
    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    );
}

impl DashboardView for App {
    fn authenticated(&self) -> bool {
        self.authenticated
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn logging_in(&self) -> bool {
        self.login.logging_in
    }

    fn read_only(&self) -> bool {
        false
    }

    fn ui_mode(&self) -> DashboardUiMode {
        DashboardUiMode::Tui
    }

    fn popup(&self) -> Popup {
        self.popup.clone()
    }

    fn sort_label(&self) -> Option<&str> {
        Some(self.sort.key.label())
    }

    fn status(&self) -> &str {
        self.status.as_str()
    }

    fn metrics(&self) -> DashboardMetrics {
        DashboardMetrics {
            cpu_usage: self.cpu_usage,
            memory_rss: self.memory_rss,
            api_port: self.active_api_port.unwrap_or(0),
        }
    }

    fn totals(&self) -> DashboardTotalsView {
        DashboardTotalsView {
            total_downloaded: self.total_downloaded,
            total_size: self.total_size,
            files_completed: self.files_completed,
            files_total: self.files_total,
            current_speed: self.current_speed,
        }
    }

    fn row_count(&self) -> usize {
        self.cached_visible_rows().len()
    }

    fn activity_counts(&self) -> DashboardActivityCounts {
        let mut counts = DashboardActivityCounts {
            file_count: 0,
            error_count: 0,
            downloading: 0,
            verifying: 0,
            queued: 0,
        };
        for file in self.iter_visible_files() {
            counts.file_count += 1;
            if self.is_verification_active(file.id()) {
                counts.verifying += 1;
            }
            if file.is_error() {
                counts.error_count += 1;
            } else if file.is_downloading() {
                counts.downloading += 1;
            } else if file.is_queued() {
                counts.queued += 1;
            }
        }
        counts
    }

    fn selected_error_message(&self, index: usize) -> Option<&str> {
        match self.cached_visible_rows().get(index)? {
            TuiRow::File { file_id, .. } => self
                .visible_file_ref(file_id)
                .and_then(|file| file.error_message()),
            TuiRow::Package(package_id) => self
                .core_state
                .packages()
                .get(package_id)
                .and_then(|package| package.error.as_deref()),
        }
    }

    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    ) {
        for (row_index, row) in self
            .cached_visible_rows()
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
        {
            match row {
                TuiRow::Package(package_id) => {
                    let Some(package) = self.core_state.packages().get(package_id) else {
                        render(row_index, None);
                        continue;
                    };
                    let stats = PackageDisplayStats::new(self, *package_id);
                    let package_status = package.status();
                    let expanded = self.is_package_expanded(package_id, package_status.is_failed());
                    render(
                        row_index,
                        Some(DashboardRowView::Package(DashboardPackageView {
                            display_name: &package.display_name,
                            folder_label: stats.folder_label(),
                            status: package_status,
                            active: stats.active(),
                            present_files: stats.present_files,
                            completed_files: stats.completed_files,
                            downloaded_bytes: stats.downloaded_bytes,
                            total_bytes: stats.total_bytes,
                            percent: percent(stats.downloaded_bytes, stats.total_bytes),
                            expanded,
                            speed_label: stats.activity_label(package_status),
                        })),
                    );
                }
                TuiRow::File {
                    package_id,
                    file_id,
                } => {
                    let Some(file) = self.visible_file_ref(file_id) else {
                        render(row_index, None);
                        continue;
                    };
                    let status = if self.is_verification_active(file.id()) {
                        DashboardFileStatusView::Verifying
                    } else {
                        match file.status_ref() {
                            crate::tui::app::VisibleFileStatusRef::Queued => {
                                DashboardFileStatusView::Queued
                            }
                            crate::tui::app::VisibleFileStatusRef::Downloading => {
                                DashboardFileStatusView::Downloading
                            }
                            crate::tui::app::VisibleFileStatusRef::Complete => {
                                DashboardFileStatusView::Complete
                            }
                            crate::tui::app::VisibleFileStatusRef::Error(message) => {
                                DashboardFileStatusView::Error(message)
                            }
                        }
                    };
                    let package_label = package_id
                        .is_none()
                        .then(|| package_label_for_file_ref(self, file_id))
                        .flatten();
                    render(
                        row_index,
                        Some(DashboardRowView::File(DashboardFileView {
                            name: file.name(),
                            size: file.size(),
                            downloaded: file.downloaded(),
                            speed: self.file_speed(file_id),
                            status,
                            include_package: package_id.is_none(),
                            package_label,
                        })),
                    );
                }
            }
        }
    }
}

impl DashboardView for DownloadDashboardState {
    fn authenticated(&self) -> bool {
        self.authenticated
    }

    fn paused(&self) -> bool {
        self.paused
    }

    fn logging_in(&self) -> bool {
        self.logging_in
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn ui_mode(&self) -> DashboardUiMode {
        self.ui_mode
    }

    fn popup(&self) -> Popup {
        self.popup.clone()
    }

    fn sort_label(&self) -> Option<&str> {
        None
    }

    fn status(&self) -> &str {
        &self.status
    }

    fn metrics(&self) -> DashboardMetrics {
        self.metrics.clone()
    }

    fn totals(&self) -> DashboardTotalsView {
        DashboardTotalsView {
            total_downloaded: self.totals.total_downloaded,
            total_size: self.totals.total_size,
            files_completed: self.totals.files_completed,
            files_total: self.totals.files_total,
            current_speed: self.totals.current_speed,
        }
    }

    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn activity_counts(&self) -> DashboardActivityCounts {
        let mut counts = DashboardActivityCounts {
            file_count: self.files.len(),
            error_count: 0,
            downloading: 0,
            verifying: 0,
            queued: 0,
        };
        for file in &self.files {
            if file.status.is_verifying() {
                counts.verifying += 1;
            }
            if file.status.is_error() {
                counts.error_count += 1;
            } else if file.status.is_downloading() {
                counts.downloading += 1;
            } else if file.status.is_queued() {
                counts.queued += 1;
            }
        }
        counts
    }

    fn selected_error_message(&self, index: usize) -> Option<&str> {
        let row = self.rows.get(index)?;
        match row {
            DashboardRow::File { file_id, .. } => self
                .files
                .iter()
                .find(|file| file.id == *file_id)
                .and_then(|file| match &file.status {
                    DashboardFileStatus::Error { message } => Some(message.as_str()),
                    DashboardFileStatus::Queued
                    | DashboardFileStatus::Downloading
                    | DashboardFileStatus::Verifying
                    | DashboardFileStatus::Complete => None,
                }),
            DashboardRow::Package { package_id } => self
                .packages
                .iter()
                .find(|package| package.id == *package_id)
                .and_then(|package| package.error.as_deref()),
        }
    }

    fn render_rows(
        &self,
        offset: usize,
        limit: usize,
        render: &mut dyn FnMut(usize, Option<DashboardRowView<'_>>),
    ) {
        let packages_by_id = self
            .packages
            .iter()
            .map(|package| (package.id.as_str(), package))
            .collect::<FxHashMap<_, _>>();
        let files_by_id = self
            .files
            .iter()
            .map(|file| (file.id.as_str(), file))
            .collect::<FxHashMap<_, _>>();
        for (row_index, row) in self.rows.iter().enumerate().skip(offset).take(limit) {
            match row {
                DashboardRow::Package { package_id } => {
                    let Some(package) = packages_by_id.get(package_id.as_str()) else {
                        render(row_index, None);
                        continue;
                    };
                    let verifying = package.file_ids.iter().any(|file_id| {
                        files_by_id
                            .get(file_id.as_str())
                            .is_some_and(|file| file.status.is_verifying())
                    });
                    let speed_label = if verifying {
                        "verify"
                    } else if package.status.is_downloading() {
                        "active"
                    } else {
                        ""
                    };
                    render(
                        row_index,
                        Some(DashboardRowView::Package(DashboardPackageView {
                            display_name: &package.display_name,
                            folder_label: package.folder_label.as_deref(),
                            status: package.status,
                            active: package.status.is_downloading() || verifying,
                            present_files: package.present_files,
                            completed_files: package.completed_files,
                            downloaded_bytes: package.downloaded_bytes,
                            total_bytes: package.total_bytes,
                            percent: package.percent,
                            expanded: package.expanded,
                            speed_label,
                        })),
                    );
                }
                DashboardRow::File {
                    package_id,
                    file_id,
                } => {
                    let Some(file) = files_by_id.get(file_id.as_str()) else {
                        render(row_index, None);
                        continue;
                    };
                    let include_package = package_id.is_empty() && !file.package_id.is_empty();
                    render(
                        row_index,
                        Some(DashboardRowView::File(DashboardFileView {
                            name: &file.name,
                            size: file.size,
                            downloaded: file.downloaded,
                            speed: file.speed,
                            status: DashboardFileStatusView::from_snapshot(&file.status),
                            include_package,
                            package_label: file.package_label.as_deref(),
                        })),
                    );
                }
            }
        }
    }
}

impl<'a> DashboardFileStatusView<'a> {
    fn from_snapshot(status: &'a DashboardFileStatus) -> Self {
        match status {
            DashboardFileStatus::Queued => Self::Queued,
            DashboardFileStatus::Downloading => Self::Downloading,
            DashboardFileStatus::Verifying => Self::Verifying,
            DashboardFileStatus::Complete => Self::Complete,
            DashboardFileStatus::Error { message } => Self::Error(message),
        }
    }

    const fn is_verifying(self) -> bool {
        match self {
            Self::Verifying => true,
            Self::Queued | Self::Downloading | Self::Complete | Self::Error(_) => false,
        }
    }

    const fn is_downloading(self) -> bool {
        match self {
            Self::Downloading => true,
            Self::Queued | Self::Verifying | Self::Complete | Self::Error(_) => false,
        }
    }
}

pub(super) fn draw_interactive_dashboard(frame: &mut Frame, app: &mut App) {
    app.ensure_visible_rows_cache();
    let layout = dashboard_layout(frame.area());
    let row_count = app.cached_visible_rows().len();
    let viewport = sync_list_viewport(
        &mut app.file_list_state,
        row_count,
        usize::from(layout.list_inner.height),
    );
    let chrome = DashboardChrome {
        url_input: app.url_input.value(),
        url_input_cursor: app.url_input.cursor(),
        url_input_active: app.url_input_active,
    };
    draw_dashboard_view(frame, app, &chrome, &layout, viewport);
}

pub fn draw_dashboard(
    frame: &mut Frame,
    state: &DownloadDashboardState,
    chrome: &DashboardChrome<'_>,
    list_state: &mut ListState,
) {
    let layout = dashboard_layout(frame.area());
    let viewport = sync_list_viewport(
        list_state,
        state.rows.len(),
        usize::from(layout.list_inner.height),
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

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "CPU usage is a display-only percentage capped to the title range"
)]
fn draw_dashboard_view<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    chrome: &DashboardChrome<'_>,
    layout: &DashboardLayout,
    viewport: ListViewport,
) {
    let area = frame.area();
    let title = match view.ui_mode() {
        DashboardUiMode::Headless => " octo-dl headless ",
        DashboardUiMode::Tui => " octo-dl ",
        DashboardUiMode::Attached => " octo-dl attached ",
    };
    let metrics = view.metrics();
    let paused = view.paused();
    let read_only = view.read_only();
    let mut title_right = String::with_capacity(64);
    let _ = write!(
        title_right,
        " {}% CPU | ",
        (metrics.cpu_usage as u16).min(999),
    );
    push_byte_label(&mut title_right, metrics.memory_rss);
    title_right.push_str(" RAM");
    if metrics.api_port != 0 {
        let _ = write!(title_right, " | API: {}", metrics.api_port);
    }
    if paused {
        title_right.push_str(" | PAUSED");
    }
    if read_only {
        title_right.push_str(" | READ-ONLY");
    }

    let border_color = if paused { Color::Yellow } else { Color::Cyan };
    let outer = Block::default()
        .title(title)
        .title_alignment(Alignment::Left)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(border_color));
    frame.render_widget(outer, area);

    let title_right_width = u16::try_from(text_width(&title_right))
        .unwrap_or(u16::MAX)
        .saturating_add(1);
    let title_left_width = u16::try_from(text_width(title))
        .unwrap_or(u16::MAX)
        .saturating_add(1);
    let right_x = area
        .x
        .saturating_add(area.width)
        .saturating_sub(title_right_width);
    if right_x > area.x.saturating_add(title_left_width) {
        frame.render_widget(
            Paragraph::new(title_right).style(Style::default().fg(border_color)),
            Rect::new(
                right_x,
                area.y,
                area.width.saturating_sub(right_x - area.x),
                1,
            ),
        );
    }

    let show_url_input = !read_only && view.popup() == Popup::None && chrome.url_input_active;
    if show_url_input {
        let url_block = Block::default()
            .title(" Add URL(s): editing ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow));
        let url_inner = url_block.inner(layout.progress);
        let (url_value, cursor_col) =
            focused_url_input_view(chrome.url_input, chrome.url_input_cursor, url_inner.width);
        frame.render_widget(
            Paragraph::new(url_value)
                .block(url_block)
                .style(Style::default().fg(Color::White)),
            layout.progress,
        );
        if let Some(cursor_col) = cursor_col
            && url_inner.height > 0
        {
            frame.set_cursor_position(Position::new(url_inner.x + cursor_col, url_inner.y));
        }
    } else {
        render_aggregate_progress(frame, view, layout.progress);
    }

    draw_dashboard_list_view(frame, view, viewport, layout.list);

    let status_line = Paragraph::new(Line::from(dashboard_status_line_view(
        view,
        layout.status.width,
        viewport.selected,
    )))
    .style(Style::default().fg(Color::White));
    frame.render_widget(status_line, layout.status);

    let controls = if read_only {
        truncate_end(
            "up/down:select  enter:open  q:quit  read-only",
            usize::from(layout.controls.width),
        )
    } else {
        controls_label_view(view, chrome, layout.controls.width)
    };
    let controls_bar = Paragraph::new(controls)
        .style(Style::default().fg(Color::DarkGray))
        .alignment(Alignment::Center);
    frame.render_widget(controls_bar, layout.controls);
}

#[cfg(test)]
pub(super) fn draw_dashboard_file_list(
    frame: &mut Frame,
    state: &DownloadDashboardState,
    list_state: &mut ListState,
    area: Rect,
) {
    let block = Block::default().borders(Borders::ALL);
    let visible_height = usize::from(block.inner(area).height);
    let viewport = sync_list_viewport(list_state, state.rows.len(), visible_height);
    draw_dashboard_list_view(frame, state, viewport, area);
}

fn draw_dashboard_list_view<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    viewport: ListViewport,
    area: Rect,
) {
    let block = Block::default()
        .title(format!(
            " {}/{}{} ",
            viewport.selected.map_or(0, |selected| selected + 1),
            view.row_count(),
            view.sort_label()
                .map_or_else(String::new, |key| format!(" | {key}"))
        ))
        .borders(Borders::ALL);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let rows_len = view.row_count();
    if inner.width == 0 || inner.height == 0 || rows_len == 0 {
        if rows_len == 0 && inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(if view.read_only() {
                    "No files queued."
                } else {
                    "No files queued. Press a to add download URLs."
                })
                .style(Style::default().fg(Color::DarkGray))
                .alignment(Alignment::Center),
                inner,
            );
        }
        return;
    }

    let visible_height = usize::from(inner.height);
    let content_width = usize::from(inner.width);
    let blank = " ".repeat(content_width);
    view.render_rows(viewport.offset, visible_height, &mut |row_index, row| {
        let line = row_index.saturating_sub(viewport.offset);
        let y = inner.y + u16::try_from(line).unwrap_or(0);
        let selected_row = viewport.selected == Some(row_index);
        frame.buffer_mut().set_stringn(
            inner.x,
            y,
            &blank,
            content_width,
            highlight_fill_style(selected_row),
        );
        match row {
            Some(DashboardRowView::Package(package)) => {
                render_package_row(frame, &package, inner.x, y, content_width, selected_row);
            }
            Some(DashboardRowView::File(file)) => {
                render_file_row(frame, &file, inner.x, y, content_width, selected_row);
            }
            None => {}
        }
    });
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "A floating-point ratio keeps Ratatui's gauge and percent label consistent"
)]
fn render_aggregate_progress<V: DashboardView + ?Sized>(frame: &mut Frame, view: &V, area: Rect) {
    let totals = view.totals();
    let ratio = if totals.total_size > 0 {
        (totals.total_downloaded as f64 / totals.total_size as f64).min(1.0)
    } else {
        0.0
    };
    let pct = (ratio * 100.0) as u16;
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL))
        .gauge_style(Style::default().fg(Color::Green))
        .ratio(ratio)
        .label(aggregate_progress_label_view(view, pct, area.width));
    frame.render_widget(gauge, area);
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
    let owned_display_name;
    let display_name = if file.include_package
        && let Some(label) = file.package_label
    {
        owned_display_name = prefixed_file_label(label, file.name);
        owned_display_name.as_str()
    } else {
        file.name
    };
    let slots = RowSlots::new(
        content_width,
        prefix_width,
        detail_width,
        text_width(display_name),
    );
    let row_style = selected_style(Style::default().fg(color), selected);
    let detail_style = selected_style(Style::default().fg(detail_color), selected);
    let mut cursor = x;
    render_text(frame, &mut cursor, y, "   ", row_style);
    render_text(frame, &mut cursor, y, icon, row_style);
    render_text(frame, &mut cursor, y, " ", row_style);
    render_truncated_text(
        frame,
        &mut cursor,
        y,
        display_name,
        slots.name_width,
        row_style,
    );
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
    let status = if app.is_verification_active(file_id) {
        DashboardFileStatusView::Verifying
    } else {
        match file.status_ref() {
            crate::tui::app::VisibleFileStatusRef::Queued => DashboardFileStatusView::Queued,
            crate::tui::app::VisibleFileStatusRef::Downloading => {
                DashboardFileStatusView::Downloading
            }
            crate::tui::app::VisibleFileStatusRef::Complete => DashboardFileStatusView::Complete,
            crate::tui::app::VisibleFileStatusRef::Error(message) => {
                DashboardFileStatusView::Error(message)
            }
        }
    };
    let view = DashboardFileView {
        name: file.name(),
        size: file.size(),
        downloaded: file.downloaded(),
        speed: app.file_speed(file_id),
        status,
        include_package,
        package_label: include_package
            .then(|| package_label_for_file_ref(app, file_id))
            .flatten(),
    };
    render_file_row(frame, &view, x, y, content_width, selected);
}

fn prefixed_file_label(prefix_label: &str, file_name: &str) -> String {
    let compact = compact_label(prefix_label);
    let mut prefixed = String::with_capacity(compact.len() + file_name.len() + 3);
    prefixed.push('[');
    prefixed.push_str(compact);
    prefixed.push_str("] ");
    prefixed.push_str(file_name);
    prefixed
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

    let prefix_width = max_width - 1;
    if value.is_ascii() {
        let prefix = &value[..prefix_width.min(value.len())];
        render_text(frame, x, y, prefix, style);
        render_text(frame, x, y, "\u{2026}", style);
        return;
    }

    let mut split_byte = 0_usize;
    for (byte_idx, ch) in value.char_indices() {
        let next_end = byte_idx + ch.len_utf8();
        if text_width(&value[..next_end]) > prefix_width {
            break;
        }
        split_byte = next_end;
    }
    if split_byte > 0 {
        render_text(frame, x, y, &value[..split_byte], style);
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

const fn decimal_len(value: u64) -> usize {
    crate::format::decimal_len(value)
}

fn decimal_str(value: u64, buf: &mut [u8; 20]) -> &str {
    crate::format::decimal_str(value, buf)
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
        if self.full_width() <= max_width {
            self.full_width()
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
    ByteLabel::new(bytes).width()
}

struct ByteLabel {
    whole: u64,
    frac: u64,
    unit: &'static str,
    fractional: bool,
}

impl ByteLabel {
    fn new(bytes: u64) -> Self {
        let parts = crate::format::ByteParts::new(bytes);
        Self {
            whole: parts.whole,
            frac: u64::from(parts.fraction.unwrap_or_default()),
            unit: parts.unit,
            fractional: parts.fraction.is_some(),
        }
    }

    const fn width(&self) -> usize {
        decimal_len(self.whole) + if self.fractional { 3 } else { 0 } + 1 + self.unit.len()
    }

    fn push_to(&self, out: &mut String) {
        push_decimal(out, self.whole);
        if self.fractional {
            out.push('.');
            out.push(char::from(
                b'0' + u8::try_from(self.frac / 10).expect("fractional digit is at most 9"),
            ));
            out.push(char::from(
                b'0' + u8::try_from(self.frac % 10).expect("fractional digit is at most 9"),
            ));
        }
        out.push(' ');
        out.push_str(self.unit);
    }
}

fn push_decimal(out: &mut String, value: u64) {
    let mut buf = [0_u8; 20];
    out.push_str(decimal_str(value, &mut buf));
}

fn push_byte_label(out: &mut String, bytes: u64) {
    ByteLabel::new(bytes).push_to(out);
}

pub(super) fn render_byte_label(
    frame: &mut Frame,
    x: &mut u16,
    y: u16,
    remaining: &mut usize,
    bytes: u64,
    style: Style,
) {
    let label = ByteLabel::new(bytes);
    let mut whole = [0_u8; 20];
    render_clipped_text(
        frame,
        x,
        y,
        remaining,
        decimal_str(label.whole, &mut whole),
        style,
    );
    if label.fractional {
        render_clipped_text(frame, x, y, remaining, ".", style);
        let tens = u8::try_from(label.frac / 10).expect("fractional digit is at most 9");
        let ones = u8::try_from(label.frac % 10).expect("fractional digit is at most 9");
        let frac = [b'0' + tens, b'0' + ones];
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

const fn percent(downloaded: u64, size: u64) -> u64 {
    if size == 0 {
        0
    } else {
        let value = downloaded.saturating_mul(100).saturating_div(size);
        if value > 100 { 100 } else { value }
    }
}

fn aggregate_progress_label_view<V: DashboardView + ?Sized>(
    view: &V,
    pct: u16,
    width: u16,
) -> String {
    let totals = view.totals();
    let mut bytes = String::with_capacity(
        byte_label_width(totals.total_downloaded) + byte_label_width(totals.total_size) + 3,
    );
    push_byte_label(&mut bytes, totals.total_downloaded);
    bytes.push_str(" / ");
    push_byte_label(&mut bytes, totals.total_size);
    let transfer = aggregate_transfer_label_view(view);
    let mut full = String::with_capacity(32 + bytes.len() + transfer.len());
    let _ = write!(
        full,
        "{pct}%  {}/{} files  {bytes}  {transfer}",
        totals.files_completed, totals.files_total
    );
    if text_width(&full) <= usize::from(width.saturating_sub(2)) {
        return full;
    }
    let mut compact = String::with_capacity(20 + transfer.len());
    let _ = write!(
        compact,
        "{pct}%  {}/{}  {transfer}",
        totals.files_completed, totals.files_total
    );
    if text_width(&compact) <= usize::from(width.saturating_sub(2)) {
        return compact;
    }
    let mut shortest = String::with_capacity(6 + transfer.len());
    let _ = write!(shortest, "{pct}%  {transfer}");
    truncate_end(&shortest, usize::from(width.saturating_sub(2)))
}

fn aggregate_transfer_label_view<V: DashboardView + ?Sized>(view: &V) -> String {
    let totals = view.totals();
    if totals.current_speed == 0 {
        return aggregate_activity_label_view(view);
    }
    let mut speed = String::with_capacity(byte_label_width(totals.current_speed) + 2);
    push_byte_label(&mut speed, totals.current_speed);
    speed.push_str("/s");
    let remaining = totals.total_size.saturating_sub(totals.total_downloaded);
    if remaining == 0 {
        return speed;
    }
    let eta_secs = remaining.div_ceil(totals.current_speed).max(1);
    let eta = format!("{eta_secs}s");
    let mut label = String::with_capacity(speed.len() + eta.len() + 7);
    label.push_str(&speed);
    label.push_str("  eta ");
    label.push_str(&eta);
    label
}

fn aggregate_activity_label_view<V: DashboardView + ?Sized>(view: &V) -> String {
    let counts = view.activity_counts();
    if view.totals().current_speed > 0 || counts.downloading > 0 || counts.verifying > 0 {
        return "active".to_string();
    }
    if counts.queued > 0 {
        let mut label = String::with_capacity(16);
        let _ = write!(label, "{} queued", counts.queued);
        return label;
    }
    "idle".to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatusSegmentKind {
    Authenticated,
    Status,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StatusSegment {
    pub(super) kind: StatusSegmentKind,
    pub(super) text: String,
}

pub(super) fn fit_status_segments(
    authenticated: Option<&str>,
    status: Option<&str>,
    error: Option<&str>,
    width: usize,
) -> Vec<StatusSegment> {
    let mut segments = Vec::new();
    if let Some(text) = authenticated.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Authenticated, text));
    }
    if let Some(text) = status.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Status, text));
    }
    if let Some(text) = error.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Error, text));
    }
    loop {
        if segments.is_empty() || width == 0 {
            return Vec::new();
        }

        let separator_width = 3_usize.saturating_mul(segments.len().saturating_sub(1));
        let mut remaining = width.saturating_sub(separator_width);
        let mut budgets = vec![0; segments.len()];
        let error_index = segments
            .iter()
            .position(|(kind, _)| *kind == StatusSegmentKind::Error);
        let final_index = error_index.unwrap_or(segments.len());

        if let Some(index) = error_index {
            budgets[index] = text_width(segments[index].1).min(remaining);
            remaining = remaining.saturating_sub(budgets[index]);
        }

        for index in 0..final_index {
            let slots = final_index - index;
            let budget = text_width(segments[index].1).min(remaining / slots.max(1));
            budgets[index] = budget;
            remaining = remaining.saturating_sub(budget);
        }
        if error_index.is_none() && final_index > 0 {
            budgets[final_index - 1] = budgets[final_index - 1].saturating_add(remaining);
        }

        if budgets.iter().all(|&budget| budget > 0) {
            return segments
                .into_iter()
                .zip(budgets)
                .map(|((kind, text), budget)| StatusSegment {
                    kind,
                    text: truncate_end(text, budget),
                })
                .filter(|segment| !segment.text.is_empty())
                .collect();
        }

        if budgets.iter().any(|&budget| budget > 0) {
            let mut next = Vec::with_capacity(segments.len());
            for (segment, budget) in segments.into_iter().zip(budgets) {
                if budget > 0 {
                    next.push(segment);
                }
            }
            segments = next;
        } else {
            segments.remove(0);
        }
    }
}

pub(super) fn status_spans(segments: Vec<StatusSegment>) -> Vec<Span<'static>> {
    segments
        .into_iter()
        .enumerate()
        .flat_map(|(index, segment)| {
            let separator =
                (index > 0).then(|| Span::styled(" | ", Style::default().fg(Color::DarkGray)));
            let color = match segment.kind {
                StatusSegmentKind::Authenticated => Color::Green,
                StatusSegmentKind::Status => Color::Cyan,
                StatusSegmentKind::Error => Color::Red,
            };
            separator.into_iter().chain(std::iter::once(Span::styled(
                segment.text,
                Style::default().fg(color),
            )))
        })
        .collect()
}

pub(super) fn dashboard_status_line_view<V: DashboardView + ?Sized>(
    view: &V,
    width: u16,
    selected: Option<usize>,
) -> Vec<Span<'static>> {
    let counts = view.activity_counts();
    let totals = view.totals();
    let selected_error = selected.and_then(|index| view.selected_error_message(index));
    status_line_policy(
        width,
        view.authenticated(),
        view.logging_in(),
        view.status(),
        counts.file_count == 0,
        counts.file_count,
        totals.files_total,
        totals.files_completed,
        counts.error_count,
        counts.downloading,
        counts.queued,
        selected_error,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "The policy combines independent status inputs into one compact line"
)]
pub(super) fn status_line_policy(
    width: u16,
    authenticated: bool,
    logging_in: bool,
    status: &str,
    files_empty: bool,
    file_count: usize,
    files_total: usize,
    files_completed: usize,
    error_count: usize,
    downloading: usize,
    queued: usize,
    selected_error: Option<&str>,
) -> Vec<Span<'static>> {
    let width = usize::from(width);
    if width <= 16 && error_count > 0 && selected_error.is_none() {
        let failure = failed_count_label(error_count);
        return status_spans(fit_status_segments(None, None, Some(&failure), width));
    }
    if width <= 32 && downloading > 0 {
        let activity = compact_activity_label(downloading, queued);
        let failure = selected_error
            .map(str::to_owned)
            .or_else(|| (error_count > 0).then(|| failed_count_label(error_count)));
        return status_spans(fit_status_segments(
            None,
            Some(&activity),
            failure.as_deref(),
            width,
        ));
    }

    let status = effective_status(
        status,
        files_empty,
        file_count,
        files_total,
        files_completed,
        downloading,
        queued,
    );
    let authenticated = if authenticated {
        Some("Logged in \u{2713}")
    } else if logging_in {
        Some("Logging in...")
    } else {
        None
    };
    let error_text = selected_error
        .map(str::to_owned)
        .or_else(|| (error_count > 0).then(|| failed_count_label(error_count)));
    status_spans(fit_status_segments(
        authenticated,
        Some(&status),
        error_text.as_deref(),
        width,
    ))
}

fn effective_status(
    status: &str,
    files_empty: bool,
    file_count: usize,
    files_total: usize,
    files_completed: usize,
    downloading: usize,
    queued: usize,
) -> String {
    if !is_processing_status(status) || files_empty {
        return status.to_string();
    }
    if downloading > 0 {
        let mut status = String::with_capacity(40);
        let _ = write!(status, "Downloading {downloading} file(s), {queued} queued");
        return status;
    }
    if files_total > 0 {
        let mut status = String::with_capacity(40);
        let _ = write!(
            status,
            "Queued {queued} file(s), {files_completed}/{files_total} complete"
        );
        return status;
    }
    let mut status = String::with_capacity(24);
    let _ = write!(status, "Queued {file_count} file(s)");
    status
}

fn failed_count_label(error_count: usize) -> String {
    let mut label = String::with_capacity(16);
    let _ = write!(label, "{error_count} failed");
    label
}

fn compact_activity_label(downloading: usize, queued: usize) -> String {
    let mut label = String::with_capacity(16);
    let _ = write!(label, "Dl {downloading}, {queued} q");
    label
}

fn controls_label_view<V: DashboardView + ?Sized>(
    view: &V,
    chrome: &DashboardChrome<'_>,
    width: u16,
) -> String {
    let text = if chrome.url_input_active {
        if width >= 34 {
            "enter:add  esc:cancel  paste:ok"
        } else if width >= 24 {
            "enter:add  esc:cancel"
        } else if width >= 14 {
            "enter:add  esc"
        } else {
            "esc"
        }
    } else if view.popup() != Popup::None {
        "esc:close"
    } else if view.ui_mode() == DashboardUiMode::Attached {
        if width >= 80 {
            "a:add  c:overwrite  up/down:select  enter:open  p:pause  d:del  r:retry  alt-r:verify  R:reset  ?:help  q:quit"
        } else if width >= 52 {
            "a:add  c:overwrite  enter:open  p:pause  d:del  r:retry  ?:help  q:quit"
        } else if width >= 32 {
            "a:add  c:overwrite  p:pause  d:del  ?:help  q:quit"
        } else {
            "p:pause  ?:help  q:quit"
        }
    } else if width >= 100 {
        "a:add  up/down:select  enter:open  s:sort  d:del  r:retry  alt-r:verify  R:reset  c:cfg  ?:help  q:quit"
    } else if width >= 86 {
        "a:add  up/down:select  enter:open  p:pause  d:del  r:retry  alt-r:verify  R:reset  ?:help  q:quit"
    } else if width >= 58 {
        "a:add  enter:open  s:sort  p:pause  d:del  r:retry  ?:help  q:quit"
    } else if width >= 40 {
        "a:add  enter:open  p:pause  d:del  ?:help  q:quit"
    } else if width >= 18 {
        "a:add  q:quit"
    } else {
        "q:quit"
    };
    truncate_end(text, usize::from(width))
}

pub(super) fn focused_url_input_view(
    value: &str,
    cursor: usize,
    width: u16,
) -> (String, Option<u16>) {
    if width == 0 {
        return (String::new(), None);
    }

    let visible_width = usize::from(width.saturating_sub(1));
    if visible_width == 0 {
        return (String::new(), Some(0));
    }

    let chars = value.chars().collect::<Vec<_>>();
    let cursor = cursor.min(chars.len());
    let mut start = cursor;
    let mut before_width = 0_usize;
    while start > 0 {
        let character_width = UnicodeWidthChar::width(chars[start - 1]).unwrap_or(0);
        if before_width.saturating_add(character_width) > visible_width {
            break;
        }
        start -= 1;
        before_width = before_width.saturating_add(character_width);
    }

    let mut end = cursor;
    let mut total_width = before_width;
    while end < chars.len() {
        let character_width = UnicodeWidthChar::width(chars[end]).unwrap_or(0);
        if total_width.saturating_add(character_width) > visible_width {
            break;
        }
        end += 1;
        total_width = total_width.saturating_add(character_width);
    }
    let visible = chars[start..end].iter().collect::<String>();
    let cursor_width = chars[start..cursor]
        .iter()
        .map(|character| UnicodeWidthChar::width(*character).unwrap_or(0))
        .sum::<usize>();
    (
        visible,
        Some(u16::try_from(cursor_width).unwrap_or(u16::MAX)),
    )
}

fn is_processing_status(status: &str) -> bool {
    status.starts_with("Processing ")
}

pub(super) const fn package_status_style(
    status: PackageStatus,
    percent: u64,
) -> (&'static str, Color) {
    match status {
        PackageStatus::Downloading | PackageStatus::Partial => {
            (package_progress_icon(percent), Color::Yellow)
        }
        PackageStatus::Failed => ("\u{2717}", Color::Red),
        PackageStatus::Complete => ("\u{2713}", Color::Green),
        PackageStatus::Queued | PackageStatus::Pending => ("\u{25cb}", Color::DarkGray),
    }
}

const fn package_progress_icon(percent: u64) -> &'static str {
    match percent {
        0 => "\u{25cb}",
        1..=24 => "\u{25d4}",
        25..=74 => "\u{25d1}",
        75..=99 => "\u{25d5}",
        _ => "\u{25cf}",
    }
}

pub(super) fn truncate_end(value: &str, max_width: usize) -> String {
    truncate_end_cow(value, max_width).into_owned()
}

pub(super) fn truncate_end_cow(value: &str, max_width: usize) -> Cow<'_, str> {
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    if value.is_ascii() {
        if value.len() <= max_width {
            return Cow::Borrowed(value);
        }
        if max_width <= 1 {
            return Cow::Borrowed("\u{2026}");
        }
        let mut truncated = value[..max_width.saturating_sub(1)].to_string();
        truncated.push('\u{2026}');
        return Cow::Owned(truncated);
    }
    if text_width(value) <= max_width {
        return Cow::Borrowed(value);
    }
    if max_width <= 1 {
        return Cow::Borrowed("\u{2026}");
    }
    let mut width = 0_usize;
    let mut truncated = String::new();
    for ch in value.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width.saturating_add(ch_width) > max_width.saturating_sub(1) {
            break;
        }
        width = width.saturating_add(ch_width);
        truncated.push(ch);
    }
    truncated.push('\u{2026}');
    Cow::Owned(truncated)
}

pub(super) fn text_width(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        UnicodeWidthStr::width(value)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        dashboard_status_line_view, draw_dashboard_file_list, focused_url_input_view, text_width,
        truncate_end,
    };
    use crate::core::PackageStatus;
    use crate::tui::dashboard::{
        DashboardFileRow, DashboardFileStatus, DashboardPackageRow, DashboardRow, DashboardUiMode,
        DownloadDashboardState,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::{Block, Borders, ListState};

    #[test]
    fn text_width_uses_unicode_display_width() {
        assert_eq!(text_width("表"), 2);
        assert_eq!(text_width("a表"), 3);
    }

    #[test]
    fn selected_package_error_is_visible_without_failed_file_count() {
        let spans = super::status_line_policy(
            80,
            true,
            false,
            "Downloading",
            false,
            1,
            1,
            0,
            0,
            1,
            0,
            Some("package collision"),
        );
        let text = spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(text.contains("package collision"));
    }

    #[test]
    fn truncate_end_respects_unicode_display_width() {
        assert_eq!(truncate_end("表x", 2), "…");
        assert_eq!(truncate_end("ab表cd", 4), "ab…");
        assert_eq!(text_width(&truncate_end("a表cd", 4)), 4);
    }

    #[test]
    fn focused_url_input_view_never_exceeds_display_width_for_wide_characters() {
        let (visible, cursor) = focused_url_input_view("表a表", 3, 4);

        assert!(text_width(&visible) <= 3);
        assert!(usize::from(cursor.expect("cursor should be visible")) <= 3);
    }

    #[test]
    fn dashboard_status_line_fits_all_spans_inside_available_width() {
        let mut state = DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723);
        state.authenticated = true;
        state.status = "Processing a very long status message".to_string();
        state.files = vec![DashboardFileRow {
            id: "failed".to_string(),
            package_id: String::new(),
            name: "failed".to_string(),
            size: 1,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Error {
                message: "connection reset by peer".to_string(),
            },
            package_label: None,
        }];
        state.rows = vec![DashboardRow::File {
            package_id: String::new(),
            file_id: "failed".to_string(),
        }];

        let spans = dashboard_status_line_view(&state, 40, Some(0));
        let width = spans
            .iter()
            .map(|span| text_width(span.content.as_ref()))
            .sum::<usize>();

        assert!(width <= 40);
    }

    #[test]
    fn fit_status_segments_does_not_deduct_separators_for_dropped_segments() {
        let segments = super::fit_status_segments(
            Some("Logged in"),
            Some("Downloading"),
            Some("Connection reset"),
            10,
        );
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].kind, super::StatusSegmentKind::Error);
        assert_eq!(text_width(&segments[0].text), 10);
    }

    #[test]
    fn collapsed_failed_package_renders_plus_and_serializes_collapsed() {
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        let mut app = crate::tui::App::new(9723, tx, true);
        let pkg_id = crate::test_support::package_id("failed", "https://mega.nz/folder/failed");
        app.apply_core_event(crate::core::CoreEvent::PackageResolved {
            package: crate::core::ResolvedPackage {
                id: pkg_id,
                source_url: "https://mega.nz/folder/failed".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/failed".to_string()),
                display_name: "Failed".to_string(),
                files: vec![
                    crate::core::ResolvedFile {
                        file_id: "file1.bin".into(),
                        path: "file1.bin".to_string(),
                        size: 100,
                    },
                    crate::core::ResolvedFile {
                        file_id: "file2.bin".into(),
                        path: "file2.bin".to_string(),
                        size: 100,
                    },
                ],
                collision: None,
            },
        });
        app.apply_core_event(crate::core::CoreEvent::FileFailed {
            file_id: "file1.bin".into(),
            message: "boom".to_string(),
        });
        app.toggle_package_expanded(pkg_id);
        app.sync_visible_files();

        let state = app.dashboard_state(DashboardUiMode::Tui, false);
        assert!(!state.packages[0].expanded);

        let backend = ratatui::backend::TestBackend::new(80, 12);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| super::super::draw(frame, &mut app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains(" + \u{2717} Failed") || text.contains(" + ! Failed"));
        assert!(!text.contains(" - "));
    }

    #[test]
    fn compact_dashboard_status_fits_width_and_keeps_failure_visible() {
        let mut state = DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723);
        for index in 0..10 {
            state.files.push(DashboardFileRow {
                id: format!("downloading-{index}"),
                package_id: String::new(),
                name: format!("downloading-{index}"),
                size: 1,
                downloaded: 0,
                speed: 0,
                status: DashboardFileStatus::Downloading,
                package_label: None,
            });
            state.files.push(DashboardFileRow {
                id: format!("queued-{index}"),
                package_id: String::new(),
                name: format!("queued-{index}"),
                size: 1,
                downloaded: 0,
                speed: 0,
                status: DashboardFileStatus::Queued,
                package_label: None,
            });
            state.files.push(DashboardFileRow {
                id: format!("failed-{index}"),
                package_id: String::new(),
                name: format!("failed-{index}"),
                size: 1,
                downloaded: 0,
                speed: 0,
                status: DashboardFileStatus::Error {
                    message: "failure".to_string(),
                },
                package_label: None,
            });
        }

        for width in [16, 20, 28, 32] {
            let spans = dashboard_status_line_view(&state, width, None);
            let rendered = spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>();
            let rendered_width = spans
                .iter()
                .map(|span| text_width(span.content.as_ref()))
                .sum::<usize>();

            assert!(
                rendered_width <= usize::from(width),
                "rendered status: {rendered:?}"
            );
            assert!(rendered.contains("failed"), "rendered status: {rendered:?}");
        }
    }

    #[test]
    fn narrow_dashboard_file_rows_preserve_the_right_border() {
        let file = DashboardFileRow {
            id: "file".to_string(),
            package_id: String::new(),
            name: "file".to_string(),
            size: 1,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: None,
        };

        for content_width in 5..=8 {
            let backend = TestBackend::new(u16::try_from(content_width + 2).unwrap(), 3);
            let mut terminal = Terminal::new(backend).expect("terminal should initialize");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(Block::default().borders(Borders::ALL), area);
                    super::render_dashboard_file_row(
                        frame,
                        &file,
                        false,
                        1,
                        1,
                        content_width,
                        false,
                    );
                })
                .expect("row should draw");

            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((u16::try_from(content_width + 1).unwrap(), 1))
                    .unwrap()
                    .symbol(),
                "│",
                "content width {content_width} overwrote the right border"
            );
        }
    }

    #[test]
    fn narrow_dashboard_rows_preserve_the_right_border() {
        let state = DownloadDashboardState {
            packages: vec![],
            files: vec![DashboardFileRow {
                id: "file".to_string(),
                package_id: String::new(),
                name: "file".to_string(),
                size: 1,
                downloaded: 0,
                speed: 0,
                status: DashboardFileStatus::Queued,
                package_label: None,
            }],
            rows: vec![DashboardRow::File {
                package_id: String::new(),
                file_id: "file".to_string(),
            }],
            ..DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723)
        };
        let backend = TestBackend::new(5, 3);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        terminal
            .draw(|frame| {
                draw_dashboard_file_list(frame, &state, &mut list_state, frame.area());
            })
            .expect("dashboard should draw");

        assert_eq!(
            terminal.backend().buffer().cell((4, 1)).unwrap().symbol(),
            "│"
        );
    }

    #[test]
    fn verifying_package_rows_render_verify_instead_of_active() {
        let state = DownloadDashboardState {
            packages: vec![DashboardPackageRow {
                id: "pkg".to_string(),
                source_url: "https://example.test".to_string(),
                display_name: "Package".to_string(),
                status: PackageStatus::Downloading,
                file_ids: vec!["file".to_string()],
                present_files: 1,
                completed_files: 0,
                downloaded_bytes: 10,
                total_bytes: 100,
                percent: 10,
                expanded: false,
                folder_label: None,
                error: None,
            }],
            files: vec![DashboardFileRow {
                id: "file".to_string(),
                package_id: "pkg".to_string(),
                name: "file".to_string(),
                size: 100,
                downloaded: 10,
                speed: 0,
                status: DashboardFileStatus::Verifying,
                package_label: None,
            }],
            rows: vec![DashboardRow::Package {
                package_id: "pkg".to_string(),
            }],
            ..DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", 9723)
        };
        let backend = TestBackend::new(80, 3);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        let mut list_state = ListState::default();
        terminal
            .draw(|frame| {
                draw_dashboard_file_list(frame, &state, &mut list_state, frame.area());
            })
            .expect("dashboard should draw");
        let buffer = terminal.backend().buffer();
        let rendered = buffer
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>();

        assert!(rendered.contains("verify"));
        assert!(!rendered.contains("active"));
    }
}
