use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{DashboardActivityCounts, DashboardView, byte_label_width, push_byte_label};
use crate::core::PackageStatus;
use crate::tui::app::Popup;
use crate::tui::dashboard::{DashboardChrome, DashboardUiMode};

pub(super) fn aggregate_progress_label_view<V: DashboardView + ?Sized>(
    view: &V,
    counts: DashboardActivityCounts,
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
    let transfer = aggregate_transfer_label_view(view, counts);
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

fn aggregate_transfer_label_view<V: DashboardView + ?Sized>(
    view: &V,
    counts: DashboardActivityCounts,
) -> String {
    let totals = view.totals();
    if totals.current_speed == 0 {
        return aggregate_activity_label_view(totals.current_speed, counts);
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

fn aggregate_activity_label_view(current_speed: u64, counts: DashboardActivityCounts) -> String {
    if current_speed > 0 || counts.downloading > 0 || counts.verifying > 0 {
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

#[cfg(test)]
pub(in crate::tui::draw) fn dashboard_status_line_view<V: DashboardView + ?Sized>(
    view: &V,
    width: u16,
    selected: Option<usize>,
) -> Vec<Span<'static>> {
    dashboard_status_line_view_with_counts_and_override(
        view,
        view.activity_counts(),
        width,
        selected,
        None,
    )
}

pub(super) fn dashboard_status_line_view_with_counts_and_override<V: DashboardView + ?Sized>(
    view: &V,
    counts: DashboardActivityCounts,
    width: u16,
    selected: Option<usize>,
    status_override: Option<&str>,
) -> Vec<Span<'static>> {
    let totals = view.totals();
    let selected_error = selected.and_then(|index| view.selected_error_message(index));
    status_line_policy(
        width,
        view.authenticated(),
        view.logging_in(),
        status_override.unwrap_or_else(|| view.status()),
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

pub(super) fn controls_label_view<V: DashboardView + ?Sized>(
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

pub(in crate::tui::draw) fn truncate_end(value: &str, max_width: usize) -> String {
    truncate_end_cow(value, max_width).into_owned()
}

pub(super) fn truncate_prefix_by_width(value: &str, max_width: usize) -> &str {
    if value.is_ascii() {
        return &value[..max_width.min(value.len())];
    }
    let mut width = 0_usize;
    let mut split_byte = 0_usize;
    for (byte_idx, ch) in value.char_indices() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width.saturating_add(ch_width) > max_width {
            break;
        }
        width = width.saturating_add(ch_width);
        split_byte = byte_idx + ch.len_utf8();
    }
    &value[..split_byte]
}

pub(super) fn truncate_end_cow(value: &str, max_width: usize) -> Cow<'_, str> {
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    if text_width(value) <= max_width {
        return Cow::Borrowed(value);
    }
    if max_width <= 1 {
        return Cow::Borrowed("\u{2026}");
    }
    let prefix = truncate_prefix_by_width(value, max_width.saturating_sub(1));
    let mut truncated = String::with_capacity(prefix.len() + '\u{2026}'.len_utf8());
    truncated.push_str(prefix);
    truncated.push('\u{2026}');
    Cow::Owned(truncated)
}

pub(in crate::tui::draw) fn text_width(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        UnicodeWidthStr::width(value)
    }
}
