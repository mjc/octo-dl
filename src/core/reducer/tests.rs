#![allow(clippy::redundant_clone, clippy::redundant_closure_for_method_calls)]

use super::*;

fn package_id(raw: &str, source_url: &str) -> PackageId {
    PackageId::parse_or_key(raw, &crate::core::PackageKey::new(source_url))
}

fn insert_package(
    state: &mut DownloadState,
    package_id: PackageId,
    source_url: &str,
    files: &[(&str, u64)],
) {
    state.packages.insert(
        package_id,
        PackageState {
            id: package_id,
            key: crate::core::PackageKey::new(source_url.to_string()),
            display_name: source_url.to_string(),
            progress: PackageProgressState {
                queued: files.len(),
                ..PackageProgressState::default()
            },
            error: None,
        },
    );
    for (file_id, size) in files {
        state.files.insert(
            (*file_id).to_string().into(),
            FileState {
                id: (*file_id).to_string().into(),
                package_id,
                source_url: source_url.to_string(),
                path: (*file_id).to_string(),
                size: *size,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
    }
}

fn sample_state() -> DownloadState {
    let pkg_id = package_id("pkg", "pkg");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    state.packages.insert(
        pkg_id,
        PackageState {
            id: pkg_id,
            key: crate::core::PackageKey::new("pkg".to_string().clone()),
            display_name: "pkg".to_string(),
            progress: PackageProgressState {
                queued: 1,
                ..PackageProgressState::default()
            },
            error: None,
        },
    );
    state.files.insert(
        "file.bin".to_string().into(),
        FileState {
            id: "file.bin".to_string().into(),
            package_id: pkg_id,
            source_url: "pkg".to_string(),
            path: "file.bin".to_string(),
            size: 100,
            lifecycle: FileLifecycle::Queued,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );
    state
}

#[test]
fn file_cannot_be_duplicated_by_repeated_events() {
    let mut state = DownloadState::default();
    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "pkg"),
                source_url: "pkg".to_string(),
                key: crate::core::PackageKey::new("pkg".to_string().clone()),
                display_name: "pkg".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "a.bin".to_string().into(),
                        path: "a.bin".to_string(),
                        size: 10,
                    },
                    ResolvedFile {
                        file_id: "a.bin".to_string().into(),
                        path: "a.bin".to_string(),
                        size: 10,
                    },
                ],
                collision: None,
            },
        },
    );
    assert_eq!(state.files.len(), 1);
    assert_eq!(
        state.package_file_ids(&package_id("pkg", "pkg")),
        vec!["a.bin".to_string()]
    );
}

#[test]
fn package_resolved_creates_only_resolved_package_for_submitted_url() {
    let mut state = DownloadState::default();
    reduce(
        &mut state,
        CoreEvent::UrlSubmitted {
            url: "https://mega.nz/folder/test".to_string(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("resolved-folder", "https://mega.nz/folder/test"),
                source_url: "https://mega.nz/folder/test".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/test".to_string().clone(),
                ),
                display_name: "Resolved Folder".to_string(),
                files: vec![ResolvedFile {
                    file_id: "a.bin".to_string().into(),
                    path: "a.bin".to_string(),
                    size: 10,
                }],
                collision: None,
            },
        },
    );

    assert!(!state.packages.contains_key(&package_id(
        "https://mega.nz/folder/test",
        "https://mega.nz/folder/test"
    )));
    assert_eq!(state.packages.len(), 1);
    let resolved_id = package_id("resolved-folder", "https://mega.nz/folder/test");
    assert_eq!(
        state.packages[&resolved_id].key.as_str(),
        "https://mega.nz/folder/test"
    );
    assert_eq!(
        state.package_file_ids(&resolved_id),
        vec!["a.bin".to_string()]
    );
    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["https://mega.nz/folder/test".to_string()]
    );
}

#[test]
fn package_resolved_tracks_source_url_without_prior_submit() {
    let mut state = DownloadState::default();

    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/persist"),
                source_url: "https://mega.nz/folder/persist".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/persist".to_string().clone(),
                ),
                display_name: "Persist".to_string(),
                files: vec![ResolvedFile {
                    file_id: "episode-1.mkv".to_string().into(),
                    path: "episode-1.mkv".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        },
    );

    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["https://mega.nz/folder/persist".to_string()]
    );
}

#[test]
fn submitting_url_after_all_files_complete_reopens_session() {
    let mut state = sample_state();
    let file_id = FileId::from("file.bin");
    state.files.get_mut(&file_id).unwrap().lifecycle = FileLifecycle::Complete;
    state
        .packages
        .get_mut(&package_id("pkg", "pkg"))
        .unwrap()
        .progress = PackageProgressState {
        complete: 1,
        ..PackageProgressState::default()
    };
    state.session_meta.status = SessionRunStatus::Completed;

    reduce(
        &mut state,
        CoreEvent::UrlSubmitted {
            url: "https://mega.nz/file/pending".to_string(),
        },
    );

    assert_eq!(state.session_meta.status, SessionRunStatus::InProgress);
}

#[test]
fn empty_session_stays_in_progress_after_empty_url_resolution() {
    let mut state = DownloadState::default();
    let url = "https://mega.nz/file/empty".to_string();

    reduce(&mut state, CoreEvent::UrlSubmitted { url: url.clone() });
    reduce(&mut state, CoreEvent::UrlResolved { url });

    assert_eq!(state.session_meta.status, SessionRunStatus::InProgress);
}

#[test]
fn package_resolved_with_no_files_does_not_leave_resume_url_state() {
    let mut state = DownloadState::default();
    let effects = reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                source_url: "https://mega.nz/folder/failed".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/failed".to_string().clone(),
                ),
                display_name: "Failed package".to_string(),
                files: Vec::new(),
                collision: Some(PackageCollision {
                    file_id: "duplicate.bin".to_string().into(),
                    existing_package_id: package_id("existing", "https://mega.nz/folder/failed"),
                    incoming_package_id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                }),
            },
        },
    );

    assert!(state.packages.is_empty());
    assert!(state.files.is_empty());
    assert!(state.urls.is_empty());
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::PersistSession(snapshot)
            if snapshot.urls.is_empty() && snapshot.packages.is_empty()
    )));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::PublishStatusMessage(message)
            if message.contains("duplicate.bin")
    )));
}

#[test]
fn package_resolved_emits_persist_effect_by_default() {
    let mut state = DownloadState::default();
    let effects = reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/persist"),
                source_url: "https://mega.nz/folder/persist".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/persist".to_string().clone(),
                ),
                display_name: "Persist".to_string(),
                files: vec![ResolvedFile {
                    file_id: "episode-1.mkv".to_string().into(),
                    path: "episode-1.mkv".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        },
    );

    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
    );
}

#[test]
fn package_resolved_can_suppress_persist_effect() {
    let mut state = DownloadState::default();
    let effects = reduce_without_session_persist(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "https://mega.nz/folder/persist"),
                source_url: "https://mega.nz/folder/persist".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/persist".to_string().clone(),
                ),
                display_name: "Persist".to_string(),
                files: vec![ResolvedFile {
                    file_id: "episode-1.mkv".to_string().into(),
                    path: "episode-1.mkv".to_string(),
                    size: 128,
                }],
                collision: None,
            },
        },
    );

    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, CoreEffect::PersistSession(_)))
    );
    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["https://mega.nz/folder/persist".to_string()]
    );
    assert_eq!(state.files.len(), 1);
}

#[test]
fn empty_package_resolution_can_suppress_early_persist_effect() {
    let mut state = DownloadState::default();
    let effects = reduce_without_session_persist(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                source_url: "https://mega.nz/folder/failed".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/failed".to_string().clone(),
                ),
                display_name: "Failed package".to_string(),
                files: Vec::new(),
                collision: Some(PackageCollision {
                    file_id: "duplicate.bin".to_string().into(),
                    existing_package_id: package_id("existing", "https://mega.nz/folder/failed"),
                    incoming_package_id: package_id("failed-pkg", "https://mega.nz/folder/failed"),
                }),
            },
        },
    );

    assert!(
        effects
            .iter()
            .all(|effect| !matches!(effect, CoreEffect::PersistSession(_)))
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::PublishStatusMessage(message)
            if message.contains("duplicate.bin")
    )));
}

#[test]
fn package_resolved_reuses_existing_nonempty_package_for_same_source_url() {
    let mut state = DownloadState::default();
    let existing_id = package_id("batch-existing", "https://mega.nz/folder/test");
    state.packages.insert(
        existing_id,
        PackageState {
            id: existing_id,
            key: crate::core::PackageKey::new("https://mega.nz/folder/test".to_string().clone()),
            display_name: "Folder".to_string(),
            progress: PackageProgressState {
                queued: 1,
                ..PackageProgressState::default()
            },
            error: None,
        },
    );
    state.files.insert(
        "a.bin".to_string().into(),
        FileState {
            id: "a.bin".to_string().into(),
            package_id: existing_id,
            source_url: "https://mega.nz/folder/test".to_string(),
            path: "folder/a.bin".to_string(),
            size: 10,
            lifecycle: FileLifecycle::Queued,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );

    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test"),
                source_url: "https://mega.nz/folder/test".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/test".to_string().clone(),
                ),
                display_name: "Folder".to_string(),
                files: vec![ResolvedFile {
                    file_id: "b.bin".to_string().into(),
                    path: "folder/b.bin".to_string(),
                    size: 20,
                }],
                collision: None,
            },
        },
    );

    assert_eq!(state.packages.len(), 1);
    let canonical_id = package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test");
    let package = &state.packages[&canonical_id];
    assert_eq!(package.key.as_str(), "https://mega.nz/folder/test");
    assert_eq!(
        state.package_file_ids(&canonical_id),
        vec!["a.bin".to_string(), "b.bin".to_string()]
    );
    assert_eq!(package.display_name, "Folder");
    assert_eq!(state.files["a.bin"].package_id, canonical_id);
    assert_eq!(state.files["b.bin"].package_id, canonical_id);
}

#[test]
fn package_resolved_placeholder_refresh_does_not_clobber_resolved_display_name() {
    let mut state = DownloadState::default();
    let existing_id = package_id("pkg-a", "https://mega.nz/folder/pkg-a");
    state.packages.insert(
        existing_id,
        PackageState {
            id: existing_id,
            key: crate::core::PackageKey::new("https://mega.nz/folder/pkg-a".to_string().clone()),
            display_name: "Package A".to_string(),
            progress: PackageProgressState {
                queued: 1,
                ..PackageProgressState::default()
            },
            error: None,
        },
    );
    state.files.insert(
        "a.bin".to_string().into(),
        FileState {
            id: "a.bin".to_string().into(),
            package_id: existing_id,
            source_url: "https://mega.nz/folder/pkg-a".to_string(),
            path: "a.bin".to_string(),
            size: 10,
            lifecycle: FileLifecycle::Failed {
                message: "boom".to_string(),
            },
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );

    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id(
                    "https://mega.nz/folder/pkg-a",
                    "https://mega.nz/folder/pkg-a",
                ),
                source_url: "https://mega.nz/folder/pkg-a".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/pkg-a".to_string().clone(),
                ),
                display_name: "https://mega.nz/folder/pkg-a".to_string(),
                files: vec![ResolvedFile {
                    file_id: "a.bin".to_string().into(),
                    path: "a.bin".to_string(),
                    size: 10,
                }],
                collision: None,
            },
        },
    );

    assert_eq!(state.packages.len(), 1);
    let canonical_id = package_id(
        "https://mega.nz/folder/pkg-a",
        "https://mega.nz/folder/pkg-a",
    );
    let package = &state.packages[&canonical_id];
    assert_eq!(package.key.as_str(), "https://mega.nz/folder/pkg-a");
    assert_eq!(package.display_name, "Package A");
    assert_eq!(
        state.package_file_ids(&canonical_id),
        vec!["a.bin".to_string()]
    );
}

#[test]
fn package_resolved_reassigns_existing_files_to_new_package_id_for_same_url() {
    let mut state = DownloadState::default();
    let old_id = package_id("https://mega.nz/folder/test", "https://mega.nz/folder/test");
    state.packages.insert(
        old_id,
        PackageState {
            id: old_id,
            key: crate::core::PackageKey::new("https://mega.nz/folder/test".to_string().clone()),
            display_name: "https://mega.nz/folder/test".to_string(),
            progress: PackageProgressState {
                queued: 1,
                ..PackageProgressState::default()
            },
            error: None,
        },
    );
    state.files.insert(
        "a.bin".to_string().into(),
        FileState {
            id: "a.bin".to_string().into(),
            package_id: old_id,
            source_url: "https://mega.nz/folder/test".to_string(),
            path: "folder/a.bin".to_string(),
            size: 10,
            lifecycle: FileLifecycle::Queued,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );

    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("batch-folder", "https://mega.nz/folder/test"),
                source_url: "https://mega.nz/folder/test".to_string(),
                key: crate::core::PackageKey::new(
                    "https://mega.nz/folder/test".to_string().clone(),
                ),
                display_name: "Folder".to_string(),
                files: vec![ResolvedFile {
                    file_id: "b.bin".to_string().into(),
                    path: "folder/b.bin".to_string(),
                    size: 20,
                }],
                collision: None,
            },
        },
    );

    assert_eq!(state.packages.len(), 1);
    assert!(!state.packages.contains_key(&old_id));
    let batch_id = package_id("batch-folder", "https://mega.nz/folder/test");
    let package = &state.packages[&batch_id];
    assert_eq!(package.key.as_str(), "https://mega.nz/folder/test");
    assert_eq!(package.display_name, "Folder");
    assert_eq!(
        state.package_file_ids(&batch_id),
        vec!["a.bin".to_string(), "b.bin".to_string()]
    );
    assert_eq!(state.files["a.bin"].package_id, batch_id);
    assert_eq!(state.files["b.bin"].package_id, batch_id);
}

#[test]
fn deleted_file_is_removed_from_core_state() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    assert!(!state.files.contains_key("file.bin"));
    assert!(state.packages.is_empty());
}

#[test]
fn deleting_last_file_removes_source_url_from_resume_state() {
    let mut state = sample_state();
    state.track_url("pkg".to_string());

    let effects = reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert!(state.urls.is_empty());
    let saved = effects.iter().find_map(|effect| match effect {
        CoreEffect::PersistSession(snapshot) => Some(snapshot),
        _ => None,
    });
    assert!(saved.is_some_and(|snapshot| snapshot.urls.is_empty()));
}

#[test]
fn deleting_middle_source_url_preserves_other_resume_urls_in_order() {
    let pkg_a = package_id("pkg-a", "url-a");
    let pkg_b = package_id("pkg-b", "url-b");
    let pkg_c = package_id("pkg-c", "url-c");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    for url in [
        "url-a".to_string(),
        "url-b".to_string(),
        "url-c".to_string(),
    ] {
        state.track_url(url);
    }
    for (pkg_id, url, file_id) in [
        (pkg_a, "url-a", "a.bin"),
        (pkg_b, "url-b", "b.bin"),
        (pkg_c, "url-c", "c.bin"),
    ] {
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: crate::core::PackageKey::new(url.to_string()),
                display_name: url.to_string(),
                progress: PackageProgressState {
                    queued: 1,
                    ..PackageProgressState::default()
                },
                error: None,
            },
        );
        state.files.insert(
            file_id.to_string().into(),
            FileState {
                id: file_id.to_string().into(),
                package_id: pkg_id,
                source_url: url.to_string(),
                path: file_id.to_string(),
                size: 1,
                lifecycle: FileLifecycle::Queued,
                progress: FileProgressState::default(),
                accounting: FileAccounting::CurrentRun,
            },
        );
    }

    let effects = reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "b.bin".to_string().into(),
        },
    );

    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["url-a".to_string(), "url-c".to_string()]
    );
    let saved = effects.iter().find_map(|effect| match effect {
        CoreEffect::PersistSession(snapshot) => Some(snapshot),
        _ => None,
    });
    assert_eq!(
        saved
            .expect("delete should persist session")
            .urls
            .iter()
            .map(|url| url.url.as_str())
            .collect::<Vec<_>>(),
        vec!["url-a", "url-c"]
    );
}

#[test]
fn insert_file_state_places_files_into_package_group_order() {
    let pkg_a = package_id("pkg-a", "url-a");
    let pkg_b = package_id("pkg-b", "url-b");
    let pkg_c = package_id("pkg-c", "url-c");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    for (pkg_id, label) in [(pkg_a, "url-a"), (pkg_b, "url-b"), (pkg_c, "url-c")] {
        state.packages.insert(
            pkg_id,
            PackageState {
                id: pkg_id,
                key: crate::core::PackageKey::new(label),
                display_name: label.to_string(),
                progress: PackageProgressState::default(),
                error: None,
            },
        );
    }

    insert_file_state(
        &mut state,
        FileState {
            id: "a-1.bin".into(),
            package_id: pkg_a,
            source_url: "url-a".to_string(),
            path: "a-1.bin".to_string(),
            size: 10,
            lifecycle: FileLifecycle::Planned,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );
    insert_file_state(
        &mut state,
        FileState {
            id: "c-1.bin".into(),
            package_id: pkg_c,
            source_url: "url-c".to_string(),
            path: "c-1.bin".to_string(),
            size: 30,
            lifecycle: FileLifecycle::Planned,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );
    insert_file_state(
        &mut state,
        FileState {
            id: "b-1.bin".into(),
            package_id: pkg_b,
            source_url: "url-b".to_string(),
            path: "b-1.bin".to_string(),
            size: 20,
            lifecycle: FileLifecycle::Planned,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );
    insert_file_state(
        &mut state,
        FileState {
            id: "b-2.bin".into(),
            package_id: pkg_b,
            source_url: "url-b".to_string(),
            path: "b-2.bin".to_string(),
            size: 25,
            lifecycle: FileLifecycle::Planned,
            progress: FileProgressState::default(),
            accounting: FileAccounting::CurrentRun,
        },
    );

    assert_eq!(
        state
            .files
            .keys()
            .map(|file_id| file_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-1.bin", "b-1.bin", "b-2.bin", "c-1.bin"]
    );
}

#[test]
fn package_move_round_trip_updates_url_order_to_match_package_order() {
    let pkg_a = package_id("pkg-a", "url-a");
    let pkg_b = package_id("pkg-b", "url-b");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    for url in ["url-a".to_string(), "url-b".to_string()] {
        state.track_url(url);
    }
    insert_package(&mut state, pkg_a, "url-a", &[("a.bin", 10)]);
    insert_package(&mut state, pkg_b, "url-b", &[("b.bin", 20)]);

    reduce(
        &mut state,
        CoreEvent::PackageMoveRequested {
            package_id: pkg_b,
            delta: -1,
        },
    );

    assert_eq!(
        state
            .packages
            .values()
            .map(|package| package.display_name.as_str())
            .collect::<Vec<_>>(),
        vec!["url-b", "url-a"]
    );
    let snapshot = snapshot_from_state(&state);
    assert_eq!(
        snapshot
            .urls
            .iter()
            .map(|entry| entry.url.as_str())
            .collect::<Vec<_>>(),
        vec!["url-b", "url-a"]
    );
    let restart = crate::core::build_restart_snapshot(&snapshot).unwrap();
    assert_eq!(
        restart.state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["url-b".to_string(), "url-a".to_string()]
    );
    assert_eq!(
        restart
            .state
            .packages
            .values()
            .map(|package| package.display_name.as_str())
            .collect::<Vec<_>>(),
        vec!["url-b", "url-a"]
    );
    assert_eq!(
        restart.state.package_file_ids(&pkg_b),
        vec!["b.bin".to_string()]
    );
    assert_eq!(
        restart.state.package_file_ids(&pkg_a),
        vec!["a.bin".to_string()]
    );
}

#[test]
fn file_move_round_trip_preserves_package_file_order() {
    let pkg_id = package_id("pkg", "url");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    state.track_url("url".to_string());
    insert_package(
        &mut state,
        pkg_id,
        "url",
        &[("a.bin", 10), ("b.bin", 20), ("c.bin", 30)],
    );

    reduce(
        &mut state,
        CoreEvent::FileMoveRequested {
            file_id: "c.bin".to_string().into(),
            delta: -2,
        },
    );

    assert_eq!(
        state.package_file_ids(&pkg_id),
        vec![
            "c.bin".to_string(),
            "a.bin".to_string(),
            "b.bin".to_string()
        ]
    );
    let snapshot = snapshot_from_state(&state);
    assert_eq!(
        snapshot.packages[0]
            .files
            .iter()
            .map(|file| file.id.as_str())
            .collect::<Vec<_>>(),
        vec!["c.bin", "a.bin", "b.bin"]
    );
    let restart = crate::core::build_restart_snapshot(&snapshot).unwrap();
    assert_eq!(
        restart.state.package_file_ids(&pkg_id),
        vec![
            "c.bin".to_string(),
            "a.bin".to_string(),
            "b.bin".to_string()
        ]
    );
}

#[test]
fn deleting_reordered_package_preserves_remaining_url_order() {
    let pkg_a = package_id("pkg-a", "url-a");
    let pkg_b = package_id("pkg-b", "url-b");
    let pkg_c = package_id("pkg-c", "url-c");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    for url in [
        "url-a".to_string(),
        "url-b".to_string(),
        "url-c".to_string(),
    ] {
        state.track_url(url);
    }
    insert_package(
        &mut state,
        pkg_a,
        "url-a",
        &[("a-1.bin", 10), ("a-2.bin", 11)],
    );
    insert_package(&mut state, pkg_b, "url-b", &[("b.bin", 20)]);
    insert_package(&mut state, pkg_c, "url-c", &[("c.bin", 30)]);

    reduce(
        &mut state,
        CoreEvent::PackageMoveRequested {
            package_id: pkg_c,
            delta: -2,
        },
    );

    let effects = reduce(&mut state, CoreEvent::PackageDeleted { package_id: pkg_a });

    assert_eq!(
        state
            .packages
            .values()
            .map(|package| package.display_name.as_str())
            .collect::<Vec<_>>(),
        vec!["url-c", "url-b"]
    );
    assert_eq!(
        state
            .files
            .keys()
            .map(|file_id| file_id.as_str())
            .collect::<Vec<_>>(),
        vec!["c.bin", "b.bin"]
    );
    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["url-c".to_string(), "url-b".to_string()]
    );
    let saved = effects.iter().find_map(|effect| match effect {
        CoreEffect::PersistSession(snapshot) => Some(snapshot),
        _ => None,
    });
    assert_eq!(
        saved
            .expect("delete should persist session")
            .urls
            .iter()
            .map(|url| url.url.as_str())
            .collect::<Vec<_>>(),
        vec!["url-c", "url-b"]
    );
}

#[test]
fn deleting_middle_package_preserves_remaining_file_order_and_totals() {
    let pkg_a = package_id("pkg-a", "url-a");
    let pkg_b = package_id("pkg-b", "url-b");
    let pkg_c = package_id("pkg-c", "url-c");
    let mut state = DownloadState::new(crate::core::SessionMeta::new());
    for url in [
        "url-a".to_string(),
        "url-b".to_string(),
        "url-c".to_string(),
    ] {
        state.track_url(url);
    }
    insert_package(
        &mut state,
        pkg_a,
        "url-a",
        &[("a-1.bin", 10), ("a-2.bin", 11)],
    );
    insert_package(
        &mut state,
        pkg_b,
        "url-b",
        &[("b-1.bin", 20), ("b-2.bin", 21)],
    );
    insert_package(&mut state, pkg_c, "url-c", &[("c-1.bin", 30)]);
    rebuild_derived_state(&mut state);
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "a-1.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "b-1.bin".to_string().into(),
        },
    );

    reduce(&mut state, CoreEvent::PackageDeleted { package_id: pkg_b });

    assert_eq!(
        state
            .files
            .keys()
            .map(|file_id| file_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-1.bin", "a-2.bin", "c-1.bin"]
    );
    assert_eq!(
        state.urls.keys().cloned().collect::<Vec<_>>(),
        vec!["url-a".to_string(), "url-c".to_string()]
    );
    assert_eq!(state.totals.run_total_bytes, 51);
    assert_eq!(state.totals.run_completed_bytes, 10);
    assert_eq!(state.totals.run_file_total, 3);
    assert_eq!(state.totals.run_file_completed, 1);
}

#[test]
fn starting_file_resets_stale_progress_from_previous_attempt() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 100,
            network_bytes_delta: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileResetRequested {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Downloading);
    assert_eq!(file.progress, FileProgressState::default());
    assert_eq!(state.totals.run_completed_bytes, 0);
}

#[test]
fn starting_file_resets_stale_resume_reuse_progress() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 80,
            reused_chunks: 2,
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.progress.verified_existing_bytes, 0);
    assert_eq!(file.progress.visible_completed_bytes, 0);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 0);
    assert_eq!(state.totals.displayed_network_bytes, 0);
}

#[test]
fn verification_started_resets_visible_progress_without_persisting() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 60,
            reused_chunks: 1,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 20,
            network_bytes_delta: 20,
        },
    );

    let effects = reduce(
        &mut state,
        CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(
        file.lifecycle,
        FileLifecycle::Verifying {
            origin_complete: false,
            restore_downloaded_network_bytes: 0,
        }
    );
    assert_eq!(file.progress.visible_completed_bytes, 0);
    assert_eq!(file.progress.verified_existing_bytes, 0);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 0);
    assert_eq!(state.totals.displayed_network_bytes, 0);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
    );
}

#[test]
fn verification_progress_advances_visible_bytes_without_network_or_lifecycle_change() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        },
    );

    let effects = reduce(
        &mut state,
        CoreEvent::FileVerificationProgress {
            file_id: "file.bin".to_string().into(),
            bytes_delta: 45,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(
        file.lifecycle,
        FileLifecycle::Verifying {
            origin_complete: false,
            restore_downloaded_network_bytes: 0,
        }
    );
    assert_eq!(file.progress.visible_completed_bytes, 45);
    assert_eq!(file.progress.verified_existing_bytes, 0);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 45);
    assert_eq!(state.totals.displayed_network_bytes, 0);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
    );
}

#[test]
fn verification_completed_restores_complete_state_without_persisting() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        },
    );

    let effects = reduce(
        &mut state,
        CoreEvent::FileVerificationCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Complete);
    assert_eq!(file.progress.visible_completed_bytes, file.size);
    assert_eq!(state.totals.run_completed_bytes, file.size);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
    );
}

#[test]
fn normal_file_completed_still_persists_session() {
    let mut state = sample_state();

    let effects = reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(_)))
    );
}

#[test]
fn reuse_then_fresh_progress_does_not_double_count_reused_bytes() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 40,
            reused_chunks: 1,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 25,
            network_bytes_delta: 25,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.progress.visible_completed_bytes, 65);
    assert_eq!(file.progress.verified_existing_bytes, 40);
    assert_eq!(file.progress.downloaded_network_bytes, 25);
    assert_eq!(state.totals.run_completed_bytes, 65);
    assert_eq!(state.totals.displayed_network_bytes, 25);
}

#[test]
fn fast_trusted_progress_then_reuse_does_not_double_count_completed_bytes() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 40,
            network_bytes_delta: 0,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 40,
            reused_chunks: 1,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.progress.visible_completed_bytes, 40);
    assert_eq!(file.progress.verified_existing_bytes, 40);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 40);
    assert_eq!(state.totals.displayed_network_bytes, 0);
}

#[test]
fn cancel_then_file_started_clears_stale_network_progress() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 20,
            network_bytes_delta: 20,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCancelled {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Downloading);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(file.progress.visible_completed_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 0);
    assert_eq!(state.totals.displayed_network_bytes, 0);
}

#[test]
fn cancel_then_file_started_clears_stale_verified_resume_bytes() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 40,
            reused_chunks: 1,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCancelled {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Downloading);
    assert_eq!(file.progress.verified_existing_bytes, 0);
    assert_eq!(file.progress.visible_completed_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 0);
}

#[test]
fn resume_reverify_clears_network_bytes_in_totals() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 30,
            network_bytes_delta: 30,
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileResumeReverified {
            file_id: "file.bin".to_string().into(),
            verified_bytes: 40,
            verified_chunks: 1,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.progress.verified_existing_bytes, 40);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(file.progress.visible_completed_bytes, 40);
    assert_eq!(state.totals.run_completed_bytes, 40);
    assert_eq!(state.totals.displayed_network_bytes, 0);
}

#[test]
fn file_resume_started_preserves_visible_partial_bytes_from_restart() {
    let mut state = sample_state();
    let file = state.files.get_mut("file.bin").unwrap();
    file.lifecycle = FileLifecycle::Queued;
    file.progress = FileProgressState {
        visible_completed_bytes: 45,
        ..FileProgressState::default()
    };
    rebuild_derived_state(&mut state);

    reduce(
        &mut state,
        CoreEvent::FileResumeStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Downloading);
    assert_eq!(file.progress.visible_completed_bytes, 45);
    assert_eq!(file.progress.verified_existing_bytes, 0);
    assert_eq!(file.progress.downloaded_network_bytes, 0);
    assert_eq!(state.totals.run_completed_bytes, 45);
    assert_eq!(state.totals.displayed_network_bytes, 0);
}

#[test]
fn cancel_resume_verification_restores_reused_progress() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 40,
            reused_chunks: 1,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCancelled {
            file_id: "file.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileCancelled {
            file_id: "file.bin".to_string().into(),
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Queued);
    assert_eq!(file.progress.verified_existing_bytes, 40);
    assert_eq!(file.progress.visible_completed_bytes, 40);
    assert_eq!(state.totals.run_completed_bytes, 40);
}

#[test]
fn cancel_completed_file_verification_restores_complete_state() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileVerificationStarted {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileCancelled {
            file_id: "file.bin".to_string().into(),
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Complete);
    assert_eq!(file.progress.visible_completed_bytes, 100);
    assert_eq!(state.totals.run_completed_bytes, 100);
    assert_eq!(state.totals.run_file_completed, 1);
}

#[test]
fn deleting_incomplete_file_emits_resume_cleanup_effect() {
    let mut state = sample_state();
    let effects = reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
    )));
}

#[test]
fn deleting_incomplete_file_emits_resume_cleanup_without_output_cleanup() {
    let mut state = sample_state();

    let effects = reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
    )));
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::DeleteOutputArtifacts { .. }))
    );
}

#[test]
fn deleting_completed_file_keeps_artifacts() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    let effects = reduce(
        &mut state,
        CoreEvent::FileDeleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert!(!effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::DeleteOutputArtifacts { .. } | CoreEffect::DeleteResumeArtifacts { .. }
    )));
}

#[test]
fn stale_download_events_cannot_demote_completed_file() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );

    reduce(
        &mut state,
        CoreEvent::FileQueued {
            file_id: "file.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileResumeStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    let file = &state.files["file.bin"];
    assert_eq!(file.lifecycle, FileLifecycle::Complete);
    assert_eq!(file.progress.visible_completed_bytes, 100);
}

#[test]
fn package_status_derives_from_mixed_files() {
    let mut state = DownloadState::default();
    reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id("pkg", "pkg"),
                source_url: "pkg".to_string(),
                key: crate::core::PackageKey::new("pkg".to_string().clone()),
                display_name: "pkg".to_string(),
                files: vec![
                    ResolvedFile {
                        file_id: "done.bin".to_string().into(),
                        path: "done.bin".to_string(),
                        size: 10,
                    },
                    ResolvedFile {
                        file_id: "todo.bin".to_string().into(),
                        path: "todo.bin".to_string(),
                        size: 10,
                    },
                ],
                collision: None,
            },
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "done.bin".to_string().into(),
        },
    );
    reduce(
        &mut state,
        CoreEvent::FileQueued {
            file_id: "todo.bin".to_string().into(),
        },
    );
    assert_eq!(
        state.packages[&package_id("pkg", "pkg")].status(),
        PackageStatus::Partial
    );
}

#[test]
fn reset_is_the_only_way_back_to_active_from_terminal() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: "file.bin".to_string().into(),
        },
    );
    let effects = reduce(
        &mut state,
        CoreEvent::FileResetRequested {
            file_id: "file.bin".to_string().into(),
        },
    );
    assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::EnqueueFileDownload { file_id } if file_id == "file.bin"
    )));
}

#[test]
fn retry_failed_file_discards_resume_artifacts_before_requeue() {
    let mut state = sample_state();
    reduce(
        &mut state,
        CoreEvent::FileFailed {
            file_id: "file.bin".to_string().into(),
            message: "corrupt".to_string(),
        },
    );

    let effects = reduce(
        &mut state,
        CoreEvent::FileRetryRequested {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::DeleteResumeArtifacts { path } if path == "file.bin"
    )));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        CoreEffect::EnqueueFileDownload { file_id } if file_id == "file.bin"
    )));
}

#[test]
fn progress_events_do_not_emit_session_persist_effect() {
    let mut state = sample_state();
    let effects = reduce(
        &mut state,
        CoreEvent::FileProgress {
            file_id: "file.bin".to_string().into(),
            total_bytes_delta: 10,
            network_bytes_delta: 10,
        },
    );

    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PublishViewSnapshot))
    );
}

#[test]
fn file_started_events_do_not_emit_session_persist_effect() {
    let mut state = sample_state();
    let effects = reduce(
        &mut state,
        CoreEvent::FileStarted {
            file_id: "file.bin".to_string().into(),
            size: 100,
        },
    );

    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
    );
}

#[test]
fn file_queued_events_do_not_emit_session_persist_effect() {
    let mut state = sample_state();
    let effects = reduce(
        &mut state,
        CoreEvent::FileQueued {
            file_id: "file.bin".to_string().into(),
        },
    );

    assert_eq!(state.files["file.bin"].lifecycle, FileLifecycle::Queued);
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PublishViewSnapshot))
    );
}

#[test]
fn resume_reuse_events_do_not_emit_session_persist_effect() {
    let mut state = sample_state();
    let effects = reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: "file.bin".to_string().into(),
            reused_bytes: 10,
            reused_chunks: 1,
        },
    );

    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, CoreEffect::PersistSession(..)))
    );
}

#[test]
fn terminal_failed_file_ignores_late_queue_start_and_cancel_events() {
    let mut state = sample_state();
    let file_id = FileId::from("file.bin");
    let _ = reduce(
        &mut state,
        CoreEvent::FileFailed {
            file_id: file_id.clone(),
            message: "boom".to_string(),
        },
    );
    assert!(matches!(
        state.files[&file_id].lifecycle,
        FileLifecycle::Failed { .. }
    ));

    for event in [
        CoreEvent::FileQueued {
            file_id: file_id.clone(),
        },
        CoreEvent::FileStarted {
            file_id: file_id.clone(),
            size: 200,
        },
        CoreEvent::FileResumeStarted {
            file_id: file_id.clone(),
            size: 200,
        },
        CoreEvent::FileCancelled {
            file_id: file_id.clone(),
        },
    ] {
        let _ = reduce(&mut state, event);
        assert!(matches!(
            state.files[&file_id].lifecycle,
            FileLifecycle::Failed { ref message } if message == "boom"
        ));
    }
}

#[test]
fn empty_package_resolution_removes_existing_files_totals_and_selection() {
    let mut state = sample_state();
    let file_id = FileId::from("file.bin");
    let package_id = state.files[&file_id].package_id;
    let source_url = state.files[&file_id].source_url.clone();
    state.selection = Some(file_id.clone());

    let _ = reduce(
        &mut state,
        CoreEvent::PackageResolved {
            package: ResolvedPackage {
                id: package_id,
                source_url: source_url.clone(),
                key: crate::core::PackageKey::new(source_url.clone()),
                display_name: "Empty".to_string(),
                files: Vec::new(),
                collision: None,
            },
        },
    );

    assert!(state.files.is_empty());
    assert!(state.selection.is_none());
    assert!(!state.urls.contains_key(&source_url));
    assert_eq!(state.totals.run_total_bytes, 0);
}

#[test]
fn delete_file_and_delete_package_clear_dangling_selection() {
    let mut state = sample_state();
    let file_id = FileId::from("file.bin");
    state.selection = Some(file_id.clone());
    let _ = reduce(&mut state, CoreEvent::FileDeleted { file_id });
    assert!(state.selection.is_none());

    let mut state = sample_state();
    let file_id = FileId::from("file.bin");
    let package_id = state.files[&file_id].package_id;
    state.selection = Some(file_id);
    let _ = reduce(&mut state, CoreEvent::PackageDeleted { package_id });
    assert!(state.selection.is_none());
}

#[test]
fn verification_and_reuse_events_are_ignored_on_invalid_lifecycle_states() {
    let mut state = sample_state();
    let file_id = FileId::from("file.bin");

    // Verification progress without Verifying lifecycle must be ignored.
    let _ = reduce(
        &mut state,
        CoreEvent::FileVerificationProgress {
            file_id: file_id.clone(),
            bytes_delta: 25,
        },
    );
    assert_eq!(state.files[&file_id].progress.visible_completed_bytes, 0);

    // Terminal Complete ignores Reuse and ResumeReverified updates.
    let _ = reduce(
        &mut state,
        CoreEvent::FileCompleted {
            file_id: file_id.clone(),
        },
    );
    let _ = reduce(
        &mut state,
        CoreEvent::FileReuseDetected {
            file_id: file_id.clone(),
            reused_bytes: 10,
            reused_chunks: 1,
        },
    );
    let _ = reduce(
        &mut state,
        CoreEvent::FileResumeReverified {
            file_id: file_id.clone(),
            verified_bytes: 10,
            verified_chunks: 1,
        },
    );
    assert_eq!(state.files[&file_id].progress.verified_existing_bytes, 0);
    assert_eq!(state.files[&file_id].progress.visible_completed_bytes, 100);
}
