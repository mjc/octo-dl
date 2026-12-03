use axum::response::IntoResponse;

use crate::core::{FileId, PackageId};
use crate::tui::dashboard::{TargetLookupResult, TargetMatch};

use super::ApiState;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ActionTarget {
    Package(PackageId),
    File(FileId),
}

pub(super) fn resolve_action_target(
    state: &ApiState,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<ActionTarget, Box<axum::response::Response>> {
    let Some(selector) = id.or(name) else {
        return Err(Box::new(
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({"error": "missing id or name"})),
            )
                .into_response(),
        ));
    };

    let Some(shared) = state.shared.as_ref() else {
        return Err(Box::new(
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"error": "interactive state not enabled"})),
            )
                .into_response(),
        ));
    };

    let resolution = shared.state_rx.borrow().targets.resolve(id, name);
    match resolution {
        TargetLookupResult::Found(TargetMatch::Package(package_id)) => {
            Ok(ActionTarget::Package(package_id))
        }
        TargetLookupResult::Found(TargetMatch::File(file_id)) => Ok(ActionTarget::File(file_id)),
        TargetLookupResult::NotFound => Err(Box::new(
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({
                    "error": format!("no package or file found for {selector}")
                })),
            )
                .into_response(),
        )),
        TargetLookupResult::Ambiguous => Err(Box::new(
            (
                axum::http::StatusCode::CONFLICT,
                axum::Json(serde_json::json!({
                    "error": "ambiguous selector; use an id"
                })),
            )
                .into_response(),
        )),
    }
}
