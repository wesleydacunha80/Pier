//! What a service on another server is doing: its containers and their logs,
//! asked of the agents. The pages for local containers read this server's
//! Docker, which knows nothing of them.

use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::{enforce_resource_role, ProjectRole};
use crate::deploy::{placement, remote};
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

fn stack_of(state: &SharedState, id: &str) -> AppResult<String> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let name: String = db
        .query_row("SELECT name FROM services WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .map_err(|_| {
            AppError::NotFound(crate::i18n::te_args(
                "errors.resources.resource_not_found",
                &[("id", id)],
            ))
        })?;
    Ok(format!("pier-{}", name.to_lowercase().replace(' ', "-")))
}

/// GET /api/v1/resources/{id}/containers — the service's containers on other
/// servers. A server that does not answer is listed with the reason.
pub async fn containers(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let stack_name = stack_of(&state, &id)?;
    let mut servers = Vec::new();
    for server_id in placement::remote_servers(&state, &id) {
        let found = match crate::api::servers::get_server_info(&state, &server_id) {
            Ok(conn) => remote::containers(&conn, &stack_name).await,
            Err(e) => Err(anyhow::anyhow!("{e}")),
        };
        let (list, error) = match found {
            Ok(found) => (shown(&found), Value::Null),
            Err(e) => (Vec::new(), e.to_string().into()),
        };
        servers.push(json!({
            "server_id": server_id,
            "server_name": placement::server_name(&state, &server_id),
            "containers": list,
            "error": error,
        }));
    }
    Ok(Json(json!({ "servers": servers })))
}

/// Without the mounts: they name folders of the other server.
fn shown(found: &Value) -> Vec<Value> {
    let mut list = found["containers"].as_array().cloned().unwrap_or_default();
    for container in &mut list {
        if let Some(fields) = container.as_object_mut() {
            fields.remove("mounts");
        }
    }
    list
}

#[derive(Deserialize)]
pub struct LogsQuery {
    server_id: String,
    container: String,
    #[serde(default)]
    tail: Option<u64>,
    #[serde(default)]
    since: Option<String>,
}

/// GET /api/v1/resources/{id}/containers/logs — the agent answers only for a
/// container of this service's stack.
pub async fn logs(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> AppResult<impl IntoResponse> {
    enforce_resource_role(&state, &user, &id, ProjectRole::Viewer)?;
    let stack_name = stack_of(&state, &id)?;
    if !placement::remote_servers(&state, &id).contains(&query.server_id) {
        return Err(AppError::NotFound(crate::i18n::te_args(
            "errors.servers.server_not_found",
            &[("id", &query.server_id)],
        )));
    }
    let conn = crate::api::servers::get_server_info(&state, &query.server_id)?;
    let lines = remote::logs(
        &conn,
        &stack_name,
        &query.container,
        query.tail.unwrap_or(200).min(5000),
        query.since.as_deref().unwrap_or_default(),
    )
    .await
    .map_err(|e| AppError::OperationFailed(e.to_string()))?;
    Ok(Json(json!({ "lines": lines })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn mounts_stay_out_of_the_answer() {
        let found = serde_json::json!({
            "present": true,
            "containers": [{"name": "a", "mounts": [{"source": "/srv"}]}],
        });
        assert_eq!(super::shown(&found), [serde_json::json!({"name": "a"})]);
    }
}
