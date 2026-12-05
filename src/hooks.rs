//! Safe argv-array post-download command hooks and HTTP webhook notifications.

use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::config::{
    HookCommand, HooksConfig, NotificationsConfig, WebhookConfig, WebhookEventKind,
};

const MAX_WEBHOOK_ATTEMPTS: usize = 2;
const WEBHOOK_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Structured package lifecycle payload passed to hooks (via env vars) and webhooks (via JSON).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageHookEvent {
    pub event: WebhookEventKind,
    pub package_id: String,
    pub package_name: String,
    pub source_kind: &'static str,
    pub output_dir: String,
    pub status: &'static str,
    pub file_count: usize,
    pub total_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Runs a single argv-array command hook with typed `OCTO_*` environment variables and a timeout.
///
/// Arguments are passed directly to the OS process launcher without shell interpolation.
/// If the timeout expires, the spawned child process is killed on drop.
///
/// # Errors
///
/// Returns an I/O error if the command fails to spawn, times out, or fails while waiting.
pub async fn execute_hook_command(
    command: &HookCommand,
    event: &PackageHookEvent,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    let mut cmd = Command::new(command.program.as_str());
    cmd.args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .env("OCTO_PACKAGE_ID", &event.package_id)
        .env("OCTO_PACKAGE_NAME", &event.package_name)
        .env("OCTO_SOURCE_KIND", event.source_kind)
        .env("OCTO_OUTPUT_DIR", &event.output_dir)
        .env("OCTO_STATUS", event.status)
        .env("OCTO_FILE_COUNT", event.file_count.to_string())
        .env("OCTO_TOTAL_BYTES", event.total_bytes.to_string());
    if let Some(error) = event.error.as_deref() {
        cmd.env("OCTO_ERROR", error);
    }

    let mut child = cmd.spawn()?;
    if let Ok(status) = tokio::time::timeout(timeout, child.wait()).await {
        status
    } else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "hook command {} exceeded {}s timeout",
                command.program,
                timeout.as_secs()
            ),
        ))
    }
}

/// Sends a JSON webhook notification with bounded retry and timeout.
///
/// # Errors
///
/// Returns a descriptive error string (never including secret auth headers) if delivery fails.
pub async fn deliver_webhook(
    http: &reqwest::Client,
    webhook: &WebhookConfig,
    event: &PackageHookEvent,
) -> Result<(), String> {
    let body = serde_json::to_vec(event).map_err(|error| error.to_string())?;
    let timeout = Duration::from_secs(webhook.timeout_secs.max(1));
    let mut last_error = String::new();

    for attempt in 0..MAX_WEBHOOK_ATTEMPTS {
        let mut request = http
            .post(&webhook.url)
            .timeout(timeout)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.clone());
        if let Some(auth) = webhook.auth_header.as_deref().filter(|v| !v.is_empty()) {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }

        match request.send().await {
            Ok(response) if response.status().is_success() => return Ok(()),
            Ok(response) => {
                let status = response.status();
                last_error = format!("HTTP {status}");
                if !status.is_server_error() {
                    return Err(last_error);
                }
            }
            Err(error) => {
                last_error = error.to_string();
            }
        }

        if attempt + 1 < MAX_WEBHOOK_ATTEMPTS {
            tokio::time::sleep(WEBHOOK_RETRY_DELAY).await;
        }
    }

    Err(last_error)
}

/// Bounded asynchronous dispatcher for post-download hooks and webhooks.
#[derive(Clone)]
pub struct HookRunner {
    hooks: HooksConfig,
    notifications: NotificationsConfig,
    semaphore: Arc<Semaphore>,
    http: Option<reqwest::Client>,
}

impl HookRunner {
    /// Creates a new runner if any hooks or webhooks are configured; returns `None` when idle.
    #[must_use]
    pub fn from_config(hooks: HooksConfig, notifications: NotificationsConfig) -> Option<Self> {
        let has_hooks = hooks.on_package_complete.is_some() || hooks.on_package_failed.is_some();
        let has_webhooks = !notifications.webhooks.is_empty();
        if !has_hooks && !has_webhooks {
            return None;
        }
        let http = if has_webhooks {
            match mega::http_client_builder().and_then(|builder| Ok(builder.build()?)) {
                Ok(client) => Some(client),
                Err(error) => {
                    log::error!("Failed to initialize webhook HTTP client: {error}");
                    None
                }
            }
        } else {
            None
        };
        let semaphore = Arc::new(Semaphore::new(hooks.max_concurrent.get()));
        Some(Self {
            hooks,
            notifications,
            semaphore,
            http,
        })
    }

    /// Dispatches matching hooks and webhooks in a bounded background Tokio task.
    pub fn dispatch(&self, event: PackageHookEvent) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let runner = self.clone();
        handle.spawn(async move {
            let Ok(_permit) = runner.semaphore.acquire().await else {
                return;
            };
            runner.run_event(&event).await;
        });
    }

    /// Executes matching hooks and webhooks synchronously within the current async context.
    pub async fn run_event(&self, event: &PackageHookEvent) {
        let hook_cmd = match event.event {
            WebhookEventKind::PackageComplete => self.hooks.on_package_complete.as_ref(),
            WebhookEventKind::PackageFailed => self.hooks.on_package_failed.as_ref(),
        };
        if let Some(cmd) = hook_cmd {
            let timeout = Duration::from_secs(self.hooks.timeout_secs.max(1));
            match execute_hook_command(cmd, event, timeout).await {
                Ok(status) if status.success() => {
                    log::info!(
                        "Post-download hook {} succeeded for package {}",
                        cmd.program,
                        event.package_name
                    );
                }
                Ok(status) => {
                    log::warn!(
                        "Post-download hook {} exited with {status} for package {}",
                        cmd.program,
                        event.package_name
                    );
                }
                Err(error) => {
                    log::warn!(
                        "Post-download hook {} failed for package {}: {error}",
                        cmd.program,
                        event.package_name
                    );
                }
            }
        }

        if let Some(http) = self.http.as_ref() {
            for webhook in &self.notifications.webhooks {
                if !webhook.subscribes_to(event.event) {
                    continue;
                }
                if let Err(error) = deliver_webhook(http, webhook, event).await {
                    log::warn!(
                        "Webhook delivery to {} failed for package {}: {error}",
                        webhook.url,
                        event.package_name
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NonEmptyPath;

    fn sample_event(kind: WebhookEventKind) -> PackageHookEvent {
        PackageHookEvent {
            event: kind,
            package_id: "pkg-123".to_string(),
            package_name: "Unsafe $(touch /tmp/pwn) `id` Name".to_string(),
            source_kind: "mega",
            output_dir: "/tmp/downloads".to_string(),
            status: match kind {
                WebhookEventKind::PackageComplete => "complete",
                WebhookEventKind::PackageFailed => "failed",
            },
            file_count: 3,
            total_bytes: 4096,
            error: match kind {
                WebhookEventKind::PackageComplete => None,
                WebhookEventKind::PackageFailed => Some("network timeout".to_string()),
            },
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_hook_passes_argv_and_env_without_shell_expansion() {
        let dir = tempfile::tempdir().unwrap();
        let output_file = dir.path().join("captured.txt");
        let script = dir.path().join("hook.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$1\" \"$OCTO_PACKAGE_NAME\" \"$OCTO_STATUS\" > {}\n",
                output_file.display()
            ),
        )
        .unwrap();
        #[allow(clippy::permissions_set_readonly_false)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cmd = HookCommand {
            program: NonEmptyPath::new(script.to_string_lossy()).unwrap(),
            args: vec!["$(echo NOT_EXPANDED)".to_string()],
        };
        let event = sample_event(WebhookEventKind::PackageComplete);
        let status = execute_hook_command(&cmd, &event, Duration::from_secs(5))
            .await
            .expect("hook should run");
        assert!(status.success());

        let captured = std::fs::read_to_string(&output_file).unwrap();
        assert_eq!(
            captured.trim(),
            "$(echo NOT_EXPANDED)|Unsafe $(touch /tmp/pwn) `id` Name|complete"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_hook_kills_child_when_timeout_elapses() {
        let cmd = HookCommand {
            program: NonEmptyPath::new("/bin/sleep").unwrap(),
            args: vec!["30".to_string()],
        };
        let event = sample_event(WebhookEventKind::PackageFailed);
        let err = execute_hook_command(&cmd, &event, Duration::from_millis(150))
            .await
            .expect_err("slow hook should time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn webhook_delivers_json_with_auth_header_and_redacts_debug() {
        use axum::Router;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use tokio::sync::oneshot;

        let (tx, rx) = oneshot::channel::<(Option<String>, serde_json::Value)>();
        let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));
        let app = Router::new().route(
            "/hook",
            post({
                let tx = Arc::clone(&tx);
                move |headers: HeaderMap, body: String| async move {
                    let auth = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let sender = tx.lock().await.take();
                    if let Some(sender) = sender {
                        let _ = sender.send((auth, json));
                    }
                    axum::http::StatusCode::OK
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let webhook = WebhookConfig {
            url: format!("http://{addr}/hook"),
            events: vec![WebhookEventKind::PackageComplete],
            auth_header: Some("Bearer super-secret-token".to_string()),
            timeout_secs: 5,
        };
        let debug_str = format!("{webhook:?}");
        assert!(!debug_str.contains("super-secret-token"));
        assert!(debug_str.contains("[REDACTED]"));

        let http = mega::http_client_builder().unwrap().build().unwrap();
        deliver_webhook(
            &http,
            &webhook,
            &sample_event(WebhookEventKind::PackageComplete),
        )
        .await
        .expect("webhook should succeed");

        let (auth, payload) = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth.as_deref(), Some("Bearer super-secret-token"));
        assert_eq!(payload["event"], "package_complete");
        assert_eq!(payload["package_id"], "pkg-123");
        assert_eq!(payload["file_count"], 3);

        server.abort();
    }
}
