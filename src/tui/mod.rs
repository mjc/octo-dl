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
#[allow(clippy::future_not_send, clippy::too_many_lines, clippy::unused_async)]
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
    if !api_enabled {
        app.api_port = 0;
    }
    let app::SharedStateChannels {
        mut action_rx,
        state_tx,
        shared_state,
    } = app
        .shared_state_channels(api_enabled, DashboardUiMode::Tui)
        .map_err(io::Error::other)?;

    // Start the API server (if enabled)
    let api_server = if let Some(listen) = tui_listen {
        let host = remote::socket_host(listen);
        app.api_port = listen.port();
        Some(
            app.start_api_server(
                host.clone(),
                listen.port(),
                Some(host.clone()),
                shared_state,
                true,
            )
            .await?,
        )
    } else {
        match api_host {
            ApiHostMode::Disabled => None,
            ApiHostMode::Configured => Some(
                app.start_api_server(
                    api_bind_host.clone(),
                    api_port,
                    Some(api_bind_host),
                    shared_state,
                    false,
                )
                .await?,
            ),
            ApiHostMode::Explicit(host) => Some(
                app.start_api_server(host.clone(), api_port, Some(host), shared_state, false)
                    .await?,
            ),
        }
    };

    app.prepare_interactive_startup();

    run_with_api_server(
        api_server,
        terminal::run_interactive_tui(
            &mut app,
            &mut download_rx,
            &mut action_rx,
            &state_tx,
            api_enabled,
        ),
    )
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
#[allow(clippy::future_not_send)]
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

    // Start the API server (with optional remote TUI publishing)
    let api_server = if let Some(listen) = tui_listen {
        let host = remote::socket_host(listen);
        app.api_port = listen.port();
        log::info!(
            "Starting API server with remote TUI stream on {host}:{}",
            listen.port()
        );
        Some(
            app.start_api_server(
                host.clone(),
                listen.port(),
                Some(host.clone()),
                shared_state,
                true,
            )
            .await?,
        )
    } else {
        let host = match explicit_api_host {
            ApiHostMode::Disabled | ApiHostMode::Configured => api_host,
            ApiHostMode::Explicit(host) => host,
        };
        log::info!("Starting API server on {host}:{api_port}");
        Some(
            app.start_api_server(host.clone(), api_port, Some(host), shared_state, false)
                .await?,
        )
    };

    log::info!("Entering headless event loop");
    run_with_api_server(api_server, async {
        app.run_headless_until_shutdown(
            &mut download_rx,
            &mut action_rx,
            Some(&state_tx),
            terminal::wait_for_shutdown_signal(),
        )
        .await;

        app.sync_session_for_shutdown();
        log::info!("Shutdown complete");
        Ok(())
    })
    .await
}

/// Attach an interactive terminal UI to a running service.
///
/// # Errors
///
/// Returns an error if terminal setup or remote communication fails.
#[allow(clippy::future_not_send)]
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
    if let Some(key) = std::env::var_os("OCTO_API_KEY").and_then(|value| {
        let value = value.to_string_lossy().trim().to_string();
        (!value.is_empty()).then_some(value)
    }) {
        return ApiKey::new(key)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error));
    }

    if let Some(path) = std::env::var_os("OCTO_API_KEY_FILE") {
        let key = std::fs::read_to_string(&path)?.trim().to_string();
        return (!key.is_empty())
            .then(|| ApiKey::new(key))
            .transpose()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error));
    }

    let path = config_path.map(PathBuf::from).or_else(|| {
        let path = PathBuf::from("config.toml");
        path.exists().then_some(path)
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
