use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt as _;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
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
const ATTACHED_STATUS_TTL: Duration = Duration::from_secs(4);

enum DashboardReaderMessage {
    State(Box<DownloadDashboardState>),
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

pub fn parse_loopback_addr(value: &str) -> Result<SocketAddr, String> {
    crate::config::parse_loopback_addr(value)
}

#[must_use]
pub fn socket_host(addr: SocketAddr) -> String {
    addr.ip().to_string()
}

#[expect(
    clippy::future_not_send,
    reason = "The attached dashboard future owns terminal state on its local task"
)]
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
            tokio::select! {
                () = &mut shutdown => app.should_quit = true,
                input_result = input.recv_result() => {
                    if let Err(error) = handle_attached_input_result(
                        &mut app,
                        input_result,
                        &mut remote_actions,
                    ) {
                        dashboard_error = Some(error);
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
                        let error = io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "dashboard reader stopped unexpectedly",
                        );
                        app.status = super::app::StatusBanner::Persistent(error.to_string());
                        dashboard_error = Some(error);
                        app.should_quit = true;
                    }
                },
            }

            if app.should_quit {
                break;
            }

            draw_attached_dashboard(&mut terminal, &mut app, addr)?;
        }

        terminal.show_cursor()?;
        dashboard_error.map_or(Ok(()), Err)
    }
    .await;

    let reader_result = dashboard_reader.shutdown().await;
    match (loop_result, reader_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(loop_error), Err(reader_error)) => Err(io::Error::other(format!(
            "{loop_error}; dashboard reader cleanup failed: {reader_error}"
        ))),
    }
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
                let mut state = state.clone();
                if let Some(alert) = app.status.active_alert_at(std::time::Instant::now()) {
                    state.status = alert.to_string();
                } else {
                    app.status.clear();
                }
                let chrome = match &app.mode {
                    AttachedMode::AddingUrls(input) => DashboardChrome {
                        url_input: input.value(),
                        url_input_cursor: input.cursor(),
                        url_input_active: true,
                    },
                    AttachedMode::Browsing | AttachedMode::Confirming(_) => {
                        DashboardChrome::read_only()
                    }
                };
                draw_dashboard(frame, &state, &chrome, &mut app.list_state);
                if let AttachedMode::Confirming(confirmation) = &app.mode {
                    draw_attached_confirmation(frame, confirmation);
                }
            } else {
                let mut state = DownloadDashboardState::empty(
                    DashboardUiMode::Attached,
                    false,
                    "Connecting...",
                    Some(addr.port()),
                );
                state.status = app.status.as_str().to_string();
                draw_dashboard(
                    frame,
                    &state,
                    &DashboardChrome::read_only(),
                    &mut app.list_state,
                );
            }
        })
        .map(|_| ())
}

fn draw_attached_confirmation(frame: &mut ratatui::Frame, confirmation: &AttachedConfirmation) {
    let area = centered_rect(58, 7, frame.area());
    frame.render_widget(Clear, area);
    let label = match confirmation.kind {
        AttachedConfirmationKind::Delete => "Delete",
        AttachedConfirmationKind::Reset => "Reset",
    };
    let target = confirmation.target_label.as_str();
    let block = Block::default()
        .title(" Confirm ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!("{label} {target}?"),
            Style::default().fg(Color::White),
        )))
        .alignment(Alignment::Center),
        sections[0],
    );
    frame.render_widget(
        Paragraph::new("y/Enter: confirm   n/Esc: cancel")
            .style(Style::default().fg(Color::DarkGray))
            .alignment(Alignment::Center),
        sections[1],
    );
}

fn centered_rect(width: u16, height: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(height),
            Constraint::Min(0),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(width),
            Constraint::Min(0),
        ])
        .split(vertical[1])[1]
}

struct DashboardReader {
    receiver: tokio::sync::mpsc::UnboundedReceiver<DashboardReaderMessage>,
    status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

impl DashboardReader {
    async fn shutdown(self) -> io::Result<()> {
        self.cancel.cancel();
        let mut task = self.task;
        match timeout(DASHBOARD_READER_SHUTDOWN_TIMEOUT, &mut task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(io::Error::other(format!(
                "dashboard reader task failed: {error}"
            ))),
            Err(_) => {
                task.abort();
                let _ = task.await;
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "dashboard reader did not shut down before the deadline",
                ))
            }
        }
    }
}

fn spawn_dashboard_reader(addr: SocketAddr, config: AttachConfig) -> DashboardReader {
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
            match dashboard_reader_session(&ws_url, &config, &tx, &task_cancel).await {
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
        receiver: rx,
        status_tx,
        cancel,
        task,
    }
}

async fn dashboard_reader_session(
    ws_url: &str,
    config: &AttachConfig,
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
        tx.send(DashboardReaderMessage::State(Box::new(state)))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "dashboard receiver closed"))?;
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
}

impl RemoteActionTarget {
    const fn new(
        addr: SocketAddr,
        api_key: Option<ApiKey>,
        status_tx: tokio::sync::mpsc::UnboundedSender<DashboardReaderMessage>,
    ) -> Self {
        Self {
            addr,
            api_key,
            status_tx,
            http_client: None,
        }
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
        DashboardReaderMessage::State(state) => {
            app.replace_state(*state);
        }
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
                    let cleaned = text.replace(['\n', '\r'], " ");
                    for ch in cleaned.chars() {
                        input.handle(tui_input::InputRequest::InsertChar(ch));
                    }
                } else {
                    submit_attached_urls(remote_actions, text.clone(), app);
                }
            }
        }
        Event::Mouse(mouse) => {
            if !attached_read_only(app) && !app.mode.is_confirming() {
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
    match &mut app.mode {
        AttachedMode::AddingUrls(_) => {
            handle_attached_url_input(app, key, remote_actions);
            return;
        }
        AttachedMode::Confirming(confirmation) => {
            let confirmation = confirmation.clone();
            handle_attached_confirmation_key(app, key, confirmation, remote_actions);
            return;
        }
        AttachedMode::Browsing => {}
    }
    if modifiers.contains(KeyModifiers::CONTROL) && *code == KeyCode::Char('c') {
        app.should_quit = true;
        return;
    }
    let read_only = attached_read_only(app);
    let is_quit = *code == KeyCode::Char('q') || *code == KeyCode::Esc;
    if read_only && !is_quit {
        return;
    }
    if let Some(command) = super::input::decode_download_key(*code, *modifiers) {
        match command {
            super::input::DownloadKeyCommand::Retry => {
                spawn_remote_action(remote_actions, "retry", selected_id(app), app);
            }
            super::input::DownloadKeyCommand::Reset => {
                open_attached_confirmation(app, AttachedConfirmationKind::Reset);
            }
            super::input::DownloadKeyCommand::Reverify => {
                spawn_remote_action(remote_actions, "reverify", selected_id(app), app);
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
            let text = match std::mem::take(&mut app.mode) {
                AttachedMode::AddingUrls(input) => input.value().to_string(),
                AttachedMode::Browsing | AttachedMode::Confirming(_) => String::new(),
            };
            submit_attached_urls(remote_actions, text, app);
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
    confirmation: AttachedConfirmation,
    remote_actions: &mut RemoteActionTarget,
) {
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => {
            app.mode = AttachedMode::Browsing;
            let endpoint = match confirmation.kind {
                AttachedConfirmationKind::Delete => "delete",
                AttachedConfirmationKind::Reset => "reset",
            };
            spawn_remote_action(remote_actions, endpoint, Some(confirmation.target_id), app);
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
    let list = super::dashboard::dashboard_layout(terminal_area).list_inner;
    if mouse.column < list.x
        || mouse.column >= list.x.saturating_add(list.width)
        || mouse.row < list.y
        || mouse.row >= list.y.saturating_add(list.height)
    {
        return;
    }
    let row = usize::from(mouse.row - list.y) + app.list_state.offset();
    if row >= state.rows.len() {
        return;
    }
    match mouse.kind {
        crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
            app.list_state.select(Some(row));
        }
        crossterm::event::MouseEventKind::ScrollUp => app.select_delta(-1),
        crossterm::event::MouseEventKind::ScrollDown => app.select_delta(1),
        _ => {}
    }
}

fn submit_attached_urls(
    remote_actions: &mut RemoteActionTarget,
    text: String,
    app: &mut AttachedDashboard,
) {
    if attached_read_only(app) {
        set_attached_status(app, "Connected dashboard is read-only".to_string());
        return;
    }
    if text.trim().is_empty() {
        return;
    }
    let client = match remote_actions.http_client() {
        Ok(client) => client,
        Err(error) => {
            set_attached_status(app, format!("URL submission failed: {error}"));
            return;
        }
    };
    let url = format!("http://{}/api/urls", remote_actions.addr);
    let api_key = remote_actions.api_key.clone();
    let status_tx = remote_actions.status_tx.clone();
    set_attached_status(app, "Adding URLs".to_string());
    tokio::spawn(async move {
        let request = api_key.as_ref().map_or_else(
            || client.post(&url),
            |key| client.post(&url).header("x-api-key", key.expose_secret()),
        );
        let result = request
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await;
        let status = match result {
            Ok(response) if response.status().is_success() => {
                match response.json::<serde_json::Value>().await {
                    Ok(body) => format!("Added {} URL(s)", body["count"].as_u64().unwrap_or(0)),
                    Err(error) => format!("URL submission failed: {error}"),
                }
            }
            Ok(response) => format!("URL submission failed: HTTP {}", response.status()),
            Err(error) => format!("URL submission failed: {error}"),
        };
        let _ = status_tx.send(DashboardReaderMessage::Status(status));
    });
}

fn toggle_attached_overwrite(remote_actions: &mut RemoteActionTarget, app: &mut AttachedDashboard) {
    if attached_read_only(app) {
        set_attached_status(app, "Connected dashboard is read-only".to_string());
        return;
    }
    let Some(state) = app.state.as_ref() else {
        return;
    };
    let force_overwrite = !state.config.force_overwrite;
    let client = match remote_actions.http_client() {
        Ok(client) => client,
        Err(error) => {
            set_attached_status(app, format!("Configuration update failed: {error}"));
            return;
        }
    };
    let url = format!("http://{}/api/config", remote_actions.addr);
    let api_key = remote_actions.api_key.clone();
    let status_tx = remote_actions.status_tx.clone();
    set_attached_status(
        app,
        format!(
            "Saving overwrite {}",
            if force_overwrite { "on" } else { "off" }
        ),
    );
    tokio::spawn(async move {
        let request = api_key.as_ref().map_or_else(
            || client.post(&url),
            |key| client.post(&url).header("x-api-key", key.expose_secret()),
        );
        let result = request
            .json(&serde_json::json!({ "force_overwrite": force_overwrite }))
            .send()
            .await;
        let status = match result {
            Ok(response) if response.status().is_success() => {
                format!(
                    "Overwrite {}",
                    if force_overwrite {
                        "enabled"
                    } else {
                        "disabled"
                    }
                )
            }
            Ok(response) => format!("Configuration update failed: HTTP {}", response.status()),
            Err(error) => format!("Configuration update failed: {error}"),
        };
        let _ = status_tx.send(DashboardReaderMessage::Status(status));
    });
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

fn selected_id(app: &AttachedDashboard) -> Option<String> {
    selected_target(app).map(|(id, _)| id)
}

fn spawn_remote_action(
    remote_actions: &mut RemoteActionTarget,
    action: &'static str,
    id: Option<String>,
    app: &mut AttachedDashboard,
) {
    if attached_read_only(app) {
        set_attached_status(app, "Connected dashboard is read-only".to_string());
        return;
    }
    if action != "pause" && id.is_none() {
        set_attached_status(app, "Select a row first".to_string());
        return;
    }
    set_attached_status(app, format!("Sending {action}"));
    let client = match remote_actions.http_client() {
        Ok(client) => client,
        Err(error) => {
            let _ = remote_actions
                .status_tx
                .send(DashboardReaderMessage::Status(format!(
                    "{action} failed: {error}"
                )));
            return;
        }
    };
    let url = format!("http://{}/api/{action}", remote_actions.addr);
    let api_key = remote_actions.api_key.clone();
    let status_tx = remote_actions.status_tx.clone();
    tokio::spawn(async move {
        let request = api_key.as_ref().map_or_else(
            || client.post(&url),
            |key| client.post(&url).header("x-api-key", key.expose_secret()),
        );
        let result = match id {
            Some(id) => request.json(&serde_json::json!({ "id": id })).send().await,
            None => request.send().await,
        };
        let status = match result {
            Ok(response) if response.status().is_success() => {
                format!("{action} accepted")
            }
            Ok(response) => format!("{action} failed: HTTP {}", response.status()),
            Err(error) => {
                log::error!("remote TUI action failed: {error}");
                format!("{action} failed: {error}")
            }
        };
        let _ = status_tx.send(DashboardReaderMessage::Status(status));
    });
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
        assert!(parse_loopback_addr("127.0.0.1:9723").is_ok());
        assert!(parse_loopback_addr("[::1]:9723").is_ok());
        assert!(parse_loopback_addr("0.0.0.0:9723").is_err());
        assert!(parse_loopback_addr("192.168.1.10:9723").is_err());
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
        assert!(dashboard.mode.is_browsing());
        assert_eq!(dashboard.status, initial_status);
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
