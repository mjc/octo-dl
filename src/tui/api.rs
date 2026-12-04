//! HTTP API server for receiving URLs and serving the remote TUI stream.
//!
//! # Security Notice
//!
//! Requests are authenticated with the configured API key when one is set.
//! The health and bookmarklet pages remain public without disclosing secrets;
//! URL submission, dashboard streaming, and interactive control routes require
//! `X-API-Key` (or a Bearer token). Permissive CORS is scoped to `/api/urls`
//! and `/api/parse` so the bookmarklet can submit from a browser.
//!
//! The server accepts arbitrary HTML content and URL lists from clients. While request bodies
//! are limited to 10MB, this is not a substitute for authentication. For production deployments,
//! consider adding reverse proxy authentication (e.g., Tailscale, Caddy with auth middleware).

mod helpers;
mod selection;

#[cfg(test)]
mod tests;

use std::io;
use std::net::IpAddr;

use axum::Router;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use self::helpers::{infer_host, infer_origin, require_api_key, send_ui_action};
use self::selection::{ActionTarget, resolve_action_target};
use super::app::{SharedAppState, UiAction};
use super::bookmarklet;
use super::event::DownloadEventSender;
use crate::config::ApiKey;
pub const DEFAULT_API_PORT: u16 = 9723;
const API_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct ApiServerHandle {
    shutdown: CancellationToken,
    task: Option<JoinHandle<io::Result<()>>>,
}

impl ApiServerHandle {
    pub(crate) async fn shutdown(mut self) -> io::Result<()> {
        self.shutdown.cancel();

        let Some(task) = self.task.take() else {
            return Ok(());
        };
        let mut task = task;
        match timeout(API_SHUTDOWN_TIMEOUT, &mut task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(io::Error::other(format!(
                "API server task failed while shutting down: {error}"
            ))),
            Err(_) => {
                task.abort();
                let _ = task.await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "API server did not shut down before the deadline",
                ))
            }
        }
    }

    pub(crate) async fn wait(&mut self) -> io::Result<()> {
        let Some(task) = self.task.as_mut() else {
            return Ok(());
        };
        let result = task
            .await
            .map_err(|error| io::Error::other(format!("API server task failed: {error}")))?;
        self.task.take();
        result
    }
}

impl Drop for ApiServerHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(Clone)]
pub(super) struct ApiState {
    tx: DownloadEventSender,
    host: String,
    shared: Option<SharedAppState>,
    remote_tui_stream: bool,
    bookmarklet_host: Option<String>,
    api_key: Option<ApiKey>,
    shutdown: CancellationToken,
}

#[derive(Deserialize)]
struct UrlRequest {
    text: String,
}

#[derive(Deserialize)]
struct ParseRequest {
    page: String,
    fallback: String,
}

#[derive(Serialize)]
struct UrlResponse {
    added: Vec<String>,
    count: usize,
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    remote_tui_stream: bool,
}

#[derive(Deserialize)]
struct LoginRequest {
    email: String,
    password: String,
    #[serde(default)]
    mfa: String,
}

#[derive(Deserialize)]
struct TargetRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Clone, Copy, Debug)]
enum TargetAction {
    Delete,
    Retry,
    Reset,
    Reverify,
}

impl TargetAction {
    fn into_ui_action(self, target: ActionTarget) -> UiAction {
        match (self, target) {
            (Self::Delete, ActionTarget::Package(id)) => UiAction::DeletePackage(id),
            (Self::Delete, ActionTarget::File(id)) => UiAction::DeleteFile(id),
            (Self::Retry, ActionTarget::Package(id)) => UiAction::RetryPackage(id),
            (Self::Retry, ActionTarget::File(id)) => UiAction::RetryFile(id),
            (Self::Reset, ActionTarget::Package(id)) => UiAction::ResetPackage(id),
            (Self::Reset, ActionTarget::File(id)) => UiAction::ResetFile(id),
            (Self::Reverify, ActionTarget::Package(id)) => UiAction::ReverifyPackage(id),
            (Self::Reverify, ActionTarget::File(id)) => UiAction::ReverifyFile(id),
        }
    }
}

fn dispatch_target_action(
    state: &ApiState,
    request: &TargetRequest,
    action: TargetAction,
) -> axum::response::Response {
    match resolve_action_target(state, request.id.as_deref(), request.name.as_deref()) {
        Ok(target) => send_ui_action(state, action.into_ui_action(target)),
        Err(response) => *response,
    }
}

#[derive(Deserialize)]
struct ConfigUpdateRequest {
    chunks_per_file: Option<std::num::NonZeroUsize>,
    mega_chunks_per_request: Option<std::num::NonZeroUsize>,
    concurrent_files: Option<std::num::NonZeroUsize>,
    force_overwrite: Option<bool>,
    cleanup_on_error: Option<bool>,
}

// ---------------------------------------------------------------------------
// Existing endpoints
// ---------------------------------------------------------------------------

async fn api_health(State(state): State<ApiState>) -> impl IntoResponse {
    axum::Json(HealthResponse {
        status: "ok".to_string(),
        remote_tui_stream: state.remote_tui_stream,
    })
}

async fn api_post_urls(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<UrlRequest>,
) -> impl IntoResponse {
    let (urls, count, outcome) = helpers::extract_and_dispatch_urls(&state, &payload.text);
    if let Some(response) = outcome.error_response() {
        return response;
    }

    axum::Json(UrlResponse { added: urls, count }).into_response()
}

async fn api_parse_page(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<ParseRequest>,
) -> impl IntoResponse {
    let urls = helpers::extract_urls_from_parse_payload(&payload.page, &payload.fallback);
    let count = urls.len();
    if let Some(response) = helpers::dispatch_urls(&state, urls.clone()).error_response() {
        return response;
    }

    axum::Json(UrlResponse { added: urls, count }).into_response()
}

async fn bookmarklet_page(State(state): State<ApiState>, headers: HeaderMap) -> impl IntoResponse {
    let fallback_host = infer_host(&headers, &state);
    let fallback_origin = infer_origin(&headers, &state);

    Html(bookmarklet::bookmarklet_html(
        &fallback_origin,
        &fallback_host,
        state.api_key.is_some(),
    ))
    .into_response()
}

// ---------------------------------------------------------------------------
// Remote TUI stream
// ---------------------------------------------------------------------------

/// GET /api/dashboard — websocket stream of application state updates for attached TUI clients.
async fn api_dashboard_ws(
    State(state): State<ApiState>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    match (state.remote_tui_stream, state.shared.as_ref()) {
        (false, _) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "remote TUI stream not enabled",
        )
            .into_response(),
        (true, Some(shared)) => ws.on_upgrade({
            let rx = shared.state_rx.clone();
            let shutdown = state.shutdown.clone();
            move |socket| dashboard_socket(socket, rx, shutdown)
        }),
        (true, None) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "interactive state not enabled",
        )
            .into_response(),
    }
}

async fn dashboard_socket(
    mut socket: WebSocket,
    mut rx: tokio::sync::watch::Receiver<super::dashboard::SharedDashboardSnapshot>,
    shutdown: CancellationToken,
) {
    if send_dashboard_snapshot(&mut socket, &rx).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _ = timeout(Duration::from_millis(250), socket.send(WsMessage::Close(None))).await;
                break;
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    let _ = timeout(Duration::from_millis(250), socket.send(WsMessage::Close(None))).await;
                    break;
                }
                if send_dashboard_snapshot(&mut socket, &rx).await.is_err() {
                    break;
                }
            }
            message = socket.recv() => {
                match message {
                    Some(Ok(WsMessage::Ping(payload))) => {
                        if socket.send(WsMessage::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Close(frame))) => {
                        let _ = socket.send(WsMessage::Close(frame)).await;
                        break;
                    }
                    Some(Ok(WsMessage::Pong(_) | WsMessage::Text(_) | WsMessage::Binary(_))) => {}
                    Some(Err(_)) | None => break,
                }
            }
        }
    }
}

async fn send_dashboard_snapshot(
    socket: &mut WebSocket,
    rx: &tokio::sync::watch::Receiver<super::dashboard::SharedDashboardSnapshot>,
) -> Result<(), axum::Error> {
    let snapshot = rx.borrow().binary.clone();
    socket.send(WsMessage::Binary(snapshot)).await
}

/// POST /api/login — submit login credentials to the shared runtime.
async fn api_login(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<LoginRequest>,
) -> impl IntoResponse {
    send_ui_action(
        &state,
        UiAction::Login {
            email: payload.email,
            password: payload.password,
            mfa: payload.mfa,
        },
    )
}

/// POST /api/pause — toggle pause state.
async fn api_pause(State(state): State<ApiState>) -> impl IntoResponse {
    send_ui_action(&state, UiAction::TogglePause)
}

/// POST /api/delete — delete a file by name.
async fn api_delete(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<TargetRequest>,
) -> impl IntoResponse {
    dispatch_target_action(&state, &payload, TargetAction::Delete)
}

/// POST /api/retry — retry a failed file.
async fn api_retry(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<TargetRequest>,
) -> impl IntoResponse {
    dispatch_target_action(&state, &payload, TargetAction::Retry)
}

/// POST /api/reset — explicitly reset a file or package for a fresh download.
async fn api_reset(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<TargetRequest>,
) -> impl IntoResponse {
    dispatch_target_action(&state, &payload, TargetAction::Reset)
}

/// POST /api/reverify — explicitly verify a file or package without resetting it.
async fn api_reverify(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<TargetRequest>,
) -> impl IntoResponse {
    dispatch_target_action(&state, &payload, TargetAction::Reverify)
}

/// POST /api/config — update download configuration.
async fn api_config(
    State(state): State<ApiState>,
    axum::Json(payload): axum::Json<ConfigUpdateRequest>,
) -> impl IntoResponse {
    send_ui_action(
        &state,
        UiAction::UpdateConfig {
            chunks_per_file: payload.chunks_per_file,
            mega_chunks_per_request: payload.mega_chunks_per_request,
            concurrent_files: payload.concurrent_files,
            force_overwrite: payload.force_overwrite,
            cleanup_on_error: payload.cleanup_on_error,
        },
    )
}

async fn require_api_key_middleware(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(response) = require_api_key(&state, request.headers()) {
        return response;
    }
    next.run(request).await
}

async fn require_protected_access_middleware(
    State(state): State<ApiState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(response) = require_api_key(&state, request.headers()) {
        return response;
    }
    if state.api_key.is_none() && request.headers().contains_key(axum::http::header::ORIGIN) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "error": "cross-origin requests are not allowed without an API key"
            })),
        )
            .into_response();
    }
    next.run(request).await
}

// ---------------------------------------------------------------------------
// Server setup
// ---------------------------------------------------------------------------

fn api_router(state: ApiState) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);
    let auth_layer =
        axum::middleware::from_fn_with_state(state.clone(), require_api_key_middleware);

    let public_routes = Router::new()
        .route("/bookmarklet", get(bookmarklet_page))
        .route("/api/health", get(api_health));

    let submission_routes = Router::new()
        .route("/api/urls", post(api_post_urls))
        .route("/api/parse", post(api_parse_page))
        .layer(auth_layer)
        .layer(cors);

    let mut protected_routes = Router::new();

    // Interactive mutation routes are exposed whenever the API is connected to app state.
    if state.shared.is_some() {
        protected_routes = protected_routes
            .route("/api/login", post(api_login))
            .route("/api/pause", post(api_pause))
            .route("/api/delete", post(api_delete))
            .route("/api/retry", post(api_retry))
            .route("/api/reset", post(api_reset))
            .route("/api/reverify", post(api_reverify))
            .route("/api/config", post(api_config));
    }

    if state.remote_tui_stream {
        protected_routes = protected_routes.route("/api/dashboard", get(api_dashboard_ws));
    }

    let protected_auth_layer =
        axum::middleware::from_fn_with_state(state.clone(), require_protected_access_middleware);

    public_routes
        .merge(submission_routes)
        .merge(protected_routes.layer(protected_auth_layer))
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024)) // 10MB limit
        .with_state(state)
}

/// Binds and starts the HTTP API server.
///
/// Binding is completed before this function returns, so callers can report
/// address-in-use and other startup failures before entering their main loop.
pub(super) async fn start_api_server(
    tx: DownloadEventSender,
    host: &str,
    port: u16,
    bookmarklet_host: Option<&str>,
    shared: Option<SharedAppState>,
    remote_tui_stream: bool,
    api_key: Option<ApiKey>,
) -> io::Result<ApiServerHandle> {
    if api_host_requires_api_key(host) && api_key.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an API key is required when binding the API outside loopback",
        ));
    }
    let shutdown = CancellationToken::new();
    let state = ApiState {
        tx,
        host: host.to_string(),
        shared,
        remote_tui_stream,
        bookmarklet_host: bookmarklet_host.map(str::to_string),
        api_key,
        shutdown: shutdown.clone(),
    };

    let listener = tokio::net::TcpListener::bind((host, port)).await?;
    let server_shutdown = shutdown.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, api_router(state))
            .with_graceful_shutdown(server_shutdown.cancelled_owned())
            .await
    });

    Ok(ApiServerHandle {
        shutdown,
        task: Some(task),
    })
}

pub(super) fn api_host_requires_api_key(host: &str) -> bool {
    !host.eq_ignore_ascii_case("localhost")
        && host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .map_or(true, |ip| !ip.is_loopback())
}

/// Runs the HTTP API server until it is externally terminated.
///
/// # Errors
///
/// Returns an error if the server cannot bind or if the server task fails.
#[cfg(test)]
pub async fn run_api_server(
    tx: DownloadEventSender,
    host: &str,
    port: u16,
    bookmarklet_host: Option<&str>,
    shared: Option<SharedAppState>,
    remote_tui_stream: bool,
    api_key: Option<ApiKey>,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    start_api_server(
        tx,
        host,
        port,
        bookmarklet_host,
        shared,
        remote_tui_stream,
        api_key,
    )
    .await?
    .wait()
    .await?;
    Ok(())
}
