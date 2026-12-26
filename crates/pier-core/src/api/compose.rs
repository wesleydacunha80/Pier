use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;

use crate::docker;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

#[derive(Deserialize)]
pub struct CreateStackRequest {
    pub name: String,
    pub yaml: String,
}

#[derive(Deserialize)]
pub struct UpdateStackRequest {
    pub yaml: String,
    /// When true, apply the new YAML to the running stack (writes compose + .env
    /// to disk and runs `docker compose up`). Defaults to false — same opt-in
    /// semantics as `PUT /api/v1/resources/{id}/env`.
    #[serde(default)]
    pub redeploy: bool,
}

/// GET /api/v1/stacks
pub async fn list(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let mut stmt = db.prepare(
        "SELECT id, name, compose_content, status, created_at FROM services WHERE service_type = 'compose'"
    )?;

    let stacks: Vec<serde_json::Value> = stmt
        .query_map([], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "has_yaml": row.get::<_, Option<String>>(2)?.is_some(),
                "status": row.get::<_, String>(3)?,
                "created_at": row.get::<_, String>(4)?,
            }))
        })?
        .filter_map(|r| r.ok())
        .collect();

    Ok(Json(stacks))
}

/// POST /api/v1/stacks
pub async fn create(
    State(state): State<SharedState>,
    Json(body): Json<CreateStackRequest>,
) -> AppResult<impl IntoResponse> {
    if body.name.trim().is_empty() || body.yaml.trim().is_empty() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.compose.name_and_yaml_required",
        )));
    }
    if !crate::safe_path::is_safe_service_name(body.name.trim()) {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.name_unsafe_chars",
        )));
    }

    let id = uuid::Uuid::new_v4().to_string();
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    db.execute(
        "INSERT INTO services (id, name, service_type, compose_content, status)
         VALUES (?1, ?2, 'compose', ?3, 'created')",
        rusqlite::params![id, body.name.trim(), body.yaml],
    )?;

    Ok(Json(serde_json::json!({"ok": true, "id": id})))
}

/// GET /api/v1/stacks/:id
pub async fn get(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let result = db.query_row(
        "SELECT id, name, compose_content, status FROM services WHERE id = ?1 AND service_type = 'compose'",
        [&id],
        |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
                "yaml": row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                "status": row.get::<_, String>(3)?,
            }))
        },
    ).map_err(|_| AppError::NotFound(crate::i18n::te_args("errors.compose.stack_not_found", &[("id", &id)])))?;

    Ok(Json(result))
}

/// PUT /api/v1/stacks/:id — update a compose stack's YAML, optionally redeploying.
///
/// Mirrors `create_compose`: Pier identity labels are injected into the stored
/// YAML so container discovery (Logs tab, port-sync, recreate, proxy) keeps
/// working — the previous handler wrote the raw YAML and stripped them. With
/// `redeploy: true` the change is applied to the running stack (writes compose +
/// `.env` to disk, runs `docker compose up`, re-syncs ports); the default
/// `false` only persists to the DB, matching `PUT /env` semantics.
pub async fn update(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateStackRequest>,
) -> AppResult<impl IntoResponse> {
    crate::i18n::to_the_end(update_stack(state, id, body)).await?
}

async fn update_stack(
    state: SharedState,
    id: String,
    body: UpdateStackRequest,
) -> AppResult<Json<serde_json::Value>> {
    // Fetch the target compose service first, so we have its name (for the stack
    // dir) and catalog_id (for label injection), and a clean 404 if it doesn't
    // exist or isn't a compose service.
    let (name, catalog_id): (String, Option<String>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, catalog_id FROM services WHERE id = ?1 AND service_type = 'compose'",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.compose.stack_not_found",
                &[("id", &id)],
            ))
        })?
    };

    // Inject Pier identity labels (idempotent) so discovery can correlate this
    // stack's containers by pier.service.id. Without this a PUT strips the labels
    // create_compose added, breaking the Logs tab / port-sync / recreate.
    // Not one that holds a file for each server of a cluster: it is no single
    // compose file.
    let yaml = if crate::deploy::placement::is_split(&body.yaml) {
        body.yaml.clone()
    } else {
        crate::deploy::inject_pier_labels(
            &body.yaml,
            &id,
            catalog_id.as_deref().unwrap_or("docker-compose"),
        )
    };

    // Persist the labeled YAML.
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "UPDATE services SET compose_content = ?1, updated_at = datetime('now')
             WHERE id = ?2 AND service_type = 'compose'",
            rusqlite::params![yaml, id],
        )?;
    }

    if !body.redeploy {
        // DB + labels persisted; running container left untouched (same opt-out
        // semantics as PUT /env with redeploy:false).
        return Ok(Json(serde_json::json!({"ok": true})));
    }

    // Apply to the running stack. Use the `pier-{slug}` stack-name convention
    // that create_compose / write_env_file / persist_container_name use — a
    // docker-compose resource lives in stacks/pier-{slug}/, not stacks/{name}/.
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));

    let auth_map = state
        .db
        .lock()
        .ok()
        .and_then(|db| docker::auth::auth_map_for_service(&db, &id).ok())
        .unwrap_or_default();
    let auth = if auth_map.is_empty() {
        None
    } else {
        Some(auth_map)
    };

    // deploy_service_stack materializes .env + docker-compose.yml on disk and
    // runs `docker compose up`, so DB and disk end up consistent.
    let placement = crate::deploy::placement::of(&state, &id);
    let result = match &placement {
        Some(p) => p.up(&state, &id, &stack_name, false).await,
        None => docker::deploy_service_stack(&state, &id, &stack_name, &yaml, auth).await,
    };
    if let (Ok(_), Some(p)) = (&result, &placement) {
        p.settle(&state, &id, &stack_name).await;
    } else if result.is_ok() {
        // Record the real docker-compose container name and re-sync ports so the
        // Logs tab and API reflect the updated stack.
        crate::deploy::persist_container_name(&state, &id, &stack_name).await;
        crate::deploy::update_ports_from_compose(&state, &id, &yaml);
    }
    let status = if result.is_ok() { "running" } else { "failed" };
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let _ = db.execute(
            "UPDATE services SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
            rusqlite::params![status, id],
        );
    }
    result.map_err(|e| AppError::Internal(anyhow::anyhow!("Redeploy failed: {e}")))?;

    Ok(Json(serde_json::json!({"ok": true, "redeployed": true})))
}

/// POST /api/v1/stacks/:id/deploy
pub async fn deploy(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    crate::i18n::to_the_end(deploy_stored(state, id)).await?
}

async fn deploy_stored(state: SharedState, id: String) -> AppResult<Json<serde_json::Value>> {
    let (name, yaml) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, compose_content FROM services WHERE id = ?1 AND service_type = 'compose'",
            [&id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.compose.stack_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let yaml =
        yaml.ok_or_else(|| AppError::BadRequest(crate::i18n::te("errors.compose.stack_no_yaml")))?;

    let auth_map = state
        .db
        .lock()
        .ok()
        .and_then(|db| docker::auth::auth_map_for_service(&db, &id).ok())
        .unwrap_or_default();
    let auth = if auth_map.is_empty() {
        None
    } else {
        Some(auth_map)
    };

    let output = if let Some(placement) = crate::deploy::placement::of(&state, &id) {
        let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
        placement
            .up(&state, &id, &stack_name, false)
            .await
            .map_err(|e| AppError::OperationFailed(e.to_string()))?
    } else {
        let output = docker::deploy_service_stack(&state, &id, &name, &yaml, auth).await?;
        // Populate port_allocations / services.port from the compose `ports:` so
        // this standalone stack reports its ports like every other deploy path.
        crate::deploy::update_ports_from_compose(&state, &id, &yaml);
        output
    };

    // Update status
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let _ = db.execute(
        "UPDATE services SET status = 'running', updated_at = datetime('now') WHERE id = ?1",
        [&id],
    );

    Ok(Json(serde_json::json!({"ok": true, "output": output})))
}

/// POST /api/v1/stacks/:id/down
pub async fn down(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name FROM services WHERE id = ?1 AND service_type = 'compose'",
            [&id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.compose.stack_not_found",
                &[("id", &id)],
            ))
        })?
    };

    let output = if let Some(placement) = crate::deploy::placement::of(&state, &id) {
        let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
        placement
            .down(&state, &stack_name)
            .await
            .map_err(|e| AppError::OperationFailed(e.to_string()))?
    } else {
        docker::compose::down_stack(&name, &state.config).await?
    };

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let _ = db.execute(
        "UPDATE services SET status = 'stopped', updated_at = datetime('now') WHERE id = ?1",
        [&id],
    );

    Ok(Json(serde_json::json!({"ok": true, "output": output})))
}

/// DELETE /api/v1/stacks/:id
pub async fn remove(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name FROM services WHERE id = ?1 AND service_type = 'compose'",
            [&id],
            |row| row.get::<_, String>(0),
        )
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.compose.stack_not_found",
                &[("id", &id)],
            ))
        })?
    };

    // Its containers on other servers are only removed from the service page.
    crate::deploy::placement::require_here(&state, &id)?;
    let left = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        crate::deploy::relocate::left_behind(&db, &id)?
    };
    if let Some(key) = left {
        return Err(AppError::Conflict(crate::i18n::te(key)));
    }
    // Auto-healing must not bring back what is being removed.
    let _guard = crate::healing::guard::lock(&id).await;
    crate::api::resources::remove_service_containers(&state, &id).await?;

    // Drop the stack's Traefik router with it — left behind, Traefik keeps
    // routing the host and renewing its certificate forever.
    let _ = crate::proxy::config::remove_domain_config(&state.config.data_dir, &id);

    // Down first, ignore errors
    let _ = docker::compose::down_stack(&name, &state.config).await;
    // Its volumes stay, and so does what root wrote in its directory.
    let mut left = None;
    if let Err(e) = docker::compose::remove_stack(&name, &state.config, false).await {
        tracing::warn!("Stack {name} dir remove failed: {e:#}");
        left = docker::compose::left_behind(&name, &state.config);
    }

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    db.execute("DELETE FROM services WHERE id = ?1", [&id])?;
    crate::healing::forget_service(&db, &id);

    Ok(Json(serde_json::json!({
        "ok": true,
        "action": "removed",
        "warning": left.as_deref().map(crate::api::resources::folder_left),
        "left_behind": left,
    })))
}
