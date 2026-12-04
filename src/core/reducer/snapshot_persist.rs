#[cfg(test)]
use std::cell::Cell;
use std::collections::HashMap;

use rustc_hash::FxBuildHasher;

use super::CoreEvent;
use super::derived::normalize_completed_file_progress;
use crate::core::model::{
    DownloadState, FileLifecycle, FileState, PackageProgressState, PackageState, SessionMeta,
};
use crate::core::session::{
    FileSnapshot, PackageSnapshot, SessionCompletionFacts, SessionSnapshot, SessionUrlSnapshot,
};

#[cfg(test)]
use crate::core::model::{FileAccounting, FileId, FileProgressState, PackageId, PackageKey};

#[cfg(test)]
thread_local! {
    static SNAPSHOT_FROM_STATE_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported by core::reducer for crate-wide callers"
)]
pub(crate) const fn should_persist_session(event: &CoreEvent) -> bool {
    match event {
        CoreEvent::FileProgress { .. }
        | CoreEvent::FileQueued { .. }
        | CoreEvent::FileStarted { .. }
        | CoreEvent::FileResumeStarted { .. }
        | CoreEvent::FileReuseDetected { .. }
        | CoreEvent::FileResumeReverified { .. }
        | CoreEvent::FileVerificationStarted { .. }
        | CoreEvent::FileVerificationProgress { .. }
        | CoreEvent::FileVerificationCompleted { .. }
        | CoreEvent::Tick => false,
        CoreEvent::UrlSubmitted { .. }
        | CoreEvent::UrlResolved { .. }
        | CoreEvent::UrlFailed { .. }
        | CoreEvent::PackageResolved { .. }
        | CoreEvent::FileCompleted { .. }
        | CoreEvent::FileFailed { .. }
        | CoreEvent::FileCancelled { .. }
        | CoreEvent::FileDeleted { .. }
        | CoreEvent::PackageDeleted { .. }
        | CoreEvent::FileRetryRequested { .. }
        | CoreEvent::FileResetRequested { .. }
        | CoreEvent::PackageMoveRequested { .. }
        | CoreEvent::FileMoveRequested { .. }
        | CoreEvent::RestartReconciled { .. } => true,
    }
}

#[cfg(test)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported for TUI regression tests"
)]
pub(crate) fn reset_snapshot_from_state_call_count() {
    SNAPSHOT_FROM_STATE_CALLS.with(|count| count.set(0));
}

#[cfg(test)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported for TUI regression tests"
)]
pub(crate) fn snapshot_from_state_call_count() -> usize {
    SNAPSHOT_FROM_STATE_CALLS.with(Cell::get)
}

/// Builds a persisted session snapshot from the current state.
///
/// # Panics
///
/// Panics if the state violates the invariant that a peeked file remains
/// available while its package snapshot is being assembled.
#[must_use]
pub fn snapshot_from_state(state: &DownloadState) -> SessionSnapshot {
    #[cfg(test)]
    SNAPSHOT_FROM_STATE_CALLS.with(|count| count.set(count.get().saturating_add(1)));
    let mut url_errors = state
        .urls
        .iter()
        .filter_map(|(url, state)| {
            state
                .error
                .as_ref()
                .map(|error| (url.clone(), error.clone()))
        })
        .collect::<HashMap<_, _, FxBuildHasher>>();
    let grouped_packages = state.iter_packages_with_files();
    let mut packages = Vec::with_capacity(grouped_packages.len());
    for (package, grouped_files) in grouped_packages {
        if grouped_files.is_empty() {
            continue;
        }
        let mut files = Vec::with_capacity(grouped_files.len());
        for file in grouped_files {
            if let Some(error) = package.error.as_ref()
                && !url_errors.contains_key(&file.source_url)
            {
                url_errors.insert(file.source_url.clone(), error.clone());
            }
            let (lifecycle, progress) = match &file.lifecycle {
                FileLifecycle::Verifying {
                    origin_complete: true,
                    restore_downloaded_network_bytes,
                } => {
                    let mut progress = file.progress.clone();
                    normalize_completed_file_progress(
                        &mut progress,
                        Some(*restore_downloaded_network_bytes),
                        file.size,
                    );
                    (FileLifecycle::Complete, progress)
                }
                FileLifecycle::Verifying {
                    origin_complete: false,
                    ..
                } => (FileLifecycle::Queued, file.progress.clone()),
                _ => (file.lifecycle.clone(), file.progress.clone()),
            };
            files.push(FileSnapshot {
                id: file.id.clone(),
                package_id: file.package_id,
                source_url: file.source_url.clone(),
                path: file.path.clone(),
                size: file.size,
                lifecycle,
                progress,
                accounting: file.accounting,
            });
        }
        packages.push(PackageSnapshot {
            id: package.id,
            key: package.key.clone(),
            display_name: package.display_name.clone(),
            files,
            error: package.error.clone(),
        });
    }
    let urls = state
        .urls
        .keys()
        .map(|url| SessionUrlSnapshot {
            url: url.clone(),
            error: url_errors.get(url).cloned(),
        })
        .collect::<Vec<_>>();
    let status = SessionCompletionFacts::from_parts(
        packages
            .iter()
            .flat_map(|package| &package.files)
            .map(|file| (file.source_url.as_str(), file.lifecycle.is_complete())),
        urls.iter()
            .map(|tracked_url| (tracked_url.url.as_str(), tracked_url.error.is_some())),
    )
    .status_for_persistence(state.session_meta.status);
    SessionSnapshot {
        version: 6,
        id: state.session_meta.session_id.clone(),
        created: state.session_meta.created,
        status,
        urls,
        packages,
        config: state.session_meta.config.clone(),
        credentials: state.session_meta.credentials.clone(),
    }
}

/// Reconstructs a [`DownloadState`] from a persisted [`SessionSnapshot`].
#[must_use]
pub fn state_from_snapshot(snapshot: &SessionSnapshot) -> DownloadState {
    let mut state = DownloadState::new(SessionMeta {
        session_id: snapshot.id.clone(),
        created: snapshot.created,
        status: snapshot.status,
        config: snapshot.config.clone(),
        credentials: snapshot.credentials.clone(),
    });

    for entry in &snapshot.urls {
        state.track_url(entry.url.clone());
        if let Some(error) = &entry.error {
            state.set_url_error(entry.url.clone(), error.clone());
        }
    }

    for package in &snapshot.packages {
        state.packages.insert(
            package.id,
            PackageState {
                id: package.id,
                key: package.key.clone(),
                display_name: package.display_name.clone(),
                progress: PackageProgressState::default(),
                error: package.error.clone(),
            },
        );
        for file in &package.files {
            state.files.insert(
                file.id.clone(),
                FileState {
                    id: file.id.clone(),
                    package_id: package.id,
                    source_url: file.source_url.clone(),
                    path: file.path.clone(),
                    size: file.size,
                    lifecycle: file.lifecycle.clone(),
                    progress: file.progress.clone(),
                    accounting: file.accounting,
                },
            );
        }
    }

    super::derived::recompute_derived(&mut state);
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package_id(raw: &str, source_url: &str) -> PackageId {
        PackageId::parse_or_key(raw, &PackageKey::new(source_url))
    }

    #[test]
    fn snapshot_from_state_preserves_package_file_order() {
        let pkg_id = package_id("pkg", "pkg");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: PackageKey::new("pkg"),
                display_name: "pkg".to_string(),
                progress: PackageProgressState {
                    queued: 2,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "b.bin".into(),
            FileState {
                id: "b.bin".into(),
                package_id: pkg_id,
                source_url: "pkg".to_string(),
                path: "b.bin".to_string(),
                size: 20,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        state.files.insert(
            "a.bin".into(),
            FileState {
                id: "a.bin".into(),
                package_id: pkg_id,
                source_url: "pkg".to_string(),
                path: "a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        let snapshot = snapshot_from_state(&state);
        let files = &snapshot.packages[0].files;
        assert_eq!(
            files
                .iter()
                .map(|file| file.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b.bin", "a.bin"]
        );
    }

    #[test]
    fn snapshot_keeps_durable_completion_during_reverification() {
        let pkg_id = package_id("pkg", "pkg");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        state.track_url("pkg".to_string());
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: PackageKey::new("pkg"),
                display_name: "pkg".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            "file.bin".into(),
            FileState {
                id: "file.bin".into(),
                package_id: pkg_id,
                source_url: "pkg".to_string(),
                path: "file.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Verifying {
                    origin_complete: true,
                    restore_downloaded_network_bytes: 7,
                },
                progress: FileProgressState {
                    verified_existing_bytes: 10,
                    ..FileProgressState::default()
                },
                accounting: FileAccounting::CurrentRun,
            },
        );

        let snapshot = snapshot_from_state(&state);
        let saved_file = snapshot.packages[0].files[0].clone();

        assert_eq!(
            snapshot.status,
            crate::core::model::SessionRunStatus::Completed
        );
        assert_eq!(saved_file.lifecycle, FileLifecycle::Complete);
        assert_eq!(saved_file.progress.visible_completed_bytes, 10);
        assert_eq!(saved_file.progress.downloaded_network_bytes, 7);
        assert_eq!(saved_file.progress.verified_existing_bytes, 0);
        let live_file = &state.files[&FileId::from("file.bin")];
        assert_eq!(
            live_file.lifecycle,
            FileLifecycle::Verifying {
                origin_complete: true,
                restore_downloaded_network_bytes: 7,
            }
        );
        assert_eq!(live_file.progress.verified_existing_bytes, 10);
        assert_eq!(live_file.progress.downloaded_network_bytes, 0);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.postcard");
        snapshot.save_to_path(&path).unwrap();
        let loaded = SessionSnapshot::load(&path).unwrap();
        let restart = crate::core::build_restart_snapshot(&loaded).unwrap();

        assert!(restart.resume_file_ids.is_empty());
        assert_eq!(
            restart.state.files[&FileId::from("file.bin")].lifecycle,
            FileLifecycle::Complete
        );
    }

    #[test]
    fn empty_session_snapshot_remains_in_progress() {
        let state = DownloadState::new(crate::core::SessionMeta::new());

        let snapshot = snapshot_from_state(&state);

        assert_eq!(
            snapshot.status,
            crate::core::model::SessionRunStatus::InProgress
        );
    }

    #[test]
    fn snapshot_from_state_projects_package_errors_onto_url_rows() {
        let pkg_id = package_id("pkg", "https://mega.nz/folder/pkg");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        state.track_url("https://mega.nz/folder/pkg".to_string());
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: PackageKey::new("https://mega.nz/folder/pkg"),
                display_name: "pkg".to_string(),
                progress: PackageProgressState {
                    failed: 1,
                    ..PackageProgressState::default()
                },
                error: Some("boom".to_string()),
            },
        );
        state.files.insert(
            "file.bin".into(),
            FileState {
                id: "file.bin".into(),
                package_id: pkg_id,
                source_url: "https://mega.nz/folder/pkg".to_string(),
                path: "file.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Failed {
                    message: "boom".to_string(),
                },
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        let snapshot = snapshot_from_state(&state);

        assert_eq!(snapshot.urls.len(), 1);
        assert_eq!(snapshot.urls[0].url, "https://mega.nz/folder/pkg");
        assert_eq!(snapshot.urls[0].error.as_deref(), Some("boom"));
    }

    #[test]
    fn snapshot_from_state_handles_distinct_equal_file_ids() {
        let pkg_id = package_id("pkg", "pkg");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        let state_file_id = FileId::from(String::from("file.bin"));
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: PackageKey::new("pkg"),
                display_name: "pkg".to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            state_file_id.clone(),
            FileState {
                id: state_file_id,
                package_id: pkg_id,
                source_url: "pkg".to_string(),
                path: "file.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        let snapshot = snapshot_from_state(&state);
        assert_eq!(snapshot.packages.len(), 1);
        assert_eq!(snapshot.packages[0].files.len(), 1);
        assert_eq!(snapshot.packages[0].files[0].id, "file.bin");
    }

    #[test]
    fn snapshot_from_state_call_count_tracks_invocations() {
        reset_snapshot_from_state_call_count();
        assert_eq!(snapshot_from_state_call_count(), 0);

        let state = DownloadState::new(crate::core::SessionMeta::new());
        let _ = snapshot_from_state(&state);

        assert_eq!(snapshot_from_state_call_count(), 1);
    }

    #[test]
    fn snapshot_from_state_preserves_out_of_order_package_files() {
        let pkg_a = package_id("pkg-a", "pkg-a");
        let pkg_b = package_id("pkg-b", "pkg-b");
        let mut state = DownloadState::new(crate::core::SessionMeta::new());
        for (id, key) in [(pkg_a, "pkg-a"), (pkg_b, "pkg-b")] {
            state.packages.insert(
                id,
                PackageState {
                    id,
                    key: PackageKey::new(key),
                    display_name: key.to_string(),
                    progress: PackageProgressState {
                        queued: 1,
                        ..PackageProgressState::default()
                    },
                    error: None,
                },
            );
        }
        // Insert pkg_b file BEFORE pkg_a file so files index is out of package order.
        state.files.insert(
            "b.bin".into(),
            FileState {
                id: "b.bin".into(),
                package_id: pkg_b,
                source_url: "pkg-b".to_string(),
                path: "b.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
        state.files.insert(
            "a.bin".into(),
            FileState {
                id: "a.bin".into(),
                package_id: pkg_a,
                source_url: "pkg-a".to_string(),
                path: "a.bin".to_string(),
                size: 10,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );

        let snapshot = snapshot_from_state(&state);
        assert_eq!(snapshot.packages.len(), 2);
        assert_eq!(snapshot.packages[0].files.len(), 1);
        assert_eq!(snapshot.packages[0].files[0].id, "a.bin");
        assert_eq!(snapshot.packages[1].files.len(), 1);
        assert_eq!(snapshot.packages[1].files[0].id, "b.bin");
    }
}
