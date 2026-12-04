use axum::http::HeaderMap;
use axum::response::IntoResponse;
use std::collections::HashSet;

use crate::extract_urls;

use super::super::app::UiAction;
use super::super::event::DownloadEvent;
use super::ApiState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DispatchOutcome {
    Accepted,
    Noop,
    Unavailable,
}

impl DispatchOutcome {
    pub(super) fn error_response(self) -> Option<axum::response::Response> {
        match self {
            Self::Unavailable => Some(
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(serde_json::json!({
                        "error": "interactive runtime unavailable"
                    })),
                )
                    .into_response(),
            ),
            Self::Accepted | Self::Noop => None,
        }
    }
}

/// Sends a `UiAction` to the event loop, returning 503 if shared state is absent.
pub(super) fn send_ui_action(state: &ApiState, action: UiAction) -> axum::response::Response {
    let outcome = state
        .shared
        .as_ref()
        .map_or(DispatchOutcome::Unavailable, |shared| {
            shared
                .action_tx
                .try_send(action)
                .map_or(DispatchOutcome::Unavailable, |()| DispatchOutcome::Accepted)
        });

    outcome.error_response().unwrap_or_else(|| {
        let status = match outcome {
            DispatchOutcome::Accepted => "accepted",
            DispatchOutcome::Noop => "noop",
            DispatchOutcome::Unavailable => unreachable!("unavailable has an error response"),
        };
        axum::Json(serde_json::json!({"status": status})).into_response()
    })
}

/// Dispatches extracted URLs — via `UiAction` if shared state is available,
/// otherwise directly as a `DownloadEvent`.
pub(super) fn dispatch_urls(state: &ApiState, urls: Vec<String>) -> DispatchOutcome {
    if urls.is_empty() {
        return DispatchOutcome::Noop;
    }
    if let Some(ref shared) = state.shared {
        shared
            .action_tx
            .try_send(UiAction::AddUrls(urls))
            .map_or(DispatchOutcome::Unavailable, |()| DispatchOutcome::Accepted)
    } else {
        state
            .tx
            .send(DownloadEvent::UrlsReceived { urls })
            .map_or(DispatchOutcome::Unavailable, |()| DispatchOutcome::Accepted)
    }
}

pub(super) fn extract_and_dispatch_urls(
    state: &ApiState,
    text: &str,
) -> (Vec<String>, usize, DispatchOutcome) {
    let urls = extract_urls(text);
    let count = urls.len();
    let outcome = dispatch_urls(state, urls.clone());
    (urls, count, outcome)
}

pub(super) fn extract_urls_from_parse_payload(page: &str, fallback: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    append_unique_urls(&mut urls, &mut seen, extract_urls(page));
    append_unique_urls(&mut urls, &mut seen, extract_urls(&html_to_text(page)));
    if !fallback.is_empty() {
        append_unique_urls(&mut urls, &mut seen, extract_urls(fallback));
    }
    urls
}

fn append_unique_urls(urls: &mut Vec<String>, seen: &mut HashSet<String>, candidates: Vec<String>) {
    for url in candidates {
        if seen.insert(url.clone()) {
            urls.push(url);
        }
    }
}

pub(super) fn provided_api_key(headers: &HeaderMap) -> Option<&str> {
    if let Some(key) = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
    {
        return Some(key);
    }

    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(token)
        })
        .filter(|value| !value.trim().is_empty())
}

fn constant_time_eq(provided: &[u8], expected: &[u8]) -> bool {
    let mut diff = provided.len() ^ expected.len();
    for (idx, &exp_byte) in expected.iter().enumerate() {
        let prov_byte = provided.get(idx).copied().unwrap_or(0);
        diff |= usize::from(prov_byte ^ exp_byte);
    }
    std::hint::black_box(diff) == 0
}

pub(super) fn require_api_key(
    state: &ApiState,
    headers: &HeaderMap,
) -> Option<axum::response::Response> {
    let expected_key = state.api_key.as_ref()?;
    if provided_api_key(headers).is_some_and(|provided| {
        constant_time_eq(provided.as_bytes(), expected_key.expose_secret().as_bytes())
    }) {
        return None;
    }

    Some(
        (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({"error": "invalid api key"})),
        )
            .into_response(),
    )
}

fn header_to_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
}

fn parse_forwarded_param(value: &str, key: &str) -> Option<String> {
    for entry in value.split(',') {
        for part in entry.split(';') {
            let mut segments = part.trim().splitn(2, '=');
            if let (Some(param), Some(raw_value)) = (segments.next(), segments.next())
                && param.eq_ignore_ascii_case(key)
            {
                let cleaned = raw_value.trim().trim_matches('"');
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    None
}

fn html_to_text(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut tag = String::new();
    let mut chars = html.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '<' => {
                in_tag = true;
                tag.clear();
            }
            '>' if in_tag => {
                if is_html_text_boundary(&tag) {
                    text.push('\n');
                }
                in_tag = false;
            }
            '&' if !in_tag => {
                let mut entity = String::new();
                while let Some(&next) = chars.peek() {
                    entity.push(next);
                    chars.next();
                    if next == ';' || entity.len() > 10 {
                        break;
                    }
                }
                text.push(decode_html_entity(&entity));
            }
            _ if !in_tag => text.push(ch),
            _ => tag.push(ch),
        }
    }

    text
}

fn is_html_text_boundary(tag: &str) -> bool {
    let name = tag
        .trim_start_matches('/')
        .split([' ', '\t', '\r', '\n', '/'])
        .next()
        .unwrap_or_default();
    [
        "address",
        "article",
        "aside",
        "blockquote",
        "br",
        "dd",
        "div",
        "dl",
        "dt",
        "fieldset",
        "figcaption",
        "figure",
        "footer",
        "form",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "header",
        "hr",
        "li",
        "main",
        "nav",
        "ol",
        "p",
        "pre",
        "section",
        "table",
        "td",
        "th",
        "tr",
        "ul",
    ]
    .iter()
    .any(|boundary| name.eq_ignore_ascii_case(boundary))
}

fn decode_html_entity(entity: &str) -> char {
    if let Some(value) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
        .and_then(|value| value.strip_suffix(';'))
        .and_then(|value| u32::from_str_radix(value, 16).ok())
        .and_then(char::from_u32)
    {
        return value;
    }
    if let Some(value) = entity
        .strip_prefix('#')
        .and_then(|value| value.strip_suffix(';'))
        .and_then(|value| value.parse::<u32>().ok())
        .and_then(char::from_u32)
    {
        return value;
    }
    match entity {
        "amp;" => '&',
        "lt;" => '<',
        "gt;" => '>',
        "quot;" => '"',
        "#39;" | "apos;" => '\'',
        _ => ' ',
    }
}

fn is_valid_host_authority(candidate: &str) -> bool {
    if candidate.is_empty()
        || candidate.contains('@')
        || candidate.contains('%')
        || candidate.ends_with(':')
    {
        return false;
    }
    let Ok(authority) = candidate.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let host = authority.host();
    if let Some(ipv6) = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        return ipv6.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !host.is_empty()
        && !host.starts_with('.')
        && !host.contains("..")
        && host.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.' || byte == b'_'
        })
}

fn infer_proto(headers: &HeaderMap) -> &'static str {
    let raw_proto = header_to_str(headers, "x-forwarded-proto")
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .map(str::to_string)
        .or_else(|| {
            header_to_str(headers, "forwarded")
                .and_then(|forwarded| parse_forwarded_param(forwarded, "proto"))
        });

    match raw_proto.as_deref() {
        Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    }
}

pub(super) fn infer_host(headers: &HeaderMap, state: &ApiState) -> String {
    if let Some(host) = header_to_str(headers, "x-forwarded-host")
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|host| is_valid_host_authority(host))
    {
        return host.to_string();
    }
    if let Some(forwarded) = header_to_str(headers, "forwarded")
        && let Some(host) = parse_forwarded_param(forwarded, "host")
        && is_valid_host_authority(&host)
    {
        return host;
    }
    if let Some(host) = header_to_str(headers, "host")
        .map(str::trim)
        .filter(|host| is_valid_host_authority(host))
    {
        return host.to_string();
    }
    state
        .bookmarklet_host
        .clone()
        .unwrap_or_else(|| state.host.clone())
}

pub(super) fn infer_origin(headers: &HeaderMap, state: &ApiState) -> String {
    let host = infer_host(headers, state);
    let proto = infer_proto(headers);
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("{proto}://[{host}]")
    } else {
        format!("{proto}://{host}")
    }
}
