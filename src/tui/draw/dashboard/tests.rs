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

    assert!(text_width(visible) <= 3);
    assert!(usize::from(cursor.expect("cursor should be visible")) <= 3);
}

#[test]
fn dashboard_status_line_fits_all_spans_inside_available_width() {
    let mut state = DownloadDashboardState::empty(DashboardUiMode::Attached, "", Some(9723));
    state.authenticated = true;
    state.status = "Processing a very long status message".to_string();
    state.files = vec![DashboardFileRow {
        id: "failed".to_string(),
        name: "failed".to_string(),
        size: 1,
        status: DashboardFileStatus::Error {
            message: "connection reset by peer".to_string(),
        },
        ..Default::default()
    }];
    state.rows = vec![DashboardRow::File {
        package_id: None,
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
        Some(std::borrow::Cow::Borrowed("Downloading")),
        Some(std::borrow::Cow::Borrowed("Connection reset")),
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
        },
    });
    app.apply_core_event(crate::core::CoreEvent::FileFailed {
        file_id: "file1.bin".into(),
        message: "boom".to_string(),
    });
    app.toggle_package_expanded(pkg_id);
    app.sync_visible_files();

    let state = app.dashboard_state(DashboardUiMode::Tui);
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
    assert!(text.contains("\u{25b8} \u{2717} Failed") || text.contains("\u{25b8} ! Failed"));
    assert!(!text.contains("\u{25be} "));
}

#[test]
fn compact_dashboard_status_fits_width_and_keeps_failure_visible() {
    let mut state = DownloadDashboardState::empty(DashboardUiMode::Attached, "", Some(9723));
    for index in 0..10 {
        state.files.push(DashboardFileRow {
            id: format!("downloading-{index}"),
            name: format!("downloading-{index}"),
            size: 1,
            status: DashboardFileStatus::Downloading,
            ..Default::default()
        });
        state.files.push(DashboardFileRow {
            id: format!("queued-{index}"),
            name: format!("queued-{index}"),
            size: 1,
            status: DashboardFileStatus::Queued,
            ..Default::default()
        });
        state.files.push(DashboardFileRow {
            id: format!("failed-{index}"),
            name: format!("failed-{index}"),
            size: 1,
            status: DashboardFileStatus::Error {
                message: "failure".to_string(),
            },
            ..Default::default()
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
        name: "file".to_string(),
        size: 1,
        status: DashboardFileStatus::Queued,
        ..Default::default()
    };

    for content_width in 5..=8 {
        let backend = TestBackend::new(u16::try_from(content_width + 2).unwrap(), 3);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(Block::default().borders(Borders::ALL), area);
                super::render_dashboard_file_row(frame, &file, false, 1, 1, content_width, false);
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
            name: "file".to_string(),
            size: 1,
            status: DashboardFileStatus::Queued,
            ..Default::default()
        }],
        rows: vec![DashboardRow::File {
            package_id: None,
            file_id: "file".to_string(),
        }],
        ..DownloadDashboardState::empty(DashboardUiMode::Attached, "", Some(9723))
    };
    let backend = TestBackend::new(5, 3);
    let mut terminal = Terminal::new(backend).expect("terminal should initialize");
    let mut list_state = ListState::default();
    list_state.select(Some(0));
    terminal
        .draw(|frame| {
            let block = Block::default().borders(Borders::ALL);
            let inner = block.inner(frame.area());
            frame.render_widget(block, frame.area());
            draw_dashboard_file_list(frame, &state, &mut list_state, inner);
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
            total_bytes: 100,
            percent: 10,
            ..Default::default()
        }],
        files: vec![DashboardFileRow {
            id: "file".to_string(),
            package_id: Some("pkg".to_string()),
            name: "file".to_string(),
            size: 100,
            downloaded: 10,
            status: DashboardFileStatus::Verifying,
            ..Default::default()
        }],
        rows: vec![DashboardRow::Package {
            package_id: "pkg".to_string(),
        }],
        ..DownloadDashboardState::empty(DashboardUiMode::Attached, "", Some(9723))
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

#[test]
fn wide_and_narrow_dashboards_render_tabs_headers_and_source_badges() {
    let mut state = DownloadDashboardState {
        packages: vec![DashboardPackageRow {
            id: "pkg".to_string(),
            source_url: "https://mega.nz/folder/demo".to_string(),
            display_name: "Demo".to_string(),
            status: PackageStatus::Downloading,
            file_ids: vec!["f1".to_string()],
            present_files: 1,
            total_bytes: 1_000_000,
            downloaded_bytes: 500_000,
            percent: 50,
            ..Default::default()
        }],
        files: vec![DashboardFileRow {
            id: "f1".to_string(),
            package_id: Some("pkg".to_string()),
            name: "f1.bin".to_string(),
            size: 1_000_000,
            downloaded: 500_000,
            speed: 100_000,
            status: DashboardFileStatus::Downloading,
            ..Default::default()
        }],
        rows: vec![DashboardRow::Package {
            package_id: "pkg".to_string(),
        }],
        ..DownloadDashboardState::empty(DashboardUiMode::Tui, "", Some(9723))
    };
    state.totals.files_total = 1;

    let chrome = crate::tui::dashboard::DashboardChrome {
        filter_counts: crate::tui::dashboard::FilterCounts {
            all: 1,
            active: 1,
            queued: 0,
            staged: 0,
            done: 0,
            failed: 0,
        },
        ..crate::tui::dashboard::DashboardChrome::browsing()
    };

    let render_at = |width: u16, height: u16| {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        let mut list_state = ListState::default();
        list_state.select(Some(0));
        terminal
            .draw(|frame| {
                super::super::draw_dashboard(frame, &state, &chrome, &mut list_state);
            })
            .expect("dashboard should draw");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    };

    let wide = render_at(104, 30);
    assert!(wide.contains("[1 All 1]"));
    assert!(wide.contains("ITEM"));
    assert!(wide.contains("SRC"));
    assert!(wide.contains("PROGRESS"));
    assert!(wide.contains("SIZE"));
    assert!(wide.contains("RATE / STATE"));
    assert!(wide.contains("MEGA"));

    let narrow = render_at(80, 24);
    assert!(narrow.contains("[1 All 1]"));
    assert!(narrow.contains("2 Act 1"));
    assert!(narrow.contains("PROG"));
    assert!(!narrow.contains("PROGRESS"));
    assert!(!narrow.contains("SIZE"));
    assert!(narrow.contains(" M "));
}

#[test]
fn wide_inspector_drawer_and_narrow_inspector_popup_render_details_and_help() {
    let mut app = {
        let (tx, _rx) = tokio::sync::mpsc::channel(64);
        crate::tui::App::new(9723, tx, true)
    };
    let pkg_id =
        crate::test_support::package_id("ubuntu", "https://mega.nz/folder/ubuntu#secretkey");
    app.apply_core_event(crate::core::CoreEvent::PackageResolved {
        package: crate::core::ResolvedPackage {
            id: pkg_id,
            source_url: "https://mega.nz/folder/ubuntu#secretkey".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/ubuntu".to_string()),
            display_name: "Ubuntu ISO".to_string(),
            files: vec![crate::core::ResolvedFile {
                file_id: "ubuntu.iso".into(),
                path: "ubuntu-24.04.iso".to_string(),
                size: 1_000,
            }],
        },
    });
    app.sync_visible_files();
    app.file_list_state.select(Some(0));
    app.inspector_open = true;

    let render_app = |app: &mut crate::tui::App, w: u16, h: u16| {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).expect("terminal should initialize");
        terminal
            .draw(|frame| super::super::draw(frame, app))
            .expect("draw should succeed");
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    };

    let wide = render_app(&mut app, 104, 30);
    assert!(wide.contains("Inspector: Ubuntu ISO"));
    assert!(wide.contains("[Overview]"));
    assert!(!wide.contains("#secretkey"));

    app.inspector_tab = crate::tui::dashboard::InspectorTab::Details;
    let wide_files = render_app(&mut app, 104, 30);
    assert!(wide_files.contains("ubuntu-24.04.iso"));

    app.popup = crate::tui::app::Popup::Inspector;
    let narrow_popup = render_app(&mut app, 80, 24);
    assert!(narrow_popup.contains("Inspector (Tab: switch"));
    assert!(narrow_popup.contains("Ubuntu ISO"));

    app.popup = crate::tui::app::Popup::Help;
    let help = render_app(&mut app, 80, 24);
    assert!(help.contains("Toggle inspector drawer"));
    assert!(help.contains("Status filter tabs"));
    assert!(help.contains("Start selected staged"));
    assert!(help.contains("Cycle selected package priority"));
}

#[test]
fn staged_package_renders_staged_state_low_disk_badge_and_inspector_metadata() {
    use crate::core::{CoreEvent, PackagePriority, ResolvedFile, ResolvedPackage};
    use crate::test_support::package_id;

    let (tx, _rx) = crate::tui::event::DownloadEventSender::channel();
    let mut app = crate::tui::app::App::new(9723, tx, true);
    let pid = package_id("pkg-staged", "https://mega.nz/folder/staged#secretkey");
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: pid,
            source_url: "https://mega.nz/folder/staged#secretkey".into(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/staged#secretkey"),
            display_name: "Staged Bundle".into(),
            files: vec![ResolvedFile {
                file_id: "bundle.7z".into(),
                path: "bundle.7z".into(),
                size: 4096,
            }],
        },
    });
    app.apply_core_event(CoreEvent::FileStaged {
        file_id: "bundle.7z".into(),
        accounting: crate::core::FileAccounting::CurrentRun,
    });
    app.apply_core_event(CoreEvent::PackagePriorityUpdated {
        package_id: pid,
        priority: PackagePriority::High,
    });
    app.package_extraction_status
        .insert(pid, "extracted 1 archive(s)".into());
    app.low_disk_paused = true;
    app.disk_available_bytes = Some(128 * 1024 * 1024);
    app.paused = true;
    app.inspector_open = true;

    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).expect("terminal should initialize");
    terminal
        .draw(|frame| super::super::draw(frame, &mut app))
        .expect("draw should succeed");
    let rendered: String = terminal
        .backend()
        .buffer()
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();

    assert!(rendered.contains("staged (S)"), "rendered={rendered}");
    assert!(rendered.contains("1 staged"), "rendered={rendered}");
    assert!(rendered.contains("6 Staged 1"), "rendered={rendered}");
    assert!(rendered.contains("LOW DISK"), "rendered={rendered}");
    assert!(rendered.contains("Prio: HIGH"), "rendered={rendered}");
    assert!(
        rendered.contains("[Press S to start]"),
        "rendered={rendered}"
    );
    assert!(
        rendered.contains("Extract: extracted 1 archive(s)"),
        "rendered={rendered}"
    );
}
