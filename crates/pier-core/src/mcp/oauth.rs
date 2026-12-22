//! OAuth 2.1 authorization server for MCP clients.
//!
//! Public clients only, with mandatory PKCE (S256). A client registers itself
//! (RFC 7591), sends the person to `/oauth/authorize`, and the person approves
//! on a panel page behind the normal login, 2FA included. Codes and tokens are
//! stored as sha256 hashes. Access tokens work only on `/mcp`: the rest of the
//! API does not know them.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Form, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_governor::governor::GovernorConfigBuilder;
use tower_governor::GovernorLayer;

use crate::auth::api_token::hash;
use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::auth::rbac::{membership, GlobalRole};
use crate::error::{AppError, AppResult};
use crate::i18n::te;
use crate::state::SharedState;

pub(super) const ACCESS_PREFIX: &str = "pier_mcp_";
const REFRESH_PREFIX: &str = "pier_mcpr_";
const SCOPE: &str = "pier";

const REQUEST_TTL: i64 = 15 * 60;
const CODE_TTL: i64 = 60;
const ACCESS_TTL: i64 = 60 * 60;
/// A connection unused for this long has to be approved again.
const REFRESH_TTL: i64 = 30 * 24 * 60 * 60;
/// How long the previous refresh token still works, for a client that lost the
/// answer to its refresh. Later use means it leaked: the connection is dropped.
const REFRESH_GRACE: i64 = 60;
const UNUSED_CLIENT_TTL: i64 = 24 * 60 * 60;
const MAX_UNUSED_CLIENTS: i64 = 500;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn secret(prefix: &str) -> String {
    let bytes: [u8; 32] = rand::random();
    format!("{prefix}{}", hex::encode(bytes))
}

pub(super) fn router() -> Router<SharedState> {
    // Peer IP is the proxy's here, so these limits are shared by everyone.
    let register_limit = Arc::new(
        GovernorConfigBuilder::default()
            .per_second(5)
            .burst_size(20)
            .finish()
            .expect("mcp register governor config"),
    );
    let flow_limit = Arc::new(
        GovernorConfigBuilder::default()
            .per_second(1)
            .burst_size(60)
            .finish()
            .expect("mcp oauth governor config"),
    );
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata),
        )
        .route(
            "/oauth/register",
            post(register).layer(GovernorLayer::new(register_limit)),
        )
        .route(
            "/oauth/authorize",
            get(authorize).layer(GovernorLayer::new(flow_limit.clone())),
        )
        .route(
            "/oauth/token",
            post(token).layer(GovernorLayer::new(flow_limit)),
        )
}

/// An OAuth error answer (RFC 6749, section 5.2).
struct OAuthError(StatusCode, &'static str, &'static str);

impl OAuthError {
    fn bad(code: &'static str, description: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, code, description)
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        (
            self.0,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": self.1, "error_description": self.2 })),
        )
            .into_response()
    }
}

impl From<rusqlite::Error> for OAuthError {
    fn from(e: rusqlite::Error) -> Self {
        tracing::error!("mcp oauth: {e}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal error",
        )
    }
}

impl From<AppError> for OAuthError {
    fn from(e: AppError) -> Self {
        tracing::error!("mcp oauth: {e}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal error",
        )
    }
}

fn base(db: &Connection) -> Result<String, OAuthError> {
    super::active_url(db).ok_or(OAuthError(
        StatusCode::NOT_FOUND,
        "not_found",
        "MCP is turned off",
    ))
}

/// Whether `resource` (RFC 8707), when sent, is this server.
fn resource_ok(resource: Option<&String>, base: &str) -> bool {
    resource.is_none_or(|r| {
        let r = r.trim_end_matches('/');
        r == base || r.strip_prefix(base) == Some("/mcp")
    })
}

async fn resource_metadata(State(state): State<SharedState>) -> Result<Json<Value>, OAuthError> {
    let db = super::lock(&state)?;
    let base = base(&db)?;
    Ok(Json(json!({
        "resource": format!("{base}/mcp"),
        "resource_name": "Pier",
        "authorization_servers": [base],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
    })))
}

async fn server_metadata(State(state): State<SharedState>) -> Result<Json<Value>, OAuthError> {
    let db = super::lock(&state)?;
    let base = base(&db)?;
    Ok(Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "authorization_response_iss_parameter_supported": true,
    })))
}

// ── Client registration ─────────────────────────────────────────────

fn is_loopback(url: &url::Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// HTTPS, a server on the person's own machine, or the Cursor app.
fn valid_redirect(uri: &str) -> bool {
    url::Url::parse(uri).is_ok_and(|u| {
        u.fragment().is_none()
            && u.username().is_empty()
            && u.password().is_none()
            && ((u.scheme() == "https" && u.host_str().is_some())
                || is_loopback(&u)
                || u.scheme() == "cursor")
    })
}

/// Exact match, except that a loopback port may change (RFC 8252, section 7.3).
fn redirect_matches(registered: &str, given: &str) -> bool {
    if registered == given {
        return true;
    }
    match (url::Url::parse(registered), url::Url::parse(given)) {
        (Ok(a), Ok(b)) => {
            is_loopback(&a)
                && is_loopback(&b)
                && valid_redirect(given)
                && a.host_str() == b.host_str()
                && a.path() == b.path()
                && a.query() == b.query()
        }
        _ => false,
    }
}

#[derive(Deserialize)]
struct Registration {
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    redirect_uris: Vec<String>,
}

async fn register(
    State(state): State<SharedState>,
    Json(body): Json<Registration>,
) -> Result<Response, OAuthError> {
    let db = super::lock(&state)?;
    base(&db)?;

    let uris = body.redirect_uris;
    if uris.is_empty()
        || uris.len() > 10
        || uris.iter().any(|u| u.len() > 2000 || !valid_redirect(u))
    {
        return Err(OAuthError::bad(
            "invalid_redirect_uri",
            "redirect_uris must be https, or http on localhost",
        ));
    }
    let name: String = body
        .client_name
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let name = match name.trim() {
        "" => "MCP client",
        n => n,
    };

    let now = now();
    db.execute(
        "DELETE FROM mcp_clients WHERE used = 0 AND created_at < ?1",
        [now - UNUSED_CLIENT_TTL],
    )?;
    let unused: i64 = db.query_row("SELECT COUNT(*) FROM mcp_clients WHERE used = 0", [], |r| {
        r.get(0)
    })?;
    if unused >= MAX_UNUSED_CLIENTS {
        return Err(OAuthError(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "too many pending registrations, try again later",
        ));
    }

    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO mcp_clients (id, name, redirect_uris, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![id, name, json!(uris).to_string(), now],
    )?;
    Ok((
        StatusCode::CREATED,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "client_id": id,
            "client_id_issued_at": now,
            "client_name": name,
            "redirect_uris": uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "scope": SCOPE,
        })),
    )
        .into_response())
}

// ── Authorization ───────────────────────────────────────────────────

/// The client's redirect URI with the outcome added to its query.
fn redirect_to(
    uri: &str,
    outcome: (&str, &str),
    state: Option<&str>,
    issuer: &str,
) -> AppResult<String> {
    let mut url =
        url::Url::parse(uri).map_err(|e| AppError::Internal(anyhow::anyhow!("redirect: {e}")))?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair(outcome.0, outcome.1);
        if let Some(s) = state {
            q.append_pair("state", s);
        }
        q.append_pair("iss", issuer);
    }
    Ok(url.into())
}

/// `GET /oauth/authorize`: check the request, remember it and move on to the
/// panel page. The page gets only an id, so the login redirect stays short and
/// nothing in the address can change what is approved.
async fn authorize(
    State(state): State<SharedState>,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    let db = super::lock(&state)?;
    let base =
        super::active_url(&db).ok_or_else(|| AppError::NotFound(te("mcp.err_turned_off")))?;

    // Until the client and its address are known, nothing is redirected.
    let unknown = || AppError::BadRequest(te("mcp.err_unknown_client"));
    let client_id = q.get("client_id").ok_or_else(unknown)?;
    let redirect_uri = q.get("redirect_uri").ok_or_else(unknown)?;
    let registered: String = db
        .query_row(
            "SELECT redirect_uris FROM mcp_clients WHERE id = ?1",
            [client_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(unknown)?;
    let registered: Vec<String> = serde_json::from_str(&registered).unwrap_or_default();
    if !registered.iter().any(|r| redirect_matches(r, redirect_uri)) {
        return Err(unknown());
    }

    let client_state = q.get("state").map(String::as_str);
    let challenge = q.get("code_challenge").map(String::as_str).unwrap_or("");
    let problem = if q.get("response_type").map(String::as_str) != Some("code") {
        Some("unsupported_response_type")
    } else if q.get("code_challenge_method").map(String::as_str) != Some("S256")
        || challenge.len() != 43
        || client_state.is_some_and(|s| s.len() > 4000)
    {
        Some("invalid_request")
    } else if !resource_ok(q.get("resource"), &base) {
        Some("invalid_target")
    } else {
        None
    };
    if let Some(code) = problem {
        let to = redirect_to(redirect_uri, ("error", code), client_state, &base)?;
        return Ok(Redirect::to(&to).into_response());
    }

    let now = now();
    db.execute("DELETE FROM mcp_requests WHERE expires_at < ?1", [now])?;
    let id = secret("");
    db.execute(
        "INSERT INTO mcp_requests (id, client_id, redirect_uri, state, code_challenge, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id,
            client_id,
            redirect_uri,
            client_state,
            challenge,
            now + REQUEST_TTL
        ],
    )?;
    Ok(Redirect::to(&format!("/oauth/consent/{id}")).into_response())
}

/// `GET /oauth/consent/{id}` (signed in): what is asking, and what it may do.
pub async fn consent_page(
    State(state): State<SharedState>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<Response> {
    let ctx = {
        let db = super::lock(&state)?;
        let request: Option<(String, String)> = db
            .query_row(
                "SELECT c.name, r.redirect_uri
                 FROM mcp_requests r JOIN mcp_clients c ON c.id = r.client_id
                 WHERE r.id = ?1 AND r.code_hash IS NULL AND r.expires_at > ?2",
                params![id, now()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((client, redirect_uri)) = request.filter(|_| super::active_url(&db).is_some())
        else {
            return Err(AppError::NotFound(te("mcp.err_request_expired")));
        };
        let destination = url::Url::parse(&redirect_uri)
            .ok()
            .and_then(|u| {
                let host = u.host_str()?.to_string();
                Some(if u.scheme() == "cursor" {
                    "Cursor".to_string()
                } else {
                    host
                })
            })
            .unwrap_or_default();
        let is_admin = user.global_role.at_least(GlobalRole::Admin);
        let projects = if is_admin {
            Vec::new()
        } else {
            project_roles(&db, &user.id)?
        };
        let can_write = is_admin || projects.iter().any(|(_, role)| role != "viewer");
        minijinja::context! {
            request_id => id,
            client => client,
            destination => destination,
            user => user.username,
            is_admin => is_admin,
            can_write => can_write,
            projects => projects,
        }
    };
    let mut page = crate::ui::pages::render(&state, "mcp/consent.html", ctx)?;
    page.headers_mut().insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    Ok(page)
}

/// `(project name, role)` of every project the user belongs to.
fn project_roles(db: &Connection, user_id: &str) -> AppResult<Vec<(String, String)>> {
    let mut out = Vec::new();
    for m in membership::list_for_user(db, user_id)? {
        let name: String = db.query_row(
            "SELECT name FROM projects WHERE id = ?1",
            [&m.project_id],
            |r| r.get(0),
        )?;
        out.push((name, m.role.as_str().to_string()));
    }
    out.sort();
    Ok(out)
}

#[derive(Deserialize)]
pub struct Decision {
    pub approve: bool,
    #[serde(default)]
    pub read_only: bool,
}

/// `POST /api/v1/account/mcp/requests/{id}`: the person's answer. Only from a
/// browser session, so a token can never approve further access for itself.
pub async fn decide(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(user): Extension<AuthUser>,
    Path(id): Path<String>,
    Json(body): Json<Decision>,
) -> AppResult<Json<Value>> {
    if user.session_id.is_empty() {
        return Err(AppError::Forbidden(te("mcp.err_needs_session")));
    }
    let (redirect, client) = {
        let db = super::lock(&state)?;
        let base =
            super::active_url(&db).ok_or_else(|| AppError::NotFound(te("mcp.err_turned_off")))?;
        let (redirect_uri, client_state, client): (String, Option<String>, String) = db
            .query_row(
                "SELECT r.redirect_uri, r.state, c.name
                 FROM mcp_requests r JOIN mcp_clients c ON c.id = r.client_id
                 WHERE r.id = ?1 AND r.code_hash IS NULL AND r.expires_at > ?2",
                params![id, now()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| AppError::NotFound(te("mcp.err_request_expired")))?;

        if !body.approve {
            db.execute("DELETE FROM mcp_requests WHERE id = ?1", [&id])?;
            let to = redirect_to(
                &redirect_uri,
                ("error", "access_denied"),
                client_state.as_deref(),
                &base,
            )?;
            return Ok(Json(json!({ "redirect": to })));
        }

        let code = secret("");
        db.execute(
            "UPDATE mcp_requests
             SET user_id = ?2, read_only = ?3, code_hash = ?4, expires_at = ?5
             WHERE id = ?1",
            params![id, user.id, body.read_only, hash(&code), now() + CODE_TTL],
        )?;
        let to = redirect_to(
            &redirect_uri,
            ("code", &code),
            client_state.as_deref(),
            &base,
        )?;
        (to, client)
    };
    audit::log(
        &state,
        AuthEvent::McpConnected,
        Some(&user.id),
        Some(addr.ip()),
        None,
        Some(json!({ "client": client, "read_only": body.read_only })),
    );
    Ok(Json(json!({ "redirect": redirect })))
}

// ── Tokens ──────────────────────────────────────────────────────────

async fn token(
    State(state): State<SharedState>,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, OAuthError> {
    let mut db = super::lock(&state)?;
    let base = base(&db)?;
    if !resource_ok(form.get("resource"), &base) {
        return Err(OAuthError::bad("invalid_target", "unknown resource"));
    }
    let answer = match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => exchange_code(&mut db, &form)?,
        Some("refresh_token") => refresh(&db, &form)?,
        _ => {
            return Err(OAuthError::bad(
                "unsupported_grant_type",
                "use authorization_code or refresh_token",
            ))
        }
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(answer)).into_response())
}

fn field<'a>(form: &'a HashMap<String, String>, key: &str) -> Result<&'a str, OAuthError> {
    form.get(key)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .ok_or(OAuthError::bad(
            "invalid_request",
            "a required parameter is missing",
        ))
}

fn token_answer(access: &str, refresh: &str) -> Value {
    json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": ACCESS_TTL,
        "refresh_token": refresh,
        "scope": SCOPE,
    })
}

fn pkce_ok(verifier: &str, challenge: &str) -> bool {
    let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));
    computed.as_bytes().ct_eq(challenge.as_bytes()).into()
}

fn exchange_code(db: &mut Connection, form: &HashMap<String, String>) -> Result<Value, OAuthError> {
    let invalid = || OAuthError::bad("invalid_grant", "the code is invalid or has expired");
    let client_id = field(form, "client_id")?;
    let code = hash(field(form, "code")?);
    let redirect_uri = field(form, "redirect_uri")?;
    let verifier = field(form, "code_verifier")?;

    struct Approved {
        id: String,
        client_id: String,
        redirect_uri: String,
        challenge: String,
        user_id: String,
        read_only: bool,
        expires_at: i64,
    }
    let approved = db
        .query_row(
            "SELECT id, client_id, redirect_uri, code_challenge, user_id, read_only, expires_at
             FROM mcp_requests WHERE code_hash = ?1 AND user_id IS NOT NULL",
            [&code],
            |r| {
                Ok(Approved {
                    id: r.get(0)?,
                    client_id: r.get(1)?,
                    redirect_uri: r.get(2)?,
                    challenge: r.get(3)?,
                    user_id: r.get(4)?,
                    read_only: r.get(5)?,
                    expires_at: r.get(6)?,
                })
            },
        )
        .optional()?
        .ok_or_else(invalid)?;
    // One attempt per code, right or wrong.
    db.execute("DELETE FROM mcp_requests WHERE id = ?1", [&approved.id])?;

    let now = now();
    if approved.expires_at < now
        || approved.client_id != client_id
        || approved.redirect_uri != redirect_uri
        || !pkce_ok(verifier, &approved.challenge)
    {
        return Err(invalid());
    }

    let (access, refresh) = (secret(ACCESS_PREFIX), secret(REFRESH_PREFIX));
    let tx = db.transaction()?;
    tx.execute("UPDATE mcp_clients SET used = 1 WHERE id = ?1", [client_id])?;
    tx.execute(
        "DELETE FROM mcp_connections WHERE refresh_expires_at < ?1",
        [now],
    )?;
    tx.execute(
        "INSERT INTO mcp_connections
            (id, user_id, client_id, read_only, access_hash, access_expires_at,
             refresh_hash, refresh_expires_at, refreshed_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            uuid::Uuid::new_v4().to_string(),
            approved.user_id,
            client_id,
            approved.read_only,
            hash(&access),
            now + ACCESS_TTL,
            hash(&refresh),
            now + REFRESH_TTL,
            now,
        ],
    )?;
    tx.commit()?;
    Ok(token_answer(&access, &refresh))
}

fn refresh(db: &Connection, form: &HashMap<String, String>) -> Result<Value, OAuthError> {
    let invalid = || OAuthError::bad("invalid_grant", "the refresh token is no longer valid");
    let client_id = field(form, "client_id")?;
    let given = hash(field(form, "refresh_token")?);
    let now = now();

    let (id, current, refreshed_at): (String, bool, i64) = db
        .query_row(
            "SELECT c.id, c.refresh_hash = ?1, c.refreshed_at
             FROM mcp_connections c JOIN users u ON u.id = c.user_id
             WHERE (c.refresh_hash = ?1 OR c.previous_refresh_hash = ?1)
               AND c.client_id = ?2 AND c.refresh_expires_at > ?3 AND u.is_active = 1",
            params![given, client_id, now],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(invalid)?;

    if !current && now - refreshed_at > REFRESH_GRACE {
        tracing::warn!("mcp oauth: an old refresh token was reused, dropping connection {id}");
        db.execute("DELETE FROM mcp_connections WHERE id = ?1", [&id])?;
        return Err(invalid());
    }

    let (access, refresh) = (secret(ACCESS_PREFIX), secret(REFRESH_PREFIX));
    // A retry with the previous token keeps it as the previous one, and does
    // not restart its grace period.
    db.execute(
        "UPDATE mcp_connections
         SET access_hash = ?2, access_expires_at = ?3,
             previous_refresh_hash = ?4, refresh_hash = ?5, refresh_expires_at = ?6,
             refreshed_at = CASE WHEN ?7 THEN ?8 ELSE refreshed_at END
         WHERE id = ?1",
        params![
            id,
            hash(&access),
            now + ACCESS_TTL,
            given,
            hash(&refresh),
            now + REFRESH_TTL,
            current,
            now,
        ],
    )?;
    Ok(token_answer(&access, &refresh))
}

/// The person behind an access token, and whether they granted reading only.
pub(super) fn lookup(db: &Connection, token: &str) -> rusqlite::Result<Option<(AuthUser, bool)>> {
    let now = now();
    let found = db
        .query_row(
            "SELECT c.id, c.read_only, u.id, u.username, u.role, u.global_role
             FROM mcp_connections c JOIN users u ON u.id = c.user_id
             WHERE c.access_hash = ?1 AND c.access_expires_at > ?2 AND u.is_active = 1",
            params![hash(token), now],
            |r| {
                let global_role: String = r.get(5)?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, bool>(1)?,
                    AuthUser {
                        id: r.get(2)?,
                        username: r.get(3)?,
                        role: r.get(4)?,
                        global_role: GlobalRole::parse(&global_role).unwrap_or(GlobalRole::User),
                        session_id: String::new(),
                        is_peer: false,
                    },
                ))
            },
        )
        .optional()?;
    let Some((id, read_only, user)) = found else {
        return Ok(None);
    };
    // At most one write a minute; it is only shown in the list of connections.
    let _ = db.execute(
        "UPDATE mcp_connections SET last_used_at = ?2
         WHERE id = ?1 AND COALESCE(last_used_at, 0) < ?2 - 60",
        params![id, now],
    );
    Ok(Some((user, read_only)))
}

/// The user's live connections, for the settings page.
pub(super) fn connections(db: &Connection, user_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(
        "SELECT m.id, c.name, m.read_only, m.created_at, m.last_used_at
         FROM mcp_connections m JOIN mcp_clients c ON c.id = m.client_id
         WHERE m.user_id = ?1 AND m.refresh_expires_at > ?2
         ORDER BY m.created_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id, now()], |r| {
        Ok(json!({
            "id": r.get::<_, String>(0)?,
            "client": r.get::<_, String>(1)?,
            "read_only": r.get::<_, bool>(2)?,
            "created_at": r.get::<_, i64>(3)?,
            "last_used_at": r.get::<_, Option<i64>>(4)?,
        }))
    })?;
    rows.collect()
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn redirect_uris_are_limited_to_safe_targets() {
        for ok in [
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:3118/callback",
            "http://127.0.0.1/cb",
            "cursor://anysphere.cursor-mcp/oauth/callback",
        ] {
            assert!(valid_redirect(ok), "{ok}");
        }
        for bad in [
            "http://example.com/cb",
            "http://localhost.example.com/cb",
            "javascript:alert(1)",
            "data:text/html,x",
            "https://user:pw@example.com/",
            "https://example.com/#x",
            "/relative",
        ] {
            assert!(!valid_redirect(bad), "{bad}");
        }
    }

    #[test]
    fn only_the_loopback_port_may_differ() {
        assert!(redirect_matches(
            "http://localhost/cb",
            "http://localhost:5000/cb"
        ));
        assert!(!redirect_matches(
            "http://localhost/cb",
            "http://localhost:5000/other"
        ));
        assert!(!redirect_matches(
            "https://a.example/cb",
            "https://a.example:444/cb"
        ));
        assert!(!redirect_matches(
            "https://a.example/cb",
            "https://a.example/cb?x=1"
        ));
    }

    /// The example of RFC 7636, appendix B.
    #[test]
    fn pkce_follows_the_rfc() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert!(pkce_ok(verifier, challenge));
        assert!(!pkce_ok("other", challenge));
    }

    #[test]
    fn resource_must_be_this_server() {
        let base = "https://p.example";
        for ok in [
            "https://p.example/mcp",
            "https://p.example/",
            "https://p.example/mcp/",
        ] {
            assert!(resource_ok(Some(&ok.to_string()), base), "{ok}");
        }
        assert!(resource_ok(None, base));
        assert!(!resource_ok(
            Some(&"https://p.example.evil/mcp".into()),
            base
        ));
    }
}
