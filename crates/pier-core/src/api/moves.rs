//! Moving a service with its data to another server: see `deploy/relocate.rs`.
//! Global admins only, by where the routes are.

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::deploy::relocate;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

#[derive(Deserialize)]
pub struct Target {
    server_id: String,
}

/// GET /api/v1/resources/{id}/move
pub async fn status(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    Ok(Json(relocate::status(&state, &id)?))
}

/// POST /api/v1/resources/{id}/move/check — what moving takes. Changes nothing.
pub async fn check(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(target): Json<Target>,
) -> AppResult<impl IntoResponse> {
    let plan = relocate::check(&state, &id, &target.server_id).await?;
    let volumes: Vec<_> = plan
        .volumes
        .iter()
        .map(|(name, size)| serde_json::json!({ "name": name, "size": size }))
        .collect();
    Ok(Json(serde_json::json!({
        "blockers": plan.blockers,
        "warnings": plan.warnings,
        "volumes": volumes,
    })))
}

/// POST /api/v1/resources/{id}/move
pub async fn start(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(target): Json<Target>,
) -> AppResult<impl IntoResponse> {
    relocate::start(&state, &id, &target.server_id).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// POST /api/v1/resources/{id}/move/cancel
pub async fn cancel(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    if !relocate::cancel(&state, &id)? {
        return Err(AppError::Conflict(crate::i18n::te("errors.move.too_late")));
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct OldData {
    move_id: String,
    /// The service's name, typed.
    confirm: String,
}

/// DELETE /api/v1/resources/{id}/move/old-data
pub async fn remove_old(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<OldData>,
) -> AppResult<impl IntoResponse> {
    let name: Option<String> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row("SELECT name FROM services WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .ok()
    };
    if name.is_none_or(|name| name != body.confirm) {
        return Err(AppError::BadRequest(crate::i18n::te("errors.move.confirm")));
    }
    crate::i18n::to_the_end(
        async move { relocate::remove_old_copy(&state, &id, &body.move_id).await },
    )
    .await??;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// Keep everything else off a service while it is being moved, and its servers
/// in Pier: what changed on the old server meanwhile would be lost.
pub async fn hold(req: Request, next: Next) -> Response {
    let refused = held(req.method(), req.uri().path(), |segment| {
        (relocate::is_moving(segment), relocate::uses_server(segment))
    });
    if refused {
        return AppError::Conflict(crate::i18n::te("errors.move.under_way")).into_response();
    }
    next.run(req).await
}

/// `moving` says of an id whether it is a service, or a server, of a move.
fn held(method: &Method, path: &str, moving: impl Fn(&str) -> (bool, bool)) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        || path.ends_with("/move/cancel")
    {
        return false;
    }
    path.split('/').filter(|s| !s.is_empty()).any(|segment| {
        let (service, server) = moving(segment);
        service || (server && (*method == Method::DELETE || path.contains("/promote")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_on_its_way_is_left_alone() {
        let moving = |segment: &str| (segment == "svc", segment == "srv");
        let held = |method, path| held(&method, path, moving);
        assert!(held(Method::POST, "/api/v1/resources/svc/redeploy"));
        assert!(held(Method::DELETE, "/api/v1/resources/svc"));
        assert!(held(Method::PUT, "/api/v1/resources/svc/env"));
        assert!(held(Method::DELETE, "/api/v1/servers/srv"));
        assert!(held(Method::POST, "/api/v1/servers/srv/promote-bundle"));
        assert!(!held(Method::GET, "/api/v1/resources/svc/move"));
        assert!(!held(Method::POST, "/api/v1/resources/svc/move/cancel"));
        assert!(!held(Method::POST, "/api/v1/resources/other/redeploy"));
        assert!(!held(Method::POST, "/api/v1/servers/srv/ping"));
    }
}
