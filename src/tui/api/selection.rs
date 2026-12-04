use crate::tui::app::QueueTarget;
use crate::tui::dashboard::TargetLookupResult;

use super::ApiState;
use super::helpers::json_error;

pub(super) fn resolve_action_target(
    state: &ApiState,
    id: Option<&str>,
    name: Option<&str>,
) -> Result<QueueTarget, Box<axum::response::Response>> {
    let Some(selector) = id.or(name) else {
        return Err(Box::new(json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "missing id or name",
        )));
    };

    let resolution = state.shared.state_rx.borrow().targets.resolve(id, name);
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
