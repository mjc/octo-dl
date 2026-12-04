use ratatui::layout::Rect;

use crate::core::PackageStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterTab {
    #[default]
    All,
    Active,
    Queued,
    Done,
    Failed,
}

impl FilterTab {
    pub const ALL: [Self; 5] = [
        Self::All,
        Self::Active,
        Self::Queued,
        Self::Done,
        Self::Failed,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Active",
            Self::Queued => "Queued",
            Self::Done => "Done",
            Self::Failed => "Failed",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Active => "Act",
            Self::Queued => "Que",
            Self::Done => "Done",
            Self::Failed => "Fail",
        }
    }

    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::All => 1,
            Self::Active => 2,
            Self::Queued => 3,
            Self::Done => 4,
            Self::Failed => 5,
        }
    }

    #[must_use]
    pub const fn from_digit(ch: char) -> Option<Self> {
        match ch {
            '1' => Some(Self::All),
            '2' => Some(Self::Active),
            '3' => Some(Self::Queued),
            '4' => Some(Self::Done),
            '5' => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    #[default]
    Overview,
    Details,
    Error,
}

impl InspectorTab {
    pub const ALL: [Self; 3] = [Self::Overview, Self::Details, Self::Error];

    #[must_use]
    pub const fn label(self, is_package: bool) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Details => {
                if is_package {
                    "Files"
                } else {
                    "Transfer"
                }
            }
            Self::Error => "Error",
        }
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Overview => Self::Details,
            Self::Details => Self::Error,
            Self::Error => Self::Overview,
        }
    }

    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Error,
            Self::Details => Self::Overview,
            Self::Error => Self::Details,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ItemFilterFlags {
    Active,
    #[default]
    Queued,
    Done,
    Failed,
}

impl ItemFilterFlags {
    #[must_use]
    pub const fn for_package(
        status: PackageStatus,
        active: bool,
        present_files: usize,
        completed_files: usize,
        any_file_failed: bool,
    ) -> Self {
        let is_failed = status.is_failed() || any_file_failed;
        if active || status.is_downloading() {
            Self::Active
        } else if is_failed {
            Self::Failed
        } else if matches_complete_package(status, present_files, completed_files) {
            Self::Done
        } else {
            Self::Queued
        }
    }

    #[must_use]
    pub const fn for_file(active: bool, complete: bool, failed: bool) -> Self {
        if failed {
            Self::Failed
        } else if active {
            Self::Active
        } else if complete {
            Self::Done
        } else {
            Self::Queued
        }
    }

    #[must_use]
    pub const fn matches_tab(self, tab: FilterTab) -> bool {
        match tab {
            FilterTab::All => true,
            FilterTab::Active => match self {
                Self::Active => true,
                Self::Queued | Self::Done | Self::Failed => false,
            },
            FilterTab::Queued => match self {
                Self::Queued => true,
                Self::Active | Self::Done | Self::Failed => false,
            },
            FilterTab::Done => match self {
                Self::Done => true,
                Self::Active | Self::Queued | Self::Failed => false,
            },
            FilterTab::Failed => match self {
                Self::Failed => true,
                Self::Active | Self::Queued | Self::Done => false,
            },
        }
    }
}

const fn matches_complete_package(
    status: PackageStatus,
    present_files: usize,
    completed_files: usize,
) -> bool {
    match status {
        PackageStatus::Complete => true,
        PackageStatus::Pending
        | PackageStatus::Queued
        | PackageStatus::Downloading
        | PackageStatus::Partial
        | PackageStatus::Failed => present_files > 0 && completed_files == present_files,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FilterCounts {
    pub all: usize,
    pub active: usize,
    pub queued: usize,
    pub done: usize,
    pub failed: usize,
}

impl FilterCounts {
    #[must_use]
    pub const fn count(self, tab: FilterTab) -> usize {
        match tab {
            FilterTab::All => self.all,
            FilterTab::Active => self.active,
            FilterTab::Queued => self.queued,
            FilterTab::Done => self.done,
            FilterTab::Failed => self.failed,
        }
    }

    pub const fn record(&mut self, flags: ItemFilterFlags) {
        self.all = self.all.saturating_add(1);
        match flags {
            ItemFilterFlags::Active => self.active = self.active.saturating_add(1),
            ItemFilterFlags::Queued => self.queued = self.queued.saturating_add(1),
            ItemFilterFlags::Done => self.done = self.done.saturating_add(1),
            ItemFilterFlags::Failed => self.failed = self.failed.saturating_add(1),
        }
    }
}

#[must_use]
pub(in crate::tui) fn tab_label_text(tab: FilterTab, counts: FilterCounts, narrow: bool) -> String {
    let label = if narrow {
        tab.short_label()
    } else {
        tab.label()
    };
    format!("{} {} {}", tab.number(), label, counts.count(tab))
}

#[must_use]
pub(in crate::tui) fn tab_hitboxes(
    tabs_area: Rect,
    counts: FilterCounts,
    narrow: bool,
) -> [(FilterTab, Rect); 5] {
    let mut hitboxes = [(FilterTab::All, Rect::default()); 5];
    if tabs_area.width == 0 || tabs_area.height == 0 {
        return hitboxes;
    }

    let right_limit = tabs_area.x.saturating_add(tabs_area.width);
    let mut cursor_x = tabs_area.x;
    for (idx, &tab) in FilterTab::ALL.iter().enumerate() {
        let label_len =
            u16::try_from(tab_label_text(tab, counts, narrow).len()).unwrap_or(u16::MAX);
        let pill_width = label_len.saturating_add(2);
        let remaining = right_limit.saturating_sub(cursor_x);
        if remaining == 0 {
            hitboxes[idx] = (tab, Rect::default());
        } else {
            let clipped_width = pill_width.min(remaining);
            hitboxes[idx] = (tab, Rect::new(cursor_x, tabs_area.y, clipped_width, 1));
        }
        cursor_x = cursor_x.saturating_add(pill_width).saturating_add(1);
    }
    hitboxes
}

#[must_use]
pub(in crate::tui) fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim();
    if needle.is_empty() {
        return true;
    }
    let needle_bytes = needle.as_bytes();
    let haystack_bytes = haystack.as_bytes();
    if needle_bytes.len() > haystack_bytes.len() {
        return false;
    }
    haystack_bytes
        .windows(needle_bytes.len())
        .any(|window| window.eq_ignore_ascii_case(needle_bytes))
}
