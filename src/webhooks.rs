//! Post-download HTTP webhook notifications.

use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Semaphore;

use crate::config::{NotificationsConfig, WebhookConfig, WebhookEventKind};

const MAX_WEBHOOK_ATTEMPTS: usize = 2;
const WEBHOOK_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Structured package lifecycle payload posted as JSON to configured webhooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackageWebhookEvent {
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

/// Sends a JSON webhook notification with bounded retry and timeout.
///
/// # Errors
///
/// Returns a descriptive error string (never including secret auth headers) if delivery fails.
pub async fn deliver_webhook(
    http: &reqwest::Client,
    webhook: &WebhookConfig,
    event: &PackageWebhookEvent,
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

/// Bounded asynchronous dispatcher for post-download HTTP webhooks.
#[derive(Clone)]
pub struct WebhookRunner {
    notifications: NotificationsConfig,
    semaphore: Arc<Semaphore>,
    http: reqwest::Client,
}

impl WebhookRunner {
    /// Creates a new runner if any webhooks are configured; returns `None` when idle or if the
    /// HTTP client fails to initialize.
    #[must_use]
    pub fn from_config(notifications: NotificationsConfig) -> Option<Self> {
        if notifications.webhooks.is_empty() {
            return None;
        }
        let http = match mega::http_client_builder().and_then(|builder| Ok(builder.build()?)) {
            Ok(client) => client,
            Err(error) => {
                log::error!("Failed to initialize webhook HTTP client: {error}");
                return None;
            }
        };
        let semaphore = Arc::new(Semaphore::new(notifications.max_concurrent.get()));
        Some(Self {
            notifications,
            semaphore,
            http,
        })
    }

    /// Dispatches matching webhooks in a bounded background Tokio task.
    pub fn dispatch(&self, event: PackageWebhookEvent) {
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

    /// Delivers matching webhooks within the current async context.
    pub async fn run_event(&self, event: &PackageWebhookEvent) {
        for webhook in &self.notifications.webhooks {
            if !webhook.subscribes_to(event.event) {
                continue;
            }
            if let Err(error) = deliver_webhook(&self.http, webhook, event).await {
                log::warn!(
                    "Webhook delivery to {} failed for package {}: {error}",
                    webhook.url,
                    event.package_name
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(kind: WebhookEventKind) -> PackageWebhookEvent {
        PackageWebhookEvent {
            event: kind,
            package_id: "pkg-123".to_string(),
            package_name: "Sample Release".to_string(),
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

    #[test]
    fn runner_is_none_without_webhooks() {
        assert!(WebhookRunner::from_config(NotificationsConfig::default()).is_none());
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

        let runner = WebhookRunner::from_config(NotificationsConfig {
            webhooks: vec![webhook],
            ..NotificationsConfig::default()
        })
        .expect("runner should initialize with webhook");

        // Unsubscribed event is ignored; matching event is delivered.
        runner
            .run_event(&sample_event(WebhookEventKind::PackageFailed))
            .await;
        runner
            .run_event(&sample_event(WebhookEventKind::PackageComplete))
            .await;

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
