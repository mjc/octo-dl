//! octo-tui - Interactive TUI for downloading MEGA files.

mod api;
mod app;
mod bookmarklet;
mod dashboard;
mod download;
mod draw;
mod event;
mod input;
mod package_name;
mod package_stats;
mod remote;
mod terminal;
mod terminal_support;
mod visible;
mod watch;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use self::api::ApiServerHandle;
use self::api::DEFAULT_API_PORT;
use self::app::App;
use self::dashboard::DashboardUiMode;
use self::event::DownloadEventSender;
pub use self::remote::AttachConfig;
use crate::config::ApiKey;

async fn run_with_api_server<F>(server: Option<ApiServerHandle>, run: F) -> io::Result<()>
where
    F: Future<Output = io::Result<()>>,
{
    let Some(mut server_handle) = server else {
        return run.await;
    };

    tokio::pin!(run);
    tokio::select! {
        result = &mut run => {
            let shutdown = server_handle.shutdown().await;
            match (result, shutdown) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
                (Err(run_error), Err(shutdown_error)) => Err(io::Error::other(format!(
                    "{run_error}; API server shutdown failed: {shutdown_error}"
                ))),
            }
        }
        server_result = server_handle.wait() => {
            match server_result {
                Ok(()) => Err(io::Error::other("API server stopped unexpectedly")),
                Err(error) => Err(error),
            }
        }
    }
}

use crate::ServiceConfig;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Selects whether the HTTP API is disabled, uses configured binding, or binds to an explicit host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiHostMode {
    Disabled,
    Configured,
    Explicit(String),
}

impl ApiHostMode {
    #[must_use]
    pub fn interactive(host: Option<String>) -> Self {
        host.map_or(Self::Disabled, Self::Explicit)
    }

    #[must_use]
    pub fn headless(host: Option<String>) -> Self {
        host.map_or(Self::Configured, Self::Explicit)
    }
}

struct ApiBindTarget {
    host: String,
    port: u16,
    remote_tui_stream: bool,
}

fn resolve_api_bind_target(
    api_host: ApiHostMode,
    configured_host: String,
    configured_port: u16,
    tui_listen: Option<SocketAddr>,
    start_when_disabled: bool,
) -> Option<ApiBindTarget> {
    if let Some(listen) = tui_listen {
        return Some(ApiBindTarget {
            host: remote::socket_host(listen),
            port: listen.port(),
            remote_tui_stream: true,
        });
    }
    let host = match api_host {
        ApiHostMode::Disabled if !start_when_disabled => return None,
        ApiHostMode::Disabled | ApiHostMode::Configured => configured_host,
        ApiHostMode::Explicit(host) => host,
    };
    Some(ApiBindTarget {
        host,
        port: configured_port,
        remote_tui_stream: false,
    })
}

async fn start_configured_api_server(
    app: &mut App,
    bind_target: Option<ApiBindTarget>,
    shared_state: Option<app::SharedAppState>,
    log_startup: bool,
) -> io::Result<Option<ApiServerHandle>> {
    let Some(target) = bind_target else {
        app.set_active_api_port(None);
        return Ok(None);
    };
    let active_port = if target.remote_tui_stream {
        Some(target.port)
    } else {
        (target.port != 0).then_some(target.port)
    };
    app.set_active_api_port(active_port);
    let Some(shared_state) = shared_state else {
        return Ok(None);
    };

    if log_startup {
        if target.remote_tui_stream {
            log::info!(
                "Starting API server with remote TUI stream on {}:{}",
                target.host,
                target.port
            );
        } else {
            log::info!("Starting API server on {}:{}", target.host, target.port);
        }
    }
    app.start_api_server(
        &target.host,
        target.port,
        Some(target.host.as_str()),
        shared_state,
        target.remote_tui_stream,
    )
    .await
    .map(Some)
}

/// Run the interactive terminal TUI.
///
/// The API is started when `api_host` is configured or explicit, or when
/// `tui_listen` publishes the remote TUI stream.
/// When `tui_listen` is set the remote TUI stream is published alongside the API.
/// When `config_path` is provided, credentials and download settings are
/// loaded from the config file.
///
/// # Errors
/// Returns an error if terminal setup fails or TUI operations encounter I/O errors.
pub async fn run(
    api_host: ApiHostMode,
    config_path: Option<&Path>,
    tui_listen: Option<SocketAddr>,
) -> io::Result<()> {
    let (download_tx, mut download_rx) = DownloadEventSender::channel();

    let (mut app, api_bind_host, api_port) =
        App::new_with_optional_service_config(download_tx, true, config_path, DEFAULT_API_PORT)?;

    let bind_target = resolve_api_bind_target(api_host, api_bind_host, api_port, tui_listen, false);
    let api_enabled = bind_target.is_some();
    let watch_enabled = app.watch_config.dir.is_some();
    let app::SharedStateChannels {
        mut action_rx,
        state_tx,
        shared_state,
    } = app
        .shared_state_channels(api_enabled || watch_enabled, DashboardUiMode::Tui)
        .map_err(io::Error::other)?;

    let watch_handle = shared_state
        .as_ref()
        .map(|shared| watch::start_watch_folder(&app.watch_config, shared.action_tx.clone()))
        .transpose()?
        .flatten();
    let api_server =
        start_configured_api_server(&mut app, bind_target, shared_state, false).await?;

    app.prepare_interactive_startup();

    let result = run_with_api_server(api_server, async move {
        let result = terminal::run_interactive_tui(
            &mut app,
            &mut download_rx,
            &mut action_rx,
            &state_tx,
            api_enabled,
        )
        .await;
        drop(state_tx);
        result
    })
    .await;
    if let Some(handle) = watch_handle {
        handle.shutdown().await;
    }
    result
}

/// Run the API server in headless mode (no TUI, no CLI).
///
/// Loads configuration from `config_path`, encrypts plaintext credentials
/// in-place, starts the API server, auto-logs in, and runs an event loop
/// that processes download events until SIGTERM/SIGINT.
///
/// # Errors
/// Returns an error if configuration loading fails, server startup fails, or I/O operations fail.
///
pub async fn run_api_only(
    explicit_api_host: ApiHostMode,
    config_path: Option<&Path>,
    tui_listen: Option<SocketAddr>,
) -> io::Result<()> {
    let (download_tx, mut download_rx) = DownloadEventSender::channel();
    let (mut app, api_host, api_port) =
        App::new_with_optional_service_config(download_tx, true, config_path, DEFAULT_API_PORT)?;
    app.prepare_headless_startup()?;
    let bind_target =
        resolve_api_bind_target(explicit_api_host, api_host, api_port, tui_listen, true);
    let app::SharedStateChannels {
        mut action_rx,
        state_tx,
        shared_state,
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .map_err(io::Error::other)?;

    let watch_handle = shared_state
        .as_ref()
        .map(|shared| watch::start_watch_folder(&app.watch_config, shared.action_tx.clone()))
        .transpose()?
        .flatten();
    let api_server = start_configured_api_server(&mut app, bind_target, shared_state, true).await?;

    log::info!("Entering headless event loop");
    let result = run_with_api_server(api_server, async {
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            Some(&state_tx),
            terminal::wait_for_shutdown_signal(),
        )
        .await;
        drop(state_tx);
        Ok(())
    })
    .await;
    if let Some(handle) = watch_handle {
        handle.shutdown().await;
    }
    app.sync_session_for_shutdown_async().await;
    log::info!("Shutdown complete");
    result
}

/// Attach an interactive terminal UI to a running service.
///
/// # Errors
///
/// Returns an error if terminal setup or remote communication fails.
pub async fn run_attach(addr: SocketAddr, config: AttachConfig) -> io::Result<()> {
    remote::run_attached_dashboard(addr, config).await
}

/// Resolve the credentials used by an attached TUI without creating or
/// modifying the service configuration.
///
/// # Errors
///
/// Returns an error when a configured credential source cannot be read or
/// contains an invalid API key.
pub fn attach_api_key(config_path: Option<&Path>) -> io::Result<Option<ApiKey>> {
    attach_api_key_from_env(
        config_path,
        std::env::var_os("OCTO_API_KEY").as_deref(),
        std::env::var_os("OCTO_API_KEY_FILE").as_deref(),
    )
}

fn attach_api_key_from_env(
    config_path: Option<&Path>,
    env_key: Option<&std::ffi::OsStr>,
    env_key_file: Option<&std::ffi::OsStr>,
) -> io::Result<Option<ApiKey>> {
    if let Some(key) = env_key.and_then(|value| {
        let value = value.to_string_lossy().trim().to_string();
        (!value.is_empty()).then_some(value)
    }) {
        return ApiKey::new(key)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error));
    }

    if let Some(path) = env_key_file.filter(|value| !value.to_string_lossy().trim().is_empty()) {
        let key = std::fs::read_to_string(path)?.trim().to_string();
        return (!key.is_empty())
            .then(|| ApiKey::new(key))
            .transpose()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error));
    }

    let path = config_path.map(PathBuf::from).or_else(|| {
        let local = PathBuf::from(crate::config::CONFIG_FILE_NAME);
        if local.exists() {
            return Some(local);
        }
        let state = crate::config::state_config_path();
        state.exists().then_some(state)
    });
    path.map_or(Ok(None), |path| {
        ServiceConfig::load(&path).map(|config| config.api.api_key)
    })
}

#[cfg(test)]
mod tests;
