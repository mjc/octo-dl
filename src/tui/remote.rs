use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::task::JoinHandle;
use tokio::time::timeout;
#[cfg(test)]
use tokio_tungstenite::tungstenite::http::HeaderMap;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderValue, Request},
    },
};

use super::dashboard::{
    AttachedConfirmation, AttachedConfirmationKind, AttachedDashboard, AttachedMode,
    DashboardChrome, DashboardUiMode, DownloadDashboardState,
};
use super::draw::draw_dashboard;
use super::terminal::wait_for_shutdown_signal;
use super::terminal_support::{
    TerminalGuard, TerminalInputError, TerminalPanicHookGuard, finish_terminal_lifecycle,
    terminal_input_channel,
};
use tokio_util::sync::CancellationToken;

use crate::config::ApiKey;

const DASHBOARD_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const DASHBOARD_READER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);
const REMOTE_ACTION_TIMEOUT: Duration = Duration::from_secs(10);
const ATTACHED_STATUS_TTL: Duration = Duration::from_secs(4);

enum DashboardReaderMessage {
    Status(String),
    Fatal {
        kind: io::ErrorKind,
        message: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachConfig {
    pub api_key: Option<ApiKey>,
}

impl AttachConfig {
    #[must_use]
    pub const fn from_api_key(api_key: Option<ApiKey>) -> Self {
        Self { api_key }
    }
}

#[must_use]
pub fn socket_host(addr: SocketAddr) -> String {
    addr.ip().to_string()
}

pub async fn run_attached_dashboard(addr: SocketAddr, config: AttachConfig) -> io::Result<()> {
    let panic_hook_guard = TerminalPanicHookGuard::install();
    let guard = TerminalGuard::new()?;
    let result = run_attached_dashboard_loop(addr, config).await;
    drop(panic_hook_guard);
    finish_terminal_lifecycle(result, guard)
}

async fn run_attached_dashboard_loop(addr: SocketAddr, config: AttachConfig) -> io::Result<()> {
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = AttachedDashboard {
        status: super::app::StatusBanner::Persistent(format!("Connecting to {addr}")),
        ..AttachedDashboard::default()
    };
    let mut input = terminal_input_channel()?;
    let attach_api_key = config.api_key.clone();
    let mut dashboard_reader = spawn_dashboard_reader(addr, config);
    let mut remote_actions =
        RemoteActionTarget::new(addr, attach_api_key, dashboard_reader.status_tx.clone());
    let loop_result = async {
        let mut dashboard_error = None;
        let shutdown = wait_for_shutdown_signal();
        tokio::pin!(shutdown);
        draw_attached_dashboard(&mut terminal, &mut app, addr)?;

        loop {
            let status_expiry = app.status.alert_deadline();
            tokio::select! {
                () = &mut shutdown => app.should_quit = true,
                () = async {
                    if let Some(deadline) = status_expiry {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    }
                }, if status_expiry.is_some() => {
                    clear_expired_attached_status(&mut app, std::time::Instant::now());
                }
                input_result = input.recv_result() => {
                    if let Err(error) = handle_attached_input_result(
                        &mut app,
                        input_result,
                        &mut remote_actions,
                    ) {
                        dashboard_error = Some(error);
                    }
                }
                state = dashboard_reader.state_slot.recv() => {
                    if let Some(state) = state {
                        app.replace_state(*state);
                    } else {
                        dashboard_error = Some(fail_attached_reader_eof(&mut app));
                    }
                }
                message = dashboard_reader.receiver.recv() => match message {
                    Some(DashboardReaderMessage::Fatal { kind, message }) => {
                        let error = io::Error::new(kind, message);
                        app.status = super::app::StatusBanner::Persistent(error.to_string());
                        dashboard_error = Some(error);
                        app.should_quit = true;
                    }
                    Some(message) => handle_dashboard_reader_message(&mut app, message),
                    None => {
                        dashboard_error = Some(fail_attached_reader_eof(&mut app));
                    }
                },
            }

            if app.should_quit {
                break;
            }

            draw_attached_dashboard(&mut terminal, &mut app, addr)?;
        }

        drop(input);
        terminal.show_cursor()?;
        dashboard_error.map_or(Ok(()), Err)
    }
    .await;

    remote_actions.shutdown().await;
    let reader_result = dashboard_reader.shutdown().await;
    match (loop_result, reader_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(loop_error), Err(reader_error)) => Err(io::Error::other(format!(
            "{loop_error}; dashboard reader cleanup failed: {reader_error}"
        ))),
    }
}

fn fail_attached_reader_eof(app: &mut AttachedDashboard) -> io::Error {
    let error = io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "dashboard reader stopped unexpectedly",
    );
    app.status = super::app::StatusBanner::Persistent(error.to_string());
    app.should_quit = true;
    error
}

fn draw_attached_dashboard(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AttachedDashboard,
    addr: SocketAddr,
) -> io::Result<()> {
    terminal
        .draw(|frame| {
            app.terminal_area = frame.area();
            if let Some(state) = &app.state {
                let alert = app.status.clear_expired_alert_at(std::time::Instant::now());
                let chrome = match &app.mode {
                    AttachedMode::AddingUrls(input) => DashboardChrome {
                        url_input: input.value(),
                        url_input_cursor: input.cursor(),
                        url_input_active: true,
                        status_override: alert,
                    },
                    AttachedMode::Browsing | AttachedMode::Confirming(_) => DashboardChrome {
                        status_override: alert,
                        ..DashboardChrome::read_only()
                    },
                };
                draw_dashboard(frame, state, &chrome, &mut app.list_state);
                if let AttachedMode::Confirming(confirmation) = &app.mode {
                    draw_attached_confirmation(frame, confirmation);
                }
            } else {
                let state = DownloadDashboardState::empty(
                    DashboardUiMode::Attached,
                    false,
                    "Connecting...",
                    Some(addr.port()),
                );
                let chrome = DashboardChrome {
                    status_override: Some(app.status.as_str()),
                    ..DashboardChrome::read_only()
                };
                draw_dashboard(frame, &state, &chrome, &mut app.list_state);
            }
        })
        .map(|_| ())
}

fn draw_attached_confirmation(frame: &mut ratatui::Frame, confirmation: &AttachedConfirmation) {
    let label = match confirmation.kind {
        AttachedConfirmationKind::Delete => "Delete",
        AttachedConfirmationKind::Reset => "Reset",
    };
    let target = confirmation.target_label.as_str();
    super::draw::draw_confirm_dialog(frame, format!("{label} {target}?"));
}

/// Coalescing latest-state slot that moves each `Box<DownloadDashboardState>`
/// into the UI loop without cloning the full dashboard snapshot per frame.
struct LatestStateSlot {
    latest: Mutex<Option<Box<DownloadDashboardState>>>,
    reader_closed: AtomicBool,
    writer_closed: AtomicBool,
    notify: tokio::sync::Notify,
}

impl LatestStateSlot {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            reader_closed: AtomicBool::new(false),
            writer_closed: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn is_reader_closed(&self) -> bool {
        self.reader_closed.load(Ordering::Acquire)
    }

    fn send_replace(&self, state: Box<DownloadDashboardState>) {
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
        self.notify.notify_one();
    }

    fn close_writer(&self) {
        self.writer_closed.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    async fn recv(&self) -> Option<Box<DownloadDashboardState>> {
        loop {
            let notified = self.notify.notified();
            let latest = self
                .latest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(state) = latest {
                return Some(state);
            }
            if self.writer_closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

struct DashboardReader {
    state_slot: Arc<LatestStateSlot>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<DashboardReaderMessage>,
    status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for DashboardReader {
    fn drop(&mut self) {
        self.state_slot.reader_closed.store(true, Ordering::Release);
    }
}

impl DashboardReader {
    async fn shutdown(mut self) -> io::Result<()> {
        self.state_slot.reader_closed.store(true, Ordering::Release);
        self.cancel.cancel();
        match timeout(DASHBOARD_READER_SHUTDOWN_TIMEOUT, &mut self.task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(io::Error::other(format!(
                "dashboard reader task failed: {error}"
            ))),
            Err(_) => {
                self.task.abort();
                let _ = (&mut self.task).await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "dashboard reader did not shut down before the deadline",
                ))
            }
        }
    }
}

fn spawn_dashboard_reader(addr: SocketAddr, config: AttachConfig) -> DashboardReader {
    let state_slot = Arc::new(LatestStateSlot::new());
    let writer_slot = Arc::clone(&state_slot);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let status_tx = tx.clone();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        let ws_url = format!("ws://{addr}/api/dashboard");
        while !task_cancel.is_cancelled() {
            if tx
                .send(DashboardReaderMessage::Status(format!(
                    "Connecting to {addr}"
                )))
                .is_err()
            {
                break;
            }
            match dashboard_reader_session(&ws_url, &config, &writer_slot, &tx, &task_cancel).await
            {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    let _ = tx.send(DashboardReaderMessage::Fatal {
                        kind: error.kind(),
                        message: error.to_string(),
                    });
                    break;
                }
                Err(error) => {
                    if tx
                        .send(DashboardReaderMessage::Status(format!(
                            "Disconnected from {addr}: {error}; reconnecting in 1s"
                        )))
                        .is_err()
                    {
                        break;
                    }
                }
            }
            tokio::select! {
                () = task_cancel.cancelled() => break,
                () = tokio::time::sleep(DASHBOARD_RECONNECT_DELAY) => {}
            }
        }
        writer_slot.close_writer();
    });
    DashboardReader {
        state_slot,
        receiver: rx,
        status_tx,
        cancel,
        task,
    }
}

async fn dashboard_reader_session(
    ws_url: &str,
    config: &AttachConfig,
    state_slot: &LatestStateSlot,
    tx: &tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let request = dashboard_request(ws_url, config)?;
    let (mut socket, _) = tokio::select! {
        () = cancel.cancelled() => return Ok(()),
        result = connect_async(request) => result
            .map_err(|error| dashboard_connection_error(error, config.api_key.is_some()))?,
    };
    let _ = tx.send(DashboardReaderMessage::Status("Connected".to_string()));

    loop {
        let Some(message) = (tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            message = socket.next() => message,
        }) else {
            break;
        };
        let message = message.map_err(io::Error::other)?;
        let Some(mut state) = dashboard_state_from_message(message)? else {
            continue;
        };
        state.ui_mode = DashboardUiMode::Attached;
        if state_slot.is_reader_closed() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "dashboard receiver closed",
            ));
        }
        state_slot.send_replace(Box::new(state));
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "dashboard websocket closed",
    ))
}

struct RemoteActionTarget {
    addr: SocketAddr,
    api_key: Option<ApiKey>,
    status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    http_client: Option<reqwest::Client>,
    in_flight: tokio::task::JoinSet<()>,
}

impl RemoteActionTarget {
    fn new(
        addr: SocketAddr,
        api_key: Option<ApiKey>,
        status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    ) -> Self {
        Self {
            addr,
            api_key,
            status_tx,
            http_client: None,
            in_flight: tokio::task::JoinSet::new(),
        }
    }

    async fn shutdown(&mut self) {
        self.in_flight.shutdown().await;
    }

    fn http_client(&mut self) -> Result<reqwest::Client, String> {
        if let Some(client) = self.http_client.as_ref() {
            return Ok(client.clone());
        }
        let client = mega::http_client_builder()
            .and_then(|builder| Ok(builder.build()?))
            .map_err(|error| error.to_string())?;
        self.http_client = Some(client.clone());
        Ok(client)
    }

    fn spawn_post<F, Fut>(
        &mut self,
        endpoint: &str,
        body: Option<serde_json::Value>,
        pending_status: Option<String>,
        failure_prefix: std::borrow::Cow<'static, str>,
        on_success: F,
        app: &mut AttachedDashboard,
    ) where
        F: FnOnce(reqwest::Response) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = String> + Send + 'static,
    {
        if attached_read_only(app) {
            set_attached_status(app, "Connected dashboard is read-only".to_string());
            return;
        }
        while self.in_flight.try_join_next().is_some() {}
        let client = match self.http_client() {
            Ok(client) => client,
            Err(error) => {
                set_attached_status(app, format!("{failure_prefix}: {error}"));
                return;
            }
        };
        if let Some(status) = pending_status {
            set_attached_status(app, status);
        }
        let url = format!("http://{}/api/{endpoint}", self.addr);
        let api_key = self.api_key.clone();
        let status_tx = self.status_tx.clone();
        self.in_flight.spawn(async move {
            let request = api_key.as_ref().map_or_else(
                || client.post(&url),
                |key| client.post(&url).header("x-api-key", key.expose_secret()),
            );
            let future = match body {
                Some(payload) => request.json(&payload).send(),
                None => request.send(),
            };
            let status = match timeout(REMOTE_ACTION_TIMEOUT, future).await {
                Ok(Ok(response)) if response.status().is_success() => on_success(response).await,
                Ok(Ok(response)) => format!("{failure_prefix}: HTTP {}", response.status()),
                Ok(Err(error)) => {
                    log::error!("remote TUI request failed: {error}");
                    format!("{failure_prefix}: {error}")
                }
                Err(_) => format!("{failure_prefix}: request timed out"),
            };
            let _ = status_tx.send(DashboardReaderMessage::Status(status));
        });
    }
}

fn handle_attached_input_result(
    app: &mut AttachedDashboard,
    result: Result<Event, TerminalInputError>,
    remote_actions: &mut RemoteActionTarget,
) -> io::Result<()> {
    match result {
        Ok(event) => {
            handle_attached_input(app, &event, remote_actions);
            Ok(())
        }
        Err(error) => {
            let error = error.into_io_error();
            app.status = super::app::StatusBanner::Persistent(format!(
                "Attached dashboard input failed: {error}"
            ));
            app.should_quit = true;
            Err(error)
        }
    }
}

fn dashboard_request(ws_url: &str, config: &AttachConfig) -> io::Result<Request<()>> {
    let mut request = ws_url.into_client_request().map_err(io::Error::other)?;
    if let Some(api_key) = config.api_key.as_ref() {
        let header = HeaderValue::from_str(api_key.expose_secret()).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid API key for dashboard attach: {error}"),
            )
        })?;
        request.headers_mut().insert("x-api-key", header);
    }
    Ok(request)
}

fn dashboard_connection_error(error: WebSocketError, api_key_supplied: bool) -> io::Error {
    if let WebSocketError::Http(response) = &error
        && (response.status().as_u16() == 401 || response.status().as_u16() == 403)
    {
        let message = if api_key_supplied {
            "dashboard authentication failed: the supplied API key was rejected"
        } else {
            "dashboard authentication required; supply --api-key or configure api.api_key"
        };
        return io::Error::new(io::ErrorKind::PermissionDenied, message);
    }
    io::Error::other(error)
}

fn dashboard_state_from_message(message: Message) -> io::Result<Option<DownloadDashboardState>> {
    match message {
        Message::Text(text) => serde_json::from_str(text.as_str())
            .map(Some)
            .map_err(io::Error::other),
        Message::Binary(bytes) => super::dashboard::dashboard_state_from_postcard(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Message::Close(_) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "dashboard websocket closed",
        )),
        _ => Ok(None),
    }
}

fn handle_dashboard_reader_message(app: &mut AttachedDashboard, message: DashboardReaderMessage) {
    match message {
        DashboardReaderMessage::Status(status) => {
            set_attached_status(app, status);
        }
        DashboardReaderMessage::Fatal { message, .. } => {
            app.status = super::app::StatusBanner::Persistent(message);
            app.should_quit = true;
        }
    }
}

fn handle_attached_input(
    app: &mut AttachedDashboard,
    event: &Event,
    remote_actions: &mut RemoteActionTarget,
) {
    match event {
        Event::Paste(text) => {
            if !attached_read_only(app) {
                if let AttachedMode::AddingUrls(input) = &mut app.mode {
                    super::input::paste_single_line(input, text);
                } else {
                    submit_attached_urls(remote_actions, text, app);
                }
            }
        }
        Event::Mouse(mouse) => {
            if !app.mode.is_confirming() {
                handle_attached_mouse(app, *mouse, app.terminal_area);
            }
        }
        Event::Key(key) => handle_attached_key(app, key, remote_actions),
        _ => {}
    }
}

fn handle_attached_key(
    app: &mut AttachedDashboard,
    key: &KeyEvent,
    remote_actions: &mut RemoteActionTarget,
) {
    let KeyEvent {
        code,
        modifiers,
        kind,
        ..
    } = key;
    if *kind == KeyEventKind::Release {
        return;
    }
    match app.mode {
        AttachedMode::AddingUrls(_) => {
            handle_attached_url_input(app, key, remote_actions);
            return;
        }
        AttachedMode::Confirming(_) => {
            handle_attached_confirmation_key(app, key, remote_actions);
            return;
        }
        AttachedMode::Browsing => {}
    }
    if modifiers.contains(KeyModifiers::CONTROL) && *code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }
    let read_only = attached_read_only(app);
    if let Some(command) = super::input::decode_download_key(*code, *modifiers) {
        if !read_only {
            match command {
                super::input::DownloadKeyCommand::Retry => {
                    spawn_selected_remote_action(remote_actions, "retry", app);
                }
                super::input::DownloadKeyCommand::Reset => {
                    open_attached_confirmation(app, AttachedConfirmationKind::Reset);
                }
                super::input::DownloadKeyCommand::Reverify => {
                    spawn_selected_remote_action(remote_actions, "reverify", app);
                }
            }
        }
        return;
    }
    if modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        return;
    }
    match code {
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Enter | KeyCode::Char(' ') => app.toggle_selected_package(),
        KeyCode::Char('p' | 'a' | 'c' | 'd') | KeyCode::Delete if read_only => {}
        KeyCode::Char('p') => spawn_remote_action(remote_actions, "pause", None, app),
        KeyCode::Char('a') => {
            let mut input = tui_input::Input::default();
            input.handle(tui_input::InputRequest::GoToEnd);
            app.mode = AttachedMode::AddingUrls(input);
        }
        KeyCode::Char('c') => toggle_attached_overwrite(remote_actions, app),
        KeyCode::Char('d') | KeyCode::Delete => {
            open_attached_confirmation(app, AttachedConfirmationKind::Delete);
        }
        KeyCode::Up | KeyCode::Char('k') => app.select_delta(-1),
        KeyCode::Down | KeyCode::Char('j') => app.select_delta(1),
        KeyCode::PageUp => app.select_delta(-10),
        KeyCode::PageDown => app.select_delta(10),
        KeyCode::Home | KeyCode::Char('g') => {
            if app
                .state
                .as_ref()
                .is_some_and(|state| !state.rows.is_empty())
            {
                app.list_state.select(Some(0));
            }
        }
        KeyCode::End | KeyCode::Char('G') => {
            if let Some(state) = &app.state
                && !state.rows.is_empty()
            {
                app.list_state.select(Some(state.rows.len() - 1));
            }
        }
        _ => {}
    }
}

fn handle_attached_url_input(
    app: &mut AttachedDashboard,
    key: &KeyEvent,
    remote_actions: &mut RemoteActionTarget,
) {
    match key.code {
        KeyCode::Esc => {
            app.mode = AttachedMode::Browsing;
        }
        KeyCode::Enter => {
            if let AttachedMode::AddingUrls(input) = std::mem::take(&mut app.mode) {
                submit_attached_urls(remote_actions, input.value(), app);
            }
        }
        _ => {
            if let AttachedMode::AddingUrls(input) = &mut app.mode
                && let Some(request) =
                    tui_input::backend::crossterm::to_input_request(&Event::Key(*key))
            {
                input.handle(request);
            }
        }
    }
}

fn open_attached_confirmation(app: &mut AttachedDashboard, kind: AttachedConfirmationKind) {
    let Some((target_id, target_label)) = selected_target(app) else {
        set_attached_status(app, "Select a row first".to_string());
        return;
    };
    app.mode = AttachedMode::Confirming(AttachedConfirmation {
        kind,
        target_id,
        target_label,
    });
}

fn handle_attached_confirmation_key(
    app: &mut AttachedDashboard,
    key: &KeyEvent,
    remote_actions: &mut RemoteActionTarget,
) {
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => {
            if let AttachedMode::Confirming(confirmation) = std::mem::take(&mut app.mode) {
                let endpoint = match confirmation.kind {
                    AttachedConfirmationKind::Delete => "delete",
                    AttachedConfirmationKind::Reset => "reset",
                };
                spawn_remote_action(
                    remote_actions,
                    endpoint,
                    Some(confirmation.target_id.as_str()),
                    app,
                );
            }
        }
        KeyCode::Char('n') | KeyCode::Esc => app.mode = AttachedMode::Browsing,
        _ => {}
    }
}

fn attached_read_only(app: &AttachedDashboard) -> bool {
    app.state.as_ref().is_none_or(|state| state.read_only)
}

fn handle_attached_mouse(
    app: &mut AttachedDashboard,
    mouse: crossterm::event::MouseEvent,
    terminal_area: ratatui::layout::Rect,
) {
    let Some(state) = &app.state else {
        return;
    };
    let layout = super::dashboard::dashboard_layout(terminal_area);
    let Some(row) = layout.list_row_at(
        mouse.column,
        mouse.row,
        app.list_state.offset(),
        state.rows.len(),
    ) else {
        return;
    };
    let is_package_disclosure = mouse.column == layout.list_inner.x.saturating_add(1)
        && state.rows.get(row).is_some_and(|entry| match entry {
            super::dashboard::DashboardRow::Package { .. } => true,
            super::dashboard::DashboardRow::File { .. } => false,
        });
    match mouse.kind {
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            app.list_state.select(Some(row));
            if is_package_disclosure {
                app.toggle_selected_package();
            }
        }
        crossterm::event::MouseEventKind::ScrollUp => app.select_delta(-1),
        crossterm::event::MouseEventKind::ScrollDown => app.select_delta(1),
        _ => {}
    }
}

fn submit_attached_urls(
    remote_actions: &mut RemoteActionTarget,
    text: &str,
    app: &mut AttachedDashboard,
) {
    if text.trim().is_empty() {
        if attached_read_only(app) {
            set_attached_status(app, "Connected dashboard is read-only".to_string());
        }
        return;
    }
    remote_actions.spawn_post(
        "urls",
        Some(serde_json::json!({ "text": text })),
        Some("Adding URLs".to_string()),
        "URL submission failed".into(),
        |response| async move {
            match response.json::<serde_json::Value>().await {
                Ok(body) => format!("Added {} URL(s)", body["count"].as_u64().unwrap_or(0)),
                Err(error) => format!("URL submission failed: {error}"),
            }
        },
        app,
    );
}

fn toggle_attached_overwrite(remote_actions: &mut RemoteActionTarget, app: &mut AttachedDashboard) {
    let Some(state) = app.state.as_ref() else {
        set_attached_status(app, "Connected dashboard is read-only".to_string());
        return;
    };
    let force_overwrite = !state.config.force_overwrite;
    remote_actions.spawn_post(
        "config",
        Some(serde_json::json!({ "force_overwrite": force_overwrite })),
        Some(format!(
            "Saving overwrite {}",
            if force_overwrite { "on" } else { "off" }
        )),
        "Configuration update failed".into(),
        move |_response| async move {
            format!(
                "Overwrite {}",
                if force_overwrite {
                    "enabled"
                } else {
                    "disabled"
                }
            )
        },
        app,
    );
}

fn selected_target(app: &AttachedDashboard) -> Option<(String, String)> {
    let state = app.state.as_ref()?;
    let row = state.rows.get(app.list_state.selected()?)?;
    match row {
        super::dashboard::DashboardRow::Package { package_id } => {
            let label = state
                .packages
                .iter()
                .find(|package| &package.id == package_id)
                .map_or_else(
                    || package_id.clone(),
                    |package| package.display_name.clone(),
                );
            Some((package_id.clone(), label))
        }
        super::dashboard::DashboardRow::File { file_id, .. } => {
            let label = state
                .files
                .iter()
                .find(|file| &file.id == file_id)
                .map_or_else(|| file_id.clone(), |file| file.name.clone());
            Some((file_id.clone(), label))
        }
    }
}

fn selected_id(app: &AttachedDashboard) -> Option<&str> {
    let state = app.state.as_ref()?;
    let row = state.rows.get(app.list_state.selected()?)?;
    match row {
        super::dashboard::DashboardRow::Package { package_id } => Some(package_id.as_str()),
        super::dashboard::DashboardRow::File { file_id, .. } => Some(file_id.as_str()),
    }
}

fn spawn_selected_remote_action(
    remote_actions: &mut RemoteActionTarget,
    action: &'static str,
    app: &mut AttachedDashboard,
) {
    let Some(body) = selected_id(app).map(|id| serde_json::json!({ "id": id })) else {
        if attached_read_only(app) {
            set_attached_status(app, "Connected dashboard is read-only".to_string());
        } else {
            set_attached_status(app, "Select a row first".to_string());
        }
        return;
    };
    spawn_remote_action_body(remote_actions, action, Some(body), app);
}

fn spawn_remote_action(
    remote_actions: &mut RemoteActionTarget,
    action: &'static str,
    id: Option<&str>,
    app: &mut AttachedDashboard,
) {
    if action != "pause" && id.is_none() {
        if attached_read_only(app) {
            set_attached_status(app, "Connected dashboard is read-only".to_string());
        } else {
            set_attached_status(app, "Select a row first".to_string());
        }
        return;
    }
    let body = id.map(|id| serde_json::json!({ "id": id }));
    spawn_remote_action_body(remote_actions, action, body, app);
}

fn spawn_remote_action_body(
    remote_actions: &mut RemoteActionTarget,
    action: &'static str,
    body: Option<serde_json::Value>,
    app: &mut AttachedDashboard,
) {
    let pending_status = format!("Sending {action}");
    remote_actions.spawn_post(
        action,
        body,
        Some(pending_status),
        format!("{action} failed").into(),
        move |_response| async move { format!("{action} accepted") },
        app,
    );
}

fn clear_expired_attached_status(app: &mut AttachedDashboard, now: std::time::Instant) -> bool {
    if app.state.is_some()
        && app.status.alert_deadline().is_some()
        && app.status.active_alert_at(now).is_none()
    {
        app.status.clear();
        return true;
    }
    false
}

fn set_attached_status(app: &mut AttachedDashboard, status: String) {
    app.status = super::app::StatusBanner::Alert {
        message: status,
        expires_at: std::time::Instant::now() + ATTACHED_STATUS_TTL,
    };
}

#[cfg(test)]
fn api_headers(api_key: Option<&ApiKey>) -> io::Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    if let Some(api_key) = api_key {
        let value = HeaderValue::from_str(api_key.expose_secret())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        headers.insert("x-api-key", value);
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn attached_key_release_is_ignored_but_repeat_is_processed() {
        let mut dashboard = AttachedDashboard::default();
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let mut event = Event::Key(KeyEvent {
            code: KeyCode::Char('q'),
            modifiers: KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Release,
            state: crossterm::event::KeyEventState::NONE,
        });

        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);

        handle_attached_input(&mut dashboard, &event, &mut remote_actions);
        assert!(!dashboard.should_quit);

        if let Event::Key(key) = &mut event {
            key.kind = crossterm::event::KeyEventKind::Repeat;
        }
        handle_attached_input(&mut dashboard, &event, &mut remote_actions);
        assert!(dashboard.should_quit);
    }

    #[tokio::test]
    async fn attached_alt_uppercase_r_sends_reverify() {
        let mut dashboard = AttachedDashboard {
            state: Some({
                let mut state = DownloadDashboardState::empty(
                    DashboardUiMode::Attached,
                    false,
                    "ready",
                    Some(9723),
                );
                state
                    .rows
                    .push(super::super::dashboard::DashboardRow::File {
                        package_id: Some("package".to_string()),
                        file_id: "file.bin".to_string(),
                    });
                state
            }),
            ..AttachedDashboard::default()
        };
        dashboard.list_state.select(Some(0));
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let event = Event::Key(KeyEvent {
            code: KeyCode::Char('R'),
            modifiers: KeyModifiers::ALT,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);

        handle_attached_input(&mut dashboard, &event, &mut remote_actions);

        assert_eq!(dashboard.status.as_str(), "Sending reverify");
        assert!(remote_actions.http_client.is_some());
    }

    #[tokio::test]
    async fn remote_action_target_reuses_cached_http_client() {
        let mut dashboard = AttachedDashboard {
            state: Some(DownloadDashboardState::empty(
                DashboardUiMode::Attached,
                false,
                "ready",
                Some(9723),
            )),
            ..AttachedDashboard::default()
        };
        let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener should bind");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut socket, _) = listener.accept().await.expect("should accept connection");
            let mut buf = [0_u8; 1024];
            for _ in 0..2 {
                let read = socket.read(&mut buf).await.expect("should read request");
                assert!(read > 0);
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .expect("should write response");
            }
        });
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        let pause_event = Event::Key(KeyEvent {
            code: KeyCode::Char('p'),
            modifiers: KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });

        handle_attached_input(&mut dashboard, &pause_event, &mut remote_actions);
        let first_status = tokio::time::timeout(Duration::from_secs(2), status_rx.recv())
            .await
            .expect("first action should finish")
            .expect("status channel should yield");
        assert!(matches!(
            first_status,
            DashboardReaderMessage::Status(ref message) if message == "pause accepted"
        ));

        handle_attached_input(&mut dashboard, &pause_event, &mut remote_actions);
        let second_status = tokio::time::timeout(Duration::from_secs(2), status_rx.recv())
            .await
            .expect("second action should reuse pooled client connection")
            .expect("status channel should yield");
        assert!(matches!(
            second_status,
            DashboardReaderMessage::Status(ref message) if message == "pause accepted"
        ));
        server
            .await
            .expect("server should receive both requests on one connection");
    }

    #[test]
    fn loopback_validation_rejects_non_loopback_listeners() {
        assert!(crate::config::parse_loopback_addr("127.0.0.1:9723").is_ok());
        assert!(crate::config::parse_loopback_addr("[::1]:9723").is_ok());
        assert!(crate::config::parse_loopback_addr("0.0.0.0:9723").is_err());
        assert!(crate::config::parse_loopback_addr("192.168.1.10:9723").is_err());
    }

    fn collapsed_package_dashboard() -> AttachedDashboard {
        let mut state =
            DownloadDashboardState::empty(DashboardUiMode::Attached, false, "ready", Some(9723));
        state
            .packages
            .push(super::super::dashboard::DashboardPackageRow {
                id: "pkg".to_string(),
                source_url: "https://mega.nz/folder/pkg".to_string(),
                display_name: "Package".to_string(),
                status: crate::core::PackageStatus::Downloading,
                file_ids: vec!["first.bin".to_string(), "second.bin".to_string()],
                present_files: 2,
                completed_files: 0,
                downloaded_bytes: 0,
                total_bytes: 30,
                percent: 0,
                expanded: false,
                folder_label: None,
                error: None,
            });
        state.files.push(super::super::dashboard::DashboardFileRow {
            id: "first.bin".to_string(),
            package_id: Some("pkg".to_string()),
            name: "first.bin".to_string(),
            size: 10,
            downloaded: 0,
            speed: 0,
            status: super::super::dashboard::DashboardFileStatus::Downloading,
            package_label: None,
        });
        state.files.push(super::super::dashboard::DashboardFileRow {
            id: "second.bin".to_string(),
            package_id: Some("pkg".to_string()),
            name: "second.bin".to_string(),
            size: 20,
            downloaded: 0,
            speed: 0,
            status: super::super::dashboard::DashboardFileStatus::Queued,
            package_label: None,
        });
        state
            .rows
            .push(super::super::dashboard::DashboardRow::Package {
                package_id: "pkg".to_string(),
            });
        let mut dashboard = AttachedDashboard {
            state: Some(state),
            ..AttachedDashboard::default()
        };
        dashboard.list_state.select(Some(0));
        dashboard
    }

    fn press(dashboard: &mut AttachedDashboard, code: KeyCode) {
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let event = Event::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        handle_attached_input(dashboard, &event, &mut remote_actions);
    }

    #[test]
    fn attached_destructive_actions_require_confirmation() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Char('d'));
        assert_eq!(
            dashboard.mode.confirmation(),
            Some(&AttachedConfirmation {
                kind: AttachedConfirmationKind::Delete,
                target_id: "pkg".to_string(),
                target_label: "Package".to_string(),
            })
        );
        press(&mut dashboard, KeyCode::Esc);
        assert!(dashboard.mode.is_browsing());
    }

    #[test]
    fn attached_read_only_state_blocks_mutating_keys() {
        let mut dashboard = collapsed_package_dashboard();
        let initial_status = dashboard.status.clone();
        dashboard.state.as_mut().expect("dashboard state").read_only = true;
        press(&mut dashboard, KeyCode::Char('d'));
        press(&mut dashboard, KeyCode::Char('p'));
        press(&mut dashboard, KeyCode::Char('a'));
        press(&mut dashboard, KeyCode::Char('c'));
        press(&mut dashboard, KeyCode::Char('r'));
        press(&mut dashboard, KeyCode::Char('R'));
        assert!(dashboard.mode.is_browsing());
        assert_eq!(dashboard.status, initial_status);
    }

    #[test]
    fn attached_read_only_allows_navigation_scrolling_and_package_toggle() {
        let mut dashboard = collapsed_package_dashboard();
        dashboard.state.as_mut().expect("dashboard state").read_only = true;
        dashboard.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let list = super::super::dashboard::dashboard_layout(dashboard.terminal_area).list_inner;

        // Expand package with Enter while read-only.
        press(&mut dashboard, KeyCode::Enter);
        assert!(dashboard.state.as_ref().unwrap().packages[0].expanded);
        assert_eq!(dashboard.state.as_ref().unwrap().rows.len(), 3);

        // Navigate with j/k/G/g.
        press(&mut dashboard, KeyCode::Char('j'));
        assert_eq!(dashboard.list_state.selected(), Some(1));
        press(&mut dashboard, KeyCode::Char('G'));
        assert_eq!(dashboard.list_state.selected(), Some(2));
        press(&mut dashboard, KeyCode::Char('g'));
        assert_eq!(dashboard.list_state.selected(), Some(0));

        // Mouse wheel and click selection work while read-only.
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        let scroll_down = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: list.x,
            row: list.y,
            modifiers: KeyModifiers::NONE,
        });
        handle_attached_input(&mut dashboard, &scroll_down, &mut remote_actions);
        assert_eq!(dashboard.list_state.selected(), Some(1));

        // Disclosure click on row 0 collapses package while read-only.
        let disclosure_click = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: list.x + 1,
            row: list.y,
            modifiers: KeyModifiers::NONE,
        });
        handle_attached_input(&mut dashboard, &disclosure_click, &mut remote_actions);
        assert_eq!(dashboard.list_state.selected(), Some(0));
        assert!(!dashboard.state.as_ref().unwrap().packages[0].expanded);
    }

    #[test]
    fn expired_attached_status_clears_after_deadline() {
        let mut dashboard = collapsed_package_dashboard();
        let now = std::time::Instant::now();
        dashboard.status = super::super::app::StatusBanner::Alert {
            message: "pause accepted".to_string(),
            expires_at: now + Duration::from_secs(4),
        };

        assert!(!clear_expired_attached_status(&mut dashboard, now));
        assert_eq!(dashboard.status.as_str(), "pause accepted");

        assert!(clear_expired_attached_status(
            &mut dashboard,
            now + Duration::from_secs(4),
        ));
        assert_eq!(dashboard.status.as_str(), "");
    }

    #[test]
    fn attached_confirmation_dialog_clamps_to_small_terminal_areas() {
        let backend = ratatui::backend::TestBackend::new(20, 4);
        let mut terminal = Terminal::new(backend).expect("test terminal should initialize");
        let confirmation = AttachedConfirmation {
            kind: AttachedConfirmationKind::Delete,
            target_id: "pkg".to_string(),
            target_label: "VeryLongPackageName".to_string(),
        };

        terminal
            .draw(|frame| draw_attached_confirmation(frame, &confirmation))
            .expect("confirm dialog must clamp without panicking on tiny terminals");
    }

    #[test]
    fn attached_control_modified_commands_are_ignored() {
        let mut dashboard = collapsed_package_dashboard();
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        let event = Event::Key(KeyEvent {
            code: KeyCode::Char('d'),
            modifiers: KeyModifiers::CONTROL,
            kind: crossterm::event::KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });

        handle_attached_input(&mut dashboard, &event, &mut remote_actions);

        assert!(dashboard.mode.is_browsing());
    }

    #[test]
    fn attached_paste_populates_the_add_url_input() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Char('a'));
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        handle_attached_input(
            &mut dashboard,
            &Event::Paste("https://mega.nz/file/example\n".to_string()),
            &mut remote_actions,
        );
        assert_eq!(
            dashboard.mode.url_input_value(),
            Some("https://mega.nz/file/example ")
        );
    }

    #[test]
    fn attached_mouse_click_selects_visible_row() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Enter);
        dashboard.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let list = super::super::dashboard::dashboard_layout(dashboard.terminal_area).list_inner;
        let mouse = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: list.x,
            row: list.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let address = "127.0.0.1:9723".parse().expect("test address should parse");
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);
        handle_attached_input(&mut dashboard, &mouse, &mut remote_actions);
        assert_eq!(dashboard.list_state.selected(), Some(1));
    }

    #[test]
    fn attached_enter_expands_and_collapses_package_files() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Enter);

        let state = dashboard.state.as_ref().expect("dashboard state");
        assert!(state.packages[0].expanded);
        assert_eq!(
            state.rows,
            vec![
                super::super::dashboard::DashboardRow::Package {
                    package_id: "pkg".to_string(),
                },
                super::super::dashboard::DashboardRow::File {
                    package_id: Some("pkg".to_string()),
                    file_id: "first.bin".to_string(),
                },
                super::super::dashboard::DashboardRow::File {
                    package_id: Some("pkg".to_string()),
                    file_id: "second.bin".to_string(),
                },
            ]
        );

        press(&mut dashboard, KeyCode::Char(' '));
        let state = dashboard.state.as_ref().expect("dashboard state");
        assert!(!state.packages[0].expanded);
        assert_eq!(state.rows.len(), 1);
    }

    #[test]
    fn attached_expansion_survives_the_next_snapshot() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Enter);

        let mut refreshed = dashboard.state.clone().expect("expanded state");
        refreshed.rows = vec![super::super::dashboard::DashboardRow::Package {
            package_id: "pkg".to_string(),
        }];
        refreshed.packages[0].expanded = false;
        dashboard.replace_state(refreshed);

        let state = dashboard.state.as_ref().expect("dashboard state");
        assert!(state.packages[0].expanded);
        assert_eq!(state.rows.len(), 3);
        assert_eq!(dashboard.list_state.selected(), Some(0));
    }

    #[tokio::test]
    async fn attached_confirmation_captures_target_id_across_snapshot_reorder() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Enter);
        // Select row 1 ("first.bin").
        dashboard.list_state.select(Some(1));

        let (status_tx, _status_rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let received_body = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
        let captured = std::sync::Arc::clone(&received_body);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 2048];
            let read = socket.read(&mut buf).await.unwrap();
            *captured.lock().await = String::from_utf8_lossy(&buf[..read]).into_owned();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        });
        let mut remote_actions = RemoteActionTarget::new(address, None, status_tx);

        // Open delete confirmation while "first.bin" is selected.
        let delete_key = Event::Key(KeyEvent {
            code: KeyCode::Char('d'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        handle_attached_input(&mut dashboard, &delete_key, &mut remote_actions);
        assert_eq!(
            dashboard.mode.confirmation().map(|c| c.target_id.as_str()),
            Some("first.bin")
        );

        // A live snapshot update reverses row order so row 1 is now "second.bin".
        let mut reordered = dashboard.state.clone().unwrap();
        reordered.rows = vec![
            super::super::dashboard::DashboardRow::Package {
                package_id: "pkg".to_string(),
            },
            super::super::dashboard::DashboardRow::File {
                package_id: Some("pkg".to_string()),
                file_id: "second.bin".to_string(),
            },
            super::super::dashboard::DashboardRow::File {
                package_id: Some("pkg".to_string()),
                file_id: "first.bin".to_string(),
            },
        ];
        dashboard.replace_state(reordered);

        let confirm_key = Event::Key(KeyEvent {
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        });
        handle_attached_input(&mut dashboard, &confirm_key, &mut remote_actions);

        server.await.unwrap();
        let request = received_body.lock().await.clone();
        assert!(request.contains(r#""id":"first.bin""#));
        assert!(!request.contains("second.bin"));
    }

    #[test]
    fn api_headers_include_the_attach_api_key() {
        let key = ApiKey::new("secret").expect("valid API key");
        let headers = api_headers(Some(&key)).expect("valid API key should make a header");
        assert_eq!(headers.get("x-api-key").unwrap(), "secret");
    }

    #[test]
    fn dashboard_state_from_text_message_parses_json_snapshot() {
        let state =
            DownloadDashboardState::empty(DashboardUiMode::Attached, true, "ready", Some(9723));
        let message = Message::Text(serde_json::to_string(&state).unwrap().into());

        let parsed = dashboard_state_from_message(message)
            .expect("message should parse")
            .expect("text message should produce state");

        assert_eq!(parsed.status, "ready");
        assert!(parsed.read_only);
    }

    #[test]
    fn dashboard_state_from_binary_message_parses_postcard_snapshot() {
        let state = DownloadDashboardState::empty(
            DashboardUiMode::Attached,
            false,
            "binary ready",
            Some(9723),
        );
        let message = Message::Binary(
            crate::tui::dashboard::dashboard_state_to_postcard(&state)
                .unwrap()
                .into(),
        );

        let parsed = dashboard_state_from_message(message)
            .expect("message should parse")
            .expect("binary message should produce state");

        assert_eq!(parsed.status, "binary ready");
        assert!(!parsed.read_only);
    }
}
