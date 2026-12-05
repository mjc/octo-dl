use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use smallvec::SmallVec;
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
    let max_width = usize::from(width.saturating_sub(2));
    let transfer = aggregate_transfer_label_view(view, counts);
    let mut label = String::with_capacity(
        36 + byte_label_width(totals.total_downloaded)
            + byte_label_width(totals.total_size)
            + transfer.len(),
    );
    let _ = write!(
        label,
        "{pct}%  {}/{} files  ",
        totals.files_completed, totals.files_total
    );
    push_byte_label(&mut label, totals.total_downloaded);
    label.push_str(" / ");
    push_byte_label(&mut label, totals.total_size);
    label.push_str("  ");
    label.push_str(&transfer);
    if text_width(&label) <= max_width {
        return label;
    }
    label.clear();
    let _ = write!(
        label,
        "{pct}%  {}/{}  {transfer}",
        totals.files_completed, totals.files_total
    );
    if text_width(&label) <= max_width {
        return label;
    }
    label.clear();
    let _ = write!(label, "{pct}%  {transfer}");
    truncate_end_cow_owned(Cow::Owned(label), max_width).into_owned()
}

fn aggregate_transfer_label_view<V: DashboardView + ?Sized>(
    view: &V,
    counts: DashboardActivityCounts,
) -> Cow<'static, str> {
    let totals = view.totals();
    if totals.current_speed == 0 {
        return aggregate_activity_label_view(totals.current_speed, counts);
    }
    let remaining = totals.total_size.saturating_sub(totals.total_downloaded);
    let mut label = String::with_capacity(byte_label_width(totals.current_speed) + 20);
    push_byte_label(&mut label, totals.current_speed);
    label.push_str("/s");
    if remaining > 0 {
        let eta_secs = remaining.div_ceil(totals.current_speed).max(1);
        let _ = write!(label, "  eta {eta_secs}s");
    }
    Cow::Owned(label)
}

fn aggregate_activity_label_view(
    current_speed: u64,
    counts: DashboardActivityCounts,
) -> Cow<'static, str> {
    if current_speed > 0 || counts.downloading > 0 || counts.verifying > 0 {
        return Cow::Borrowed("active");
    }
    if counts.queued > 0 {
        let mut label = String::with_capacity(16);
        let _ = write!(label, "{} queued", counts.queued);
        return Cow::Owned(label);
    }
    if counts.staged > 0 {
        let mut label = String::with_capacity(16);
        let _ = write!(label, "{} staged", counts.staged);
        return Cow::Owned(label);
    }
    Cow::Borrowed("idle")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatusSegmentKind {
    Authenticated,
    Status,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StatusSegment<'a> {
    pub(super) kind: StatusSegmentKind,
    pub(super) text: Cow<'a, str>,
}

pub(super) fn fit_status_segments<'a>(
    authenticated: Option<&'a str>,
    status: Option<Cow<'a, str>>,
    error: Option<Cow<'a, str>>,
    width: usize,
) -> SmallVec<[StatusSegment<'a>; 3]> {
    let mut segments: SmallVec<[(StatusSegmentKind, Cow<'a, str>); 3]> = SmallVec::new();
    if let Some(text) = authenticated.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Authenticated, Cow::Borrowed(text)));
    }
    if let Some(text) = status.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Status, text));
    }
    if let Some(text) = error.filter(|text| !text.is_empty()) {
        segments.push((StatusSegmentKind::Error, text));
    }
    loop {
        if segments.is_empty() || width == 0 {
            return SmallVec::new();
        }

        let separator_width = 3_usize.saturating_mul(segments.len().saturating_sub(1));
        let mut remaining = width.saturating_sub(separator_width);
        let mut budgets = [0_usize; 3];
        let error_index = segments
            .iter()
            .position(|(kind, _)| *kind == StatusSegmentKind::Error);
        let final_index = error_index.unwrap_or(segments.len());

        if let Some(index) = error_index {
            budgets[index] = text_width(&segments[index].1).min(remaining);
            remaining = remaining.saturating_sub(budgets[index]);
        }

        for index in 0..final_index {
            let slots = final_index - index;
            let budget = text_width(&segments[index].1).min(remaining / slots.max(1));
            budgets[index] = budget;
            remaining = remaining.saturating_sub(budget);
        }
        if error_index.is_none() && final_index > 0 {
            budgets[final_index - 1] = budgets[final_index - 1].saturating_add(remaining);
        }

        let active_budgets = &budgets[..segments.len()];
        if active_budgets.iter().all(|&budget| budget > 0) {
            return segments
                .into_iter()
                .zip(budgets)
                .map(|((kind, text), budget)| StatusSegment {
                    kind,
                    text: truncate_end_cow_owned(text, budget),
                })
                .filter(|segment| !segment.text.is_empty())
                .collect();
        }

        if active_budgets.iter().any(|&budget| budget > 0) {
            let mut idx = 0;
            segments.retain(|_| {
                let keep = budgets[idx] > 0;
                idx += 1;
                keep
            });
        } else {
            segments.remove(0);
        }
    }
}

pub(super) fn status_spans<'a>(
    segments: impl IntoIterator<Item = StatusSegment<'a>>,
) -> Vec<Span<'a>> {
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
) -> Vec<Span<'_>> {
    dashboard_status_line_view_with_counts_and_override(
        view,
        view.activity_counts(),
        width,
        selected,
        None,
    )
}

pub(super) fn dashboard_status_line_view_with_counts_and_override<'a, V: DashboardView + ?Sized>(
    view: &'a V,
    counts: DashboardActivityCounts,
    width: u16,
    selected: Option<usize>,
    status_override: Option<&'a str>,
) -> Vec<Span<'a>> {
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
pub(super) fn status_line_policy<'a>(
    width: u16,
    authenticated: bool,
    logging_in: bool,
    status: &'a str,
    files_empty: bool,
    file_count: usize,
    files_total: usize,
    files_completed: usize,
    error_count: usize,
    downloading: usize,
    queued: usize,
    selected_error: Option<&'a str>,
) -> Vec<Span<'a>> {
    let width = usize::from(width);
    if width <= 16 && error_count > 0 && selected_error.is_none() {
        return status_spans(fit_status_segments(
            None,
            None,
            Some(Cow::Owned(failed_count_label(error_count))),
            width,
        ));
    }
    let error_text = selected_error
        .map(Cow::Borrowed)
        .or_else(|| (error_count > 0).then(|| Cow::Owned(failed_count_label(error_count))));
    if width <= 32 && downloading > 0 {
        return status_spans(fit_status_segments(
            None,
            Some(Cow::Owned(compact_activity_label(downloading, queued))),
            error_text,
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
    status_spans(fit_status_segments(
        authenticated,
        Some(status),
        error_text,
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
) -> Cow<'_, str> {
    if !is_processing_status(status) || files_empty {
        return Cow::Borrowed(status);
    }
    if downloading > 0 {
        let mut status = String::with_capacity(40);
        let _ = write!(status, "Downloading {downloading} file(s), {queued} queued");
        return Cow::Owned(status);
    }
    if files_total > 0 {
        let mut status = String::with_capacity(40);
        let _ = write!(
            status,
            "Queued {queued} file(s), {files_completed}/{files_total} complete"
        );
        return Cow::Owned(status);
    }
    let mut status = String::with_capacity(24);
    let _ = write!(status, "Queued {file_count} file(s)");
    Cow::Owned(status)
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
) -> Cow<'static, str> {
    let text = if *view.popup() == Popup::AddDownload {
        if width >= 58 {
            "enter:add  ctrl+s:stage  ctrl+p:add paused  esc:cancel"
        } else if width >= 40 {
            "enter:add  ctrl+s:stage  esc:cancel"
        } else if width >= 24 {
            "enter:add  esc:cancel"
        } else if width >= 14 {
            "enter:add  esc"
        } else {
            "esc"
        }
    } else if chrome.filter_editing {
        if width >= 36 {
            "type:filter  enter:done  esc:clear"
        } else {
            "enter:done  esc:clear"
        }
    } else if *view.popup() != Popup::None {
        "esc:close"
    } else if view.ui_mode() == DashboardUiMode::Attached {
        if width >= 112 {
            "a:add  /:filter  1-6:tabs  enter:open  space/p:pause  S:start  P:prio  i:info  c:policy  d:del  r:retry  ?:help  q:quit"
        } else if width >= 88 {
            "a:add  /:filter  1-6:tabs  space:pause  S:start  P:prio  i:info  c:policy  ?:help  q:quit"
        } else if width >= 56 {
            "a:add  /:filter  space:pause  S:start  i:info  ?:help  q:quit"
        } else if width >= 32 {
            "a:add  /:filter  space:pause  q:quit"
        } else {
            "p:pause  q:quit"
        }
    } else if width >= 112 {
        "a:add  /:filter  1-6:tabs  enter:open  space/p:pause  S:start  P:prio  i:info  s:sort  d:del  c:cfg  ?:help  q:quit"
    } else if width >= 88 {
        "a:add  /:filter  1-6:tabs  space:pause  S:start  P:prio  i:info  c:cfg  ?:help  q:quit"
    } else if width >= 58 {
        "a:add  /:filter  1-6:tabs  space:pause  i:info  d:del  ?:help  q:quit"
    } else if width >= 40 {
        "a:add  /:filter  space:pause  ?:help  q:quit"
    } else if width >= 18 {
        "a:add  q:quit"
    } else {
        "q:quit"
    };
    truncate_end_cow(text, usize::from(width))
}

pub(in crate::tui::draw) fn focused_url_input_view(
    value: &str,
    cursor: usize,
    width: u16,
) -> (&str, Option<u16>) {
    if width == 0 {
        return ("", None);
    }

    let visible_width = usize::from(width.saturating_sub(1));
    if visible_width == 0 {
        return ("", Some(0));
    }

    let cursor_byte = value
        .char_indices()
        .nth(cursor)
        .map_or(value.len(), |(idx, _)| idx);
    let mut start_byte = cursor_byte;
    let mut before_width = 0_usize;
    for (byte_idx, ch) in value[..cursor_byte].char_indices().rev() {
        let character_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if before_width.saturating_add(character_width) > visible_width {
            break;
        }
        start_byte = byte_idx;
        before_width = before_width.saturating_add(character_width);
    }

    let mut end_byte = cursor_byte;
    let mut total_width = before_width;
    for (rel_idx, ch) in value[cursor_byte..].char_indices() {
        let character_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if total_width.saturating_add(character_width) > visible_width {
            break;
        }
        end_byte = cursor_byte + rel_idx + ch.len_utf8();
        total_width = total_width.saturating_add(character_width);
    }
    (
        &value[start_byte..end_byte],
        Some(u16::try_from(before_width).unwrap_or(u16::MAX)),
    )
}

fn is_processing_status(status: &str) -> bool {
    status.starts_with("Processing ")
}

pub(super) const fn package_status_style(
    status: PackageStatus,
    _percent: u64,
) -> (&'static str, Color) {
    match status {
        PackageStatus::Downloading | PackageStatus::Partial => ("\u{25cf}", Color::Cyan),
        PackageStatus::Failed => ("\u{2717}", Color::Red),
        PackageStatus::Complete => ("\u{2713}", Color::Green),
        PackageStatus::Staged => ("\u{25c7}", Color::Magenta),
        PackageStatus::Queued | PackageStatus::Pending => ("\u{00b7}", Color::DarkGray),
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

fn truncate_end_cow_owned(value: Cow<'_, str>, max_width: usize) -> Cow<'_, str> {
    if max_width == 0 {
        return Cow::Borrowed("");
    }
    if text_width(&value) <= max_width {
        return value;
    }
    if max_width <= 1 {
        return Cow::Borrowed("\u{2026}");
    }
    let prefix = truncate_prefix_by_width(&value, max_width.saturating_sub(1));
    let mut truncated = String::with_capacity(prefix.len() + '\u{2026}'.len_utf8());
    truncated.push_str(prefix);
    truncated.push('\u{2026}');
    Cow::Owned(truncated)
}

pub(super) fn truncate_end_cow(value: &str, max_width: usize) -> Cow<'_, str> {
    truncate_end_cow_owned(Cow::Borrowed(value), max_width)
}

pub(in crate::tui::draw) fn text_width(value: &str) -> usize {
    if value.is_ascii() {
        value.len()
    } else {
        UnicodeWidthStr::width(value)
    }
}
