use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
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
    DashboardChrome, DashboardUiMode, DownloadDashboardState, FilterCounts, FilterTab,
    InspectorTab, NARROW_WIDTH_THRESHOLD, dashboard_layout_with_options, filtered_snapshot_view,
    snapshot_filter_counts, tab_hitboxes,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteAction {
    Pause,
    Start,
    Delete,
    Retry,
    Reset,
    Reverify,
}

impl RemoteAction {
    const fn endpoint(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Start => "start",
            Self::Delete => "delete",
            Self::Retry => "retry",
            Self::Reset => "reset",
            Self::Reverify => "reverify",
        }
    }
}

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
                changed = dashboard_reader.state_rx.changed() => {
                    if changed.is_ok() {
                        let latest = dashboard_reader.state_rx.borrow_and_update().clone();
                        if let Some(state) = latest {
                            app.replace_state(state);
                        }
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
            if let Some(raw_state) = app.state.as_deref() {
                let alert = app.status.clear_expired_alert_at(std::time::Instant::now());
                let counts = snapshot_filter_counts(raw_state);
                let visible =
                    filtered_snapshot_view(raw_state, app.filter.tab, app.filter.input.value());
                let chrome = DashboardChrome {
                    status_override: alert,
                    filter_tab: app.filter.tab,
                    filter_counts: counts,
                    filter_query: app.filter.input.value(),
                    filter_editing: app.filter.editing,
                    filter_cursor: app.filter.input.cursor(),
                    inspector_open: app.inspector_open && matches_browsing_mode(&app.mode),
                    inspector_tab: app.inspector_tab,
                };
                draw_dashboard(frame, &visible, &chrome, &mut app.list_state);
                match &app.mode {
                    AttachedMode::AddingUrls(input) => {
                        super::draw::draw_add_download_popup(
                            frame,
                            input.value(),
                            input.cursor(),
                            &visible.download_dir,
                        );
                    }
                    AttachedMode::Confirming(confirmation) => {
                        draw_attached_confirmation(frame, confirmation);
                    }
                    AttachedMode::Inspector => {
                        super::draw::draw_dashboard_inspector_popup(
                            frame,
                            visible.as_ref(),
                            app.inspector_tab,
                            app.list_state.selected(),
                        );
                    }
                    AttachedMode::Help => {
                        super::draw::draw_help_popup(frame);
                    }
                    AttachedMode::Browsing => {}
                }
            } else {
                let state = DownloadDashboardState::empty(
                    DashboardUiMode::Attached,
                    "Connecting...",
                    Some(addr.port()),
                );
                let chrome = DashboardChrome {
                    status_override: Some(app.status.as_str()),
                    ..DashboardChrome::browsing()
                };
                draw_dashboard(frame, &state, &chrome, &mut app.list_state);
            }
        })
        .map(|_| ())
}

const fn matches_browsing_mode(mode: &AttachedMode) -> bool {
    match mode {
        AttachedMode::Browsing => true,
        AttachedMode::AddingUrls(_)
        | AttachedMode::Confirming(_)
        | AttachedMode::Inspector
        | AttachedMode::Help => false,
    }
}

fn draw_attached_confirmation(frame: &mut ratatui::Frame, confirmation: &AttachedConfirmation) {
    let label = match confirmation.kind {
        AttachedConfirmationKind::Delete => "Delete",
        AttachedConfirmationKind::Reset => "Reset",
    };
    let target = confirmation.target_label.as_str();
    super::draw::draw_confirm_dialog(frame, format!("{label} {target}?"));
}

struct DashboardReader {
    state_rx: watch::Receiver<Option<Arc<DownloadDashboardState>>>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<DashboardReaderMessage>,
    status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl Drop for DashboardReader {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl DashboardReader {
    async fn shutdown(mut self) -> io::Result<()> {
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
    let (state_tx, state_rx) = watch::channel(None);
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
            match dashboard_reader_session(&ws_url, &config, &state_tx, &tx, &task_cancel).await {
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
    });
    DashboardReader {
        state_rx,
        receiver: rx,
        status_tx,
        cancel,
        task,
    }
}

async fn dashboard_reader_session(
    ws_url: &str,
    config: &AttachConfig,
    state_tx: &watch::Sender<Option<Arc<DownloadDashboardState>>>,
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
        if state_tx.is_closed() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "dashboard receiver closed",
            ));
        }
        state_tx.send_replace(Some(Arc::new(state)));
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
        if app.state.is_none() {
            set_attached_status(app, "Not connected to dashboard".to_string());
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
            if app.state.is_some() {
                if app.filter.editing {
                    app.apply_filter_preserving_selection(|filter| {
                        super::input::paste_single_line(&mut filter.input, text);
                    });
                } else if let AttachedMode::AddingUrls(input) = &mut app.mode {
                    super::input::paste_single_line(input, text);
                } else if matches_browsing_mode(&app.mode) {
                    let mut input = tui_input::Input::default();
                    super::input::paste_single_line(&mut input, text);
                    app.mode = AttachedMode::AddingUrls(input);
                }
            }
        }
        Event::Mouse(mouse) => {
            if !app.mode.blocks_mouse() {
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
    if key.kind == KeyEventKind::Release {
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
        AttachedMode::Inspector => {
            handle_attached_inspector_key(app, key);
            return;
        }
        AttachedMode::Help => {
            if key.code == KeyCode::Esc || key.code == KeyCode::Char('?') {
                app.mode = AttachedMode::Browsing;
            }
            return;
        }
        AttachedMode::Browsing => {}
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }
    if app.filter.editing {
        handle_attached_filter_key(app, key);
        return;
    }
    let connected = app.state.is_some();
    if let Some(command) = super::input::decode_download_key(key.code, key.modifiers) {
        if connected {
            match command {
                super::input::DownloadKeyCommand::Retry => {
                    spawn_selected_remote_action(remote_actions, RemoteAction::Retry, app);
                }
                super::input::DownloadKeyCommand::Reset => {
                    open_attached_confirmation(app, AttachedConfirmationKind::Reset);
                }
                super::input::DownloadKeyCommand::Reverify => {
                    spawn_selected_remote_action(remote_actions, RemoteAction::Reverify, app);
                }
            }
        }
        return;
    }
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return;
    }
    handle_attached_browsing_key(app, key.code, connected, remote_actions);
}

fn handle_attached_browsing_key(
    app: &mut AttachedDashboard,
    code: KeyCode,
    connected: bool,
    remote_actions: &mut RemoteActionTarget,
) {
    match code {
        KeyCode::Esc if app.filter.is_active() => {
            app.apply_filter_preserving_selection(|filter| {
                filter.tab = FilterTab::All;
                filter.input.reset();
            });
        }
        KeyCode::Esc if app.inspector_open => {
            app.inspector_open = false;
        }
        KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
        KeyCode::Char('/') => {
            app.filter.editing = true;
            app.filter.input.handle(tui_input::InputRequest::GoToEnd);
        }
        KeyCode::Char(digit @ '1'..='6') => {
            if let Some(tab) = FilterTab::from_digit(digit) {
                app.apply_filter_preserving_selection(|filter| filter.tab = tab);
            }
        }
        KeyCode::Char('?') => {
            app.mode = AttachedMode::Help;
        }
        KeyCode::Char('i') => {
            if app.terminal_area.width <= NARROW_WIDTH_THRESHOLD {
                app.mode = AttachedMode::Inspector;
            } else {
                app.inspector_open = !app.inspector_open;
            }
        }
        KeyCode::Tab if app.inspector_open => {
            app.inspector_tab = app.inspector_tab.next();
        }
        KeyCode::BackTab if app.inspector_open => {
            app.inspector_tab = app.inspector_tab.previous();
        }
        KeyCode::Enter => app.toggle_selected_package(),
        KeyCode::Right => app.set_selected_package_expanded(true),
        KeyCode::Left => app.set_selected_package_expanded(false),
        KeyCode::Char('p' | ' ' | 'P' | 'S' | 'a' | 'c' | 'd') | KeyCode::Delete if !connected => {}
        KeyCode::Char('p' | ' ') => {
            spawn_remote_action(remote_actions, RemoteAction::Pause, None, app);
        }
        KeyCode::Char('P') => cycle_attached_priority(remote_actions, app),
        KeyCode::Char('S') => {
            spawn_selected_remote_action(remote_actions, RemoteAction::Start, app);
        }
        KeyCode::Char('a') => {
            let mut input = tui_input::Input::default();
            input.handle(tui_input::InputRequest::GoToEnd);
            app.mode = AttachedMode::AddingUrls(input);
        }
        KeyCode::Char('c') => cycle_attached_duplicate_policy(remote_actions, app),
        KeyCode::Char('d') | KeyCode::Delete => {
            open_attached_confirmation(app, AttachedConfirmationKind::Delete);
        }
        KeyCode::Up | KeyCode::Char('k') => app.select_delta(-1),
        KeyCode::Down | KeyCode::Char('j') => app.select_delta(1),
        KeyCode::PageUp => app.select_delta(-10),
        KeyCode::PageDown => app.select_delta(10),
        KeyCode::Home | KeyCode::Char('g') => {
            if app
                .visible_state()
                .is_some_and(|state| !state.rows.is_empty())
            {
                app.list_state.select(Some(0));
            }
        }
        KeyCode::End | KeyCode::Char('G') => {
            if let Some(visible) = app.visible_state()
                && !visible.rows.is_empty()
            {
                app.list_state.select(Some(visible.rows.len() - 1));
            }
        }
        _ => {}
    }
}

fn handle_attached_filter_key(app: &mut AttachedDashboard, key: &KeyEvent) {
    match key.code {
        KeyCode::Enter => {
            app.filter.editing = false;
        }
        KeyCode::Esc => {
            app.apply_filter_preserving_selection(|filter| {
                filter.input.reset();
                filter.editing = false;
            });
        }
        _ => {
            if let Some(request) = super::input::text_edit_request(*key) {
                app.apply_filter_preserving_selection(|filter| {
                    filter.input.handle(request);
                });
            }
        }
    }
}

fn handle_attached_inspector_key(app: &mut AttachedDashboard, key: &KeyEvent) {
    match key.code {
        KeyCode::Esc | KeyCode::Char('i' | 'q') => app.mode = AttachedMode::Browsing,
        KeyCode::Tab | KeyCode::Right => app.inspector_tab = app.inspector_tab.next(),
        KeyCode::BackTab | KeyCode::Left => app.inspector_tab = app.inspector_tab.previous(),
        KeyCode::Char('1') => app.inspector_tab = InspectorTab::Overview,
        KeyCode::Char('2') => app.inspector_tab = InspectorTab::Details,
        KeyCode::Char('3') => app.inspector_tab = InspectorTab::Error,
        _ => {}
    }
}

fn handle_attached_url_input(
    app: &mut AttachedDashboard,
    key: &KeyEvent,
    remote_actions: &mut RemoteActionTarget,
) {
    let add_paused = key.modifiers.contains(KeyModifiers::CONTROL)
        && (key.code == KeyCode::Char('p') || key.code == KeyCode::Char('P'));
    let add_staged = key.modifiers.contains(KeyModifiers::CONTROL)
        && (key.code == KeyCode::Char('s') || key.code == KeyCode::Char('S'));
    if key.code == KeyCode::Enter || add_paused || add_staged {
        if let AttachedMode::AddingUrls(input) = std::mem::take(&mut app.mode) {
            if add_paused && !app.state.as_ref().is_some_and(|s| s.paused) {
                spawn_remote_action(remote_actions, RemoteAction::Pause, None, app);
            }
            submit_attached_urls(remote_actions, input.value(), add_staged, app);
        }
        return;
    }
    match key.code {
        KeyCode::Esc => {
            app.mode = AttachedMode::Browsing;
        }
        _ => {
            if let AttachedMode::AddingUrls(input) = &mut app.mode
                && let Some(request) = super::input::text_edit_request(*key)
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
                let action = match confirmation.kind {
                    AttachedConfirmationKind::Delete => RemoteAction::Delete,
                    AttachedConfirmationKind::Reset => RemoteAction::Reset,
                };
                spawn_remote_action(
                    remote_actions,
                    action,
                    Some(confirmation.target_id.as_str()),
                    app,
                );
            }
        }
        KeyCode::Char('n') | KeyCode::Esc => app.mode = AttachedMode::Browsing,
        _ => {}
    }
}

fn handle_attached_mouse(
    app: &mut AttachedDashboard,
    mouse: crossterm::event::MouseEvent,
    terminal_area: ratatui::layout::Rect,
) {
    let counts = app
        .state
        .as_deref()
        .map_or_else(FilterCounts::default, snapshot_filter_counts);
    let layout = dashboard_layout_with_options(terminal_area, app.inspector_open);
    let pointer = ratatui::layout::Position::new(mouse.column, mouse.row);
    if mouse.kind == crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left)
        && layout.tabs.contains(pointer)
    {
        for (tab, rect) in tab_hitboxes(layout.tabs, counts, layout.narrow) {
            if rect.contains(pointer) {
                app.apply_filter_preserving_selection(|filter| filter.tab = tab);
                return;
            }
        }
    }

    let Some(visible) = app.visible_state() else {
        return;
    };
    let visible_len = visible.rows.len();
    let is_package_disclosure = mouse.column >= layout.list.x.saturating_add(1)
        && mouse.column <= layout.list.x.saturating_add(3)
        && layout
            .list_row_at(
                mouse.column,
                mouse.row,
                app.list_state.offset(),
                visible_len,
            )
            .and_then(|row| visible.rows.get(row))
            .is_some_and(|entry| match entry {
                super::dashboard::DashboardRow::Package { .. } => true,
                super::dashboard::DashboardRow::File { .. } => false,
            });
    let row_hit = layout.list_row_at(
        mouse.column,
        mouse.row,
        app.list_state.offset(),
        visible_len,
    );
    drop(visible);

    match mouse.kind {
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            if let Some(row) = row_hit {
                app.list_state.select(Some(row));
                if is_package_disclosure {
                    app.toggle_selected_package();
                }
            }
        }
        crossterm::event::MouseEventKind::ScrollUp if layout.list.contains(pointer) => {
            app.select_delta(-1);
        }
        crossterm::event::MouseEventKind::ScrollDown if layout.list.contains(pointer) => {
            app.select_delta(1);
        }
        _ => {}
    }
}

fn submit_attached_urls(
    remote_actions: &mut RemoteActionTarget,
    text: &str,
    staged: bool,
    app: &mut AttachedDashboard,
) {
    if text.trim().is_empty() {
        return;
    }
    remote_actions.spawn_post(
        "urls",
        Some(serde_json::json!({ "text": text, "staged": staged })),
        Some(if staged {
            "Staging URLs".to_string()
        } else {
            "Adding URLs".to_string()
        }),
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

fn cycle_attached_priority(remote_actions: &mut RemoteActionTarget, app: &mut AttachedDashboard) {
    let Some((package_id, next_priority)) = app.visible_state().and_then(|visible| {
        let row = visible.rows.get(app.list_state.selected()?)?;
        let package_id = match row {
            super::dashboard::DashboardRow::Package { package_id }
            | super::dashboard::DashboardRow::File {
                package_id: Some(package_id),
                ..
            } => package_id.clone(),
            super::dashboard::DashboardRow::File {
                package_id: None, ..
            } => return None,
        };
        let current = visible
            .packages
            .iter()
            .find(|package| package.id == package_id)
            .map_or(crate::core::PackagePriority::Normal, |package| {
                package.priority
            });
        Some((package_id, current.cycle()))
    }) else {
        set_attached_status(app, "Select a package row first".to_string());
        return;
    };
    let label = next_priority.label();
    remote_actions.spawn_post(
        "priority",
        Some(serde_json::json!({ "id": package_id, "priority": next_priority })),
        Some(format!("Setting priority to {label}")),
        "Priority update failed".into(),
        move |_response| async move { format!("Package priority set to {label}") },
        app,
    );
}

fn cycle_attached_duplicate_policy(
    remote_actions: &mut RemoteActionTarget,
    app: &mut AttachedDashboard,
) {
    let Some(state) = app.state.as_ref() else {
        set_attached_status(app, "Not connected to dashboard".to_string());
        return;
    };
    let next_policy = match state.config.effective_duplicate_policy() {
        crate::config::DuplicatePolicy::Skip => crate::config::DuplicatePolicy::Rename,
        crate::config::DuplicatePolicy::Rename => crate::config::DuplicatePolicy::Overwrite,
        crate::config::DuplicatePolicy::Overwrite => crate::config::DuplicatePolicy::Skip,
    };
    let (wire_value, label) = match next_policy {
        crate::config::DuplicatePolicy::Skip => ("skip", "Skip"),
        crate::config::DuplicatePolicy::Rename => ("rename", "Rename"),
        crate::config::DuplicatePolicy::Overwrite => ("overwrite", "Overwrite"),
    };
    remote_actions.spawn_post(
        "config",
        Some(serde_json::json!({ "duplicate_policy": wire_value })),
        Some(format!("Saving duplicate policy {label}")),
        "Configuration update failed".into(),
        move |_response| async move { format!("Duplicate policy: {label}") },
        app,
    );
}

fn selected_target(app: &AttachedDashboard) -> Option<(String, String)> {
    let visible = app.visible_state()?;
    let row = visible.rows.get(app.list_state.selected()?)?;
    match row {
        super::dashboard::DashboardRow::Package { package_id } => {
            let label = visible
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
            let label = visible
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
    let index = app.list_state.selected()?;
    let target = if app.filter.is_active() {
        let visible = filtered_snapshot_view(state, app.filter.tab, app.filter.input.value());
        visible
            .rows
            .get(index)
            .and_then(|row| state.rows.iter().find(|candidate| *candidate == row))?
    } else {
        state.rows.get(index)?
    };
    match target {
        super::dashboard::DashboardRow::Package { package_id } => Some(package_id.as_str()),
        super::dashboard::DashboardRow::File { file_id, .. } => Some(file_id.as_str()),
    }
}

fn spawn_selected_remote_action(
    remote_actions: &mut RemoteActionTarget,
    action: RemoteAction,
    app: &mut AttachedDashboard,
) {
    let Some(body) = selected_id(app).map(|id| serde_json::json!({ "id": id })) else {
        if app.state.is_none() {
            set_attached_status(app, "Not connected to dashboard".to_string());
        } else {
            set_attached_status(app, "Select a row first".to_string());
        }
        return;
    };
    spawn_remote_action_body(remote_actions, action, Some(body), app);
}

fn spawn_remote_action(
    remote_actions: &mut RemoteActionTarget,
    action: RemoteAction,
    id: Option<&str>,
    app: &mut AttachedDashboard,
) {
    if action != RemoteAction::Pause && id.is_none() {
        if app.state.is_none() {
            set_attached_status(app, "Not connected to dashboard".to_string());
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
    action: RemoteAction,
    body: Option<serde_json::Value>,
    app: &mut AttachedDashboard,
) {
    let endpoint = action.endpoint();
    let pending_status = format!("Sending {endpoint}");
    remote_actions.spawn_post(
        endpoint,
        body,
        Some(pending_status),
        format!("{endpoint} failed").into(),
        move |_response| async move { format!("{endpoint} accepted") },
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
    app.status = super::app::StatusBanner::alert(status);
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
            state: Some(Arc::new({
                let mut state =
                    DownloadDashboardState::empty(DashboardUiMode::Attached, "ready", Some(9723));
                state
                    .rows
                    .push(super::super::dashboard::DashboardRow::File {
                        package_id: Some("package".to_string()),
                        file_id: "file.bin".to_string(),
                    });
                state
            })),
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
            state: Some(Arc::new(DownloadDashboardState::empty(
                DashboardUiMode::Attached,
                "ready",
                Some(9723),
            ))),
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
            DownloadDashboardState::empty(DashboardUiMode::Attached, "ready", Some(9723));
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
                ..Default::default()
            });
        state.files.push(super::super::dashboard::DashboardFileRow {
            id: "first.bin".to_string(),
            package_id: Some("pkg".to_string()),
            name: "first.bin".to_string(),
            size: 10,
            downloaded: 0,
            speed: 0,
            status: super::super::dashboard::DashboardFileStatus::Downloading,
            ..Default::default()
        });
        state.files.push(super::super::dashboard::DashboardFileRow {
            id: "second.bin".to_string(),
            package_id: Some("pkg".to_string()),
            name: "second.bin".to_string(),
            size: 20,
            downloaded: 0,
            speed: 0,
            status: super::super::dashboard::DashboardFileStatus::Queued,
            ..Default::default()
        });
        state
            .rows
            .push(super::super::dashboard::DashboardRow::Package {
                package_id: "pkg".to_string(),
            });
        let mut dashboard = AttachedDashboard {
            state: Some(Arc::new(state)),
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
    fn attached_disconnected_state_blocks_mutating_keys() {
        let mut dashboard = AttachedDashboard::default();
        let initial_status = dashboard.status.clone();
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
    fn attached_navigation_scrolling_and_package_toggle() {
        let mut dashboard = collapsed_package_dashboard();
        dashboard.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let list = super::super::dashboard::dashboard_layout(dashboard.terminal_area).list;

        // Expand package with Enter.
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

        // Mouse wheel and click selection work.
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

        // Disclosure click on row 0 collapses package.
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
        let list = super::super::dashboard::dashboard_layout(dashboard.terminal_area).list;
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

        press(&mut dashboard, KeyCode::Enter);
        let state = dashboard.state.as_ref().expect("dashboard state");
        assert!(!state.packages[0].expanded);
        assert_eq!(state.rows.len(), 1);
    }

    #[test]
    fn attached_expansion_survives_the_next_snapshot() {
        let mut dashboard = collapsed_package_dashboard();
        press(&mut dashboard, KeyCode::Enter);

        let mut refreshed = (**dashboard.state.as_ref().expect("expanded state")).clone();
        refreshed.rows = vec![super::super::dashboard::DashboardRow::Package {
            package_id: "pkg".to_string(),
        }];
        refreshed.packages[0].expanded = false;
        dashboard.replace_state(Arc::new(refreshed));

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
        let mut reordered = (**dashboard.state.as_ref().unwrap()).clone();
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
        dashboard.replace_state(Arc::new(reordered));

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
    fn dashboard_request_includes_the_attach_api_key() {
        let key = ApiKey::new("secret").expect("valid API key");
        let request = dashboard_request(
            "ws://127.0.0.1:9723/api/dashboard",
            &AttachConfig::from_api_key(Some(key)),
        )
        .expect("valid API key should build a websocket request");
        assert_eq!(request.headers().get("x-api-key").unwrap(), "secret");
    }

    #[test]
    fn dashboard_state_from_text_message_parses_json_snapshot() {
        let state = DownloadDashboardState::empty(DashboardUiMode::Attached, "ready", Some(9723));
        let message = Message::Text(serde_json::to_string(&state).unwrap().into());

        let parsed = dashboard_state_from_message(message)
            .expect("message should parse")
            .expect("text message should produce state");

        assert_eq!(parsed.status, "ready");
    }

    #[test]
    fn dashboard_state_from_binary_message_parses_postcard_snapshot() {
        let state =
            DownloadDashboardState::empty(DashboardUiMode::Attached, "binary ready", Some(9723));
        let message = Message::Binary(
            crate::tui::dashboard::dashboard_state_to_postcard(&state)
                .unwrap()
                .into(),
        );

        let parsed = dashboard_state_from_message(message)
            .expect("message should parse")
            .expect("binary message should produce state");

        assert_eq!(parsed.status, "binary ready");
    }

    #[test]
    fn attached_filter_tabs_search_inspector_and_viewports_work_cleanly() {
        let mut dashboard = collapsed_package_dashboard();
        dashboard.terminal_area = ratatui::layout::Rect::new(0, 0, 104, 30);

        let render_text = |dash: &mut AttachedDashboard, w: u16, h: u16| {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut term = ratatui::Terminal::new(backend).expect("terminal should init");
            let raw_state = dash.state.as_deref().unwrap();
            let visible = super::super::dashboard::filtered_snapshot_view(
                raw_state,
                dash.filter.tab,
                dash.filter.input.value(),
            );
            let counts = super::super::dashboard::snapshot_filter_counts(raw_state);
            let chrome = DashboardChrome {
                status_override: None,
                filter_tab: dash.filter.tab,
                filter_counts: counts,
                filter_query: dash.filter.input.value(),
                filter_editing: dash.filter.editing,
                filter_cursor: dash.filter.input.cursor(),
                inspector_open: dash.inspector_open,
                inspector_tab: dash.inspector_tab,
            };
            term.draw(|frame| {
                draw_dashboard(frame, &visible, &chrome, &mut dash.list_state);
                if matches!(dash.mode, AttachedMode::Inspector) {
                    super::super::draw::draw_dashboard_inspector_popup(
                        frame,
                        visible.as_ref(),
                        dash.inspector_tab,
                        dash.list_state.selected(),
                    );
                }
            })
            .expect("draw should succeed");
            term.backend()
                .buffer()
                .content
                .iter()
                .map(ratatui::buffer::Cell::symbol)
                .collect::<String>()
        };

        // Toggle wide inspector drawer and inspect item
        press(&mut dashboard, KeyCode::Char('i'));
        assert!(dashboard.inspector_open);
        let wide_text = render_text(&mut dashboard, 104, 30);
        assert!(wide_text.contains("Inspector: Package"));

        // Switch to Failed tab (0 failed -> empty list message)
        press(&mut dashboard, KeyCode::Char('5'));
        assert_eq!(dashboard.filter.tab, FilterTab::Failed);
        assert_eq!(dashboard.visible_state().unwrap().rows.len(), 0);

        // Esc clears filter back to All
        press(&mut dashboard, KeyCode::Esc);
        assert_eq!(dashboard.filter.tab, FilterTab::All);
        assert_eq!(dashboard.visible_state().unwrap().rows.len(), 1);

        // Narrow terminal renders inspector as centered popup, and tiny 20x16 does not panic
        dashboard.inspector_open = false;
        dashboard.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        press(&mut dashboard, KeyCode::Char('i'));
        assert!(matches!(dashboard.mode, AttachedMode::Inspector));
        let narrow_text = render_text(&mut dashboard, 80, 24);
        assert!(narrow_text.contains("Inspector (Tab: switch"));
        let _tiny = render_text(&mut dashboard, 20, 16);

        // Close inspector, switch to Staged tab (6), and toggle Help popup (?)
        press(&mut dashboard, KeyCode::Esc);
        press(&mut dashboard, KeyCode::Char('6'));
        assert_eq!(dashboard.filter.tab, FilterTab::Staged);
        press(&mut dashboard, KeyCode::Char('?'));
        assert!(matches!(dashboard.mode, AttachedMode::Help));
        press(&mut dashboard, KeyCode::Char('?'));
        assert!(matches!(dashboard.mode, AttachedMode::Browsing));
    }
}
