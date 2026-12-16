//! Keeps the plaintext catalogue routes closed to the network until the owner
//! opts in (ADR-051).
//!
//! A plaintext request carries no identity, so these routes cannot tell a
//! paired library from a stranger. Closed therefore means closed to every host
//! but this device; paired libraries read the catalogue through the encrypted
//! endpoint, which knows who is asking.

use axum::{
    Json, RequestPartsExt,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::infrastructure::{AppState, auth::LoopbackNoBrowser};

/// Module id of the owner's opt-in, as written by `theme_provider.dart` into
/// `installation_profile.enabled_modules`. Absent means closed.
const SHARE_BEFORE_PAIRING_MODULE: &str = "share_catalogue_before_pairing";

/// Error code a refused caller receives. The local proxy forwards it, so the
/// app can explain the refusal instead of showing an empty library.
pub(crate) const CATALOGUE_NOT_SHARED: &str = "catalogue_not_shared";

/// The refusal itself, also used by the proxy to forward it unchanged.
pub(crate) fn catalogue_not_shared() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": CATALOGUE_NOT_SHARED })),
    )
        .into_response()
}

/// Serves the catalogue to this device, and to the network only when the owner
/// opted in. The setting is read on every request, so it applies at once.
///
/// This device is recognised by its address, not by a token: the preview of
/// what others see reads these routes over loopback, on purpose without one.
pub(crate) async fn catalogue_gate_layer(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = request.into_parts();
    let is_this_device = parts.extract::<LoopbackNoBrowser>().await.is_ok();

    if is_this_device || shares_before_pairing(&state).await {
        next.run(Request::from_parts(parts, body)).await
    } else {
        catalogue_not_shared()
    }
}

/// A profile that cannot be read counts as "not shared".
async fn shares_before_pairing(state: &AppState) -> bool {
    state
        .gamification_repo
        .is_module_enabled(SHARE_BEFORE_PAIRING_MODULE)
        .await
        .unwrap_or(false)
}
