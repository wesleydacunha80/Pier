//! Built-in MCP server: lets Claude and other AI clients operate Pier as the
//! person who connected them.
//!
//! * [`server`] speaks MCP (Streamable HTTP, JSON responses) at `/mcp`.
//! * [`tools`] is what the client can do. Each tool goes through Pier's own API
//!   in-process, as the connected user, so every role check applies unchanged.
//! * [`oauth`] signs people in: OAuth 2.1 with PKCE and dynamic client
//!   registration, which is what claude.ai connectors use.
//!
//! Off by default. It needs the platform domain, because clients on the web
//! reach it through Traefik with a valid certificate, and because that domain,
//! never the request's `Host`, names the OAuth issuer.

pub mod oauth;
mod server;
#[cfg(test)]
mod tests;
mod tools;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::GlobalRole;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

const ENABLED: &str = "mcp.enabled";

fn setting(db: &Connection, key: &str) -> String {
    db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .unwrap_or_default()
}

/// `https://<platform domain>`, or `None` while the panel has no public domain.
fn public_url(db: &Connection) -> Option<String> {
    let domain = crate::proxy::config::normalize_domain(&setting(db, "proxy.platform_domain"));
    if domain.is_empty() || setting(db, "proxy.enabled") == "false" {
        return None;
    }
    Some(match crate::proxy::options::https_port(db) {
        443 => format!("https://{domain}"),
        port => format!("https://{domain}:{port}"),
    })
}

/// The public URL while MCP is turned on.
fn active_url(db: &Connection) -> Option<String> {
    (setting(db, ENABLED) == "true")
        .then(|| public_url(db))
        .flatten()
}

fn lock(state: &SharedState) -> AppResult<std::sync::MutexGuard<'_, Connection>> {
    Ok(state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?)
}

/// `/mcp` and the OAuth endpoints. Outside `/api/v1`: clients look for the
/// `.well-known` documents at the root of the host.
pub fn router(state: SharedState) -> Router<SharedState> {
    let api: Router = crate::api::api_router(state.clone()).with_state(state);
    Router::new()
        .route(
            "/mcp",
            post(server::handle)
                .get(server::no_stream)
                .delete(server::no_stream),
        )
        .layer(Extension(server::Api(api)))
        .merge(oauth::router())
}

/// `GET /api/v1/account/mcp`: the address and the caller's own connections.
pub async fn status(
    State(state): State<SharedState>,
    Extension(user): Extension<AuthUser>,
) -> AppResult<Json<Value>> {
    let db = lock(&state)?;
    Ok(Json(json!({
        "enabled": active_url(&db).is_some(),
        "url": public_url(&db).map(|u| format!("{u}/mcp")),
        "standard_port": crate::proxy::options::https_port(&db) == 443,
        "can_manage": user.global_role.at_least(GlobalRole::Admin),
        "connections": oauth::connections(&db, &user.id)?,
    })))
}

/// `DELETE /api/v1/account/mcp/{id}`: disconnect one of the caller's clients.
pub async fn disconnect(
    State(state): State<SharedState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let removed = lock(&state)?.execute(
        "DELETE FROM mcp_connections WHERE id = ?1 AND user_id = ?2",
        [&id, &user.id],
    )?;
    if removed == 0 {
        return Err(AppError::NotFound(crate::i18n::te(
            "mcp.err_connection_not_found",
        )));
    }
    crate::auth::audit::log(
        &state,
        crate::auth::audit::AuthEvent::McpDisconnected,
        Some(&user.id),
        None,
        None,
        None,
    );
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
pub struct Settings {
    pub enabled: bool,
}

/// `PUT /api/v1/admin/settings/mcp`: turn the server on or off (admins).
pub async fn update_settings(
    State(state): State<SharedState>,
    Extension(user): Extension<AuthUser>,
    Json(body): Json<Settings>,
) -> AppResult<Json<Value>> {
    {
        let db = lock(&state)?;
        if body.enabled && public_url(&db).is_none() {
            return Err(AppError::BadRequest(crate::i18n::te(
                "mcp.err_needs_domain",
            )));
        }
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            [ENABLED, if body.enabled { "true" } else { "false" }],
        )?;
    }
    crate::auth::audit::log(
        &state,
        crate::auth::audit::AuthEvent::McpSettingsChanged,
        Some(&user.id),
        None,
        None,
        Some(json!({ "enabled": body.enabled })),
    );
    Ok(Json(json!({ "ok": true })))
}

/// Routes any signed-in person may use, merged into `/api/v1`.
pub fn account_routes() -> Router<SharedState> {
    Router::new()
        .route("/account/mcp", get(status))
        .route("/account/mcp/{id}", axum::routing::delete(disconnect))
        .route("/account/mcp/requests/{id}", post(oauth::decide))
}
