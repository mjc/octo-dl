//! All drawing / rendering functions.

mod dashboard;
mod popup;

#[cfg(test)]
use crate::core::PackageStatus;

pub use self::dashboard::draw_dashboard;
use self::dashboard::truncate_end;
#[cfg(test)]
use self::dashboard::{
    ActiveDetailSuffix, FileDetail, PackageDetail, RowSlots, byte_label_width,
    dashboard_status_line_view, render_app_file_row, render_byte_label, render_package_name,
    render_truncated_text, text_width,
};
pub(super) use self::popup::draw_confirm_dialog;
use super::app::{App, Popup};
#[cfg(test)]
use super::dashboard::DashboardChrome;
#[cfg(test)]
use super::package_stats::PackageDisplayStats;

pub fn draw(frame: &mut ratatui::Frame, app: &mut App) {
    dashboard::draw_interactive_dashboard(frame, app);
    match app.popup {
        Popup::None => {}
        Popup::Login => popup::draw_login_popup(frame, app),
        Popup::Confirm(_) => popup::draw_confirm_popup(frame, app),
        Popup::Config => popup::draw_config_popup(frame, app),
        Popup::Sort => popup::draw_sort_popup(frame, app),
        Popup::Help => popup::draw_help_popup(frame),
        Popup::ErrorDetail(ref message) => popup::draw_error_detail_popup(frame, message),
    }
}

#[cfg(test)]
#[expect(
    clippy::cast_possible_truncation,
    reason = "Test fixtures use small, fixed terminal dimensions"
)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::{Color, Style};
    use ratatui::widgets::{Block, Borders};

    use super::*;
    use crate::core::{CoreEvent, ResolvedFile, ResolvedPackage};
    use crate::test_support::package_id;
    use crate::tui::app::{App, ConfirmAction, FileEntry, FileStatus};
    use crate::tui::dashboard::{
        DashboardFileRow, DashboardFileStatus, DashboardMetrics, DashboardRow, DashboardTotals,
        DashboardUiMode, DownloadDashboardState,
    };
    use crate::tui::event::DownloadEventSender;
    use crate::tui::package_name::PackageName;

    fn test_app() -> App {
        let (tx, _rx) = DownloadEventSender::channel();
        App::new(9723, tx, true)
    }

    fn render_text(app: &mut App) -> String {
        render_text_with_size(app, 100, 24)
    }

    fn render_text_with_size(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("draw should succeed");
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut output = String::new();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let cell = buffer.cell((x, y)).expect("cell should exist");
                output.push_str(cell.symbol());
            }
            output.push('\n');
        }
        output
    }

    fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("draw should succeed");
        terminal.backend().buffer().clone()
    }

    fn render_dashboard_text_with_size(
        state: &DownloadDashboardState,
        width: u16,
        height: u16,
        selected: Option<usize>,
    ) -> String {
        let buffer = render_dashboard_buffer(state, width, height, selected);
        let area = buffer.area;
        let mut output = String::new();
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let cell = buffer.cell((x, y)).expect("cell should exist");
                output.push_str(cell.symbol());
            }
            output.push('\n');
        }
        output
    }

    fn render_dashboard_buffer(
        state: &DownloadDashboardState,
        width: u16,
        height: u16,
        selected: Option<usize>,
    ) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        let mut list_state = ratatui::widgets::ListState::default();
        list_state.select(selected);
        terminal
            .draw(|frame| {
                draw_dashboard(frame, state, &DashboardChrome::browsing(), &mut list_state);
            })
            .expect("draw should succeed");
        terminal.backend().buffer().clone()
    }

    fn buffer_contains_text_with_color(
        buffer: &ratatui::buffer::Buffer,
        needle: &str,
        color: Color,
    ) -> bool {
        let needle = needle.chars().collect::<Vec<_>>();
        let area = buffer.area;
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let mut matched = true;
                for (offset, expected) in needle.iter().enumerate() {
                    let Some(cell) = buffer.cell((x + offset as u16, y)) else {
                        matched = false;
                        break;
                    };
                    if !cell.symbol().starts_with(*expected) || cell.fg != color {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    return true;
                }
            }
        }
        false
    }

    fn buffer_contains_text_with_style(
        buffer: &ratatui::buffer::Buffer,
        needle: &str,
        fg: Color,
        bg: Color,
    ) -> bool {
        let needle = needle.chars().collect::<Vec<_>>();
        let area = buffer.area;
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let mut matched = true;
                for (offset, expected) in needle.iter().enumerate() {
                    let Some(cell) = buffer.cell((x + offset as u16, y)) else {
                        matched = false;
                        break;
                    };
                    if !cell.symbol().starts_with(*expected) || cell.fg != fg || cell.bg != bg {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    return true;
                }
            }
        }
        false
    }

    fn render_single_line(
        width: u16,
        draw_fn: impl FnOnce(&mut ratatui::Frame, &mut u16),
    ) -> String {
        let backend = TestBackend::new(width, 1);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| {
                let mut x = 0;
                draw_fn(frame, &mut x);
            })
            .expect("draw should succeed");
        let buffer = terminal.backend().buffer();
        let area = buffer.area;
        let mut output = String::new();
        for x in area.x..area.x + area.width {
            let cell = buffer.cell((x, area.y)).expect("cell should exist");
            output.push_str(cell.symbol());
        }
        output
    }

    fn render_byte_label_text(bytes: u64, width: usize) -> String {
        render_single_line(width as u16, |frame, x| {
            let mut remaining = width;
            render_byte_label(frame, x, 0, &mut remaining, bytes, Style::default());
        })
    }

    fn render_package_detail_text(detail: &PackageDetail<'_>, width: usize) -> String {
        render_single_line(width as u16, |frame, x| {
            detail.render(frame, x, 0, width, Style::default());
        })
    }

    fn render_file_detail_text(detail: &FileDetail<'_>, width: usize) -> String {
        render_single_line(width as u16, |frame, x| {
            detail.render(frame, x, 0, width, Style::default());
        })
    }

    fn render_package_name_text(name: &PackageName<'_>, width: usize) -> String {
        render_single_line(width as u16, |frame, x| {
            render_package_name(frame, name, x, 0, width, Style::default());
        })
    }

    #[test]
    fn byte_label_renders_without_allocated_format_bytes_path() {
        let cases = [
            (0, "0 B"),
            (500, "500 B"),
            (1024, "1.00 KB"),
            (1536, "1.50 KB"),
            (1_048_576, "1.00 MB"),
            (1_073_741_824, "1.00 GB"),
        ];

        for (bytes, expected) in cases {
            let rendered = render_byte_label_text(bytes, expected.len());
            assert_eq!(rendered, expected);
            assert_eq!(byte_label_width(bytes), expected.len());
        }
    }

    #[test]
    fn byte_label_rounds_scaled_units_like_format_bytes() {
        let rendered = render_byte_label_text(1537, "1.50 KB".len());

        assert_eq!(rendered, "1.50 KB");
    }

    #[test]
    fn truncated_text_handles_ascii_and_tiny_widths() {
        let wide = render_single_line(5, |frame, x| {
            render_truncated_text(frame, x, 0, "download.bin", 5, Style::default());
        });
        let tiny = render_single_line(1, |frame, x| {
            render_truncated_text(frame, x, 0, "download.bin", 1, Style::default());
        });

        assert_eq!(wide, "down\u{2026}");
        assert_eq!(tiny, "\u{2026}");
    }

    #[test]
    fn truncated_text_never_overflows_when_the_next_character_is_wide() {
        let rendered = render_single_line(2, |frame, x| {
            render_truncated_text(frame, x, 0, "表x", 2, Style::default());
        });

        assert_eq!(rendered, "… ");
    }

    #[test]
    fn compact_local_status_fits_width_and_keeps_failure_visible() {
        let mut app = test_app();
        for index in 0..10 {
            app.insert_test_file(FileEntry {
                id: crate::core::FileId::from(format!("downloading-{index}")),
                name: format!("downloading-{index}"),
                size: 1,
                downloaded: 0,
                status: FileStatus::Downloading,
            });
            app.insert_test_file(FileEntry {
                id: crate::core::FileId::from(format!("queued-{index}")),
                name: format!("queued-{index}"),
                size: 1,
                downloaded: 0,
                status: FileStatus::Queued,
            });
            app.insert_test_file(FileEntry {
                id: crate::core::FileId::from(format!("failed-{index}")),
                name: format!("failed-{index}"),
                size: 1,
                downloaded: 0,
                status: FileStatus::Error("failure".to_string()),
            });
        }

        for width in [16, 20, 28, 32] {
            let spans = dashboard_status_line_view(&app, width, None);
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
    fn narrow_local_rows_preserve_the_right_border() {
        let mut app = test_app();
        let file_id = crate::core::FileId::from("file");
        app.insert_test_file(FileEntry {
            id: file_id.clone(),
            name: "file".to_string(),
            size: 1,
            downloaded: 0,
            status: FileStatus::Queued,
        });
        for content_width in 5..=8 {
            let backend = TestBackend::new((content_width + 2) as u16, 3);
            let mut terminal = Terminal::new(backend).expect("terminal should initialize");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    frame.render_widget(Block::default().borders(Borders::ALL), area);
                    render_app_file_row(frame, &app, true, &file_id, 1, 1, content_width, false);
                })
                .expect("row should draw");

            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell(((content_width + 1) as u16, 1))
                    .unwrap()
                    .symbol(),
                "│",
                "content width {content_width} overwrote the right border"
            );
        }
    }

    #[test]
    fn password_masking_uses_characters_not_utf8_bytes() {
        let mut app = test_app();
        app.popup = Popup::Login;
        app.login.set_credentials(
            "user@example.com".to_string(),
            "密码".to_string(),
            String::new(),
        );

        let rendered = render_text_with_size(&mut app, 80, 20);
        let stars = rendered
            .chars()
            .filter(|character| *character == '*')
            .count();

        assert_eq!(stars, 2);
    }

    #[test]
    fn file_detail_renders_active_verify_speed_and_complete_states() {
        let active = FileDetail::Active {
            downloaded: 40,
            size: 100,
            pct: 40,
            suffix: ActiveDetailSuffix::Active,
        };
        let verifying = FileDetail::Active {
            downloaded: 40,
            size: 100,
            pct: 40,
            suffix: ActiveDetailSuffix::Verify,
        };
        let speed = FileDetail::Active {
            downloaded: 40,
            size: 100,
            pct: 40,
            suffix: ActiveDetailSuffix::Speed {
                bytes_per_sec: 1536,
            },
        };
        let complete = FileDetail::Complete { size: 1536 };

        assert_eq!(
            render_file_detail_text(&active, active.width()),
            "[████░░░░░░] 40%  active"
        );
        assert_eq!(
            render_file_detail_text(&verifying, verifying.width()),
            "[████░░░░░░] 40%  verify"
        );
        assert_eq!(
            render_file_detail_text(&speed, speed.width()),
            "[████░░░░░░] 40%  1.50 KB/s"
        );
        assert_eq!(
            render_file_detail_text(&complete, complete.width()),
            "1.50 KB  done"
        );
    }

    #[test]
    fn file_detail_clips_active_detail_to_available_width() {
        let active = FileDetail::Active {
            downloaded: 40,
            size: 100,
            pct: 40,
            suffix: ActiveDetailSuffix::Active,
        };

        let rendered = render_file_detail_text(&active, 12);

        assert_eq!(rendered, "[████░░░░░░\u{2026}");
    }

    #[test]
    fn package_detail_renders_full_and_compact_forms() {
        let detail = PackageDetail {
            completed: 1,
            present: 2,
            downloaded: 1536,
            total_bytes: 2048,
            percent: 75,
            speed_label: "active",
        };

        assert_eq!(
            render_package_detail_text(&detail, detail.full_width()),
            "1/2 files  1.50 KB / 2.00 KB   75%  active"
        );
        assert_eq!(
            render_package_detail_text(&detail, detail.compact_width()),
            "1/2  2.00 KB   75%  active"
        );
    }

    #[test]
    fn package_detail_clips_compact_form_when_width_is_tiny() {
        let detail = PackageDetail {
            completed: 12,
            present: 345,
            downloaded: 1536,
            total_bytes: 2048,
            percent: 99,
            speed_label: "verify",
        };

        let rendered = render_package_detail_text(&detail, 10);

        assert_eq!(rendered, "12/345  2.");
    }

    #[test]
    fn package_name_borrows_folder_labels_and_mega_url_ids() {
        let folder_label =
            PackageName::new("https://mega.nz/folder/abc#secret", Some("Folder Name"));
        let folder_url = PackageName::new("https://mega.nz/folder/abc#secret", None);
        let file_url = PackageName::new("https://mega.nz/file/def#secret", None);
        let plain_path = PackageName::new("/downloads/Series Name", None);

        assert_eq!(
            render_package_name_text(&folder_label, folder_label.width()),
            "Folder Name"
        );
        assert_eq!(
            render_package_name_text(&folder_url, folder_url.width()),
            "Folder abc"
        );
        assert_eq!(
            render_package_name_text(&file_url, file_url.width()),
            "File def"
        );
        assert_eq!(
            render_package_name_text(&plain_path, plain_path.width()),
            "Series Name"
        );
    }

    #[test]
    fn package_name_truncates_prefixed_mega_labels_without_allocating_name_string() {
        let name = PackageName::new("https://mega.nz/folder/abcdef#secret", None);

        let rendered = render_package_name_text(&name, 8);

        assert_eq!(rendered, "Folder \u{2026}");
    }

    #[test]
    fn row_slots_allocate_name_detail_and_filler_widths() {
        let slots = RowSlots::new(40, 5, 12, 80);

        assert_eq!(slots.detail_width, 12);
        assert_eq!(slots.name_width, 22);
        assert_eq!(slots.filler_width, 1);
    }

    #[test]
    fn row_slots_saturate_when_content_is_too_narrow() {
        let slots = RowSlots::new(8, 5, 12, 80);

        assert_eq!(slots.detail_width, 3);
        assert_eq!(slots.name_width, 0);
        assert_eq!(slots.filler_width, 0);
    }

    #[test]
    fn package_row_stats_collects_totals_activity_and_common_folder() {
        let mut app = test_app();
        let package_id = package_id("pkg-1", "https://mega.nz/folder/pkg");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id,
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "one.bin".to_string().into(),
                        path: "Folder/one.bin".to_string(),
                        size: 100,
                    },
                    ResolvedFile {
                        file_id: "two.bin".to_string().into(),
                        path: "Folder/two.bin".to_string(),
                        size: 200,
                    },
                ],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "one.bin".to_string().into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "one.bin".to_string().into(),
            total_bytes_delta: 40,
            network_bytes_delta: 40,
        });
        let verifying_id: crate::core::FileId = "two.bin".to_string().into();
        app.mark_verification_inflight(
            verifying_id,
            crate::tui::app::VerificationTarget::Resume,
            crate::tui::app::VerificationOwner::Explicit(
                crate::tui::event::VerificationOperationId::new(1),
            ),
        );

        let stats = PackageDisplayStats::new(&app, package_id);

        assert_eq!(stats.present_files, 2);
        assert_eq!(stats.completed_files, 0);
        assert_eq!(stats.downloaded_bytes, 40);
        assert_eq!(stats.total_bytes, 300);
        assert_eq!(stats.folder_label(), Some("Folder"));
        assert!(stats.active());
        assert_eq!(stats.activity_label(PackageStatus::Queued), "verify");
    }

    #[test]
    fn package_row_stats_suppresses_conflicting_folder_label() {
        let mut app = test_app();
        let package_id = package_id("pkg-1", "https://mega.nz/folder/pkg");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id,
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "one.bin".to_string().into(),
                        path: "One/one.bin".to_string(),
                        size: 100,
                    },
                    ResolvedFile {
                        file_id: "two.bin".to_string().into(),
                        path: "Two/two.bin".to_string(),
                        size: 200,
                    },
                ],
            },
        });

        let stats = PackageDisplayStats::new(&app, package_id);

        assert_eq!(stats.folder_label(), None);
        assert_eq!(stats.activity_label(PackageStatus::Downloading), "active");
    }

    #[test]
    fn draw_main_shows_command_mode_navigation() {
        let mut app = test_app();
        app.insert_test_file(FileEntry {
            id: "queued.bin".to_string().into(),
            name: "queued.bin".to_string(),
            size: 10,
            downloaded: 0,
            status: FileStatus::Queued,
        });

        let rendered = render_text(&mut app);

        assert!(!rendered.contains("Add URL(s):"));
        assert!(rendered.contains("0%"));
        assert!(rendered.contains("a:add"));
        assert!(rendered.contains("up/down:select"));
        assert!(rendered.contains("queued.bin"));
        assert!(!rendered.contains("enter:add"));
    }

    #[test]
    fn draw_main_shows_url_editing_mode() {
        let mut app = test_app();
        app.url_input_active = true;
        app.url_input = tui_input::Input::from("https://mega.nz/file/test");

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Add URL(s): editing"));
        assert!(rendered.contains("https://mega.nz/file/test"));
        assert!(rendered.contains("enter:add"));
        assert!(rendered.contains("esc:cancel"));
        assert!(!rendered.contains("q:quit"));
    }

    #[test]
    fn draw_main_swaps_url_input_back_to_progress_when_editing_ends() {
        let mut app = test_app();
        app.url_input_active = true;
        app.url_input = tui_input::Input::from("https://mega.nz/file/test");

        let editing = render_text(&mut app);
        assert!(editing.contains("Add URL(s): editing"));
        assert!(editing.contains("https://mega.nz/file/test"));

        app.url_input_active = false;
        app.url_input.reset();

        let command_mode = render_text(&mut app);
        assert!(!command_mode.contains("Add URL(s):"));
        assert!(!command_mode.contains("https://mega.nz/file/test"));
        assert!(command_mode.contains("0%"));
        assert!(command_mode.contains("a:add"));
    }

    #[test]
    fn draw_main_narrow_width_keeps_quit_visible() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(FileEntry {
            id: "queued.bin".to_string().into(),
            name: "queued.bin".to_string(),
            size: 10,
            downloaded: 0,
            status: FileStatus::Queued,
        });

        let backend = TestBackend::new(20, 16);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| draw(frame, &mut app))
            .expect("draw should succeed");
        let rendered = {
            let buffer = terminal.backend().buffer();
            let area = buffer.area;
            let mut output = String::new();
            for y in area.y..area.y + area.height {
                for x in area.x..area.x + area.width {
                    let cell = buffer.cell((x, y)).expect("cell should exist");
                    output.push_str(cell.symbol());
                }
                output.push('\n');
            }
            output
        };

        assert!(rendered.contains("q:quit"));
        assert!(rendered.contains("a:add"));
    }

    #[test]
    fn draw_main_narrow_status_prioritizes_activity_and_failures() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.set_authenticated_for_test();
        app.set_status("Processing 3 URL(s)...");
        app.replace_test_files(vec![
            FileEntry {
                id: "active.bin".to_string().into(),
                name: "active.bin".to_string(),
                size: 10,
                downloaded: 5,
                status: FileStatus::Downloading,
            },
            FileEntry {
                id: "queued.bin".to_string().into(),
                name: "queued.bin".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Queued,
            },
            FileEntry {
                id: "failed.bin".to_string().into(),
                name: "failed.bin".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Error("boom".to_string()),
            },
        ]);

        let rendered = render_text_with_size(&mut app, 28, 16);

        assert!(rendered.contains("Dl 1, 1 q"));
        assert!(rendered.contains("1 failed"));
        assert!(!rendered.contains("Logged in"));
    }

    #[test]
    fn draw_main_tight_status_falls_back_to_failure_summary() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.set_authenticated_for_test();
        app.set_status("Processing 2 URL(s)...");
        app.replace_test_files(vec![
            FileEntry {
                id: "active.bin".to_string().into(),
                name: "active.bin".to_string(),
                size: 10,
                downloaded: 5,
                status: FileStatus::Downloading,
            },
            FileEntry {
                id: "failed.bin".to_string().into(),
                name: "failed.bin".to_string(),
                size: 10,
                downloaded: 0,
                status: FileStatus::Error("boom".to_string()),
            },
        ]);

        let rendered = render_text_with_size(&mut app, 14, 16);

        assert!(rendered.contains("1 failed"));
        assert!(!rendered.contains("Logged in"));
        assert!(!rendered.contains("Downloading"));
    }

    #[test]
    fn draw_login_popup_wraps_long_login_error() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.popup = Popup::Login;
        app.login.error = Some("invalid RSA private key format".to_string());

        let rendered = render_text_with_size(&mut app, 54, 18);

        assert!(rendered.contains("Login failed"));
        assert!(rendered.contains("invalid RSA private key format"));
        assert!(!rendered.contains("Login failed: Login failed"));
    }

    #[test]
    fn draw_main_narrow_url_mode_keeps_escape_visible() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.url_input_active = true;

        let backend = TestBackend::new(16, 16);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| draw(frame, &mut app))
            .expect("draw should succeed");
        let rendered = {
            let buffer = terminal.backend().buffer();
            let area = buffer.area;
            let mut output = String::new();
            for y in area.y..area.y + area.height {
                for x in area.x..area.x + area.width {
                    let cell = buffer.cell((x, y)).expect("cell should exist");
                    output.push_str(cell.symbol());
                }
                output.push('\n');
            }
            output
        };

        assert!(rendered.contains("esc"));
        assert!(rendered.contains("enter:add"));
    }

    #[test]
    fn draw_confirm_popup_shows_destructive_action_prompt() {
        let mut app = test_app();
        app.insert_test_file(FileEntry {
            id: "danger.bin".to_string().into(),
            name: "danger.bin".to_string(),
            size: 10,
            downloaded: 0,
            status: FileStatus::Queued,
        });
        app.popup = Popup::Confirm(ConfirmAction::Delete(crate::tui::app::QueueTarget::File(
            "danger.bin".to_string().into(),
        )));

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Confirm"));
        assert!(rendered.contains("Delete file: danger.bin"));
        assert!(rendered.contains("y/Enter: confirm"));
        assert!(rendered.contains("n/Esc: cancel"));
    }

    #[test]
    fn draw_main_renders_package_rows_as_primary_rows() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "first.bin".to_string().into(),
                        path: "first.bin".to_string(),
                        size: 10,
                    },
                    ResolvedFile {
                        file_id: "second.bin".to_string().into(),
                        path: "second.bin".to_string(),
                        size: 20,
                    },
                ],
            },
        });
        app.apply_core_event(CoreEvent::FileQueued {
            file_id: "first.bin".to_string().into(),
            accounting: crate::core::FileAccounting::CurrentRun,
        });
        app.apply_core_event(CoreEvent::FileQueued {
            file_id: "second.bin".to_string().into(),
            accounting: crate::core::FileAccounting::CurrentRun,
        });

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Mega Package"));
        assert!(rendered.contains("0/2 files"));
        assert!(!rendered.contains("first.bin"));
        assert!(!rendered.contains("second.bin"));
        assert!(!rendered.contains(">>"));
        assert_eq!(app.file_list_state.selected(), Some(0));
    }

    #[test]
    fn draw_main_expanding_package_shows_file_children() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "b.bin".to_string().into(),
                        path: "b.bin".to_string(),
                        size: 20,
                    },
                    ResolvedFile {
                        file_id: "a.bin".to_string().into(),
                        path: "a.bin".to_string(),
                        size: 10,
                    },
                ],
            },
        });
        app.expand_package(package_id("pkg-1", "https://mega.nz/folder/pkg"));

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Mega Package"));
        assert!(rendered.contains("a.bin"));
        assert!(rendered.contains("b.bin"));
        assert!(
            rendered.find("b.bin").expect("b.bin should render")
                < rendered.find("a.bin").expect("a.bin should render")
        );
    }

    #[test]
    fn draw_main_uses_folder_name_for_url_package_row() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id(
                    "https://mega.nz/folder/abc#secret",
                    "https://mega.nz/folder/abc#secret",
                ),
                source_url: "https://mega.nz/folder/abc#secret".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/abc#secret".to_string()),
                display_name: "https://mega.nz/folder/abc#secret".to_string(),
                files: vec![ResolvedFile {
                    file_id: "file.bin".to_string().into(),
                    path: "Folder Name/file.bin".to_string(),
                    size: 10,
                }],
            },
        });

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Folder Name"));
        assert!(!rendered.contains("https://mega.nz"));
        assert!(!rendered.contains("secret"));
    }

    #[test]
    fn draw_main_uses_progress_glyph_for_merged_package_rows() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-merged", "https://mega.nz/folder/a"),
                source_url: "https://mega.nz/folder/a".to_string(),
                key: crate::core::PackageKey::new("Merged Package".to_string()),
                display_name: "Merged Package".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "episode-1.mkv".to_string().into(),
                        path: "season/episode-1.mkv".to_string(),
                        size: 100,
                    },
                    ResolvedFile {
                        file_id: "episode-2.mkv".to_string().into(),
                        path: "season/episode-2.mkv".to_string(),
                        size: 100,
                    },
                ],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "episode-1.mkv".to_string().into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "episode-1.mkv".to_string().into(),
            total_bytes_delta: 50,
            network_bytes_delta: 50,
        });

        let rendered = render_text(&mut app);

        assert!(rendered.contains("◑ Merged Package"));
        assert!(rendered.contains(" 25%"));
    }

    #[test]
    fn draw_main_colors_active_file_progress_yellow() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(FileEntry {
            id: "active.bin".to_string().into(),
            name: "active.bin".to_string(),
            size: 100,
            downloaded: 40,
            status: FileStatus::Downloading,
        });

        let buffer = render_buffer(&mut app, 100, 24);
        let area = buffer.area;
        let mut saw_yellow_progress = false;
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let cell = buffer.cell((x, y)).expect("cell should exist");
                if cell.symbol() == "4" && cell.fg == Color::Yellow {
                    saw_yellow_progress = true;
                    break;
                }
            }
            if saw_yellow_progress {
                break;
            }
        }

        assert!(
            saw_yellow_progress,
            "active file progress should render in yellow"
        );
    }

    #[test]
    fn draw_main_colors_verification_progress_blue() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        let file_id: crate::core::FileId = "verify.bin".to_string().into();
        app.insert_test_file(FileEntry {
            id: file_id.clone(),
            name: "verify.bin".to_string(),
            size: 100,
            downloaded: 40,
            status: FileStatus::Queued,
        });
        app.mark_verification_inflight(
            file_id,
            crate::tui::app::VerificationTarget::Resume,
            crate::tui::app::VerificationOwner::Explicit(
                crate::tui::event::VerificationOperationId::new(1),
            ),
        );

        let buffer = render_buffer(&mut app, 100, 24);
        let area = buffer.area;
        let mut saw_blue_progress = false;
        for y in area.y..area.y + area.height {
            for x in area.x..area.x + area.width {
                let cell = buffer.cell((x, y)).expect("cell should exist");
                if cell.symbol() == "4" && cell.fg == Color::Blue {
                    saw_blue_progress = true;
                    break;
                }
            }
            if saw_blue_progress {
                break;
            }
        }

        assert!(
            saw_blue_progress,
            "verification progress should render in blue"
        );
    }

    #[test]
    fn draw_main_does_not_show_verify_without_explicit_target() {
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        let file_id: crate::core::FileId = "queued.bin".to_string().into();
        app.insert_test_file(FileEntry {
            id: file_id.clone(),
            name: "queued.bin".to_string(),
            size: 100,
            downloaded: 0,
            status: FileStatus::Queued,
        });
        app.set_reverify_pending(file_id, true);

        let buffer = render_buffer(&mut app, 100, 24);

        assert!(
            !buffer_contains_text_with_color(&buffer, "queued.bin", Color::Blue),
            "inflight bookkeeping without a target should not render as active verification"
        );
    }

    #[test]
    fn draw_main_colors_active_package_blue_while_downloading() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "active.bin".to_string().into(),
                    path: "active.bin".to_string(),
                    size: 20,
                }],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "active.bin".to_string().into(),
            size: 20,
        });

        let buffer = render_buffer(&mut app, 100, 24);

        assert!(
            buffer_contains_text_with_color(&buffer, "Mega Package", Color::Blue),
            "downloading package row should render in blue"
        );
    }

    #[test]
    fn draw_main_colors_active_package_blue_while_verifying() {
        let mut app = test_app();
        let file_id: crate::core::FileId = "verify.bin".to_string().into();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: "verify.bin".to_string(),
                    size: 20,
                }],
            },
        });
        app.apply_core_event(CoreEvent::FileCompleted {
            file_id: file_id.clone(),
        });
        app.mark_verification_inflight(
            file_id,
            crate::tui::app::VerificationTarget::Completed,
            crate::tui::app::VerificationOwner::Explicit(
                crate::tui::event::VerificationOperationId::new(1),
            ),
        );

        let buffer = render_buffer(&mut app, 100, 24);

        assert!(
            buffer_contains_text_with_color(&buffer, "Mega Package", Color::Blue),
            "verifying package row should render in blue"
        );
    }

    #[test]
    fn draw_main_failed_packages_expand_by_default() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "active.bin".to_string().into(),
                    path: "active.bin".to_string(),
                    size: 20,
                }],
            },
        });
        app.apply_core_event(CoreEvent::FileFailed {
            file_id: "active.bin".to_string().into(),
            message: "boom".to_string(),
        });

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Mega Package"));
        assert!(rendered.contains("active.bin"));
    }

    #[test]
    fn draw_main_downloading_packages_do_not_auto_expand() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg-1", "https://mega.nz/folder/pkg"),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
                display_name: "Mega Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: "active.bin".to_string().into(),
                    path: "active.bin".to_string(),
                    size: 20,
                }],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "active.bin".to_string().into(),
            size: 20,
        });

        let rendered = render_text(&mut app);

        assert!(rendered.contains("Mega Package"));
        assert!(!rendered.contains("active.bin"));
    }

    #[test]
    fn draw_main_replaces_stale_processing_status_when_files_exist() {
        let mut app = test_app();
        app.set_status("Processing 13 URL(s)...");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Root".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "active.bin".to_string().into(),
                        path: "active.bin".to_string(),
                        size: 100,
                    },
                    ResolvedFile {
                        file_id: "queued.bin".to_string().into(),
                        path: "queued.bin".to_string(),
                        size: 100,
                    },
                ],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "active.bin".to_string().into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "active.bin".to_string().into(),
            total_bytes_delta: 20,
            network_bytes_delta: 20,
        });

        let rendered = render_text(&mut app);

        assert!(!rendered.contains("Processing 13 URL"));
        assert!(rendered.contains("Downloading 1 file(s), 1 queued"));
    }

    #[test]
    fn draw_main_does_not_show_zero_byte_rate_for_active_work() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Root".to_string(),
                files: vec![ResolvedFile {
                    file_id: "active.bin".to_string().into(),
                    path: "active.bin".to_string(),
                    size: 100,
                }],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "active.bin".to_string().into(),
            size: 100,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "active.bin".to_string().into(),
            total_bytes_delta: 20,
            network_bytes_delta: 20,
        });
        app.expand_package(package_id("pkg", "https://mega.nz/folder/root"));
        app.current_speed = 0;

        let rendered = render_text(&mut app);

        assert!(!rendered.contains("0 B/s"));
        assert!(rendered.contains("active"));
    }

    #[test]
    fn draw_main_shows_bandwidth_and_eta_for_active_transfers() {
        let mut app = test_app();
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/root"),
                source_url: "https://mega.nz/folder/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/folder/root".to_string()),
                display_name: "Root".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "active.bin".to_string().into(),
                        path: "active.bin".to_string(),
                        size: 50,
                    },
                    ResolvedFile {
                        file_id: "queued.bin".to_string().into(),
                        path: "queued.bin".to_string(),
                        size: 50,
                    },
                ],
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: "active.bin".to_string().into(),
            size: 50,
        });
        app.apply_core_event(CoreEvent::FileProgress {
            file_id: "active.bin".to_string().into(),
            total_bytes_delta: 20,
            network_bytes_delta: 20,
        });
        app.current_speed = 20;

        let rendered = render_text(&mut app);

        assert!(rendered.contains("20 B/s"));
        assert!(rendered.contains("eta 4s"));
    }

    fn sample_dashboard_state() -> DownloadDashboardState {
        DownloadDashboardState {
            authenticated: true,
            paused: false,
            logging_in: false,
            login_error: None,
            popup: Popup::None,
            ui_mode: DashboardUiMode::Attached,
            status: "ready".to_string(),
            packages: Vec::new(),
            files: Vec::new(),
            rows: Vec::new(),
            totals: DashboardTotals {
                total_downloaded: 0,
                total_size: 0,
                files_completed: 0,
                files_total: 0,
                current_speed: 0,
                run_total_bytes: 0,
                run_completed_bytes: 0,
                run_file_total: 0,
                run_file_completed: 0,
            },
            metrics: DashboardMetrics {
                cpu_usage: 0.0,
                memory_rss: 0,
                api_port: Some(9723),
            },
            config: crate::DownloadConfig::default(),
        }
    }

    #[test]
    fn draw_dashboard_snapshot_renders_orphan_file_package_prefix() {
        let mut state = sample_dashboard_state();
        state.files.push(DashboardFileRow {
            id: "file-1".to_string(),
            package_id: Some("pkg-1".to_string()),
            name: "movie.mkv".to_string(),
            size: 100,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: Some("pkg".to_string()),
        });
        state.rows.push(DashboardRow::File {
            package_id: None,
            file_id: "file-1".to_string(),
        });

        let rendered = render_dashboard_text_with_size(&state, 80, 12, None);

        assert!(rendered.contains("[pkg] movie.mkv"));
    }

    #[test]
    fn draw_dashboard_snapshot_keeps_selected_missing_row_highlight() {
        let mut state = sample_dashboard_state();
        state.rows.push(DashboardRow::Package {
            package_id: "missing".to_string(),
        });

        let buffer = render_dashboard_buffer(&state, 80, 12, Some(0));

        assert!(buffer_contains_text_with_style(
            &buffer,
            " ",
            Color::Reset,
            Color::DarkGray,
        ));
    }

    #[test]
    fn draw_dashboard_snapshot_highlights_selected_verifying_detail() {
        let mut state = sample_dashboard_state();
        state.files.push(DashboardFileRow {
            id: "file-1".to_string(),
            package_id: Some("pkg-1".to_string()),
            name: "verify.bin".to_string(),
            size: 100,
            downloaded: 40,
            speed: 0,
            status: DashboardFileStatus::Verifying,
            package_label: None,
        });
        state.rows.push(DashboardRow::File {
            package_id: Some("pkg-1".to_string()),
            file_id: "file-1".to_string(),
        });

        let buffer = render_dashboard_buffer(&state, 80, 12, Some(0));

        assert!(buffer_contains_text_with_style(
            &buffer,
            "verify",
            Color::Blue,
            Color::DarkGray,
        ));
    }

    #[test]
    fn draw_dashboard_snapshot_keeps_selected_queued_name_legible() {
        let mut state = sample_dashboard_state();
        state.files.push(DashboardFileRow {
            id: "queued.bin".to_string(),
            package_id: Some("pkg-1".to_string()),
            name: "queued.bin".to_string(),
            size: 100,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: None,
        });
        state.rows.push(DashboardRow::File {
            package_id: Some("pkg-1".to_string()),
            file_id: "queued.bin".to_string(),
        });

        let buffer = render_dashboard_buffer(&state, 80, 12, Some(1));

        assert!(buffer_contains_text_with_style(
            &buffer,
            "queued.bin",
            Color::White,
            Color::DarkGray,
        ));
    }

    #[test]
    fn dashboard_hides_api_port_when_listener_is_disabled() {
        let mut state = sample_dashboard_state();
        state.metrics.api_port = None;

        let rendered = render_dashboard_text_with_size(&state, 100, 16, None);

        assert!(!rendered.contains("API:"));
    }

    #[test]
    fn empty_dashboard_shows_add_url_hint() {
        let state = DownloadDashboardState::empty(DashboardUiMode::Tui, "", None);

        let rendered = render_dashboard_text_with_size(&state, 80, 16, None);

        assert!(rendered.contains("No files queued"));
        assert!(rendered.contains("add download URLs"));
    }
}
