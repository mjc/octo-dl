use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::core::PackageStatus;
use crate::format::percent;
use crate::tui::dashboard::{InspectorTab, SourceKind};
use crate::tui::draw::popup::centered_rect;

use super::status::truncate_end;
use super::table::{format_compact_bytes, format_rate_and_eta};
use super::view::{DashboardView, InspectorSummary};
use super::{DashboardChrome, render_text};

pub(super) fn render_inspector_drawer<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    chrome: &DashboardChrome<'_>,
    selected: Option<usize>,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let Some(summary) = view.selected_inspector(selected) else {
        frame.render_widget(
            Paragraph::new(" No item selected. Select a package or file to inspect.")
                .style(Style::default().fg(Color::DarkGray)),
            area,
        );
        return;
    };

    render_inspector_header(frame, &summary, chrome.inspector_tab, area);
    let body = Rect::new(
        area.x,
        area.y.saturating_add(1),
        area.width,
        area.height.saturating_sub(1),
    );
    if body.height == 0 {
        return;
    }

    let lines = inspector_body_lines(&summary, chrome.inspector_tab, usize::from(body.width));
    frame.render_widget(Paragraph::new(lines), body);
}

pub(in crate::tui::draw) fn draw_inspector_popup<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    tab: InspectorTab,
    selected: Option<usize>,
) {
    render_inspector_popup_view(frame, view, tab, selected);
}

pub(in crate::tui) fn draw_dashboard_inspector_popup(
    frame: &mut Frame,
    state: &crate::tui::dashboard::DownloadDashboardState,
    tab: InspectorTab,
    selected: Option<usize>,
) {
    render_inspector_popup_view(frame, state, tab, selected);
}

fn render_inspector_popup_view<V: DashboardView + ?Sized>(
    frame: &mut Frame,
    view: &V,
    tab: InspectorTab,
    selected: Option<usize>,
) {
    let area = centered_rect(76, 13, frame.area());
    frame.render_widget(Clear, area);

    let block = Block::default()
        .title(" Inspector (Tab: switch  1-3: tab  Esc/i: close) ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(summary) = view.selected_inspector(selected) else {
        frame.render_widget(
            Paragraph::new("No item selected.").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(1)])
        .split(inner);

    render_inspector_header(frame, &summary, tab, chunks[0]);
    let lines = inspector_body_lines(&summary, tab, usize::from(chunks[1].width));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), chunks[1]);
}

fn render_inspector_header(
    frame: &mut Frame,
    summary: &InspectorSummary,
    active_tab: InspectorTab,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let mut tab_spans = Vec::new();
    for tab in InspectorTab::ALL {
        let label = tab.label(summary.is_package);
        if !tab_spans.is_empty() {
            tab_spans.push(Span::raw(" "));
        }
        if tab == active_tab {
            tab_spans.push(Span::styled(
                format!("[{label}]"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            tab_spans.push(Span::styled(
                format!(" {label} "),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }

    let tabs_width: usize = tab_spans.iter().map(|s| s.content.chars().count()).sum();
    let max_title = usize::from(area.width).saturating_sub(tabs_width + 4);
    let title = truncate_end(&summary.title, max_title.max(8));

    let mut cursor = area.x;
    render_text(
        frame,
        &mut cursor,
        area.y,
        "Inspector: ",
        Style::default().fg(Color::DarkGray),
    );
    render_text(
        frame,
        &mut cursor,
        area.y,
        &title,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );

    if let Some(tabs_x) = area
        .x
        .saturating_add(area.width)
        .checked_sub(u16::try_from(tabs_width).unwrap_or(u16::MAX))
        && tabs_x > cursor
    {
        frame.render_widget(
            Paragraph::new(Line::from(tab_spans)),
            Rect::new(tabs_x, area.y, u16::try_from(tabs_width).unwrap_or(0), 1),
        );
    }
}

fn inspector_body_lines(
    summary: &InspectorSummary,
    tab: InspectorTab,
    width: usize,
) -> Vec<Line<'static>> {
    match tab {
        InspectorTab::Overview => vec![
            overview_source_line(summary, width),
            overview_save_line(summary, width),
            overview_stats_line(summary, width),
        ],
        InspectorTab::Details => details_lines(summary, width),
        InspectorTab::Error => error_lines(summary, width),
    }
}

fn overview_source_line(summary: &InspectorSummary, width: usize) -> Line<'static> {
    let badge = summary.source_kind.badge();
    let prefix_len = 8 + badge.len() + 3;
    let url_budget = width.saturating_sub(prefix_len);
    let url = if summary.source_url.is_empty() {
        "-"
    } else {
        summary.source_url.as_str()
    };
    Line::from(vec![
        Span::styled("Source: ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("[{badge}] "), Style::default().fg(Color::Cyan)),
        Span::styled(
            truncate_end(url, url_budget),
            Style::default().fg(Color::White),
        ),
    ])
}

fn overview_save_line(summary: &InspectorSummary, width: usize) -> Line<'static> {
    let dest = if summary.destination.is_empty() {
        "."
    } else {
        summary.destination.as_str()
    };
    Line::from(vec![
        Span::styled("Save:   ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            truncate_end(dest, width.saturating_sub(8)),
            Style::default().fg(Color::Gray),
        ),
    ])
}

fn overview_stats_line(summary: &InspectorSummary, width: usize) -> Line<'static> {
    let pct = percent(summary.downloaded_bytes, summary.total_bytes);
    let mut text = format!(
        "State: {}  Size: {}/{} ({pct}%)",
        summary.state_label,
        format_compact_bytes(summary.downloaded_bytes),
        format_compact_bytes(summary.total_bytes),
    );
    if let Some(priority) = summary.priority {
        let _ = write!(text, "  Prio: {}", priority.label());
    }
    if summary.is_package {
        let _ = write!(
            text,
            "  Files: {}/{}",
            summary.completed_files, summary.present_files
        );
    }
    if summary.speed > 0 {
        let remaining = summary.total_bytes.saturating_sub(summary.downloaded_bytes);
        let _ = write!(
            text,
            "  Rate: {}",
            format_rate_and_eta(summary.speed, remaining, false)
        );
    }
    if summary.is_staged {
        text.push_str("  [Press S to start]");
    }
    if let Some(extract) = summary.extraction_status.as_deref() {
        let _ = write!(text, "  Extract: {extract}");
    }
    Line::from(Span::styled(
        truncate_end(&text, width),
        Style::default().fg(Color::Gray),
    ))
}

fn details_lines(summary: &InspectorSummary, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(extract) = summary.extraction_status.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_end(&format!("Archive extraction: {extract}"), width),
            Style::default().fg(if extract.contains("failed") {
                Color::Red
            } else {
                Color::Green
            }),
        )));
    }
    if summary.detail_rows.is_empty() && lines.is_empty() {
        return vec![Line::from(Span::styled(
            "No item details recorded yet.",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let remaining_slots = 3_usize.saturating_sub(lines.len());
    for entry in summary.detail_rows.iter().take(remaining_slots) {
        lines.push(Line::from(Span::styled(
            truncate_end(entry, width),
            Style::default().fg(Color::Gray),
        )));
    }
    lines
}

fn error_lines(summary: &InspectorSummary, width: usize) -> Vec<Line<'static>> {
    let Some(error) = summary.error.as_deref() else {
        return vec![Line::from(Span::styled(
            "No error recorded for this selection.",
            Style::default().fg(Color::DarkGray),
        ))];
    };
    vec![
        Line::from(Span::styled(
            truncate_end(error, width),
            Style::default().fg(Color::Red),
        )),
        Line::from(Span::styled(
            "Press e for full scrollable error details.",
            Style::default().fg(Color::DarkGray),
        )),
    ]
}

pub(super) fn join_destination(base: &str, rel: &str) -> String {
    if base.is_empty() || base == "." {
        return rel.to_string();
    }
    if rel.is_empty() {
        return base.to_string();
    }
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        rel.trim_start_matches('/')
    )
}

pub(super) fn package_state_summary(
    status: PackageStatus,
    verifying: bool,
    active: bool,
) -> Cow<'static, str> {
    if verifying {
        Cow::Borrowed("verifying")
    } else if active || status.is_downloading() {
        Cow::Borrowed("downloading")
    } else if status.is_failed() {
        Cow::Borrowed("failed")
    } else if status == PackageStatus::Complete {
        Cow::Borrowed("complete")
    } else if status.is_staged() {
        Cow::Borrowed("staged")
    } else {
        Cow::Borrowed("queued")
    }
}

pub(super) const fn source_kind_for_display() -> SourceKind {
    SourceKind::Mega
}
