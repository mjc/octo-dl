use super::super::app::{SharedAppState, UiAction};
use super::super::dashboard::{
    DashboardFileRow, DashboardFileStatus, DashboardPackageRow, DashboardUiMode,
    DownloadDashboardState, SharedDashboardSnapshot, TargetIndex, TargetMatch,
};
use super::super::event::{DownloadEvent, DownloadEventSender};
use super::helpers::{self, infer_host, require_api_key};
use super::selection;
use super::*;
use crate::config::ApiKey;
use crate::test_support::package_id;
use axum::body::to_bytes;
use axum::http::{HeaderValue, StatusCode};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::net::TcpListener;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

fn api_key(value: &str) -> ApiKey {
    ApiKey::new(value).expect("test API key should be non-empty")
}

#[derive(Deserialize)]
struct TestSnapshotFile {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct TestSnapshotPackage {
    id: String,
    #[serde(default)]
    source_url: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Deserialize)]
struct TestSnapshotState {
    #[serde(default)]
    files: Vec<TestSnapshotFile>,
    #[serde(default)]
    packages: Vec<TestSnapshotPackage>,
}

fn state_without_shared() -> (ApiState, mpsc::Receiver<DownloadEvent>) {
    let (tx, rx) = DownloadEventSender::channel();
    (
        ApiState {
            tx,
            host: "127.0.0.1".to_string(),
            shared: None,
            remote_tui_stream: false,
            bookmarklet_host: None,
            api_key: None,
            shutdown: CancellationToken::new(),
        },
        rx,
    )
}

fn state_with_snapshot(snapshot: &str) -> (ApiState, mpsc::Receiver<UiAction>) {
    state_with_snapshot_options(snapshot, None, None)
}

fn state_with_snapshot_and_sender(
    snapshot: &str,
) -> (
    ApiState,
    mpsc::Receiver<UiAction>,
    watch::Sender<SharedDashboardSnapshot>,
) {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let (action_tx, action_rx) = mpsc::channel(64);
    let (state_tx, state_rx) = watch::channel(shared_snapshot_from_json(snapshot));
    (
        ApiState {
            tx: event_tx,
            host: "127.0.0.1".to_string(),
            shared: Some(SharedAppState {
                action_tx,
                state_rx,
            }),
            remote_tui_stream: false,
            bookmarklet_host: None,
            api_key: None,
            shutdown: CancellationToken::new(),
        },
        action_rx,
        state_tx,
    )
}

fn state_with_dashboard(
    files: Vec<DashboardFileRow>,
    packages: Vec<DashboardPackageRow>,
    bookmarklet_host: Option<String>,
    api_key: Option<ApiKey>,
) -> (ApiState, mpsc::Receiver<UiAction>) {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let (action_tx, action_rx) = mpsc::channel(64);
    let mut state = DownloadDashboardState::empty(DashboardUiMode::Tui, false, "", Some(9723));
    state.files = files;
    state.packages = packages;
    let snapshot = SharedDashboardSnapshot {
        binary: bytes::Bytes::from(
            super::super::dashboard::dashboard_state_to_postcard(&state)
                .expect("test snapshot should serialize"),
        ),
        targets: Arc::new(TargetIndex::from_dashboard(&state)),
    };
    let (_state_tx, state_rx) = watch::channel(snapshot);
    (
        ApiState {
            tx: event_tx,
            host: "127.0.0.1".to_string(),
            shared: Some(SharedAppState {
                action_tx,
                state_rx,
            }),
            remote_tui_stream: false,
            bookmarklet_host,
            api_key,
            shutdown: CancellationToken::new(),
        },
        action_rx,
    )
}

fn state_with_file_rows(files: Vec<(String, String)>) -> (ApiState, mpsc::Receiver<UiAction>) {
    state_with_dashboard(
        files
            .into_iter()
            .map(|(id, name)| DashboardFileRow {
                id,
                package_id: None,
                name,
                size: 0,
                downloaded: 0,
                speed: 0,
                status: DashboardFileStatus::Queued,
                package_label: None,
            })
            .collect(),
        Vec::new(),
        None,
        None,
    )
}

fn state_with_package_rows(
    packages: Vec<(String, String, String)>,
) -> (ApiState, mpsc::Receiver<UiAction>) {
    state_with_dashboard(
        Vec::new(),
        packages
            .into_iter()
            .map(|(id, source_url, display_name)| DashboardPackageRow {
                id,
                source_url,
                display_name,
                status: crate::core::PackageStatus::Pending,
                file_ids: Vec::new(),
                present_files: 0,
                completed_files: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                percent: 0,
                expanded: false,
                folder_label: None,
                error: None,
            })
            .collect(),
        None,
        None,
    )
}

fn state_with_snapshot_options(
    snapshot: &str,
    bookmarklet_host: Option<String>,
    api_key: Option<ApiKey>,
) -> (ApiState, mpsc::Receiver<UiAction>) {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let (action_tx, action_rx) = mpsc::channel(64);
    let (_state_tx, state_rx) = watch::channel(shared_snapshot_from_json(snapshot));
    (
        ApiState {
            tx: event_tx,
            host: "127.0.0.1".to_string(),
            shared: Some(SharedAppState {
                action_tx,
                state_rx,
            }),
            remote_tui_stream: false,
            bookmarklet_host,
            api_key,
            shutdown: CancellationToken::new(),
        },
        action_rx,
    )
}

fn shared_snapshot_from_json(snapshot: &str) -> SharedDashboardSnapshot {
    let snapshot =
        serde_json::from_str::<TestSnapshotState>(snapshot).expect("test snapshot should parse");
    let mut state = DownloadDashboardState::empty(DashboardUiMode::Tui, false, "", Some(9723));
    state.files = snapshot
        .files
        .into_iter()
        .map(|file| DashboardFileRow {
            id: file.id,
            package_id: None,
            name: file.name,
            size: 0,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: None,
        })
        .collect();
    state.packages = snapshot
        .packages
        .into_iter()
        .map(|package| DashboardPackageRow {
            id: package.id,
            source_url: package.source_url,
            display_name: package.display_name,
            status: crate::core::PackageStatus::Pending,
            file_ids: Vec::new(),
            present_files: 0,
            completed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 0,
            expanded: false,
            folder_label: None,
            error: None,
        })
        .collect();
    SharedDashboardSnapshot {
        binary: bytes::Bytes::from(
            super::super::dashboard::dashboard_state_to_postcard(&state)
                .expect("test snapshot should serialize"),
        ),
        targets: Arc::new(TargetIndex::from_dashboard(&state)),
    }
}

mod property_tests {
    use super::*;
    use proptest::prelude::*;

    fn target_name_strategy(prefix: &'static str) -> impl Strategy<Value = String> {
        prop::string::string_regex(&format!("{prefix}[a-z0-9]{{1,8}}")).unwrap()
    }

    proptest! {
        #[test]
        fn resolve_action_target_returns_unique_file_name_match(
            target_id in target_name_strategy("target-id-"),
            target_name in target_name_strategy("target-name-"),
            other_files in prop::collection::vec(
                (target_name_strategy("other-id-"), target_name_strategy("other-name-")),
                0..8,
            ),
        ) {
            let mut files = vec![(target_id.clone(), target_name.clone())];
            files.extend(other_files);
            let (state, _rx) = state_with_file_rows(files);
            let expected: crate::core::FileId = target_id.into();

            let resolved = selection::resolve_action_target(&state, None, Some(&target_name))
                .expect("unique file name should resolve");

            prop_assert_eq!(resolved, TargetMatch::File(expected));
        }

        #[test]
        fn resolve_action_target_rejects_duplicate_file_name_matches(
            first_id in target_name_strategy("first-id-"),
            second_id in target_name_strategy("second-id-"),
            duplicate_name in target_name_strategy("dup-name-"),
            other_files in prop::collection::vec(
                (target_name_strategy("other-id-"), target_name_strategy("other-name-")),
                0..8,
            ),
        ) {
            let mut files = vec![
                (first_id, duplicate_name.clone()),
                (second_id, duplicate_name.clone()),
            ];
            files.extend(other_files);
            let (state, _rx) = state_with_file_rows(files);

            let duplicate = selection::resolve_action_target(&state, None, Some(&duplicate_name))
                .expect_err("duplicate file names should conflict");

            prop_assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        }

        #[test]
        fn resolve_action_target_matches_unique_package_by_name_and_id(
            target_slug in target_name_strategy("pkg-"),
            target_display_name in target_name_strategy("Package "),
            other_suffixes in prop::collection::vec(target_name_strategy("other-"), 0..8),
        ) {
            let target_source_url = format!("https://mega.nz/folder/{target_slug}");
            let target_package_id = package_id(&target_slug, &target_source_url).to_string();
            let mut packages = vec![(
                target_package_id.clone(),
                target_source_url.clone(),
                target_display_name.clone(),
            )];
            packages.extend(other_suffixes.into_iter().map(|suffix| {
                let source_url = format!("https://mega.nz/folder/{suffix}");
                (
                    package_id(&suffix, &source_url).to_string(),
                    source_url,
                    format!("Other {suffix}"),
                )
            }));
            let (state, _rx) = state_with_package_rows(packages);

            let by_name = selection::resolve_action_target(
                &state,
                None,
                Some(&target_display_name),
            )
                .expect("package lookup should succeed");
            let by_id = selection::resolve_action_target(&state, Some(&target_package_id), None)
                .expect("package lookup should succeed");
            prop_assert_eq!(
                by_name,
                TargetMatch::Package(package_id(&target_slug, &target_source_url))
            );
            prop_assert_eq!(
                by_id,
                TargetMatch::Package(package_id(&target_slug, &target_source_url))
            );
        }

        #[test]
        fn resolve_action_target_rejects_duplicate_package_display_names(
            left_slug in target_name_strategy("left-"),
            right_slug in target_name_strategy("right-"),
            display_name in target_name_strategy("Package "),
            other_suffixes in prop::collection::vec(target_name_strategy("other-"), 0..8),
        ) {
            let left_source_url = format!("https://mega.nz/folder/{left_slug}");
            let right_source_url = format!("https://mega.nz/folder/{right_slug}");
            let mut packages = vec![
                (
                    package_id(&left_slug, &left_source_url).to_string(),
                    left_source_url,
                    display_name.clone(),
                ),
                (
                    package_id(&right_slug, &right_source_url).to_string(),
                    right_source_url,
                    display_name.clone(),
                ),
            ];
            packages.extend(other_suffixes.into_iter().map(|suffix| {
                let source_url = format!("https://mega.nz/folder/{suffix}");
                (
                    package_id(&suffix, &source_url).to_string(),
                    source_url,
                    format!("Other {suffix}"),
                )
            }));
            let (state, _rx) = state_with_package_rows(packages);

            let duplicate = selection::resolve_action_target(&state, None, Some(&display_name))
                .expect_err("duplicate package names should conflict");

            prop_assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        }
    }
}

#[test]
fn dispatch_urls_without_shared_state_sends_download_event() {
    let (state, mut rx) = state_without_shared();
    let urls = vec!["https://mega.nz/file/abc#key".to_string()];

    helpers::dispatch_urls(&state, urls.clone());

    match rx.try_recv().expect("download event should be sent") {
        DownloadEvent::UrlsReceived { urls: received } => assert_eq!(received, urls),
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn dispatch_urls_without_shared_state_reports_a_full_event_queue() {
    let (tx, mut rx) = DownloadEventSender::channel_with_capacity(1);
    let state = ApiState {
        tx,
        host: "127.0.0.1".to_string(),
        shared: None,
        remote_tui_stream: false,
        bookmarklet_host: None,
        api_key: None,
        shutdown: CancellationToken::new(),
    };
    state
        .tx
        .send(DownloadEvent::StatusMessage("occupy queue".to_string()))
        .expect("test event should occupy the queue");

    assert_eq!(
        helpers::dispatch_urls(&state, vec!["https://mega.nz/file/full#key".to_string()]),
        helpers::DispatchOutcome::Unavailable
    );
    assert!(matches!(
        rx.try_recv().expect("occupying event should remain queued"),
        DownloadEvent::StatusMessage(message) if message == "occupy queue"
    ));
}

#[test]
fn dispatch_urls_without_shared_state_reports_a_closed_event_queue() {
    let (tx, rx) = DownloadEventSender::channel_with_capacity(1);
    drop(rx);
    let state = ApiState {
        tx,
        host: "127.0.0.1".to_string(),
        shared: None,
        remote_tui_stream: false,
        bookmarklet_host: None,
        api_key: None,
        shutdown: CancellationToken::new(),
    };

    assert_eq!(
        helpers::dispatch_urls(&state, vec!["https://mega.nz/file/closed#key".to_string()]),
        helpers::DispatchOutcome::Unavailable
    );
}

#[test]
fn dispatch_urls_with_shared_state_sends_ui_action() {
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);
    let urls = vec!["https://mega.nz/folder/abc#key".to_string()];

    helpers::dispatch_urls(&state, urls.clone());

    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => assert_eq!(received, urls),
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[test]
fn resolve_action_target_matches_explicit_file_id() {
    let (state, _rx) =
        state_with_snapshot(r#"{"files":[{"id":"file-id","name":"file.mkv"}],"packages":[]}"#);

    let target = selection::resolve_action_target(&state, Some("file-id"), None)
        .expect("explicit id should resolve");

    assert_eq!(target, TargetMatch::File("file-id".into()));
}

#[test]
fn resolve_action_target_reports_all_lookup_cases() {
    let (state, _rx) = state_with_snapshot(
        r#"{"files":[{"id":"one","name":"unique.mkv"},{"id":"two","name":"dup.mkv"},{"id":"three","name":"dup.mkv"}]}"#,
    );

    let target = selection::resolve_action_target(&state, None, Some("unique.mkv"))
        .expect("unique name should resolve");
    assert_eq!(target, TargetMatch::File("one".into()));

    let missing =
        selection::resolve_action_target(&state, None, None).expect_err("missing selector");
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);

    let not_found =
        selection::resolve_action_target(&state, None, Some("missing.mkv")).expect_err("not found");
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);

    let duplicate =
        selection::resolve_action_target(&state, None, Some("dup.mkv")).expect_err("duplicate");
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
}

#[test]
fn resolve_action_target_matches_package_rows() {
    let package_id_str = package_id("pkg", "https://mega.nz/folder/pkg").to_string();
    let other_package_id_str = package_id("other", "https://mega.nz/folder/other").to_string();
    let (state, _rx) = state_with_snapshot(&format!(
        r#"{{"packages":[{{"id":"{package_id_str}","source_url":"https://mega.nz/folder/pkg","display_name":"Package"}},{{"id":"{other_package_id_str}","source_url":"https://mega.nz/folder/other","display_name":"Other"}}],"files":[]}}"#
    ));

    let expected = TargetMatch::Package(package_id("pkg", "https://mega.nz/folder/pkg"));
    let by_id = selection::resolve_action_target(&state, Some(&package_id_str), None)
        .expect("package lookup should succeed");
    assert_eq!(by_id, expected);

    let by_name = selection::resolve_action_target(&state, None, Some("Package"))
        .expect("package lookup should succeed");
    assert_eq!(by_name, expected);
}

#[tokio::test]
async fn retry_api_dispatches_package_action_for_package_id() {
    let package_id_str = package_id("pkg", "https://mega.nz/folder/pkg").to_string();
    let (state, mut rx) = state_with_snapshot(&format!(
        r#"{{"packages":[{{"id":"{package_id_str}","source_url":"https://mega.nz/folder/pkg","display_name":"Package"}}],"files":[]}}"#
    ));

    let _ = api_retry(
        State(state),
        axum::Json(TargetRequest {
            id: Some(package_id_str.clone()),
            name: None,
        }),
    )
    .await
    .into_response();

    match rx.try_recv().expect("UI action should be sent") {
        UiAction::RetryPackage(id) => assert_eq!(id.to_string(), package_id_str),
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[tokio::test]
async fn target_action_dispatch_preserves_file_and_package_actions() {
    let package_id_str = package_id("pkg", "https://mega.nz/folder/pkg").to_string();
    let (state, mut rx) = state_with_dashboard(
        vec![DashboardFileRow {
            id: "file-id".to_string(),
            package_id: Some(package_id_str.clone()),
            name: "file.mkv".to_string(),
            size: 0,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: None,
        }],
        vec![DashboardPackageRow {
            id: package_id_str.clone(),
            source_url: "https://mega.nz/folder/pkg".to_string(),
            display_name: "Package".to_string(),
            status: crate::core::PackageStatus::Pending,
            file_ids: vec!["file-id".to_string()],
            present_files: 1,
            completed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 0,
            expanded: false,
            folder_label: None,
            error: None,
        }],
        None,
        None,
    );

    let cases = [
        (TargetAction::Delete, "file"),
        (TargetAction::Retry, "file"),
        (TargetAction::Reset, "file"),
        (TargetAction::Reverify, "file"),
        (TargetAction::Delete, "package"),
        (TargetAction::Retry, "package"),
        (TargetAction::Reset, "package"),
        (TargetAction::Reverify, "package"),
    ];

    for (action, target_kind) in cases {
        let id = if target_kind == "file" {
            "file-id"
        } else {
            &package_id_str
        };
        let response = dispatch_target_action(
            &state,
            &TargetRequest {
                id: Some(id.to_string()),
                name: None,
            },
            action,
        );
        assert_eq!(response.status(), StatusCode::OK);

        let received = rx.try_recv().expect("target action should be dispatched");
        match (action, target_kind, received) {
            (TargetAction::Delete, "file", UiAction::DeleteFile(id))
            | (TargetAction::Retry, "file", UiAction::RetryFile(id))
            | (TargetAction::Reset, "file", UiAction::ResetFile(id))
            | (TargetAction::Reverify, "file", UiAction::ReverifyFile(id)) => {
                assert_eq!(id, "file-id");
            }
            (TargetAction::Delete, "package", UiAction::DeletePackage(id))
            | (TargetAction::Retry, "package", UiAction::RetryPackage(id))
            | (TargetAction::Reset, "package", UiAction::ResetPackage(id))
            | (TargetAction::Reverify, "package", UiAction::ReverifyPackage(id)) => {
                assert_eq!(id.to_string(), package_id_str);
            }
            (action, target_kind, other) => {
                panic!("unexpected action for {action:?} {target_kind}: {other:?}")
            }
        }
    }
}

struct TestHttpServer {
    base_url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_router_server(state: ApiState) -> TestHttpServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener should bind");
    let addr = listener
        .local_addr()
        .expect("test listener should have an address");
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, api_router(state)).await;
    });
    TestHttpServer {
        base_url: format!("http://{addr}"),
        task,
    }
}

fn test_http_client() -> reqwest::Client {
    mega::http_client_builder()
        .expect("http client builder should exist")
        .build()
        .expect("http client should build")
}

#[tokio::test]
async fn control_api_rejects_missing_api_key_before_dispatching() {
    let (mut state, mut rx) =
        state_with_snapshot_options(r#"{"files":[]}"#, None, Some(api_key("secret")));
    state.remote_tui_stream = true;
    let server = spawn_router_server(state).await;

    let response = test_http_client()
        .post(format!("{}/api/pause", server.base_url))
        .send()
        .await
        .expect("API server should respond");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        response
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn reset_api_dispatches_file_action_with_api_key() {
    let (state, mut rx) = state_with_snapshot_options(
        r#"{"files":[{"id":"file-id","name":"file.mkv"}]}"#,
        None,
        Some(api_key("secret")),
    );
    let server = spawn_router_server(state).await;

    let response = test_http_client()
        .post(format!("{}/api/reset", server.base_url))
        .header("x-api-key", "secret")
        .json(&serde_json::json!({ "id": "file-id" }))
        .send()
        .await
        .expect("API server should respond");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(matches!(
        rx.try_recv().expect("reset action should be sent"),
        UiAction::ResetFile(id) if id == "file-id"
    ));
}

#[tokio::test]
async fn delete_rejects_a_name_shared_by_a_package_and_file() {
    let package_id_str = package_id("pkg", "https://mega.nz/folder/pkg").to_string();
    let (state, mut rx) = state_with_dashboard(
        vec![DashboardFileRow {
            id: "file-id".to_string(),
            package_id: Some(package_id_str.clone()),
            name: "same-name".to_string(),
            size: 1,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: Some("same-name".to_string()),
        }],
        vec![DashboardPackageRow {
            id: package_id_str,
            source_url: "https://mega.nz/folder/pkg".to_string(),
            display_name: "same-name".to_string(),
            status: crate::core::PackageStatus::Pending,
            file_ids: vec!["file-id".to_string()],
            present_files: 1,
            completed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 1,
            percent: 0,
            expanded: false,
            folder_label: None,
            error: None,
        }],
        None,
        None,
    );

    let response = api_delete(
        State(state),
        axum::Json(TargetRequest {
            id: None,
            name: Some("same-name".to_string()),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn dashboard_url_submission_still_requires_configured_api_key() {
    let (state, mut rx) = state_with_snapshot_options(
        r#"{"files":[]}"#,
        Some("127.0.0.1".to_string()),
        Some(api_key("secret")),
    );
    let server = spawn_router_server(state).await;

    let response = test_http_client()
        .post(format!("{}/api/urls", server.base_url))
        .json(&serde_json::json!({ "text": "https://mega.nz/file/abc#key" }))
        .send()
        .await
        .expect("API server should respond");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn mutation_routes_require_the_configured_api_key() {
    let (state, mut action_rx) = state_with_snapshot_options(
        r#"{"files":[]}"#,
        Some("127.0.0.1".to_string()),
        Some(api_key("secret")),
    );
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("test port should be available")
        .local_addr()
        .expect("test listener should have an address")
        .port();
    let server = tokio::spawn(run_api_server(
        state.tx.clone(),
        "127.0.0.1",
        port,
        Some("127.0.0.1"),
        state.shared.clone(),
        false,
        state.api_key.clone(),
    ));
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let response = mega::http_client_builder()
        .unwrap()
        .build()
        .unwrap()
        .post(format!("http://127.0.0.1:{port}/api/pause"))
        .send()
        .await
        .expect("API server should accept the request");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(action_rx.try_recv().is_err());
    server.abort();
}

#[test]
fn sending_an_action_to_a_closed_runtime_reports_unavailability() {
    let (state, action_rx) = state_with_snapshot(r#"{"files":[]}"#);
    drop(action_rx);

    let response = helpers::send_ui_action(&state, UiAction::TogglePause);

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn dashboard_websocket_answers_ping_without_waiting_for_state_change() {
    let (state, _action_rx, _state_tx) = state_with_snapshot_and_sender(r#"{"files":[]}"#);
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("test port should be available")
        .local_addr()
        .expect("test listener should have an address")
        .port();
    let server = tokio::spawn(run_api_server(
        state.tx.clone(),
        "127.0.0.1",
        port,
        Some("127.0.0.1"),
        state.shared.clone(),
        true,
        state.api_key.clone(),
    ));
    tokio::time::sleep(std::time::Duration::from_millis(10)).await;

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/api/dashboard"))
            .await
            .expect("dashboard websocket should connect");
    let _initial_snapshot = socket
        .next()
        .await
        .expect("server should send an initial snapshot")
        .expect("initial snapshot should be valid");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Ping(
            vec![1, 2, 3].into(),
        ))
        .await
        .expect("client should send ping");
    let pong = tokio::time::timeout(std::time::Duration::from_millis(100), async {
        loop {
            match socket.next().await {
                Some(Ok(tokio_tungstenite::tungstenite::Message::Pong(payload))) => {
                    break payload;
                }
                Some(_) => {}
                None => panic!("dashboard websocket closed before pong"),
            }
        }
    })
    .await
    .expect("server should answer ping while state is unchanged");

    assert_eq!(pong.as_ref(), &[1, 2, 3]);
    server.abort();
}

#[tokio::test]
async fn api_startup_returns_bind_error_before_main_loop() {
    let occupied = TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
    let (event_tx, _event_rx) = DownloadEventSender::channel();

    let result = start_api_server(
        event_tx,
        "127.0.0.1",
        occupied
            .local_addr()
            .expect("listener should have an address")
            .port(),
        None,
        None,
        false,
        None,
    )
    .await;

    let Err(error) = result else {
        panic!("startup should fail while the port is occupied");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn api_shutdown_releases_port_before_owner_returns() {
    let address = TcpListener::bind("127.0.0.1:0")
        .expect("test listener should bind")
        .local_addr()
        .expect("listener should have an address");
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let server = start_api_server(
        event_tx,
        "127.0.0.1",
        address.port(),
        None,
        None,
        false,
        None,
    )
    .await
    .expect("API server should start");

    server
        .shutdown()
        .await
        .expect("API server should stop cleanly");
    TcpListener::bind(address).expect("owner should be able to rebind after shutdown");
}

#[tokio::test]
async fn cancelling_api_wait_keeps_shutdown_joinable() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
    let address = listener.local_addr().expect("listener has address");
    let shutdown = CancellationToken::new();
    let server_shutdown = shutdown.clone();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        server_shutdown.cancelled().await;
        let _ = release_rx.await;
        drop(listener);
        Ok(())
    });
    let mut server = ApiServerHandle {
        shutdown,
        task: Some(task),
    };

    assert!(
        tokio::time::timeout(Duration::from_millis(10), server.wait())
            .await
            .is_err()
    );

    let shutdown = server.shutdown();
    tokio::pin!(shutdown);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut shutdown)
            .await
            .is_err()
    );
    release_tx
        .send(())
        .expect("server task should still be waiting");
    shutdown
        .await
        .expect("shutdown should join the server after release");
    TcpListener::bind(address).expect("listener should be released before shutdown returns");
}

#[test]
fn transient_url_id_resolves_to_its_file_action_target() {
    let url = "https://mega.nz/file/transient#key";
    let (state, _rx) = state_with_dashboard(
        vec![DashboardFileRow {
            id: url.to_string(),
            package_id: Some(url.to_string()),
            name: "transient".to_string(),
            size: 0,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Error {
                message: "source unavailable".to_string(),
            },
            package_label: None,
        }],
        Vec::new(),
        None,
        None,
    );

    assert_eq!(
        selection::resolve_action_target(&state, Some(url), None)
            .expect("transient URL ID should resolve unambiguously"),
        TargetMatch::File(url.to_string().into())
    );
}

#[test]
fn transient_url_name_resolves_to_its_file_action_target() {
    let url = "https://mega.nz/file/transient#key";
    let (state, _rx) = state_with_dashboard(
        vec![DashboardFileRow {
            id: url.to_string(),
            package_id: Some(url.to_string()),
            name: "transient".to_string(),
            size: 0,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Error {
                message: "source unavailable".to_string(),
            },
            package_label: None,
        }],
        Vec::new(),
        None,
        None,
    );

    assert_eq!(
        selection::resolve_action_target(&state, None, Some("transient"))
            .expect("transient URL name should resolve to its file"),
        TargetMatch::File(url.to_string().into())
    );
}

#[test]
fn resolve_action_target_rejects_package_file_name_collision() {
    let package_id_str = package_id("pkg", "https://mega.nz/folder/pkg").to_string();
    let (state, _rx) = state_with_dashboard(
        vec![DashboardFileRow {
            id: "file-id".to_string(),
            package_id: Some(package_id_str.clone()),
            name: "same-name".to_string(),
            size: 0,
            downloaded: 0,
            speed: 0,
            status: DashboardFileStatus::Queued,
            package_label: None,
        }],
        vec![DashboardPackageRow {
            id: package_id_str,
            source_url: "https://mega.nz/folder/pkg".to_string(),
            display_name: "same-name".to_string(),
            status: crate::core::PackageStatus::Pending,
            file_ids: vec!["file-id".to_string()],
            present_files: 1,
            completed_files: 0,
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 0,
            expanded: false,
            folder_label: None,
            error: None,
        }],
        None,
        None,
    );

    let collision = selection::resolve_action_target(&state, None, Some("same-name"))
        .expect_err("a name shared by a package and file should conflict");

    assert_eq!(collision.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn parse_api_extracts_url_from_syntax_highlighted_code_html() {
    let dir = tempdir().unwrap();
    let _guard = crate::test_support::StateDirectoryGuard::set(dir.path());
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);

    let response = api_parse_page(
        State(state),
        axum::Json(ParseRequest {
            page:
                r"<pre><code><span>https://mega.nz/</span><span>file/abc123#key</span></code></pre>"
                    .to_string(),
            fallback: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => {
            assert_eq!(
                received,
                vec!["https://mega.nz/file/abc123#key".to_string()]
            );
        }
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[tokio::test]
async fn parse_api_keeps_highlighted_links_when_page_also_has_raw_links() {
    let dir = tempdir().unwrap();
    let _guard = crate::test_support::StateDirectoryGuard::set(dir.path());
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);

    let response = api_parse_page(
        State(state),
        axum::Json(ParseRequest {
            page: concat!(
                r#"<a href="https://mega.nz/file/first#key1">First</a>"#,
                r#"<pre><code><span>https://mega.nz/</span><span>file/second#key2</span></code></pre>"#
            )
            .to_string(),
            fallback: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => assert_eq!(
            received,
            vec![
                "https://mega.nz/file/first#key1".to_string(),
                "https://mega.nz/file/second#key2".to_string(),
            ]
        ),
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[tokio::test]
async fn parse_api_preserves_block_boundaries_between_links_and_text() {
    for page in [
        "<p>https://mega.nz/file/abc#key</p><p>More</p>",
        "<div>https://mega.nz/file/abc#key</div><div>More</div>",
        "https://mega.nz/file/abc#key<BR class=\"break\"/>More",
    ] {
        let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);
        let response = api_parse_page(
            State(state),
            axum::Json(ParseRequest {
                page: page.to_string(),
                fallback: String::new(),
            }),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        match rx.try_recv().expect("UI action should be sent") {
            UiAction::AddUrls(received) => {
                assert_eq!(received, vec!["https://mega.nz/file/abc#key"], "{page}");
            }
            other => panic!("unexpected UI action: {other:?}"),
        }
    }
}

#[tokio::test]
async fn parse_api_keeps_adjacent_link_blocks_separate() {
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);
    let response = api_parse_page(
        State(state),
        axum::Json(ParseRequest {
            page: concat!(
                "<p>https://mega.nz/file/first#key1</p>",
                "<p><span>https://mega.nz/</span><span>file/second#key2</span></p>"
            )
            .to_string(),
            fallback: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => assert_eq!(
            received,
            vec![
                "https://mega.nz/file/first#key1",
                "https://mega.nz/file/second#key2"
            ]
        ),
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[tokio::test]
async fn parse_api_extracts_multiple_folder_urls_from_pre_code_html() {
    let dir = tempdir().unwrap();
    let _guard = crate::test_support::StateDirectoryGuard::set(dir.path());
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);

    let response = api_parse_page(
        State(state),
        axum::Json(ParseRequest {
            page: r"<pre><code>
https://mega.nz/folder/first#first-key
https://mega.nz/folder/second#second-key
</code></pre>"
                .to_string(),
            fallback: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => {
            assert_eq!(
                received,
                vec![
                    "https://mega.nz/folder/first#first-key".to_string(),
                    "https://mega.nz/folder/second#second-key".to_string(),
                ]
            );
        }
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[tokio::test]
async fn parse_api_extracts_code_url_with_numeric_html_entities() {
    let dir = tempdir().unwrap();
    let _guard = crate::test_support::StateDirectoryGuard::set(dir.path());
    let (state, mut rx) = state_with_snapshot(r#"{"files":[]}"#);

    let response = api_parse_page(
        State(state),
        axum::Json(ParseRequest {
            page: r"<pre><code>https&#58;&#47;&#47;mega.nz&#47;folder&#47;abc123&#35;key456</code></pre>"
                .to_string(),
            fallback: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(response.status(), StatusCode::OK);
    match rx.try_recv().expect("UI action should be sent") {
        UiAction::AddUrls(received) => {
            assert_eq!(received, vec!["https://mega.nz/folder/abc123#key456"]);
        }
        other => panic!("unexpected UI action: {other:?}"),
    }
}

#[test]
fn resolve_action_target_requires_valid_shared_state() {
    let (state, _rx) = state_without_shared();
    let unavailable =
        selection::resolve_action_target(&state, None, Some("file.mkv")).expect_err("no dashboard");
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn resolve_action_target_uses_target_index_without_decoding_postcard() {
    let (event_tx, _event_rx) = DownloadEventSender::channel();
    let (action_tx, _action_rx) = mpsc::channel(64);
    let mut dashboard = DownloadDashboardState::empty(DashboardUiMode::Tui, false, "", Some(9723));
    dashboard.files.push(DashboardFileRow {
        id: "file-id".to_string(),
        package_id: None,
        name: "file.mkv".to_string(),
        size: 0,
        downloaded: 0,
        speed: 0,
        status: DashboardFileStatus::Queued,
        package_label: None,
    });
    let (_state_tx, state_rx) = watch::channel(SharedDashboardSnapshot {
        binary: bytes::Bytes::from_static(b"not postcard"),
        targets: Arc::new(TargetIndex::from_dashboard(&dashboard)),
    });
    let state = ApiState {
        tx: event_tx,
        host: "127.0.0.1".to_string(),
        shared: Some(SharedAppState {
            action_tx,
            state_rx,
        }),
        remote_tui_stream: false,
        bookmarklet_host: None,
        api_key: None,
        shutdown: CancellationToken::new(),
    };

    assert_eq!(
        selection::resolve_action_target(&state, None, Some("file.mkv"))
            .expect("lookup should use target index directly"),
        TargetMatch::File("file-id".into())
    );
}

#[test]
fn require_api_key_accepts_header_and_bearer_token() {
    let (mut state, _rx) = state_without_shared();
    state.api_key = Some(api_key("secret"));

    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static("secret"));
    assert!(require_api_key(&state, &headers).is_none());

    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::AUTHORIZATION,
        HeaderValue::from_static("Bearer secret"),
    );
    assert!(require_api_key(&state, &headers).is_none());

    for scheme in ["bearer", "BEARER", "BeArEr"] {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("{scheme} secret")).unwrap(),
        );
        assert!(require_api_key(&state, &headers).is_none(), "{scheme}");
    }
}

#[test]
fn require_api_key_rejects_missing_or_wrong_key() {
    let (mut state, _rx) = state_without_shared();
    state.api_key = Some(api_key("secret"));

    let headers = HeaderMap::new();
    let missing = require_api_key(&state, &headers).expect("missing key should reject");
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);

    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static("wrong"));
    let wrong = require_api_key(&state, &headers).expect("wrong key should reject");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bookmarklet_does_not_leak_configured_api_key_and_disables_cors() {
    let (state, _rx) = state_with_dashboard(Vec::new(), Vec::new(), None, Some(api_key("secret")));
    let server = spawn_router_server(state).await;

    let response = test_http_client()
        .get(format!("{}/bookmarklet", server.base_url))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .expect("bookmarklet request should succeed");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    let body = response
        .text()
        .await
        .expect("response body should be readable");
    assert!(!body.contains("secret"));
    assert!(body.contains("window.prompt"));
}

#[tokio::test]
async fn permissive_cors_applies_only_to_submission_routes() {
    let (mut state, _rx) =
        state_with_snapshot_options(r#"{"files":[]}"#, None, Some(api_key("secret")));
    state.remote_tui_stream = true;
    let server = spawn_router_server(state).await;
    let client = test_http_client();

    for route in ["/api/urls", "/api/parse"] {
        let preflight = client
            .request(
                axum::http::Method::OPTIONS,
                format!("{}{route}", server.base_url),
            )
            .header("Origin", "https://example.com")
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "content-type,x-api-key")
            .send()
            .await
            .expect("CORS preflight should succeed");
        assert!(preflight.status().is_success(), "{route} preflight failed");
        assert_eq!(
            preflight
                .headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|value| value.to_str().ok()),
            Some("*"),
            "{route} should allow bookmarklet CORS"
        );
    }

    for route in ["/api/health", "/bookmarklet"] {
        let response = client
            .get(format!("{}{route}", server.base_url))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .expect("public route should respond");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "{route} must not send permissive CORS headers"
        );
    }

    let pause_preflight = client
        .request(
            axum::http::Method::OPTIONS,
            format!("{}/api/pause", server.base_url),
        )
        .header("Origin", "https://evil.example")
        .header("Access-Control-Request-Method", "POST")
        .send()
        .await
        .expect("preflight request should complete");
    assert!(
        pause_preflight
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}

#[tokio::test]
async fn bookmarklet_uses_the_origin_visible_to_the_browser() {
    let (state, _rx) = state_with_dashboard(
        Vec::new(),
        Vec::new(),
        Some("trusted.example:9723".into()),
        None,
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        HeaderValue::from_static("attacker.example"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));

    let response = bookmarklet_page(State(state), headers)
        .await
        .into_response();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("https://attacker.example"));
    assert!(!body.contains("trusted.example:9723"));
}

#[test]
fn forwarded_header_drives_public_host() {
    let (state, _rx) = state_without_shared();
    let mut headers = HeaderMap::new();
    headers.insert(
        "forwarded",
        HeaderValue::from_static(r#"for=192.0.2.10;proto=https;host="octo.example""#),
    );

    assert_eq!(infer_host(&headers, &state), "octo.example");
}

#[test]
fn forwarded_host_precedence_matches_proxy_conventions() {
    let (state, _rx) = state_without_shared();
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        HeaderValue::from_static("public.example, internal.example"),
    );
    headers.insert(
        "forwarded",
        HeaderValue::from_static("proto=http;host=ignored.example"),
    );

    assert_eq!(infer_host(&headers, &state), "public.example");
}

#[tokio::test]
async fn api_shutdown_closes_active_dashboard_websocket_promptly() {
    let (state, _action_rx, state_tx) = state_with_snapshot_and_sender(r#"{"files":[]}"#);
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("test port should be available")
        .local_addr()
        .expect("test listener should have an address")
        .port();
    let handle = start_api_server(
        state.tx.clone(),
        "127.0.0.1",
        port,
        Some("127.0.0.1"),
        state.shared.clone(),
        true,
        None,
    )
    .await
    .expect("API server should start");

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/api/dashboard"))
            .await
            .expect("dashboard websocket should connect");
    let _initial = socket
        .next()
        .await
        .expect("server should send initial snapshot")
        .expect("initial snapshot should succeed");

    // Case 1: state_tx is still alive when shutdown() is called; the shared
    // CancellationToken must still close the WebSocket handler promptly.
    let shutdown_result =
        tokio::time::timeout(std::time::Duration::from_secs(1), handle.shutdown())
            .await
            .expect("shutdown should not wait for the 5s timeout with an active WS client");
    shutdown_result.expect("API server should shut down cleanly");

    let next_frame = tokio::time::timeout(std::time::Duration::from_millis(500), socket.next())
        .await
        .expect("client should observe close promptly");
    assert!(matches!(
        next_frame,
        Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None
    ));
    drop(state);
    drop(state_tx);

    // Case 2: state_tx is dropped before shutdown() (as run_with_api_server does).
    let (state, _action_rx, state_tx) = state_with_snapshot_and_sender(r#"{"files":[]}"#);
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("test port should be available")
        .local_addr()
        .expect("test listener should have an address")
        .port();
    let handle = start_api_server(
        state.tx.clone(),
        "127.0.0.1",
        port,
        Some("127.0.0.1"),
        state.shared.clone(),
        true,
        None,
    )
    .await
    .expect("API server should start");
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/api/dashboard"))
            .await
            .expect("dashboard websocket should connect");
    let _initial = socket
        .next()
        .await
        .expect("server should send initial snapshot")
        .expect("initial snapshot should succeed");
    drop(state);
    drop(state_tx);

    tokio::time::timeout(std::time::Duration::from_secs(1), handle.shutdown())
        .await
        .expect("shutdown should complete promptly after state_tx drops")
        .expect("API server should shut down cleanly");
    let next_frame = tokio::time::timeout(std::time::Duration::from_millis(500), socket.next())
        .await
        .expect("client should observe close promptly");
    assert!(matches!(
        next_frame,
        Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) | None
    ));
}

#[tokio::test]
async fn unauthenticated_control_and_dashboard_routes_reject_browser_origin() {
    let (mut state, mut action_rx) = state_with_snapshot_options(r#"{"files":[]}"#, None, None);
    state.remote_tui_stream = true;
    let server = spawn_router_server(state).await;
    let client = test_http_client();

    let pause_response = client
        .post(format!("{}/api/pause", server.base_url))
        .header("Origin", "https://evil.example")
        .send()
        .await
        .expect("request should complete");
    assert_eq!(pause_response.status(), StatusCode::FORBIDDEN);
    assert!(action_rx.try_recv().is_err());

    let ws_url = server.base_url.replacen("http://", "ws://", 1);
    let mut ws_request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(format!(
            "{ws_url}/api/dashboard"
        ))
        .expect("WS request should build");
    ws_request
        .headers_mut()
        .insert("Origin", HeaderValue::from_static("https://evil.example"));
    let ws_error = tokio_tungstenite::connect_async(ws_request)
        .await
        .expect_err("cross-site WS upgrade without API key must be rejected");
    assert!(matches!(
        ws_error,
        tokio_tungstenite::tungstenite::Error::Http(response)
            if response.status() == StatusCode::FORBIDDEN
    ));

    // Non-browser requests without Origin continue to work on loopback without a key,
    // and submission routes remain accessible from the bookmarklet origin.
    let cli_pause = client
        .post(format!("{}/api/pause", server.base_url))
        .send()
        .await
        .expect("non-browser pause should complete");
    assert_eq!(cli_pause.status(), StatusCode::OK);
    assert!(matches!(action_rx.try_recv(), Ok(UiAction::TogglePause)));

    let bookmarklet_submit = client
        .post(format!("{}/api/urls", server.base_url))
        .header("Origin", "https://example.com")
        .json(&serde_json::json!({ "text": "https://mega.nz/file/abc#key" }))
        .send()
        .await
        .expect("submission route should allow bookmarklet Origin");
    assert_eq!(bookmarklet_submit.status(), StatusCode::OK);
}

#[test]
fn infer_origin_rejects_untrusted_schemes_and_malformed_hosts() {
    let (state, _rx) = state_with_dashboard(
        Vec::new(),
        Vec::new(),
        Some("fallback.example:9723".into()),
        None,
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        HeaderValue::from_static("javascript:alert(1)//"),
    );
    headers.insert("x-forwarded-proto", HeaderValue::from_static("javascript"));
    assert_eq!(
        helpers::infer_origin(&headers, &state),
        "http://fallback.example:9723"
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-host",
        HeaderValue::from_static("evil.example%22;alert(1)//"),
    );
    headers.insert("host", HeaderValue::from_static("good.example:8080"));
    headers.insert("x-forwarded-proto", HeaderValue::from_static("data"));
    assert_eq!(
        helpers::infer_origin(&headers, &state),
        "http://good.example:8080"
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        "forwarded",
        HeaderValue::from_static(r#"proto=HTTPS;host="[::1]:9723""#),
    );
    assert_eq!(
        helpers::infer_origin(&headers, &state),
        "https://[::1]:9723"
    );
}
