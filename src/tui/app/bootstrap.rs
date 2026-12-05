use std::borrow::Cow;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(test)]
#[path = "tests_bootstrap.rs"]
mod tests;

use indexmap::IndexMap;
use ratatui::widgets::ListState;
use rustc_hash::FxHashSet;
use tokio::sync::{mpsc, watch};

#[cfg(test)]
use crate::DownloadConfig;
use crate::config::{ApiKey, CredentialKey, prepare_download_root};
use crate::{
    ServiceConfig,
    core::{DownloadState, SavedMegaSession, SessionMeta},
};

use crate::tui::dashboard::{DashboardUiMode, SharedDashboardSnapshot};

use super::{
    ApiMode, App, AuthState, DownloadEvent, FileIdMap, FileUiMap, NoCredentialsFallback,
    PackageExpansionOverrides, Popup, SharedAppState, SharedStateChannels, UiAction,
};
use crate::tui::event::DownloadRequest;
use crate::tui::event::{DownloadEventSender, LoginOutcome};

const AUTO_LOGIN_IDLE_DELAY: Duration = Duration::from_millis(750);

fn fail_login(tx: &DownloadEventSender, error: impl Into<String>, clear_saved_session: bool) {
    let _ = tx.send(DownloadEvent::LoginResult(LoginOutcome::Failure {
        error: error.into(),
        clear_saved_session,
    }));
}

async fn finalize_background_auth(
    client: mega::Client,
    email: &str,
    credential_key: Option<&CredentialKey>,
    http: reqwest::Client,
    client_tx: tokio::sync::oneshot::Sender<super::super::event::AuthenticatedClient>,
    event_tx: &DownloadEventSender,
    clear_saved_session: bool,
) {
    let saved_session = client
        .serialize_session()
        .await
        .ok()
        .zip(credential_key)
        .map(|(session, key)| SavedMegaSession::encrypt(email, &session, key));
    let _ = client_tx.send(super::super::event::AuthenticatedClient::new(client, http));
    let _ = event_tx.send(DownloadEvent::LoginResult(LoginOutcome::Success {
        saved_session,
        clear_saved_session,
    }));
}

fn parse_api_port_override(raw: Option<&str>) -> Option<u16> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u16>().ok())
}

fn state_dir_service_config_path() -> PathBuf {
    crate::config::state_config_path()
}

fn default_service_config_path() -> PathBuf {
    env::current_dir().map_or_else(
        |_| state_dir_service_config_path(),
        |dir| lexical_user_path(dir).join(crate::config::CONFIG_FILE_NAME),
    )
}

fn lexical_user_path(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Ok(path) = path.strip_prefix("/private") {
        return PathBuf::from("/").join(path);
    }
    path
}

fn distinct_fallback_service_config_path(primary: &Path) -> Option<PathBuf> {
    let fallback = state_dir_service_config_path();
    (fallback != primary).then_some(fallback)
}

impl App {
    fn credential_config_path(&self) -> Cow<'_, Path> {
        self.persist_config_path.as_deref().map_or_else(
            || Cow::Owned(state_dir_service_config_path()),
            Cow::Borrowed,
        )
    }

    pub(crate) fn persisted_credential_key(&self) -> io::Result<CredentialKey> {
        let config_path = self.credential_config_path();
        ServiceConfig::load_or_create_credential_key(&config_path)
    }

    pub(crate) fn session_credential_key(
        &self,
        credentials: &crate::core::SavedCredentials,
    ) -> io::Result<CredentialKey> {
        let path = self.credential_config_path();
        ServiceConfig::load_resume_key(credentials, &path)
    }

    pub fn new<E>(api_port: u16, event_tx: E, quit_enabled: bool) -> Self
    where
        E: Into<DownloadEventSender>,
    {
        let (url_tx, url_rx) = mpsc::channel::<DownloadRequest>(64);
        let (pause_tx, pause_rx) = watch::channel(false);
        let (token_tx, token_rx) = mpsc::channel::<super::TokenMessage>(256);
        Self {
            popup: super::Popup::None,
            should_quit: false,
            quit_policy: super::QuitPolicy::from_bool(quit_enabled),
            login: super::LoginState::new(),
            auth: AuthState::Unauthenticated,
            saved_mega_session: None,
            last_user_activity: Instant::now(),
            url_input: tui_input::Input::default(),
            filter: super::FilterState::new(),
            inspector_open: false,
            inspector_tab: crate::tui::dashboard::InspectorTab::Overview,
            last_terminal_width: 104,
            cached_visible_rows: Vec::new(),
            cached_visible_rows_key: None,
            visible_rows_revision: 0,
            dashboard_revision: 0,
            dashboard_snapshot_cache_key: None,
            dashboard_snapshot_cache: SharedDashboardSnapshot::default(),
            overlay_files: IndexMap::new(),
            deleted_url_tombstones: FxHashSet::default(),
            staged_urls: FxHashSet::default(),
            file_ui: FileUiMap::default(),
            queued_file_effects: IndexMap::new(),
            pending_url_submissions: rustc_hash::FxHashSet::default(),
            pending_url_batches: Vec::new(),
            file_list_state: ListState::default(),
            expansion_overrides: PackageExpansionOverrides::default(),
            sort: super::SortState::new(),
            current_speed: 0,
            aggregate_rate: super::progress::transfer_rate_estimator(),
            status: super::StatusBanner::default(),
            paused: false,
            config: super::ConfigState::new(),
            watch_config: crate::config::WatchConfig::default(),
            archive_config: crate::config::ArchiveConfig::default(),
            archive_passwords: std::sync::Arc::new(Vec::new()),
            webhook_runner: None,
            notified_package_outcomes: rustc_hash::FxHashMap::default(),
            package_extraction_status: rustc_hash::FxHashMap::default(),
            bandwidth_limiter: std::sync::Arc::new(crate::download::BandwidthLimiter::new(None)),
            disk_available_bytes: None,
            low_disk_paused: false,
            event_tx: event_tx.into(),
            url_tx,
            pause_tx,
            token_rx,
            download_task: super::runtime::DownloadTaskLifecycle::new(
                super::runtime::PendingDownloadChannels {
                    url_rx,
                    pause_rx,
                    token_tx,
                },
            ),
            file_runtime: FileIdMap::default(),
            next_verification_operation_id: 1,
            session_active: false,
            session_persistence: super::SessionPersistence::new(),
            core_state: DownloadState::new(SessionMeta::new()),
            api: ApiMode::from_configured_port(api_port),
            api_key: None,
            persist_config_path: None,
            cpu_usage: 0.0,
            last_tick: Instant::now(),
            memory_rss: 0,
            batch: super::BatchState::default(),
            #[cfg(test)]
            visible_sync_count: 0,
            #[cfg(test)]
            session_persist_count: 0,
        }
    }

    pub(crate) fn new_with_optional_service_config<E>(
        event_tx: E,
        quit_enabled: bool,
        config_path: Option<&Path>,
        default_api_port: u16,
    ) -> io::Result<(Self, String, u16)>
    where
        E: Into<DownloadEventSender>,
    {
        if let Some(path) = config_path {
            let path = absolute_config_path(path)?;
            let mut app = Self::new(0, event_tx, quit_enabled);
            app.persist_config_path = Some(path.clone());
            let (host, port) = app.apply_service_config(&path)?;
            app.api = ApiMode::from_configured_port(port);
            return Ok((app, host, port));
        }

        let env_api_port = parse_api_port_override(env::var("OCTO_API_PORT").ok().as_deref());
        let fallback_api_port = env_api_port.unwrap_or(default_api_port);
        let config_path = default_service_config_path();
        let fallback_config_path = distinct_fallback_service_config_path(&config_path);
        let mut app = Self::new(fallback_api_port, event_tx, quit_enabled);
        app.persist_config_path = Some(config_path.clone());

        let selected = if config_path.exists() {
            Some((config_path, fallback_config_path))
        } else if let Some(fallback) = fallback_config_path
            && fallback.exists()
        {
            app.persist_config_path = Some(fallback.clone());
            Some((fallback, None))
        } else {
            None
        };
        if let Some((active_path, credential_fallback)) = selected {
            let (host, configured_port) = app.apply_service_config(&active_path)?;
            if !app.login.has_credentials()
                && let Some(fallback) = credential_fallback.as_deref()
            {
                app.load_missing_credentials_from_config(fallback)?;
            }
            let port = env_api_port.unwrap_or(configured_port);
            app.api = ApiMode::from_configured_port(port);
            return Ok((app, host, port));
        }

        Ok((app, "127.0.0.1".to_string(), fallback_api_port))
    }

    pub(crate) fn require_credentials(&self, config_path: &Path) -> io::Result<()> {
        if self.login.has_credentials() {
            return Ok(());
        }

        log::error!(
            "No credentials configured. Edit {} and set email/password under [credentials], then restart.",
            config_path.display()
        );
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("No credentials in {}", config_path.display()),
        ))
    }

    pub(crate) fn prepare_interactive_startup(&mut self) {
        self.resume_latest_session();
        self.load_credentials_from_env();
    }

    pub(crate) fn prepare_headless_startup(&mut self) -> io::Result<()> {
        self.load_credentials_from_env();
        let config_path = self
            .persist_config_path
            .as_deref()
            .map_or_else(|| Cow::Owned(default_service_config_path()), Cow::Borrowed);
        self.require_credentials(&config_path)?;
        self.resume_latest_session();
        self.auto_login(NoCredentialsFallback::Silent);
        Ok(())
    }

    pub(crate) fn note_user_activity(&mut self) {
        self.last_user_activity = Instant::now();
        if let AuthState::Deferred { deadline, .. } = &mut self.auth {
            *deadline = self.last_user_activity + AUTO_LOGIN_IDLE_DELAY;
        }
    }

    pub(crate) fn schedule_auto_login(&mut self, fallback: NoCredentialsFallback) {
        if self.is_authenticated() || self.is_logging_in() || self.download_task.has_started() {
            return;
        }
        let existing_fallback = match &self.auth {
            AuthState::Deferred { fallback, .. } => Some(*fallback),
            _ => None,
        };
        let next_fallback = match (existing_fallback, fallback) {
            (Some(NoCredentialsFallback::ShowPopup), _) | (_, NoCredentialsFallback::ShowPopup) => {
                NoCredentialsFallback::ShowPopup
            }
            _ => NoCredentialsFallback::Silent,
        };
        self.auth = AuthState::Deferred {
            fallback: next_fallback,
            deadline: self.last_user_activity + AUTO_LOGIN_IDLE_DELAY,
        };
    }

    pub(crate) fn poll_deferred_auto_login(&mut self) -> bool {
        if self.is_authenticated() || self.is_logging_in() || self.download_task.has_started() {
            if self.auth.is_deferred() {
                self.clear_deferred_auto_login();
            }
            return false;
        }
        let AuthState::Deferred { fallback, deadline } = self.auth else {
            return false;
        };
        if Instant::now() < deadline || self.filter.editing || self.popup != Popup::None {
            return false;
        }
        self.auth = AuthState::Unauthenticated;
        self.auto_login(fallback)
    }

    fn clear_deferred_auto_login(&mut self) {
        if self.auth.is_deferred() {
            self.auth = AuthState::Unauthenticated;
        }
    }

    fn matching_saved_mega_session(&self) -> Option<(String, String)> {
        let key = self.persisted_credential_key().ok()?;
        let saved = self.saved_mega_session.as_ref()?.decrypt_with_key(&key)?;
        if self.login.has_credentials() && !saved.0.eq_ignore_ascii_case(self.login.email()) {
            return None;
        }
        Some(saved)
    }

    pub(crate) fn shared_state_channels(
        &self,
        enabled: bool,
        ui_mode: DashboardUiMode,
    ) -> Result<SharedStateChannels, postcard::Error> {
        let (action_tx, action_rx) = mpsc::channel::<UiAction>(64);
        let initial_state = if enabled {
            SharedDashboardSnapshot {
                binary: bytes::Bytes::from(self.dashboard_postcard(ui_mode)?),
                targets: std::sync::Arc::new(self.target_index()),
            }
        } else {
            SharedDashboardSnapshot::default()
        };
        let (state_tx, state_rx) = watch::channel(initial_state);
        let shared_state = enabled.then_some(SharedAppState {
            action_tx,
            state_rx,
        });
        Ok(SharedStateChannels {
            action_rx,
            state_tx,
            shared_state,
        })
    }

    pub(crate) async fn start_api_server(
        &self,
        host: &str,
        port: u16,
        bookmarklet_host: Option<&str>,
        shared_state: SharedAppState,
        remote_tui_stream: bool,
    ) -> io::Result<super::super::api::ApiServerHandle> {
        super::super::api::start_api_server(
            host,
            port,
            bookmarklet_host,
            shared_state,
            remote_tui_stream,
            self.api_key.clone(),
        )
        .await
    }

    pub(crate) fn begin_login(&mut self) {
        self.clear_deferred_auto_login();
        self.begin_background_auth(None);
    }

    fn begin_background_auth(&mut self, resume_session: Option<(String, String)>) {
        if self.is_authenticated() || self.is_logging_in() || self.auth.has_pending_client_rx() {
            return;
        }

        self.login.error = None;
        self.set_status(if resume_session.is_some() {
            "Resuming saved session..."
        } else {
            "Logging in..."
        });
        let tx = self.event_tx.clone();
        let email = self.login.email().to_owned();
        let password = self.login.password().to_owned();
        let mfa = self.login.mfa_option().map(str::to_owned);
        let credential_key = self.persisted_credential_key().ok();
        let (client_tx, client_rx) = tokio::sync::oneshot::channel();
        self.auth = AuthState::LoggingIn { client_rx };

        tokio::spawn(async move {
            let mut clear_saved_session = false;
            let _ = tx.send(DownloadEvent::StatusMessage(if resume_session.is_some() {
                "Resuming saved session...".to_string()
            } else {
                "Logging in...".to_string()
            }));

            let http = match crate::download::build_http_client() {
                Ok(http) => http,
                Err(e) => {
                    fail_login(&tx, format!("Failed to build HTTP client: {e}"), false);
                    return;
                }
            };

            let build_client = || mega::Client::builder().build(http.clone());

            let mut mega_client = match build_client() {
                Ok(client) => client,
                Err(e) => {
                    fail_login(&tx, format!("Failed to create MEGA client: {e}"), false);
                    return;
                }
            };

            if let Some((session_email, serialized_session)) = resume_session {
                match mega_client.resume_session(&serialized_session).await {
                    Ok(()) => {
                        finalize_background_auth(
                            mega_client,
                            &session_email,
                            credential_key.as_ref(),
                            http,
                            client_tx,
                            &tx,
                            false,
                        )
                        .await;
                        return;
                    }
                    Err(_) => {
                        clear_saved_session = true;
                    }
                }

                mega_client = match build_client() {
                    Ok(client) => client,
                    Err(e) => {
                        fail_login(
                            &tx,
                            format!("Failed to create MEGA client: {e}"),
                            clear_saved_session,
                        );
                        return;
                    }
                };
            }

            if email.is_empty() || password.is_empty() {
                fail_login(&tx, "No saved credentials available", clear_saved_session);
                return;
            }

            if let Err(e) = mega_client.login(&email, &password, mfa.as_deref()).await {
                fail_login(&tx, e.to_string(), clear_saved_session);
                return;
            }

            finalize_background_auth(
                mega_client,
                &email,
                credential_key.as_ref(),
                http,
                client_tx,
                &tx,
                clear_saved_session,
            )
            .await;
        });
    }

    pub(crate) fn auto_login(&mut self, fallback: NoCredentialsFallback) -> bool {
        self.clear_deferred_auto_login();
        if let Some(saved_session) = self.matching_saved_mega_session() {
            self.begin_background_auth(Some(saved_session));
            true
        } else if self.login.has_credentials() {
            self.begin_background_auth(None);
            true
        } else {
            if fallback == NoCredentialsFallback::ShowPopup {
                self.popup = Popup::Login;
                return true;
            }
            false
        }
    }

    pub(crate) fn load_credentials_from_env(&mut self) {
        let email = env::var("MEGA_EMAIL").unwrap_or_default();
        let password = env::var("MEGA_PASSWORD").unwrap_or_default();
        let mfa = env::var("MEGA_MFA").unwrap_or_default();
        if !email.is_empty() || !password.is_empty() {
            log::info!("Using MEGA credentials from environment variables");
        }
        self.login
            .set_credentials_if_missing(&email, &password, &mfa);
    }

    fn load_missing_credentials_from_config(&mut self, config_path: &Path) -> io::Result<()> {
        if self.login.has_credentials() || !config_path.exists() {
            return Ok(());
        }

        let mut service_config = ServiceConfig::load(config_path)?;
        if !service_config.credentials.has_credentials() {
            return Ok(());
        }

        let key = service_config.ensure_credential_key();
        if let Some((email, password, mfa)) =
            service_config.credentials.decrypt_if_needed_with_key(&key)
        {
            log::info!("Loaded fallback credentials from {}", config_path.display());
            self.login
                .set_credentials_if_missing(&email, &password, &mfa);
            if self.api_key.is_none() {
                self.api_key = service_config.api.api_key.take();
            }
        } else {
            log::warn!(
                "Failed to decrypt fallback credentials from {}",
                config_path.display()
            );
        }

        Ok(())
    }

    fn apply_runtime_sections(
        &mut self,
        service_config: &mut ServiceConfig,
        key: &CredentialKey,
    ) -> bool {
        self.sync_effective_rate_limit();
        self.watch_config = service_config.watch.clone();
        let encrypted_archives = service_config
            .archives
            .encrypt_passwords_in_place_with_key(key);
        if encrypted_archives {
            log::info!("Encrypting plaintext archive passwords in config file");
        }
        self.archive_config = service_config.archives.clone();
        self.archive_passwords = std::sync::Arc::new(
            service_config
                .archives
                .decrypt_passwords_with_key(Some(key)),
        );
        self.webhook_runner =
            crate::webhooks::WebhookRunner::from_config(service_config.notifications.clone())
                .map(std::sync::Arc::new);
        self.api_key.clone_from(&service_config.api.api_key);
        encrypted_archives
    }

    pub(crate) fn apply_service_config(&mut self, config_path: &Path) -> io::Result<(String, u16)> {
        let mut service_config = ServiceConfig::load_or_create(config_path)?;
        let had_valid_credential_key = service_config.credential_key.is_some();
        let key = service_config.ensure_credential_key();
        let mut config_dirty = !had_valid_credential_key;
        log::info!("Loaded config from {}", config_path.display());

        let requested_root = service_config.download.path.as_deref().map(Path::new);
        let download_root =
            prepare_download_root(requested_root).map_err(|error| match requested_root {
                Some(path) => crate::fs::contextualize_io_error(
                    "Failed to create download directory",
                    path,
                    error,
                ),
                None => error,
            })?;
        if let Some(ref download_dir) = download_root {
            log::info!("Download directory: {}", download_dir.display());
        }

        self.config.config = service_config.download.clone();
        self.config.config.path = download_root
            .map(|path| crate::NonEmptyPath::new(path.to_string_lossy()))
            .transpose()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        if self.apply_runtime_sections(&mut service_config, &key) {
            config_dirty = true;
        }

        let mut credentials_from_config = false;
        if service_config.credentials.has_credentials() {
            if let Some((email, password, mfa)) =
                service_config.credentials.decrypt_if_needed_with_key(&key)
            {
                log::info!("Loaded credentials from config file");
                credentials_from_config = self.login.set_credentials(email, password, mfa);

                if !service_config.credentials.is_encrypted() {
                    log::info!("Encrypting plaintext credentials in config file");
                    service_config.credentials = crate::ServiceCredentials::plaintext(
                        self.login.email(),
                        self.login.password(),
                        String::new(),
                        service_config.credentials.saved_session().cloned(),
                    );
                    service_config.credentials.encrypt_in_place_with_key(&key);
                    config_dirty = true;
                }
            } else {
                log::warn!(
                    "Failed to decrypt credentials from config (machine key mismatch?). Falling back to environment variables."
                );
            }
        }

        if !credentials_from_config {
            if let (Ok(email), Ok(password)) = (env::var("MEGA_EMAIL"), env::var("MEGA_PASSWORD")) {
                log::info!(
                    "Using credentials from MEGA_EMAIL and MEGA_PASSWORD environment variables"
                );
                self.login.set_credentials(
                    email,
                    password,
                    env::var("MEGA_MFA").unwrap_or_default(),
                );
            } else if service_config.credentials.has_credentials() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Failed to decrypt credentials from config file. Set MEGA_EMAIL and MEGA_PASSWORD environment variables, or re-create the config file as the current user.",
                ));
            }
        }

        self.saved_mega_session =
            service_config
                .credentials
                .saved_session()
                .cloned()
                .filter(|saved_session| {
                    let Some((email, _)) = saved_session.decrypt_with_key(&key) else {
                        log::warn!("Failed to decrypt saved MEGA session from config");
                        return false;
                    };
                    !self.login.has_credentials() || email.eq_ignore_ascii_case(self.login.email())
                });

        if service_config.api.api_key.is_none() {
            use aes_gcm::aead::rand_core::RngCore as _;
            use std::fmt::Write as _;

            let mut bytes = [0_u8; 16];
            aes_gcm::aead::OsRng.fill_bytes(&mut bytes);
            let mut raw = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                let _ = write!(raw, "{byte:02x}");
            }
            let key = ApiKey::new(raw).expect("generated API key must be non-empty");
            log::info!("Generated new API key");
            service_config.api.api_key = Some(key);
            self.api_key.clone_from(&service_config.api.api_key);
            config_dirty = true;
        }
        if config_dirty {
            service_config.save(config_path)?;
        }

        Ok((service_config.api.host, service_config.api.port))
    }

    pub(crate) fn persist_login_credentials_to_config(&self) -> io::Result<()> {
        let Some(config_path) = self.persist_config_path.as_deref() else {
            return Ok(());
        };

        let mut service_config = ServiceConfig::load_or_create(config_path)?;
        let key = service_config.ensure_credential_key();
        if self.login.has_credentials() {
            service_config.credentials = crate::ServiceCredentials::plaintext(
                self.login.email(),
                self.login.password(),
                String::new(),
                self.saved_mega_session.clone(),
            );
            service_config.credentials.encrypt_in_place_with_key(&key);
        } else {
            service_config
                .credentials
                .set_saved_session(self.saved_mega_session.clone());
        }
        service_config.api.port = self.api.configured_port();
        service_config.api.api_key.clone_from(&self.api_key);
        service_config.download = self.config.config.clone();
        service_config.archives.auto_extract = self.archive_config.auto_extract;
        service_config.archives.delete_after_extract = self.archive_config.delete_after_extract;
        service_config.save(config_path)
    }
}

fn absolute_config_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }

    Ok(std::env::current_dir()?.join(path))
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use crate::core::{SavedCredentials, SessionSnapshot, SessionUrlSnapshot};
    use crate::test_support::{CurrentDirGuard, StateDirectoryGuard};

    #[test]
    fn tui_resume_uses_original_key_after_cwd_and_config_change() {
        let state = tempfile::tempdir().unwrap();
        let _state = StateDirectoryGuard::set(state.path());
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let key;
        {
            let _cwd = CurrentDirGuard::set(first.path());
            let (tx, _rx) = DownloadEventSender::channel();
            let mut app = App::new(0, tx, true);
            app.persist_config_path = Some(first.path().join("config.toml"));
            key = app.persisted_credential_key().unwrap();
            let mut session = SessionSnapshot::new(
                DownloadConfig::default(),
                SavedCredentials::encrypt_with_key(
                    "original@example.com",
                    "original-password",
                    Some("123456"),
                    &key,
                ),
            );
            session.urls.push(SessionUrlSnapshot {
                url: "https://mega.nz/file/pending".into(),
                error: None,
            });
            session.save().unwrap();
        }
        let _cwd = CurrentDirGuard::set(second.path());
        let (tx, _rx) = DownloadEventSender::channel();
        let mut app = App::new(0, tx, true);
        app.persist_config_path = Some(second.path().join("config.toml"));
        assert_ne!(app.persisted_credential_key().unwrap(), key);
        std::fs::remove_file(first.path().join("config.toml.key")).unwrap();
        std::fs::remove_file(first.path().join("config.toml")).unwrap();
        app.resume_latest_session();
        assert_eq!(app.login.email(), "original@example.com");
        assert_eq!(app.login.password(), "original-password");
        assert!(app.login.mfa().is_empty());
        let saved = &app.core_state.session_meta.credentials;
        assert_eq!(app.session_credential_key(saved).unwrap(), key);
        assert!(saved.decrypt_with_key(&key).is_some());
        // Lookup also works with no current config to read or create.
        app.persist_config_path = Some(second.path().join("absent.toml"));
        assert_eq!(app.session_credential_key(saved).unwrap(), key);
        assert!(!app.persist_config_path.as_ref().unwrap().exists());
    }
}
