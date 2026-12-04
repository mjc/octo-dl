use super::*;
use crate::tui::dashboard::DownloadDashboardState;
use crate::{
    core::{CoreEvent, PackageKey, ResolvedFile, ResolvedPackage},
    test_support::{StateDirectoryGuard, package_id},
    tui::event::TokenMessage,
};
use tempfile::tempdir;
use tokio::sync::oneshot;

#[tokio::test]
async fn reset_attempt_token_is_accepted_before_file_start() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let file_id = FileId::from("episode.bin");
    let source_url = "https://mega.nz/folder/root";
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", source_url),
            source_url: source_url.to_string(),
            key: PackageKey::new(source_url),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    let attempt_id = crate::tui::event::DownloadAttemptId::new(1);
    app.set_attempt_id(file_id.clone(), attempt_id);
    app.set_reset_pending(file_id.clone(), true);

    let token = CancellationToken::new();
    app.handle_token_message(TokenMessage {
        file_id: file_id.clone(),
        attempt_id,
        token: token.clone(),
    });

    assert!(!token.is_cancelled());
    assert!(app.has_cancellation_token(&file_id));
}

#[tokio::test]
async fn initial_attempt_token_is_accepted_without_explicit_attempt_id() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let file_id = FileId::from("episode.bin");
    let source_url = "https://mega.nz/folder/root";
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", source_url),
            source_url: source_url.to_string(),
            key: PackageKey::new(source_url),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    assert!(!app.file_runtime.contains_key(&file_id));

    let token = CancellationToken::new();
    app.handle_token_message(TokenMessage {
        file_id: file_id.clone(),
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        token: token.clone(),
    });

    assert!(!token.is_cancelled());
    assert!(app.has_cancellation_token(&file_id));
}

#[tokio::test]
async fn download_task_stop_waits_for_cleanup_acknowledgement() {
    let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
    let (finish_cleanup_tx, finish_cleanup_rx) = oneshot::channel();
    let cancellation = tokio_util::sync::CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let join = tokio::spawn(async move {
        task_cancellation.cancelled().await;
        cleanup_started_tx.send(()).unwrap();
        finish_cleanup_rx.await.unwrap();
    });
    let mut task = DownloadTaskLifecycle::running(cancellation, join);

    task.request_stop();
    cleanup_started_rx.await.unwrap();
    assert!(matches!(task, DownloadTaskLifecycle::Stopping(_)));

    finish_cleanup_tx.send(()).unwrap();
    task.await_stop().await.unwrap();

    assert!(matches!(task, DownloadTaskLifecycle::Stopped));
}

#[tokio::test]
async fn download_task_stop_failure_is_retained_and_reportable() {
    let cancellation = tokio_util::sync::CancellationToken::new();
    let join = tokio::spawn(async { panic!("cleanup failed") });
    let mut task = DownloadTaskLifecycle::running(cancellation, join);

    task.request_stop();
    let error = task.await_stop().await.unwrap_err();

    assert!(error.contains("cleanup failed"));
    assert!(matches!(task, DownloadTaskLifecycle::Failed(_)));
}

#[tokio::test]
async fn timed_out_download_task_stop_is_aborted_and_reaped() {
    let cancellation = tokio_util::sync::CancellationToken::new();
    let join = tokio::spawn(std::future::pending::<()>());
    let mut task = DownloadTaskLifecycle::running(cancellation, join);

    task.request_stop();
    assert!(
        tokio::time::timeout(Duration::from_millis(10), task.await_stop())
            .await
            .is_err()
    );
    let error = task.abort_and_reap().await.unwrap_err();

    assert!(error.contains("did not acknowledge shutdown"));
    assert!(matches!(task, DownloadTaskLifecycle::Failed(_)));
}

#[tokio::test]
async fn failed_download_task_stop_is_visible_to_the_app() {
    let (event_tx, mut event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let join = tokio::spawn(async { panic!("cleanup failed") });
    app.download_task =
        DownloadTaskLifecycle::running(tokio_util::sync::CancellationToken::new(), join);

    app.download_task.request_stop();
    app.await_download_task_stop(Duration::from_secs(1)).await;

    assert!(app.status().contains("cleanup failed"));
    let event = event_rx.recv().await.expect("shutdown failure is emitted");
    assert!(matches!(
        event,
        DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::DownloadTask,
            ..
        }
    ));
}

#[tokio::test]
async fn completed_download_task_failure_is_reported_before_shutdown() {
    let (event_tx, mut event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let join = tokio::spawn(async { panic!("download supervisor failed") });
    app.download_task =
        DownloadTaskLifecycle::running(tokio_util::sync::CancellationToken::new(), join);

    while !app.download_task.is_finished() {
        tokio::task::yield_now().await;
    }
    app.poll_download_task().await;

    assert!(app.status().contains("download supervisor failed"));
    assert!(app.download_task.has_started());
    let event = event_rx.recv().await.expect("task failure is emitted");
    assert!(matches!(
        event,
        DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::DownloadTask,
            ..
        }
    ));
}

fn shared_snapshot(shared_state: &crate::tui::app::SharedAppState) -> DownloadDashboardState {
    crate::tui::dashboard::dashboard_state_from_postcard(
        shared_state.state_rx.borrow().binary.as_ref(),
    )
    .expect("shared state should contain valid postcard")
}

async fn assert_task_stays_pending<T>(handle: &tokio::task::JoinHandle<T>) {
    for _ in 0..8 {
        tokio::task::yield_now().await;
        assert!(
            !handle.is_finished(),
            "task finished before the gated event was released"
        );
    }
}

#[test]
fn ensure_download_session_refreshes_existing_session_credentials_without_mfa() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let config_path = dir.path().join("config.toml");
    let config = crate::ServiceConfig::load_or_create(&config_path).expect("config should exist");
    let key = config.credential_key.expect("config key should load");
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    app.persist_config_path = Some(config_path);
    let mut session = SessionSnapshot::new(
        DownloadConfig::default(),
        SavedCredentials::encrypt_with_key("stale@example.com", "stale-pass", Some("654321"), &key),
    );
    session.urls.push(SessionUrlSnapshot {
        url: "https://mega.nz/folder/root".to_string(),
        error: None,
    });
    app.install_session(&session);
    assert!(app.login.set_credentials(
        "fresh@example.com".to_string(),
        "fresh-pass".to_string(),
        "123456".to_string()
    ));

    app.ensure_download_session(&DownloadConfig::default());

    let (email, password, mfa) = app
        .session_snapshot()
        .expect("session should remain installed")
        .credentials
        .decrypt_with_key(&app.persisted_credential_key().unwrap())
        .expect("saved credentials should decrypt");
    assert_eq!(email, "fresh@example.com");
    assert_eq!(password, "fresh-pass");
    assert!(mfa.is_none());
}

#[test]
fn progress_summary_pct_waits_for_network_bytes() {
    assert_eq!(progress_summary_pct(2, 6_360, 54_790, 0), None);
    assert_eq!(progress_summary_pct(2, 6_360, 54_790, 128), Some(11));
}

#[test]
fn begin_shutdown_cancels_active_tokens() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let token = tokio_util::sync::CancellationToken::new();
    app.set_cancellation_token(crate::core::FileId::from("episode.bin"), token.clone());

    let waiting = app.begin_shutdown();

    assert!(waiting);
    assert!(app.paused);
    assert!(token.is_cancelled());
}

#[tokio::test]
async fn headless_shutdown_waits_for_file_cancellation_events() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, download_rx) = DownloadEventSender::channel();
    let (_action_tx, action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx.clone(), true);
    let file_id = crate::core::FileId::from("episode.bin");
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/root"),
            source_url: "https://mega.nz/folder/root".to_string(),
            key: PackageKey::new("https://mega.nz/folder/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: "episode.bin".to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    app.apply_core_event(CoreEvent::FileStarted {
        file_id: file_id.clone(),
        size: 128,
    });
    let token = tokio_util::sync::CancellationToken::new();
    app.set_cancellation_token(file_id.clone(), token.clone());
    let cancelled_id = file_id.clone();
    let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = release_cancel_rx.await;
        let _ = event_tx.send(DownloadEvent::FileCancelled {
            id: cancelled_id,
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });
    });

    let handle = tokio::spawn(async move {
        let mut download_rx = download_rx;
        let mut action_rx = action_rx;
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            None,
            std::future::ready(()),
        )
        .await;
        app
    });

    while !token.is_cancelled() {
        tokio::task::yield_now().await;
    }
    assert_task_stays_pending(&handle).await;
    release_cancel_tx.send(()).unwrap();

    let app = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("headless shutdown should complete after cancellation drains")
        .expect("headless task should join");

    assert!(token.is_cancelled());
    assert!(!app.has_cancellation_tokens());
    assert_eq!(app.shutdown_pending_count(), 0);
    assert!(app.paused);
}

#[tokio::test]
async fn headless_shutdown_waits_for_download_task_cleanup_acknowledgement() {
    let (event_tx, mut download_rx) = DownloadEventSender::channel();
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx, true);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let task_cancellation = cancellation.clone();
    let (cleanup_started_tx, cleanup_started_rx) = oneshot::channel();
    let (finish_cleanup_tx, finish_cleanup_rx) = oneshot::channel();
    let join = tokio::spawn(async move {
        task_cancellation.cancelled().await;
        cleanup_started_tx.send(()).unwrap();
        finish_cleanup_rx.await.unwrap();
    });
    app.download_task = DownloadTaskLifecycle::running(cancellation, join);

    let handle = tokio::spawn(async move {
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            None,
            std::future::ready(()),
        )
        .await;
        app
    });

    cleanup_started_rx.await.unwrap();
    assert_task_stays_pending(&handle).await;
    finish_cleanup_tx.send(()).unwrap();
    let app = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("shutdown waits for task cleanup, then completes")
        .expect("headless runtime joins");

    assert!(matches!(app.download_task, DownloadTaskLifecycle::Stopped));
}

#[tokio::test]
async fn headless_shutdown_forces_completion_after_workers_miss_deadline() {
    let (event_tx, mut download_rx) = DownloadEventSender::channel();
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx, true);
    let token = tokio_util::sync::CancellationToken::new();
    app.set_cancellation_token(crate::core::FileId::from("episode.bin"), token.clone());

    tokio::time::timeout(
        Duration::from_secs(1),
        app.run_headless_until_shutdown_with_timeout(
            &mut download_rx,
            &mut action_rx,
            None,
            std::future::ready(()),
            Duration::from_millis(10),
        ),
    )
    .await
    .expect("shutdown should be bounded");

    assert!(token.is_cancelled());
    assert_eq!(app.shutdown_pending_count(), 0);
}

#[tokio::test]
async fn headless_shutdown_waits_for_late_download_token_registration() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, download_rx) = DownloadEventSender::channel();
    let (_action_tx, action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx.clone(), true);
    let token_tx = app.pending_token_sender();
    let file_id = crate::core::FileId::from("episode.bin");

    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/root"),
            source_url: "https://mega.nz/folder/root".to_string(),
            key: PackageKey::new("https://mega.nz/folder/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: "episode.bin".to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    app.apply_core_event(CoreEvent::FileStarted {
        file_id: file_id.clone(),
        size: 128,
    });

    let token = tokio_util::sync::CancellationToken::new();
    let sent_token = token.clone();
    let sent_id = file_id.clone();
    let send_tx = event_tx.clone();
    let (release_token_tx, release_token_rx) = oneshot::channel();
    let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = release_token_rx.await;
        let _ = token_tx
            .send(TokenMessage {
                file_id: sent_id.clone(),
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                token: sent_token,
            })
            .await;
        let _ = release_cancel_rx.await;
        let _ = send_tx.send(DownloadEvent::FileCancelled {
            id: sent_id,
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });
    });

    let handle = tokio::spawn(async move {
        let mut download_rx = download_rx;
        let mut action_rx = action_rx;
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            None,
            std::future::ready(()),
        )
        .await;
        app
    });

    assert_task_stays_pending(&handle).await;
    release_token_tx.send(()).unwrap();
    while !token.is_cancelled() {
        tokio::task::yield_now().await;
    }
    assert_task_stays_pending(&handle).await;
    release_cancel_tx.send(()).unwrap();

    let app = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("headless shutdown should finish after late cancellation")
        .expect("headless task should join");

    assert!(token.is_cancelled());
    assert_eq!(app.shutdown_pending_count(), 0);
    assert!(!app.has_cancellation_tokens());
    assert!(app.paused);
}

#[tokio::test]
async fn delayed_token_and_result_from_deleted_attempt_cannot_affect_readded_file() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let file_id = FileId::from("episode.bin");
    let source_url = "https://mega.nz/folder/root";
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", source_url),
            source_url: source_url.to_string(),
            key: PackageKey::new(source_url),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    app.handle_file_start_event(
        file_id.clone(),
        128,
        crate::tui::event::DownloadAttemptId::new(0),
    );
    let old_token = tokio_util::sync::CancellationToken::new();

    app.perform_delete_file_action(&file_id);
    app.ensure_core_file(
        &file_id,
        source_url,
        file_id.as_str(),
        128,
        crate::core::FileAccounting::CurrentRun,
    );
    app.handle_file_start_event(
        file_id.clone(),
        128,
        crate::tui::event::DownloadAttemptId::new(1),
    );

    let current_token = tokio_util::sync::CancellationToken::new();
    app.handle_token_message(TokenMessage {
        file_id: file_id.clone(),
        attempt_id: crate::tui::event::DownloadAttemptId::new(1),
        token: current_token.clone(),
    });
    app.handle_token_message(TokenMessage {
        file_id: file_id.clone(),
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        token: old_token.clone(),
    });

    assert!(old_token.is_cancelled());
    assert!(!current_token.is_cancelled());
    assert!(app.has_cancellation_token(&file_id));

    app.handle_file_complete_event(
        file_id.clone(),
        crate::tui::event::DownloadAttemptId::new(0),
    );
    let file = app
        .core_state
        .files()
        .get(&file_id)
        .expect("file should remain tracked");
    assert_eq!(file.lifecycle, crate::core::FileLifecycle::Downloading);
}

#[tokio::test]
async fn headless_shutdown_waits_for_late_resume_validation_token_registration() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, download_rx) = DownloadEventSender::channel();
    let (_action_tx, action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx.clone(), true);
    let token_tx = app.pending_token_sender();
    let file_id = crate::core::FileId::from("episode.bin");

    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", "https://mega.nz/folder/root"),
            source_url: "https://mega.nz/folder/root".to_string(),
            key: PackageKey::new("https://mega.nz/folder/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: "episode.bin".to_string(),
                size: 128,
            }],
            collision: None,
        },
    });
    app.handle_resume_validation_started_event(
        file_id.clone(),
        crate::tui::event::DownloadAttemptId::new(0),
    );

    let token = tokio_util::sync::CancellationToken::new();
    let sent_token = token.clone();
    let sent_id = file_id.clone();
    let send_tx = event_tx.clone();
    let (release_token_tx, release_token_rx) = oneshot::channel();
    let (release_cancel_tx, release_cancel_rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = release_token_rx.await;
        let _ = token_tx
            .send(TokenMessage {
                file_id: sent_id.clone(),
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                token: sent_token,
            })
            .await;
        let _ = release_cancel_rx.await;
        let _ = send_tx.send(DownloadEvent::FileCancelled {
            id: sent_id,
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        });
    });

    let handle = tokio::spawn(async move {
        let mut download_rx = download_rx;
        let mut action_rx = action_rx;
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            None,
            std::future::ready(()),
        )
        .await;
        app
    });

    assert_task_stays_pending(&handle).await;
    release_token_tx.send(()).unwrap();
    while !token.is_cancelled() {
        tokio::task::yield_now().await;
    }
    assert_task_stays_pending(&handle).await;
    release_cancel_tx.send(()).unwrap();

    let app = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("headless shutdown should finish after late verification cancellation")
        .expect("headless task should join");

    assert!(token.is_cancelled());
    assert_eq!(app.shutdown_pending_count(), 0);
    assert!(!app.has_cancellation_tokens());
    assert!(app.paused);
}

#[test]
fn ensure_download_session_does_not_create_empty_session() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    assert!(app.login.set_credentials(
        "fresh@example.com".to_string(),
        "fresh-pass".to_string(),
        String::new()
    ));

    app.ensure_download_session(&DownloadConfig::default());

    assert!(!app.has_active_session());
    assert!(SessionSnapshot::latest().is_none());
}

#[test]
fn publish_dashboard_snapshot_updates_single_shared_receiver() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let crate::tui::app::SharedStateChannels {
        state_tx,
        shared_state,
        ..
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .unwrap();
    let shared_state = shared_state.expect("shared state should be enabled");

    app.set_status("updated from runtime");

    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );

    let snapshot = shared_snapshot(&shared_state);
    assert_eq!(snapshot.status, "updated from runtime");
}

#[test]
fn tui_dashboard_snapshot_skips_single_internal_receiver() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let crate::tui::app::SharedStateChannels {
        state_tx,
        shared_state,
        ..
    } = app
        .shared_state_channels(true, DashboardUiMode::Tui)
        .unwrap();
    let shared_state = shared_state.expect("shared state should be enabled");
    let initial = shared_state.state_rx.borrow().binary.clone();

    app.set_status("should not publish");

    assert!(
        !app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Tui, false,)
            .unwrap()
    );
    assert_eq!(
        shared_state.state_rx.borrow().binary.as_ref(),
        initial.as_ref()
    );

    let _remote_rx = shared_state.state_rx.clone();

    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Tui, false,)
            .unwrap()
    );
    assert_eq!(shared_snapshot(&shared_state).status, "should not publish");
}

#[test]
fn dashboard_snapshot_reuses_cache_until_revision_changes() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let crate::tui::app::SharedStateChannels {
        state_tx,
        shared_state,
        ..
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .unwrap();
    let shared_state = shared_state.expect("shared state should be enabled");

    app.set_status("first");
    app.mark_dashboard_dirty();
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    assert_eq!(shared_snapshot(&shared_state).status, "first");

    app.set_status("second");
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    assert_eq!(shared_snapshot(&shared_state).status, "first");

    app.mark_dashboard_dirty();
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    assert_eq!(shared_snapshot(&shared_state).status, "second");
}

#[test]
fn dashboard_snapshot_reuses_binary_cache_until_revision_changes() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let crate::tui::app::SharedStateChannels {
        state_tx,
        shared_state,
        ..
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .unwrap();
    let shared_state = shared_state.expect("shared state should be enabled");

    app.set_status("first");
    app.mark_dashboard_dirty();
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    let first = shared_state.state_rx.borrow().binary.clone();
    let first_ptr = first.as_ptr();

    app.set_status("second");
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    assert_eq!(shared_state.state_rx.borrow().binary.as_ptr(), first_ptr);
    assert_eq!(shared_snapshot(&shared_state).status, "first");

    app.mark_dashboard_dirty();
    assert!(
        app.publish_dashboard_snapshot_if_observed(&state_tx, DashboardUiMode::Headless, false,)
            .unwrap()
    );
    assert_eq!(shared_snapshot(&shared_state).status, "second");
}

#[test]
fn terminal_tick_bounds_download_event_drain_to_keep_input_responsive() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (download_tx, mut download_rx) =
        DownloadEventSender::channel_with_capacity(MAX_DOWNLOAD_EVENTS_PER_TICK + 10);
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut sys = System::new();

    for index in 0..MAX_DOWNLOAD_EVENTS_PER_TICK + 10 {
        download_tx
            .send(DownloadEvent::StatusMessage(format!("status {index}")))
            .expect("download event should send");
    }

    assert!(app.handle_terminal_tick(&mut download_rx, &mut action_rx, 1, &mut sys, None, false,));

    assert_eq!(download_rx.len(), 10);
    assert_eq!(
        app.status(),
        format!("status {}", MAX_DOWNLOAD_EVENTS_PER_TICK - 1)
    );
}

#[test]
fn drain_download_events_flushes_retained_lifecycle_events_on_later_ticks() {
    let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(1);
    let mut app = App::new(9723, event_tx.clone(), true);
    let first = DownloadEvent::ScopeError {
        scope: super::super::super::event::ErrorScope::Setup,
        error: "one".to_string(),
    };
    let second = DownloadEvent::ScopeError {
        scope: super::super::super::event::ErrorScope::DownloadTask,
        error: "two".to_string(),
    };

    event_tx
        .send(first)
        .expect("first lifecycle event should enter the channel");
    event_tx
        .send(second)
        .expect("second lifecycle event should enter the sender backlog");

    assert!(app.drain_download_events(&mut download_rx));
    assert!(app.overlay_files.contains_key("setup"));
    assert!(app.drain_download_events(&mut download_rx));
    assert!(app.overlay_files.contains_key("download task"));
}

#[test]
fn drain_download_events_preserves_all_lifecycle_events() {
    let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(1);
    let mut app = App::new(9723, event_tx.clone(), true);

    event_tx
        .send(DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::Setup,
            error: "one".to_string(),
        })
        .expect("first lifecycle event should enter the channel");
    event_tx
        .send(DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::DownloadTask,
            error: "two".to_string(),
        })
        .expect("second lifecycle event should enter the backlog");
    event_tx
        .send(DownloadEvent::ScopeError {
            scope: super::super::super::event::ErrorScope::File(FileId::from("verify")),
            error: "three".to_string(),
        })
        .expect("third lifecycle event should enter the durable backlog");

    assert!(app.drain_download_events(&mut download_rx));
    assert!(app.overlay_files.contains_key("setup"));
    assert!(app.drain_download_events(&mut download_rx));
    assert!(app.overlay_files.contains_key("download task"));
    assert!(app.drain_download_events(&mut download_rx));
    assert!(!event_tx.has_pending_lifecycle_events());
}

#[test]
fn terminal_tick_does_not_dirty_dashboard_when_idle() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (_download_tx, mut download_rx) = mpsc::channel(64);
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut sys = System::new();

    assert!(!app.handle_terminal_tick(&mut download_rx, &mut action_rx, 1, &mut sys, None, false,));
}

#[test]
fn terminal_tick_dirties_dashboard_for_active_transfer_speed_refresh() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (_download_tx, mut download_rx) = mpsc::channel(64);
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut sys = System::new();

    app.insert_test_file(FileEntry {
        id: "file.bin".into(),
        name: "file.bin".to_string(),
        size: 100,
        downloaded: 1,
        status: FileStatus::Downloading,
    });

    assert!(app.handle_terminal_tick(&mut download_rx, &mut action_rx, 1, &mut sys, None, true,));
}

#[test]
fn terminal_tick_skips_active_transfer_dashboard_publish_without_remote_client() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (_download_tx, mut download_rx) = mpsc::channel(64);
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut sys = System::new();

    app.insert_test_file(FileEntry {
        id: "file.bin".into(),
        name: "file.bin".to_string(),
        size: 100,
        downloaded: 1,
        status: FileStatus::Downloading,
    });

    assert!(!app.handle_terminal_tick(&mut download_rx, &mut action_rx, 1, &mut sys, None, false,));
}

#[test]
fn drain_download_events_coalesces_progress_for_same_file_within_tick() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (download_tx, mut download_rx) = mpsc::channel(64);

    app.apply_core_event(crate::core::CoreEvent::PackageResolved {
        package: crate::core::ResolvedPackage {
            id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
            source_url: "https://mega.nz/file/root".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![crate::core::ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.apply_core_event(crate::core::CoreEvent::FileStarted {
        file_id: "file.bin".to_string().into(),
        size: 100,
    });

    for _ in 0..3 {
        download_tx
            .try_send(DownloadEvent::Progress {
                id: "file.bin".into(),
                delta: crate::core::ProgressDelta::network(10),
                attempt_id: crate::tui::event::DownloadAttemptId::new(0),
            })
            .expect("progress event should send");
    }

    assert!(app.drain_download_events(&mut download_rx));

    let file = app
        .core_state
        .files()
        .get("file.bin")
        .expect("file should exist");
    assert_eq!(file.progress.visible_completed_bytes, 30);
    assert_eq!(file.progress.downloaded_network_bytes, 30);
}

#[test]
fn drain_download_events_applies_verification_progress_without_attempt_id() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (download_tx, mut download_rx) = mpsc::channel(64);

    app.apply_core_event(crate::core::CoreEvent::PackageResolved {
        package: crate::core::ResolvedPackage {
            id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
            source_url: "https://mega.nz/file/root".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![crate::core::ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.mark_verification_inflight(
        "file.bin".to_string().into(),
        crate::tui::app::VerificationTarget::Resume,
        crate::tui::app::VerificationOwner::Explicit(
            crate::tui::event::VerificationOperationId::new(1),
        ),
    );
    app.apply_core_event(crate::core::CoreEvent::FileVerificationStarted {
        file_id: "file.bin".to_string().into(),
    });

    download_tx
        .try_send(DownloadEvent::VerificationProgress {
            id: "file.bin".into(),
            operation_id: None,
            bytes_delta: 25,
        })
        .expect("verification progress event should send");

    assert!(app.drain_download_events(&mut download_rx));

    let file = app
        .core_state
        .files()
        .get("file.bin")
        .expect("file should exist");
    assert_eq!(file.progress.visible_completed_bytes, 25);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
}

#[test]
fn drain_download_events_starts_resume_validation_from_download_event() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (download_tx, mut download_rx) = mpsc::channel(64);

    app.apply_core_event(crate::core::CoreEvent::PackageResolved {
        package: crate::core::ResolvedPackage {
            id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
            source_url: "https://mega.nz/file/root".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![crate::core::ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });

    download_tx
        .try_send(DownloadEvent::ResumeValidationStarted {
            id: "file.bin".into(),
            attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        })
        .expect("resume validation start should send");

    assert!(app.drain_download_events(&mut download_rx));

    assert!(app.is_verifying("file.bin"));
    assert!(app.verification_is_inflight("file.bin"));
    assert_eq!(
        app.verification_run("file.bin")
            .and_then(|run| run.verification.target()),
        Some(crate::tui::app::VerificationTarget::Resume)
    );
    let file = app
        .core_state
        .files()
        .get("file.bin")
        .expect("file should exist");
    assert_eq!(file.progress.visible_completed_bytes, 0);
}

#[test]
fn drain_download_events_applies_verification_skip() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let (download_tx, mut download_rx) = mpsc::channel(64);

    app.apply_core_event(crate::core::CoreEvent::PackageResolved {
        package: crate::core::ResolvedPackage {
            id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
            source_url: "https://mega.nz/file/root".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![crate::core::ResolvedFile {
                file_id: "file.bin".to_string().into(),
                path: "file.bin".to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.mark_verification_inflight(
        "file.bin".to_string().into(),
        crate::tui::app::VerificationTarget::Resume,
        crate::tui::app::VerificationOwner::Explicit(
            crate::tui::event::VerificationOperationId::new(1),
        ),
    );
    app.apply_core_event(crate::core::CoreEvent::FileVerificationStarted {
        file_id: "file.bin".to_string().into(),
    });

    download_tx
        .try_send(DownloadEvent::VerificationSkipped {
            id: "file.bin".into(),
            completed: false,
        })
        .expect("verification skip should send");

    assert!(app.drain_download_events(&mut download_rx));
    assert!(!app.is_verifying("file.bin"));
    assert!(!app.verification_is_inflight("file.bin"));
}

#[test]
fn progress_wakeup_does_not_move_later_progress_before_file_start() {
    for capacity in [256, 1] {
        let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(capacity);
        let mut app = App::new(9723, event_tx.clone(), true);
        let file_id = FileId::from("file-b.bin");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        let attempt_id = crate::tui::event::DownloadAttemptId::new(0);

        event_tx
            .send(DownloadEvent::Progress {
                id: "file-a.bin".into(),
                delta: crate::core::ProgressDelta::network(1),
                attempt_id,
            })
            .expect("first transfer should enqueue a progress wakeup");
        event_tx
            .send(DownloadEvent::FileStart {
                id: file_id.clone(),
                size: 100,
                attempt_id,
            })
            .expect("file start should remain ordered after the wakeup");
        event_tx
            .send(DownloadEvent::Progress {
                id: file_id.clone(),
                delta: crate::core::ProgressDelta::network(10),
                attempt_id,
            })
            .expect("second transfer progress should be retained");

        for _ in 0..8 {
            if !app.drain_download_events(&mut download_rx) {
                break;
            }
        }

        let file = app
            .core_state
            .files()
            .get(&file_id)
            .expect("file should remain tracked");
        assert_eq!(file.progress.downloaded_network_bytes, 10);
        assert_eq!(file.progress.visible_completed_bytes, 10);
    }
}

#[test]
fn token_for_completed_file_does_not_create_shutdown_work() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let mut app = App::new(9723, event_tx, true);
    let file_id = FileId::from("already-complete.bin");
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
            source_url: "https://mega.nz/file/root".to_string(),
            key: crate::core::PackageKey::new("https://mega.nz/file/root".to_string()),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 100,
            }],
            collision: None,
        },
    });
    app.handle_file_start_event(
        file_id.clone(),
        100,
        crate::tui::event::DownloadAttemptId::new(0),
    );
    app.handle_file_complete_event(
        file_id.clone(),
        crate::tui::event::DownloadAttemptId::new(0),
    );

    app.handle_token_message(super::super::TokenMessage {
        file_id: file_id.clone(),
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
        token: tokio_util::sync::CancellationToken::new(),
    });

    assert!(!app.has_cancellation_token(&file_id));
    assert!(!app.begin_shutdown());
}

fn check_sender_progress_before_terminal(terminal: &str) {
    for capacity in [256, 1] {
        let (event_tx, mut download_rx) = DownloadEventSender::channel_with_capacity(capacity);
        let mut app = App::new(9723, event_tx.clone(), true);
        let file_id = FileId::from("ordered.bin");
        app.apply_core_event(CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: crate::test_support::package_id("pkg", "https://mega.nz/file/root"),
                source_url: "https://mega.nz/file/root".to_string(),
                key: crate::core::PackageKey::new("https://mega.nz/file/root"),
                display_name: "Package".to_string(),
                files: vec![ResolvedFile {
                    file_id: file_id.clone(),
                    path: file_id.to_string(),
                    size: 100,
                }],
                collision: None,
            },
        });
        let attempt_id = crate::tui::event::DownloadAttemptId::new(0);
        event_tx
            .send(DownloadEvent::FileStart {
                id: file_id.clone(),
                size: 100,
                attempt_id,
            })
            .unwrap();
        // A full channel still retains this delta in the real sender.
        let _ = event_tx.send(DownloadEvent::Progress {
            id: file_id.clone(),
            delta: crate::core::ProgressDelta::network(25),
            attempt_id,
        });
        event_tx
            .send(match terminal {
                "complete" => DownloadEvent::FileComplete {
                    id: file_id.clone(),
                    attempt_id,
                },
                "cancel" => DownloadEvent::FileCancelled {
                    id: file_id.clone(),
                    attempt_id,
                },
                "error" => DownloadEvent::FileError {
                    id: file_id.clone(),
                    attempt_id,
                    error: "failed".to_string(),
                },
                _ => unreachable!(),
            })
            .unwrap();
        for _ in 0..8 {
            if !app.drain_download_events(&mut download_rx) {
                break;
            }
        }
        let file = &app.core_state.files()[&file_id];
        assert_eq!(
            file.progress.downloaded_network_bytes, 25,
            "{terminal}, channel capacity {capacity}"
        );
        let expected = match terminal {
            "complete" => crate::core::FileLifecycle::Complete,
            "cancel" => crate::core::FileLifecycle::Queued,
            "error" => crate::core::FileLifecycle::Failed {
                message: "failed".to_string(),
            },
            _ => unreachable!(),
        };
        assert_eq!(file.lifecycle, expected, "channel capacity {capacity}");
        let snapshot = crate::core::snapshot_from_state(&app.core_state);
        assert_eq!(
            snapshot.packages[0].files[0]
                .progress
                .downloaded_network_bytes,
            25
        );
    }
}

#[test]
fn sender_progress_precedes_completion() {
    check_sender_progress_before_terminal("complete");
}

#[test]
fn sender_progress_precedes_cancellation() {
    check_sender_progress_before_terminal("cancel");
}

#[test]
fn sender_progress_precedes_failure() {
    check_sender_progress_before_terminal("error");
}

#[tokio::test]
async fn headless_250ms_tick_updates_speeds_and_publishes_live_snapshot() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, mut download_rx) = DownloadEventSender::channel();
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx.clone(), true);
    let crate::tui::app::SharedStateChannels {
        state_tx,
        shared_state,
        ..
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .unwrap();
    let mut shared_state = shared_state.expect("shared state should be enabled");

    let file_id = FileId::from("episode.bin");
    let source_url = "https://mega.nz/folder/root";
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", source_url),
            source_url: source_url.to_string(),
            key: PackageKey::new(source_url),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 10_000_000,
            }],
            collision: None,
        },
    });
    app.handle_file_start_event(
        file_id.clone(),
        10_000_000,
        crate::tui::event::DownloadAttemptId::new(0),
    );
    app.handle_file_progress_event(
        file_id.clone(),
        crate::core::ProgressDelta::network(1_200_000),
        crate::tui::event::DownloadAttemptId::new(0),
    );

    let seeded_start = std::time::Instant::now()
        .checked_sub(Duration::from_millis(1_200))
        .expect("seeded start should precede now");
    app.aggregate_rate.reset(0, seeded_start);
    app.file_ui
        .entry(file_id.clone())
        .or_default()
        .rate
        .reset(0, seeded_start);
    app.file_ui
        .entry(file_id.clone())
        .or_default()
        .rate
        .record(1_200_000, std::time::Instant::now());
    app.current_speed = 0;

    let initial_revision = app.dashboard_revision;
    let shutdown = std::sync::Arc::new(tokio::sync::Notify::new());
    let shutdown_waiter = std::sync::Arc::clone(&shutdown);
    let handle = tokio::spawn(async move {
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            Some(&state_tx),
            async move { shutdown_waiter.notified().await },
        )
        .await;
        app
    });

    let snapshot = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            shared_state
                .state_rx
                .changed()
                .await
                .expect("shared state sender should remain open");
            let snapshot = shared_snapshot(&shared_state);
            if snapshot.totals.current_speed > 0 {
                return snapshot;
            }
        }
    })
    .await
    .expect("250ms headless tick should publish live non-zero speed");

    assert!(snapshot.totals.current_speed > 0);
    assert!(
        snapshot
            .files
            .iter()
            .find(|file| file.name == "episode.bin")
            .is_some_and(|file| file.speed > 0)
    );

    let _ = event_tx.send(DownloadEvent::FileCancelled {
        id: file_id,
        attempt_id: crate::tui::event::DownloadAttemptId::new(0),
    });
    shutdown.notify_one();
    let app = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("headless loop should shut down")
        .expect("headless task should join");
    assert!(app.dashboard_revision > initial_revision);
}

#[tokio::test]
async fn headless_250ms_tick_updates_speeds_without_state_tx() {
    let dir = tempdir().expect("temp dir should exist");
    let _guard = StateDirectoryGuard::set(dir.path());
    let (event_tx, mut download_rx) = DownloadEventSender::channel();
    let (_action_tx, mut action_rx) = mpsc::channel(64);
    let mut app = App::new(9723, event_tx.clone(), true);

    let file_id = FileId::from("episode.bin");
    let source_url = "https://mega.nz/folder/root";
    app.apply_core_event(CoreEvent::PackageResolved {
        package: ResolvedPackage {
            id: package_id("pkg", source_url),
            source_url: source_url.to_string(),
            key: PackageKey::new(source_url),
            display_name: "Package".to_string(),
            files: vec![ResolvedFile {
                file_id: file_id.clone(),
                path: file_id.to_string(),
                size: 10_000_000,
            }],
            collision: None,
        },
    });
    app.handle_file_start_event(
        file_id.clone(),
        10_000_000,
        crate::tui::event::DownloadAttemptId::new(0),
    );
    app.handle_file_progress_event(
        file_id.clone(),
        crate::core::ProgressDelta::network(1_200_000),
        crate::tui::event::DownloadAttemptId::new(0),
    );
    let seeded_start = std::time::Instant::now()
        .checked_sub(Duration::from_millis(1_200))
        .expect("seeded start should precede now");
    app.aggregate_rate.reset(0, seeded_start);
    app.file_ui
        .entry(file_id.clone())
        .or_default()
        .rate
        .reset(0, seeded_start);
    app.file_ui
        .entry(file_id.clone())
        .or_default()
        .rate
        .record(1_200_000, std::time::Instant::now());
    app.current_speed = 0;
    let initial_revision = app.dashboard_revision;
    let initial_last_tick = app.last_tick;

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        app.run_headless_until_shutdown_with_timeout(
            &mut download_rx,
            &mut action_rx,
            None,
            async move {
                let _ = shutdown_rx.await;
            },
            Duration::from_millis(20),
        )
        .await;
        app
    });

    tokio::time::sleep(Duration::from_millis(350)).await;
    let _ = shutdown_tx.send(());

    let app = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("headless loop should shut down")
        .expect("headless task should join");
    assert!(app.last_tick > initial_last_tick);
    assert!(app.dashboard_revision > initial_revision);
}
