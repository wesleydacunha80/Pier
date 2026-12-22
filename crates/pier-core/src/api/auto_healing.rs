//! Settings and state of auto-healing (see [`crate::healing`]). Global admins
//! only; the auto-sleep of one service is part of that service's settings.

use axum::extract::State;
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use crate::error::{AppError, AppResult};
use crate::healing::{self, settings::Update};
use crate::state::SharedState;

/// GET /api/v1/system/auto-healing
pub async fn get(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let services = healing::services(&db, None)?;
    let sleeping: Vec<_> = services
        .iter()
        .filter_map(|s| {
            let entry = healing::sleep::asleep(&db, &s.id)?;
            Some(serde_json::json!({
                "service_id": s.id, "service": s.name, "since": entry.since,
            }))
        })
        .collect();
    let problems: Vec<_> = services
        .iter()
        .filter_map(|s| {
            let ep = healing::crash::episode(&db, &s.id)?;
            Some(serde_json::json!({
                "service_id": s.id, "service": s.name,
                "attempts": ep.attempts, "gave_up": ep.gave_up,
            }))
        })
        .collect();
    let locale = crate::i18n::current_locale();
    let events: Vec<_> = healing::events::list(&db)
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "at": e.at, "kind": e.kind, "ok": e.ok,
                "service_id": e.service_id, "service": e.service,
                "detail": e.note.render(&locale),
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "settings": healing::settings::load(&db),
        "events": events,
        "sleeping": sleeping,
        "problems": problems,
    })))
}

/// PUT /api/v1/system/auto-healing
pub async fn update(
    State(state): State<SharedState>,
    Json(body): Json<Update>,
) -> AppResult<impl IntoResponse> {
    if let Some(field) = body.invalid_field() {
        return Err(AppError::BadRequest(crate::i18n::te(&format!(
            "errors.healing.invalid_{field}"
        ))));
    }
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    healing::settings::save(&db, &body)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Disk,
    Ssl,
}

#[derive(Deserialize)]
pub struct RunRequest {
    pub target: Target,
}

/// POST /api/v1/system/auto-healing/run: do it now. `result` is null when
/// there was nothing to do.
pub async fn run(
    State(state): State<SharedState>,
    Json(body): Json<RunRequest>,
) -> AppResult<impl IntoResponse> {
    // Detached: leaving the page must not stop a cleanup or a Traefik restart
    // halfway.
    let work = tokio::spawn(async move {
        match body.target {
            Target::Disk => healing::disk::tick(&state, true).await,
            Target::Ssl => healing::ssl::tick(&state, true).await,
        }
    });
    let result = work
        .await
        .map_err(|e| anyhow::anyhow!("auto-healing run: {e}"))??
        .map(|note| note.render(&crate::i18n::current_locale()));
    Ok(Json(serde_json::json!({ "ok": true, "result": result })))
}
