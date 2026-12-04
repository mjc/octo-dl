use crate::tui::dashboard::{TargetLookupResult, TargetMatch};

use super::ApiState;
use super::helpers::json_error;

pub(super) fn resolve_action_target(
    state: &ApiState,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<TargetMatch, Box<axum::response::Response>> {
    let Some(selector) = id.or(name) else {
        return Err(Box::new(json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "missing id or name",
        )));
    };

    let Some(shared) = state.shared.as_ref() else {
        return Err(Box::new(json_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "interactive state not enabled",
        )));
    };

    let resolution = shared.state_rx.borrow().targets.resolve(id, name);
    match resolution {
        TargetLookupResult::Found(target) => Ok(target),
        TargetLookupResult::NotFound => Err(Box::new(json_error(
            axum::http::StatusCode::NOT_FOUND,
            format!("no package or file found for {selector}"),
        ))),
        TargetLookupResult::Ambiguous => Err(Box::new(json_error(
            axum::http::StatusCode::CONFLICT,
            "ambiguous selector; use an id",
        ))),
    }
}
