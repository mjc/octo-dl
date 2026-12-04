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
mod session;
mod terminal;
mod terminal_support;
mod visible;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use self::api::ApiServerHandle;
use self::api::DEFAULT_API_PORT;
use self::app::App;
pub use self::dashboard::{DashboardUiMode, DownloadDashboardState};
use self::event::DownloadEventSender;
pub use self::remote::AttachConfig;
use crate::config::ApiKey;

async fn run_with_api_server<F>(mut server: Option<ApiServerHandle>, run: F) -> io::Result<()>
where
    F: Future<Output = io::Result<()>>,
{
    let Some(mut server_handle) = server.take() else {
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

struct ApiServerStartup {
    api_host: ApiHostMode,
    configured_host: String,
    configured_port: u16,
    tui_listen: Option<SocketAddr>,
    shared_state: Option<app::SharedAppState>,
    start_when_disabled: bool,
    log_startup: bool,
}

async fn start_configured_api_server(
    app: &mut App,
    startup: ApiServerStartup,
) -> io::Result<Option<ApiServerHandle>> {
    let (host, port, bookmarklet_host, remote_tui_stream) = if let Some(listen) = startup.tui_listen
    {
        let host = remote::socket_host(listen);
        app.set_active_api_port(Some(listen.port()));
        (host.clone(), listen.port(), Some(host), true)
    } else {
        let host = match startup.api_host {
            ApiHostMode::Disabled if !startup.start_when_disabled => {
                app.set_active_api_port(None);
                return Ok(None);
            }
            ApiHostMode::Disabled | ApiHostMode::Configured => startup.configured_host,
            ApiHostMode::Explicit(host) => host,
        };
        app.set_active_api_port((startup.configured_port != 0).then_some(startup.configured_port));
        (host.clone(), startup.configured_port, Some(host), false)
    };

    if startup.log_startup {
        if remote_tui_stream {
            log::info!("Starting API server with remote TUI stream on {host}:{port}");
        } else {
            log::info!("Starting API server on {host}:{port}");
        }
    }
    app.start_api_server(
        host,
        port,
        bookmarklet_host,
        startup.shared_state,
        remote_tui_stream,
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

    let api_enabled = match api_host {
        ApiHostMode::Disabled => tui_listen.is_some(),
        ApiHostMode::Configured | ApiHostMode::Explicit(_) => true,
    };
    let app::SharedStateChannels {
        mut action_rx,
        state_tx,
        shared_state,
    } = app
        .shared_state_channels(api_enabled, DashboardUiMode::Tui)
        .map_err(io::Error::other)?;

    let api_server = start_configured_api_server(
        &mut app,
        ApiServerStartup {
            api_host,
            configured_host: api_bind_host,
            configured_port: api_port,
            tui_listen,
            shared_state,
            start_when_disabled: false,
            log_startup: false,
        },
    )
    .await?;

    app.prepare_interactive_startup();

    run_with_api_server(api_server, async move {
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
    .await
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
    let app::SharedStateChannels {
        mut action_rx,
        state_tx,
        shared_state,
    } = app
        .shared_state_channels(true, DashboardUiMode::Headless)
        .map_err(io::Error::other)?;

    let api_server = start_configured_api_server(
        &mut app,
        ApiServerStartup {
            api_host: explicit_api_host,
            configured_host: api_host,
            configured_port: api_port,
            tui_listen,
            shared_state,
            start_when_disabled: true,
            log_startup: true,
        },
    )
    .await?;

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
        let local = PathBuf::from("config.toml");
        if local.exists() {
            return Some(local);
        }
        let state = crate::core::SessionSnapshot::app_state_dir().join("config.toml");
        state.exists().then_some(state)
    });
    path.map_or(Ok(None), |path| {
        ServiceConfig::load(&path).map(|config| config.api.api_key)
    })
}

/// # Errors
///
/// Returns an error when the value is not a loopback socket address.
pub fn parse_loopback_addr(value: &str) -> Result<SocketAddr, String> {
    remote::parse_loopback_addr(value)
}

#[cfg(test)]
mod tests;
