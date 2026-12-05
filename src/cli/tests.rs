use super::*;
use crate::test_support::{
    CurrentDirGuard, FileFixtureStatus, UrlFixtureStatus, push_file, session_snapshot,
};

#[test]
fn progress_bar_creation() {
    let bar = make_progress_bar(1000, "test.txt");
    assert_eq!(bar.length(), Some(1000));
}

#[test]
fn malformed_numeric_cli_values_are_rejected() {
    let error = parse_args(["--parallel", "not-a-number"].map(str::to_string))
        .expect_err("malformed parallel value should be rejected");
    assert!(error.contains("--parallel requires a positive integer"));

    let error = parse_args(["--chunks", "0"].map(str::to_string))
        .expect_err("zero chunks value should be rejected");
    assert!(error.contains("--chunks requires a positive integer"));
}

#[test]
fn cli_source_boundary_normalizes_and_types_inputs() {
    let options = parse_args(["https://mega.nz/#F!folder!key", "./links.DLC"].map(str::to_string))
        .expect("supported sources should parse");

    assert_eq!(
        options.action,
        CliAction::Download {
            urls: vec!["https://mega.nz/folder/folder#key".to_string()],
            dlc_files: vec!["./links.DLC".to_string()],
        }
    );
}

#[test]
fn duplicate_direct_sources_are_admitted_once() {
    let options = parse_args(
        [
            "https://mega.nz/file/abc#key",
            "https://mega.nz/file/abc#key",
        ]
        .map(str::to_string),
    )
    .expect("duplicate source inputs should be accepted");

    assert_eq!(
        options.action,
        CliAction::Download {
            urls: vec!["https://mega.nz/file/abc#key".to_string()],
            dlc_files: Vec::new(),
        }
    );
}

#[test]
fn source_deduplication_preserves_first_seen_order_across_expansions() {
    let mut urls = vec![
        "https://mega.nz/file/one#key".to_string(),
        "https://mega.nz/file/two#key".to_string(),
        "https://mega.nz/file/one#key".to_string(),
    ];
    deduplicate_source_urls(&mut urls);
    assert_eq!(
        urls,
        [
            "https://mega.nz/file/one#key",
            "https://mega.nz/file/two#key"
        ]
    );
}

#[test]
fn completion_requires_successful_fetches_and_downloads() {
    assert!(cli_run_can_complete(false, false));
    assert!(!cli_run_can_complete(true, false));
    assert!(!cli_run_can_complete(false, true));
    assert!(!cli_run_can_complete(true, true));
}

#[test]
fn distinct_remote_handles_cannot_claim_the_same_output_path() {
    assert!(
        crate::download::validate_distinct_output_owners([("payload.bin", "same-handle"); 2])
            .is_ok()
    );
    assert!(
        crate::download::validate_distinct_output_owners([
            ("payload.bin", "handle-a"),
            ("payload.bin", "handle-b"),
        ])
        .is_err()
    );
    assert!(
        crate::download::validate_distinct_output_owners([
            ("one.bin", "handle-a"),
            ("two.bin", "handle-b"),
        ])
        .is_ok()
    );
}

#[test]
fn resume_config_uses_saved_values_unless_cli_overrides_them() {
    let saved = DownloadConfig {
        path: Some(crate::NonEmptyPath::new("/saved/root").unwrap()),
        chunks_per_file: std::num::NonZeroUsize::new(6).unwrap(),
        mega_chunks_per_request: std::num::NonZeroUsize::new(3).unwrap(),
        concurrent_files: std::num::NonZeroUsize::new(9).unwrap(),
        force_overwrite: true,
        cleanup_on_error: true,
        ..DownloadConfig::default()
    };
    let defaults = parse_args(std::iter::empty()).expect("defaults should parse");
    let resumed = effective_resume_config(&saved, defaults.overrides);
    assert_eq!(resumed, saved);

    let overrides = parse_args(["--chunks", "8", "--parallel", "2", "--force"].map(str::to_string))
        .expect("explicit options should parse");
    let resumed = effective_resume_config(&saved, overrides.overrides);
    assert_eq!(resumed.path.as_deref(), Some("/saved/root"));
    assert_eq!(resumed.chunks_per_file.get(), 8);
    assert_eq!(resumed.concurrent_files.get(), 2);
    assert!(resumed.force_overwrite);
    assert!(resumed.cleanup_on_error);
}

#[test]
fn no_option_cli_download_config_matches_download_defaults() {
    let cli = parse_args(std::iter::empty()).expect("defaults should parse");

    assert_eq!(
        cli.overrides.to_download_config(),
        DownloadConfig::default()
    );
}

#[test]
fn resume_prefers_current_mfa_and_rejects_replaying_saved_code() {
    assert_eq!(
        resume_mfa(Some("111111".into()), Some("222222".into())).unwrap(),
        Some("222222".into())
    );
    assert!(
        resume_mfa(Some("111111".into()), None)
            .unwrap_err()
            .contains("MEGA_MFA")
    );
    assert_eq!(resume_mfa(None, None).unwrap(), None);
}

#[test]
fn cli_credentials_use_the_persisted_random_config_key() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("config.toml");
    let first = load_cli_credential_key(Some(&config_path)).unwrap();
    let second = load_cli_credential_key(Some(&config_path)).unwrap();
    assert_eq!(first, second);

    let saved = SavedCredentials::encrypt_with_key("user", "password", None, &first);
    assert_eq!(
        saved.decrypt_with_key(&second),
        Some(("user".into(), "password".into(), None))
    );
}

#[test]
fn cli_resume_keeps_original_key_across_directories_and_configs() {
    let state = tempfile::tempdir().unwrap();
    let _state = crate::test_support::StateDirectoryGuard::set(state.path());
    let first_dir = tempfile::tempdir().unwrap();
    let second_dir = tempfile::tempdir().unwrap();
    let key;
    let path;
    {
        let _cwd = CurrentDirGuard::set(first_dir.path());
        key = load_cli_credential_key(None).unwrap();
        let mut session = session_snapshot(vec![(
            "https://mega.nz/file/pending",
            UrlFixtureStatus::Pending,
        )]);
        session.credentials =
            SavedCredentials::encrypt_with_key("original", "password", None, &key);
        session.save().unwrap();
        path = session.state_path();
    }
    let _cwd = CurrentDirGuard::set(second_dir.path());
    let other_key = load_cli_credential_key(None).unwrap();
    assert_ne!(other_key, key);
    // Neither changing config nor losing the original config loses the archived key.
    std::fs::remove_file(first_dir.path().join("config.toml.key")).unwrap();
    std::fs::remove_file(first_dir.path().join("config.toml")).unwrap();
    let restored = SessionSnapshot::load(&path).unwrap();
    assert_eq!(
        load_cli_resume_key(&restored.credentials, None).unwrap(),
        key
    );
    assert_eq!(
        load_cli_resume_key(&restored.credentials, Some(Path::new("config.toml"))).unwrap(),
        key
    );
    let absent = second_dir.path().join("absent.toml");
    assert_eq!(
        load_cli_resume_key(&restored.credentials, Some(&absent)).unwrap(),
        key
    );
    assert!(!absent.exists());
    assert_eq!(
        restored.credentials.decrypt_with_key(&key),
        Some(("original".into(), "password".into(), None))
    );
}

#[test]
fn cli_refuses_to_create_session_credentials_when_key_archive_cannot_be_written() {
    let state = tempfile::tempdir().unwrap();
    let _state = crate::test_support::StateDirectoryGuard::set(state.path());
    std::fs::create_dir_all(SessionSnapshot::state_dir()).unwrap();
    std::fs::write(
        SessionSnapshot::state_dir().join("credential-keys"),
        b"blocked",
    )
    .unwrap();
    assert!(load_cli_credential_key(Some(&state.path().join("config.toml"))).is_err());
    assert!(SessionSnapshot::latest().is_none());
}

#[test]
fn configured_download_root_is_absolute_without_changing_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let _cwd = CurrentDirGuard::set(temp.path());
    let root = temp.path().join("saved-root");
    let mut config = DownloadConfig {
        path: Some(crate::NonEmptyPath::new("saved-root").unwrap()),
        ..DownloadConfig::default()
    };
    prepare_cli_download_root(&mut config).unwrap();
    assert_eq!(
        std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap(),
        std::fs::canonicalize(temp.path()).unwrap()
    );
    assert_eq!(
        std::fs::canonicalize(config.path.as_deref().unwrap()).unwrap(),
        std::fs::canonicalize(&root).unwrap()
    );
}

async fn spawn_test_downloader(
    file_name: &str,
    size: u64,
    seed: u64,
) -> (
    crate::fake_mega::FakeMegaServer,
    crate::Downloader,
    mega::Nodes,
) {
    let fixture = crate::fake_mega::create_fake_mega_fixture(file_name, size, seed).unwrap();
    let server = crate::fake_mega::FakeMegaServer::spawn(fixture, 1).unwrap();
    let http = mega::http_client_builder().unwrap().build().unwrap();
    let client = mega::Client::builder()
        .origin(server.origin().clone())
        .build(http)
        .unwrap();
    let nodes = client
        .fetch_public_nodes(&server.fixture().public_url())
        .await
        .unwrap();
    let downloader = crate::Downloader::new(client, DownloadConfig::default());
    (server, downloader, nodes)
}

#[tokio::test]
async fn newly_resolved_resume_files_are_registered_before_download_scheduling() {
    let temp = tempfile::tempdir().unwrap();
    let _cwd = CurrentDirGuard::set(temp.path());
    let (server, downloader, nodes) = spawn_test_downloader("payload.bin", 64, 19).await;
    let source_url = server.fixture().public_url();
    let mut session = session_snapshot(vec![(
        source_url.as_str(),
        UrlFixtureStatus::Error("unavailable during first run".into()),
    )]);

    let all_nodes = [(source_url.as_str(), nodes)];
    let (_, package) = collect_cli_batch(&downloader, &NoProgress, &all_nodes, |_, _| true)
        .await
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
    register_cli_package_in_session(&mut session, &source_url, &package).unwrap();

    let file = session
        .iter_files()
        .next()
        .expect("newly collected file must be tracked before it is scheduled");
    assert_eq!(file.path, package.files[0].item.path);
    assert_eq!(file.source_url, source_url);
    assert!(matches!(
        &file.lifecycle,
        crate::core::FileLifecycle::Queued
    ));
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn colliding_output_paths_from_distinct_remote_handles_fail_collection() {
    let temp = tempfile::tempdir().unwrap();
    let _cwd = CurrentDirGuard::set(temp.path());
    let (first_server, first_downloader, first_nodes) =
        spawn_test_downloader("payload.bin", 64, 19).await;
    let (second_server, _second_downloader, second_nodes) =
        spawn_test_downloader("payload.bin", 64, 29).await;
    let first_url = first_server.fixture().public_url();
    let second_url = second_server.fixture().public_url();
    let all_nodes = [
        (first_url.as_str(), first_nodes),
        (second_url.as_str(), second_nodes),
    ];

    let error = collect_cli_batch(&first_downloader, &NoProgress, &all_nodes, |_, _| true)
        .await
        .err()
        .expect("different remote handles must not silently share a destination")
        .to_string();
    assert!(error.contains("same output path"));
    first_server.shutdown().await.unwrap();
    second_server.shutdown().await.unwrap();
}

#[test]
fn cli_source_boundary_rejects_unsupported_inputs() {
    let Err(error) = parse_args(["https://example.com/file/id"].map(str::to_string)) else {
        panic!("non-MEGA URLs should be rejected at submission");
    };
    assert!(error.contains("invalid download source"));
}

#[test]
fn persist_session_reloads_canonical_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let _guard = crate::test_support::StateDirectoryGuard::set(dir.path());
    let mut session = session_snapshot(vec![(
        "https://mega.nz/file/root",
        UrlFixtureStatus::Fetched,
    )]);
    push_file(
        &mut session,
        0,
        "episode-1.mkv",
        128,
        FileFixtureStatus::Pending,
    );
    persist_session(&mut session).unwrap();

    assert_eq!(
        session
            .iter_files()
            .map(|file| file.id.clone())
            .collect::<Vec<_>>(),
        vec![FileId::from("episode-1.mkv")]
    );
}

#[test]
fn resume_url_selection_includes_pending_and_fetched() {
    let session = session_snapshot(vec![
        ("https://mega.nz/file/pending", UrlFixtureStatus::Pending),
        ("https://mega.nz/file/fetched", UrlFixtureStatus::Fetched),
        (
            "https://mega.nz/file/error",
            UrlFixtureStatus::Error("nope".to_string()),
        ),
    ]);

    let restart = build_restart_snapshot(&session).expect("fixture snapshot is valid");
    let urls = resumable_urls(&session, restart.resumable_urls());
    assert_eq!(
        urls,
        vec![
            (0, "https://mega.nz/file/pending".to_string()),
            (1, "https://mega.nz/file/fetched".to_string()),
            (2, "https://mega.nz/file/error".to_string()),
        ]
    );
}

#[test]
fn resume_url_selection_excludes_fetched_urls_with_only_terminal_files() {
    let dir = tempfile::tempdir().unwrap();
    let _cwd = CurrentDirGuard::set(dir.path());
    let mut session = session_snapshot(vec![(
        "https://mega.nz/file/complete",
        UrlFixtureStatus::Fetched,
    )]);
    push_file(
        &mut session,
        0,
        "complete.bin",
        123,
        FileFixtureStatus::Completed,
    );
    std::fs::write("complete.bin", vec![0_u8; 123]).unwrap();

    let restart = build_restart_snapshot(&session).expect("fixture snapshot is valid");
    let urls = resumable_urls(&session, restart.resumable_urls());
    assert!(urls.is_empty());
}

#[test]
fn resumable_url_indices_preserve_original_positions_around_terminal_sources() {
    let dir = tempfile::tempdir().unwrap();
    let _cwd = CurrentDirGuard::set(dir.path());
    let mut session = session_snapshot(vec![
        ("https://mega.nz/file/pending", UrlFixtureStatus::Pending),
        ("https://mega.nz/file/complete", UrlFixtureStatus::Fetched),
        (
            "https://mega.nz/file/error",
            UrlFixtureStatus::Error("nope".into()),
        ),
    ]);
    push_file(
        &mut session,
        1,
        "complete.bin",
        123,
        FileFixtureStatus::Completed,
    );
    std::fs::write("complete.bin", vec![0_u8; 123]).unwrap();

    let restart = build_restart_snapshot(&session).expect("fixture snapshot is valid");
    let urls = resumable_urls(&session, restart.resumable_urls());

    assert_eq!(
        urls,
        vec![
            (0, "https://mega.nz/file/pending".to_string()),
            (2, "https://mega.nz/file/error".to_string()),
        ]
    );
}

#[test]
fn duplicate_session_package_registration_is_deduplicated() {
    let mut session = session_snapshot(vec![(
        "https://mega.nz/file/root",
        UrlFixtureStatus::Fetched,
    )]);
    let package_id = crate::test_support::package_id("pkg", "pkg");
    session.packages.push(PackageSnapshot {
        id: package_id,
        key: PackageKey::new("pkg"),
        display_name: "pkg".to_string(),
        files: vec![crate::core::queued_file_snapshot(
            "episode-1.mkv".to_string(),
            package_id,
            "https://mega.nz/file/root".to_string(),
            "episode-1.mkv".to_string(),
            128,
        )],
        error: None,
        priority: crate::core::PackagePriority::Normal,
    });

    let package_entry = session
        .packages
        .iter_mut()
        .find(|entry| entry.id == package_id)
        .expect("package exists");
    let mut known_file_ids = package_entry
        .files
        .iter()
        .map(|file| file.id.clone())
        .collect::<std::collections::HashSet<_>>();
    for path in ["episode-1.mkv", "episode-1.mkv", "episode-2.mkv"] {
        if known_file_ids.insert(path.to_string().into()) {
            package_entry.files.push(crate::core::queued_file_snapshot(
                path.to_string(),
                package_id,
                "https://mega.nz/file/root".to_string(),
                path.to_string(),
                128,
            ));
        }
    }
    session.prune_empty_packages();
    crate::core::validate_snapshot(&session).unwrap();

    assert_eq!(
        session
            .iter_files()
            .map(|file| file.id.clone())
            .collect::<Vec<_>>(),
        vec![FileId::from("episode-1.mkv"), FileId::from("episode-2.mkv")]
    );
}

#[tokio::test]
async fn collect_and_register_cli_packages_assigns_distinct_source_urls_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let _cwd = crate::test_support::CurrentDirGuard::set(dir.path());
    let (first_server, downloader, first_nodes) =
        spawn_test_downloader("shared.bin", 128, 11).await;
    let (second_server, _second_downloader, second_nodes) =
        spawn_test_downloader("shared", 128, 12).await;

    let url1 = first_server.fixture().public_url();
    let url2 = second_server.fixture().public_url();
    let mut session = session_snapshot(vec![
        (url1.as_str(), UrlFixtureStatus::Fetched),
        (url2.as_str(), UrlFixtureStatus::Fetched),
    ]);
    let all_nodes = vec![(url1.as_str(), first_nodes), (url2.as_str(), second_nodes)];

    let packages = collect_and_register_cli_packages(
        &downloader,
        &NoProgress,
        &all_nodes,
        &mut session,
        |_, _| true,
    )
    .await
    .unwrap();

    assert_eq!(packages.len(), 1);
    assert_eq!(session.packages.len(), 1);
    assert_eq!(session.packages[0].files.len(), 2);
    assert_eq!(session.packages[0].files[0].path, "shared/shared.bin");
    assert_eq!(session.packages[0].files[0].source_url, url1);
    assert_eq!(session.packages[0].files[1].path, "shared/shared");
    assert_eq!(session.packages[0].files[1].source_url, url2);

    first_server.shutdown().await.unwrap();
    second_server.shutdown().await.unwrap();
}

#[test]
fn resume_filter_skips_ignored_paths_when_resumable_file_ids_is_empty() {
    let resumable_file_ids = std::collections::HashSet::new();
    let ignored_paths = HashSet::from(["done.bin"]);
    assert!(!should_collect_resumable_item(
        "https://mega.nz/file/root",
        "node-1",
        "done.bin",
        &resumable_file_ids,
        &ignored_paths
    ));
    assert!(should_collect_resumable_item(
        "https://mega.nz/file/root",
        "node-2",
        "pending.bin",
        &resumable_file_ids,
        &ignored_paths
    ));
}

#[tokio::test]
async fn download_all_persists_completed_file_incrementally() {
    let dir = tempfile::tempdir().unwrap();
    let _state_guard = crate::test_support::StateDirectoryGuard::set(&dir.path().join("state"));
    std::fs::create_dir_all(dir.path().join("out")).unwrap();
    let _cwd = crate::test_support::CurrentDirGuard::set(&dir.path().join("out"));

    let (good_server, downloader, good_nodes) = spawn_test_downloader("good.bin", 1024, 21).await;
    let url = good_server.fixture().public_url();
    let all_nodes = [(url.as_str(), good_nodes)];
    let packages = collect_cli_batch(&downloader, &NoProgress, &all_nodes, |_, _| true)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, package)| package)
        .collect::<Vec<_>>();

    let mut session = session_snapshot(vec![(url.as_str(), UrlFixtureStatus::Fetched)]);
    register_cli_package_in_session(&mut session, &url, &packages[0]).unwrap();
    persist_session(&mut session).unwrap();

    let items: Vec<CliDownloadItem> = packages.into_iter().flat_map(|p| p.files).collect();
    let multi = MultiProgress::new();
    let bar = multi.add(ProgressBar::hidden());
    let cli_progress = Arc::new(CliDownloadProgress::new(multi, bar));
    let mut builder = SessionStatsBuilder::new();
    let had_failures = download_all(
        &downloader,
        &items,
        &cli_progress,
        &mut builder,
        &mut session,
    )
    .await
    .unwrap();

    assert!(!had_failures);
    let reloaded = SessionSnapshot::load(&session.state_path()).unwrap();
    assert!(
        reloaded
            .iter_files()
            .all(|file| file.lifecycle.is_complete())
    );

    good_server.shutdown().await.unwrap();
}

#[test]
fn parse_args_supports_rate_limit_disk_floor_and_duplicate_policy() {
    let parsed = parse_args(
        [
            "--max-rate",
            "10M",
            "--min-free-bytes",
            "2G",
            "--duplicate-policy",
            "rename",
            "https://mega.nz/file/abc#def",
        ]
        .map(str::to_string),
    )
    .expect("new runway flags should parse");
    let config = parsed.overrides.to_download_config();
    assert_eq!(
        config.max_download_bytes_per_sec,
        std::num::NonZeroU64::new(10 * 1024 * 1024)
    );
    assert_eq!(config.min_free_bytes, 2 * 1024 * 1024 * 1024);
    assert_eq!(
        config.duplicate_policy,
        crate::config::DuplicatePolicy::Rename
    );
    assert!(!config.force_overwrite);
}

#[test]
fn parse_args_validates_delete_archives_and_reads_password_file() {
    let err = parse_args(["--delete-archives", "https://mega.nz/file/abc#def"].map(str::to_string))
        .expect_err("--delete-archives without --extract should fail");
    assert!(err.contains("--extract"), "err={err}");

    let dir = tempfile::tempdir().unwrap();
    let pw_file = dir.path().join("passwords.txt");
    std::fs::write(&pw_file, "first-secret\n\nsecond-secret\r\n").unwrap();

    let parsed = parse_args([
        "--extract".to_string(),
        "--delete-archives".to_string(),
        "--archive-password-file".to_string(),
        pw_file.to_string_lossy().into_owned(),
        "https://mega.nz/file/abc#def".to_string(),
    ])
    .expect("archive flags with password file should parse");
    assert!(parsed.archive.extract);
    assert!(parsed.archive.delete_after_extract);
    assert_eq!(
        parsed.archive.passwords,
        vec!["first-secret".to_string(), "second-secret".to_string()]
    );
}
