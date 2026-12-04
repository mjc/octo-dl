use std::io;
use std::panic;
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use sysinfo::System;
use tokio::sync::{mpsc, watch};

use super::app::{App, NoCredentialsFallback, UiAction};
use super::dashboard::SharedDashboardSnapshot;
use super::draw::draw;
use super::event::DownloadEvent;
use super::input::{InputOutcome, handle_event, request_quit};
use super::terminal_support::{
    TerminalGuard, TerminalInputError, TerminalPanicHookGuard, finish_terminal_lifecycle,
    terminal_input_channel,
};

const INTERACTIVE_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(250);
const INTERACTIVE_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(5);

fn should_draw_after_tick(app: &App, dashboard_dirty: bool) -> bool {
    dashboard_dirty || app.has_active_dashboard_transfer()
}

fn handle_terminal_input(
    app: &mut App,
    event: crossterm::event::Event,
    area: ratatui::layout::Rect,
) -> InputOutcome {
    let outcome = handle_event(app, event, area);
    if outcome == InputOutcome::StateChanged {
        app.note_user_activity();
    }
    outcome
}

fn begin_interactive_shutdown(app: &mut App, shutting_down: &mut bool) -> bool {
    if app.should_quit && !*shutting_down {
        *shutting_down = true;
        app.drain_token_messages();
        app.skip_all_shutdown_verifications();
        let _waiting = app.begin_shutdown();
        app.clear_shutdown_pending();
        return true;
    }

    false
}

#[cfg(test)]
fn finish_interactive_shutdown_if_ready(app: &mut App, shutting_down: &mut bool) -> bool {
    if begin_interactive_shutdown(app, shutting_down) {
        app.sync_session_for_shutdown();
        return true;
    }

    false
}

async fn drain_late_shutdown_tokens(app: &mut App) {
    let deadline = tokio::time::Instant::now() + INTERACTIVE_SHUTDOWN_GRACE_PERIOD;
    let mut poll = tokio::time::interval(INTERACTIVE_SHUTDOWN_POLL_INTERVAL);

    loop {
        app.drain_token_messages();
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::select! {
            _ = poll.tick() => {}
            () = tokio::time::sleep_until(deadline) => break,
        }
    }
    app.drain_token_messages();
}

pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
        match sigterm {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => log::info!("Received SIGINT"),
                    _ = sigterm.recv() => log::info!("Received SIGTERM"),
                }
            }
            Err(e) => {
                log::warn!("Failed to register SIGTERM handler: {e}");
                let _ = tokio::signal::ctrl_c().await;
                log::info!("Received SIGINT");
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        log::info!("Received Ctrl-C");
    }
}

pub async fn run_interactive_tui(
    app: &mut App,
    download_rx: &mut mpsc::Receiver<DownloadEvent>,
    action_rx: &mut mpsc::Receiver<UiAction>,
    state_tx: &watch::Sender<SharedDashboardSnapshot>,
    state_sync_enabled: bool,
) -> io::Result<()> {
    let panic_hook_guard = TerminalPanicHookGuard::install();
    let result =
        run_interactive_tui_loop(app, download_rx, action_rx, state_tx, state_sync_enabled).await;
    drop(panic_hook_guard);
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "The select loop owns terminal initialization, input, drawing, and teardown"
)]
async fn run_interactive_tui_loop(
    app: &mut App,
    download_rx: &mut mpsc::Receiver<DownloadEvent>,
    action_rx: &mut mpsc::Receiver<UiAction>,
    state_tx: &watch::Sender<SharedDashboardSnapshot>,
    state_sync_enabled: bool,
) -> io::Result<()> {
    let terminal_guard = TerminalGuard::new().map_err(io::Error::other)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => return finish_terminal_lifecycle(Err(error), terminal_guard),
    };
    if let Err(error) = terminal.clear() {
        return finish_terminal_lifecycle(Err(error), terminal_guard);
    }

    let mut tick_count: u32 = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.tick().await;
    let mut input_rx = match terminal_input_channel() {
        Ok(input) => input,
        Err(error) => return finish_terminal_lifecycle(Err(error), terminal_guard),
    };
    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);
    let mut sys = System::new();
    let pid = sysinfo::get_current_pid().ok();
    let mut needs_draw = true;
    let mut dashboard_dirty = state_sync_enabled;
    let mut auto_login_after_first_draw = true;
    let mut shutting_down = false;

    let loop_result = async {
        loop {
            let mut publish_dashboard_now = false;
            if needs_draw {
                terminal.draw(|f| draw(f, app))?;
                needs_draw = false;
                if auto_login_after_first_draw {
                    auto_login_after_first_draw = false;
                    app.schedule_auto_login(NoCredentialsFallback::ShowPopup);
                }
            }

            tokio::select! {
                () = &mut shutdown => {
                    request_quit(app);
                    needs_draw = true;
                    dashboard_dirty = true;
                    publish_dashboard_now = true;
                }
                input = input_rx.recv_result() => {
                    let event = input.map_err(TerminalInputError::into_io_error)?;
                    let size = terminal.size()?;
                    match handle_terminal_input(
                        app,
                        event,
                        ratatui::layout::Rect::new(0, 0, size.width, size.height),
                    ) {
                        InputOutcome::Ignored => {}
                        InputOutcome::RedrawOnly => {
                            needs_draw = true;
                        }
                        InputOutcome::StateChanged => {
                            needs_draw = true;
                            dashboard_dirty = true;
                            publish_dashboard_now = true;
                        }
                    }
                }
                Some(event) = download_rx.recv() => {
                    app.handle_download_event(event);
                    let _ = app.drain_download_events(download_rx);
                    dashboard_dirty = true;
                }
                Some(action) = action_rx.recv() => {
                    app.note_user_activity();
                    app.handle_ui_action(action);
                    let _ = app.drain_ui_actions(action_rx);
                    needs_draw = true;
                    dashboard_dirty = true;
                    publish_dashboard_now = true;
                }
                _ = tick.tick() => {
                    tick_count = tick_count.saturating_add(1);
                    let publish_active_transfer_ticks = state_tx.receiver_count() > 1;
                    dashboard_dirty |= app.handle_terminal_tick(
                        download_rx,
                        action_rx,
                        tick_count,
                        &mut sys,
                        pid,
                        publish_active_transfer_ticks,
                    );
                    needs_draw |= should_draw_after_tick(app, dashboard_dirty);
                    publish_dashboard_now |= dashboard_dirty;
                }
            }

            app.poll_download_task().await;

            if state_sync_enabled && dashboard_dirty && publish_dashboard_now {
                app.mark_dashboard_dirty();
                if let Err(error) = app.publish_snapshot_if_observed(state_tx) {
                    log::error!("Failed to serialize dashboard snapshot: {error}");
                }
                dashboard_dirty = false;
            }

            if begin_interactive_shutdown(app, &mut shutting_down) {
                app.sync_session_for_shutdown_async().await;
                drain_late_shutdown_tokens(app).await;
                app.await_download_task_stop(INTERACTIVE_SHUTDOWN_GRACE_PERIOD)
                    .await;
                break;
            }
        }
        Ok::<(), io::Error>(())
    }
    .await;

    drop(input_rx);
    let operation = loop_result.and_then(|()| terminal.show_cursor());
    finish_terminal_lifecycle(operation, terminal_guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        CoreEvent, FileId, FileLifecycle, PackageKey, ResolvedFile, ResolvedPackage,
    };
    use crate::tui::app::{FileEntry, FileStatus, VerificationTarget};
    use crate::tui::terminal_support::TerminalPanicHookGuard;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    use crate::test_support::{StateDirectoryGuard, package_id};

    static TEST_PANIC_HOOK_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn terminal_panic_hook_runs_cleanup_before_previous_hook() {
        let _lock = TEST_PANIC_HOOK_LOCK.lock().unwrap();
        let original_hook = panic::take_hook();
        let events = Arc::new(Mutex::new(Vec::new()));
        let cleanup_events = Arc::clone(&events);
        let previous_events = Arc::clone(&events);

        panic::set_hook(Box::new(move |_| {
            previous_events.lock().unwrap().push("previous");
        }));

        let hook_guard = TerminalPanicHookGuard::install_with_cleanup(Arc::new(move || {
            cleanup_events.lock().unwrap().push("cleanup");
        }));

        let _ = panic::catch_unwind(|| panic!("boom"));

        drop(hook_guard);
        panic::set_hook(original_hook);

        let events = events.lock().unwrap();
        assert_eq!(events.as_slice(), ["cleanup", "previous"]);
    }

    #[test]
    fn terminal_panic_hook_restores_previous_hook_after_drop() {
        let _lock = TEST_PANIC_HOOK_LOCK.lock().unwrap();
        let original_hook = panic::take_hook();
        let events = Arc::new(Mutex::new(Vec::new()));
        let cleanup_events = Arc::clone(&events);
        let previous_events = Arc::clone(&events);

        panic::set_hook(Box::new(move |_| {
            previous_events.lock().unwrap().push("previous");
        }));

        let hook_guard = TerminalPanicHookGuard::install_with_cleanup(Arc::new(move || {
            cleanup_events.lock().unwrap().push("cleanup");
        }));
        drop(hook_guard);

        let _ = panic::catch_unwind(|| panic!("boom"));

        panic::set_hook(original_hook);

        let events = events.lock().unwrap();
        assert_eq!(events.as_slice(), ["previous"]);
    }

    #[test]
    fn terminal_panic_hook_does_not_leak_after_a_caught_panic() {
        let _lock = TEST_PANIC_HOOK_LOCK.lock().unwrap();
        let original_hook = panic::take_hook();
        let events = Arc::new(Mutex::new(Vec::new()));
        let cleanup_events = Arc::clone(&events);
        let previous_events = Arc::clone(&events);

        panic::set_hook(Box::new(move |_| {
            previous_events.lock().unwrap().push("previous");
        }));

        let _ = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            let _hook_guard = TerminalPanicHookGuard::install_with_cleanup(Arc::new(move || {
                cleanup_events.lock().unwrap().push("cleanup");
            }));
            panic!("caught inner panic");
        }));

        let _ = panic::catch_unwind(|| panic!("later panic"));

        panic::set_hook(original_hook);

        let events = events.lock().unwrap();
        assert_eq!(events.as_slice(), ["cleanup", "previous", "previous"]);
    }

    #[tokio::test]
    async fn interactive_shutdown_cancels_late_download_tokens() {
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let token_tx = app.pending_token_sender();
        let token = tokio_util::sync::CancellationToken::new();
        let late_token = token.clone();

        app.should_quit = true;
        let mut shutting_down = false;
        assert!(begin_interactive_shutdown(&mut app, &mut shutting_down));
        app.sync_session_for_shutdown_async().await;

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            token_tx
                .try_send(crate::tui::event::TokenMessage {
                    file_id: "late.bin".into(),
                    attempt_id: crate::tui::event::DownloadAttemptId::new(0),
                    token: late_token,
                })
                .expect("late token should queue");
        });

        drain_late_shutdown_tokens(&mut app).await;

        assert!(token.is_cancelled());
    }

    #[test]
    fn tick_draw_stays_idle_without_dirty_state_or_active_transfer() {
        let (tx, _rx) = crate::tui::event::DownloadEventSender::channel();
        let app = App::new(9723, tx, true);
        assert!(!should_draw_after_tick(&app, false));
    }

    #[test]
    fn tick_draw_continues_for_active_transfer_without_dashboard_publish() {
        let (tx, _rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, tx, true);
        app.insert_test_file(FileEntry {
            id: "file.bin".into(),
            name: "file.bin".to_string(),
            size: 100,
            downloaded: 1,
            status: FileStatus::Downloading,
        });
        assert!(should_draw_after_tick(&app, false));
    }

    #[test]
    fn interactive_quit_syncs_session_without_waiting_for_cancellation() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 128,
        });
        app.handle_file_progress_event(
            file_id.clone(),
            crate::core::ProgressDelta::network(64),
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.flush_session_persistence();

        let latest_before_quit =
            crate::core::SessionSnapshot::latest().expect("session should exist before quit");
        assert_eq!(
            latest_before_quit
                .find_file("episode.bin")
                .expect("file should exist before quit")
                .progress
                .visible_completed_bytes,
            0
        );

        let token = tokio_util::sync::CancellationToken::new();
        app.set_cancellation_token(file_id, token.clone());
        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert!(shutting_down);
        assert!(app.paused);
        assert!(token.is_cancelled());
        assert_eq!(app.shutdown_pending_count(), 0);

        let latest = crate::core::SessionSnapshot::latest().expect("session should be saved");
        let file = latest
            .find_file("episode.bin")
            .expect("file should exist after shutdown");
        assert_eq!(file.progress.visible_completed_bytes, 64);
        assert_eq!(file.progress.downloaded_network_bytes, 64);
        assert_eq!(file.lifecycle, FileLifecycle::Queued);
    }

    #[test]
    fn interactive_quit_skips_late_download_token_registration() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 128,
        });
        app.handle_file_progress_event(
            file_id,
            crate::core::ProgressDelta::network(64),
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.flush_session_persistence();

        let latest_before_quit =
            crate::core::SessionSnapshot::latest().expect("session should exist before quit");
        assert_eq!(
            latest_before_quit
                .find_file("episode.bin")
                .expect("file should exist before quit")
                .progress
                .visible_completed_bytes,
            0
        );

        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert!(shutting_down);
        assert!(app.paused);
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.has_cancellation_tokens());

        let latest_during_shutdown =
            crate::core::SessionSnapshot::latest().expect("session should be saved");
        assert_eq!(
            latest_during_shutdown
                .find_file("episode.bin")
                .expect("file should still exist after shutdown")
                .progress
                .visible_completed_bytes,
            64
        );
    }

    #[test]
    fn interactive_quit_skips_late_resume_validation_without_waiting() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.handle_resume_validation_started_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.handle_resume_validation_chunk_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
            64,
        );
        app.flush_session_persistence();

        let latest_before_quit =
            crate::core::SessionSnapshot::latest().expect("session should exist before quit");
        assert_eq!(
            latest_before_quit
                .find_file("episode.bin")
                .expect("file should exist before quit")
                .progress
                .visible_completed_bytes,
            0
        );

        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert!(shutting_down);
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.is_verifying(&file_id));
        assert!(!app.verification_is_inflight(&file_id));
        assert!(
            !app.verification_run(&file_id)
                .is_some_and(|run| run.verification.blocks_shutdown())
        );

        let latest_during_shutdown =
            crate::core::SessionSnapshot::latest().expect("session should be saved");
        assert_eq!(
            latest_during_shutdown
                .find_file("episode.bin")
                .expect("file should still exist after shutdown")
                .progress
                .visible_completed_bytes,
            64
        );
    }

    #[test]
    fn interactive_quit_after_pause_does_not_wait_on_stale_tokens() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.apply_core_event(CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 128,
        });
        let token = tokio_util::sync::CancellationToken::new();
        app.set_cancellation_token(file_id, token.clone());

        app.pause_downloads();
        assert!(token.is_cancelled());
        assert!(!app.has_cancellation_tokens());

        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert_eq!(app.shutdown_pending_count(), 0);
    }

    #[test]
    fn interactive_quit_skips_manual_reverify_without_blocking_shutdown() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.mark_verification_inflight(
            file_id.clone(),
            VerificationTarget::Resume,
            crate::tui::app::VerificationOwner::Explicit(
                crate::tui::event::VerificationOperationId::new(1),
            ),
        );
        app.apply_core_event(CoreEvent::FileVerificationStarted {
            file_id: file_id.clone(),
        });
        app.handle_verification_progress_event(
            file_id.clone(),
            crate::tui::event::VerificationOperationId::new(1),
            64,
        );
        app.flush_session_persistence();

        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert!(shutting_down);
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.is_verifying(&file_id));
        assert!(!app.verification_is_inflight(&file_id));

        let latest = crate::core::SessionSnapshot::latest().expect("session should be saved");
        let file = latest
            .find_file("episode.bin")
            .expect("file should exist after shutdown");
        assert_eq!(file.progress.visible_completed_bytes, 64);
        assert_eq!(file.progress.verified_existing_bytes, 0);
        assert_eq!(file.lifecycle, FileLifecycle::Queued);
    }

    #[test]
    fn interactive_quit_skips_resume_validation_without_blocking_shutdown() {
        let dir = tempdir().expect("temp dir should exist");
        let _guard = StateDirectoryGuard::set(dir.path());
        let (event_tx, _event_rx) = crate::tui::event::DownloadEventSender::channel();
        let mut app = App::new(9723, event_tx, true);
        let file_id = FileId::from("episode.bin");

        app.ensure_session_for_pending_urls();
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
            },
        });
        app.handle_resume_validation_started_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
        );
        app.handle_resume_validation_chunk_event(
            file_id.clone(),
            crate::tui::event::DownloadAttemptId::new(0),
            64,
        );
        app.flush_session_persistence();

        app.should_quit = true;
        let mut shutting_down = false;

        assert!(finish_interactive_shutdown_if_ready(
            &mut app,
            &mut shutting_down
        ));
        assert!(shutting_down);
        assert_eq!(app.shutdown_pending_count(), 0);
        assert!(!app.is_verifying(&file_id));
        assert!(!app.verification_is_inflight(&file_id));
        assert!(
            !app.verification_run(&file_id)
                .is_some_and(|run| run.verification.blocks_shutdown())
        );
    }
}
