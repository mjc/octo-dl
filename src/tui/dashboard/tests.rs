use super::*;
use crate::tui::app::App;

#[test]
fn attached_selection_follows_row_identity_when_snapshot_inserts_rows() {
    let mut dashboard = AttachedDashboard::default();
    let mut first = DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", Some(9723));
    first.rows = vec![
        DashboardRow::Package {
            package_id: "package-a".to_string(),
        },
        DashboardRow::Package {
            package_id: "package-b".to_string(),
        },
    ];
    dashboard.replace_state(first);
    dashboard.list_state.select(Some(1));

    let mut updated =
        DownloadDashboardState::empty(DashboardUiMode::Attached, true, "", Some(9723));
    updated.rows = vec![
        DashboardRow::Package {
            package_id: "package-a".to_string(),
        },
        DashboardRow::File {
            package_id: Some("package-a".to_string()),
            file_id: "file-a".to_string(),
        },
        DashboardRow::Package {
            package_id: "package-b".to_string(),
        },
    ];
    dashboard.replace_state(updated);

    assert_eq!(dashboard.list_state.selected(), Some(2));
    assert_eq!(
        dashboard.state.as_ref().unwrap().rows[2],
        DashboardRow::Package {
            package_id: "package-b".to_string(),
        }
    );
}
use crate::core::{CoreEvent, ResolvedFile, ResolvedPackage};
use crate::test_support::package_id;
use tokio::sync::mpsc;

fn assert_borrowed_json_matches_owned_state(app: &App, ui_mode: DashboardUiMode, read_only: bool) {
    let borrowed: serde_json::Value =
        serde_json::from_str(&app.dashboard_json(ui_mode, read_only)).unwrap();
    let owned = serde_json::to_value(app.dashboard_state(ui_mode, read_only)).unwrap();
    assert_eq!(borrowed, owned);
}

fn assert_borrowed_postcard_matches_owned_state(
    app: &App,
    ui_mode: DashboardUiMode,
    read_only: bool,
) {
    let borrowed: DownloadDashboardState = dashboard_state_from_postcard(
        &app.borrowed_dashboard_postcard(ui_mode, read_only).unwrap(),
    )
    .unwrap();
    let owned = app.dashboard_state(ui_mode, read_only);
    assert_eq!(borrowed, owned);
}

#[test]
fn borrowed_dashboard_postcard_computes_package_stats_once_per_package() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    resolve_test_package(
        &mut app,
        "Package",
        vec![
            ("one.bin", "folder/one.bin", 100),
            ("two.bin", "folder/two.bin", 300),
        ],
    );
    reset_core_package_stats_call_count();

    let _: DownloadDashboardState = dashboard_state_from_postcard(
        &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
            .unwrap(),
    )
    .unwrap();

    assert_eq!(core_package_stats_call_count(), 1);
}

#[test]
fn borrowed_dashboard_postcard_preserves_package_file_id_order() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    let package_id = package_id("pkg", "https://mega.nz/folder/pkg");
    resolve_test_package(
        &mut app,
        "Package",
        vec![
            ("one.bin", "folder/one.bin", 100),
            ("two.bin", "folder/two.bin", 200),
            ("three.bin", "folder/three.bin", 300),
        ],
    );
    app.apply_core_event(CoreEvent::FileMoveRequested {
        file_id: "three.bin".into(),
        delta: -2,
    });

    let state = dashboard_state_from_postcard(
        &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
            .unwrap(),
    )
    .unwrap();

    assert_eq!(state.packages.len(), 1);
    assert_eq!(state.packages[0].id, package_id.to_string());
    assert_eq!(
        state.packages[0].file_ids,
        vec![
            "three.bin".to_string(),
            "one.bin".to_string(),
            "two.bin".to_string()
        ]
    );
}

#[test]
fn borrowed_dashboard_postcard_preserves_text_and_empty_package_ids() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.upsert_overlay_file(
        crate::tui::app::FileEntry {
            id: "overlay/with-source.bin".into(),
            name: "with-source.bin".to_string(),
            size: 10,
            downloaded: 3,
            status: FileStatus::Queued,
        },
        Some("https://mega.nz/folder/text-id".to_string()),
    );
    app.upsert_overlay_file(
        crate::tui::app::FileEntry {
            id: "overlay/no-source.bin".into(),
            name: "no-source.bin".to_string(),
            size: 20,
            downloaded: 0,
            status: FileStatus::Queued,
        },
        None,
    );

    let state = dashboard_state_from_postcard(
        &app.borrowed_dashboard_postcard(DashboardUiMode::Tui, false)
            .unwrap(),
    )
    .unwrap();

    assert!(
        state
            .files
            .iter()
            .any(|file| file.id == "overlay/with-source.bin"
                && file.package_id.as_deref() == Some("https://mega.nz/folder/text-id"))
    );
    assert!(
        state
            .files
            .iter()
            .any(|file| file.id == "overlay/no-source.bin" && file.package_id.is_none())
    );
    assert!(state.rows.iter().any(|row| matches!(
        row,
        DashboardRow::File {
            package_id,
            file_id
        } if file_id == "overlay/no-source.bin" && package_id.is_none()
    )));
}

fn resolve_test_package(app: &mut App, display_name: &str, files: Vec<(&str, &str, u64)>) {
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/pkg"),
            source_url: "https://mega.nz/folder/pkg".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
            display_name: display_name.to_string(),
            files: files
                .into_iter()
                .map(|(file_id, path, size)| ResolvedFile {
                    file_id: file_id.into(),
                    path: path.to_string(),
                    size,
                })
                .collect(),
            collision: None,
        },
    });
}

#[test]
fn borrowed_dashboard_json_matches_owned_core_package_projection() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.set_status("busy");
    app.paused = true;
    app.login.error = Some("bad credentials".to_string());
    resolve_test_package(
        &mut app,
        "Package",
        vec![
            ("one.bin", "folder/one.bin", 100),
            ("two.bin", "folder/two.bin", 300),
        ],
    );
    app.apply_core_event(CoreEvent::FileStarted {
        file_id: "one.bin".into(),
        size: 100,
    });
    app.apply_core_event(CoreEvent::FileProgress {
        file_id: "one.bin".into(),
        total_bytes_delta: 40,
        network_bytes_delta: 40,
    });

    assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Headless, true);
    assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Headless, true);
}

#[test]
fn borrowed_dashboard_json_matches_owned_legacy_overlay_error_projection() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.show_overlay_error(&"overlay.bin".into(), "folder/overlay.bin", "boom");
    app.set_status("failed");

    assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
    assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
}

#[test]
fn borrowed_dashboard_json_matches_owned_verification_projection() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    resolve_test_package(
        &mut app,
        "https://mega.nz/folder/pkg",
        vec![("file.bin", "folder/file.bin", 100)],
    );
    let file_id: FileId = "file.bin".into();
    app.mark_verification_inflight(
        file_id,
        crate::tui::app::VerificationTarget::Resume,
        crate::tui::app::VerificationOwner::Explicit(
            crate::tui::event::VerificationOperationId::new(1),
        ),
    );

    assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Attached, true);
    assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Attached, true);
}

#[test]
fn borrowed_dashboard_json_matches_owned_expanded_row_projection() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    let package_id = package_id("pkg", "https://mega.nz/folder/pkg");
    resolve_test_package(
        &mut app,
        "Package",
        vec![("file.bin", "folder/file.bin", 100)],
    );
    app.expand_package(package_id);
    app.sync_visible_files();

    assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
    assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
}

#[test]
fn borrowed_dashboard_json_matches_owned_without_visible_row_cache() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.insert_test_file(super::super::app::FileEntry {
        id: "loose.bin".into(),
        name: "loose.bin".to_string(),
        size: 42,
        downloaded: 7,
        status: FileStatus::Downloading,
    });

    assert_borrowed_json_matches_owned_state(&app, DashboardUiMode::Tui, false);
    assert_borrowed_postcard_matches_owned_state(&app, DashboardUiMode::Tui, false);
}

#[test]
fn dashboard_projection_uses_core_package_totals() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/pkg"),
            source_url: "https://mega.nz/folder/pkg".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.apply_core_event(CoreEvent::FileStarted {
        file_id: "file.bin".to_string().into(),
        size: 100,
    });
    app.apply_core_event(CoreEvent::FileProgress {
        file_id: "file.bin".to_string().into(),
        total_bytes_delta: 40,
        network_bytes_delta: 40,
    });

    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert_eq!(state.packages.len(), 1);
    assert_eq!(state.packages[0].present_files, 1);
    assert_eq!(state.packages[0].downloaded_bytes, 40);
    assert_eq!(state.packages[0].percent, 40);
    assert_eq!(state.files[0].status, DashboardFileStatus::Downloading);
}

#[test]
fn dashboard_projection_allows_full_progress_before_complete_status() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/pkg"),
            source_url: "https://mega.nz/folder/pkg".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.handle_download_event(crate::tui::event::DownloadEvent::FileStart {
        id: "file.bin".to_string().into(),
        size: 100,
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
    });
    app.handle_download_event(crate::tui::event::DownloadEvent::Progress {
        id: "file.bin".to_string().into(),
        delta: crate::core::ProgressDelta::network(100),
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
    });

    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert_eq!(state.packages[0].downloaded_bytes, 100);
    assert_eq!(state.packages[0].percent, 100);
    assert_eq!(state.files[0].downloaded, 100);
    assert_eq!(state.files[0].status, DashboardFileStatus::Downloading);
}

#[test]
fn dashboard_projection_uses_inflight_verification_for_verify_status() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.insert_test_file(super::super::app::FileEntry {
        id: "file.bin".to_string().into(),
        name: "file.bin".to_string(),
        size: 100,
        downloaded: 0,
        status: FileStatus::Queued,
    });
    app.set_reverify_pending(crate::core::FileId::from("file.bin"), true);

    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert_eq!(state.files[0].status, DashboardFileStatus::Queued);

    app.mark_verification_inflight(
        "file.bin".to_string().into(),
        crate::tui::app::VerificationTarget::Resume,
        crate::tui::app::VerificationOwner::Explicit(
            crate::tui::event::VerificationOperationId::new(1),
        ),
    );
    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert_eq!(state.files[0].status, DashboardFileStatus::Verifying);
}

#[test]
fn dashboard_package_ignores_stale_inflight_without_target() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/pkg"),
            source_url: "https://mega.nz/folder/pkg".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/folder/pkg".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.set_reverify_pending(crate::core::FileId::from("file.bin"), true);

    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert_eq!(state.packages[0].status, PackageStatus::Queued);
    assert_eq!(state.files[0].status, DashboardFileStatus::Queued);
}

#[test]
fn dashboard_projection_hides_empty_failed_packages() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    let package_id = package_id("failed", "https://mega.nz/folder/failed");
    app.core_state
        .insert_package_for_test(crate::core::PackageState {
            id: package_id,
            key: crate::core::PackageKey::new("https://mega.nz/folder/failed".to_string()),
            display_name: "Failed".to_string(),
            progress: crate::core::model::PackageProgressState::default(),
            error: Some("boom".to_string()),
        });

    let state = app.dashboard_state(DashboardUiMode::Tui, false);

    assert!(state.packages.is_empty());
    assert!(state.rows.is_empty());
}

#[test]
fn dashboard_snapshot_serializes_error_file_status() {
    let (tx, _rx) = mpsc::channel(64);
    let mut app = App::new(9723, tx, true);
    app.insert_test_file(super::super::app::FileEntry {
        id: "file.bin".to_string().into(),
        name: "file.bin".to_string(),
        size: 100,
        downloaded: 0,
        status: FileStatus::Error("network failed".to_string()),
    });
    app.recompute_totals();

    let state = app.dashboard_state(DashboardUiMode::Tui, false);
    let json = serde_json::to_string(&state).expect("error snapshots should serialize");
    assert!(json.contains(r#""error":{"message":"network failed"}"#));
    assert!(json.contains(r#""message":"network failed""#));

    let decoded: DownloadDashboardState =
        serde_json::from_str(&json).expect("error snapshots should deserialize");
    assert!(matches!(
        decoded.files[0].status,
        DashboardFileStatus::Error { .. }
    ));
}

#[test]
fn dashboard_snapshot_round_trips_for_remote_attach() {
    let state = DownloadDashboardState::empty(DashboardUiMode::Headless, true, "ready", Some(9723));

    let json = serde_json::to_string(&state).expect("dashboard should serialize");
    let decoded: DownloadDashboardState =
        serde_json::from_str(&json).expect("dashboard should deserialize");
    assert_eq!(decoded.status, "ready");
    assert!(decoded.read_only);
}
