//! Image notices: a CI job says "this image has a new version" and Pier pulls
//! it and redeploys the services that use it.
//!
//! One token serves every repository. It can do nothing else: it is not an API
//! token and has no user behind it. Only its sha256 is stored, so a lost token
//! is replaced, never read back.
//!
//! The panel's port can stay closed. While a token exists, Traefik passes one
//! path of any site it serves, [`PUBLIC_PATH`], on to [`receive`].

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::{ConnectInfo, State};
use axum::http::header::{HeaderMap, AUTHORIZATION, USER_AGENT};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::auth::api_token;
use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::docker::pull::split_reference;
use crate::error::{AppError, AppResult};
use crate::i18n::te_args;
use crate::state::SharedState;

/// The path a CI job calls, on the domain of any site served by Pier.
pub const PUBLIC_PATH: &str = "/.well-known/pier/image";
/// Where Traefik sends it.
pub const API_PATH: &str = "/api/v1/webhooks/image";

const TOKEN_PREFIX: &str = "pier_image_";
const KEY_HASH: &str = "image_notice.token_hash";
const KEY_PREFIX: &str = "image_notice.token_prefix";
const KEY_CREATED: &str = "image_notice.created_at";
const KEY_USED: &str = "image_notice.last_used_at";

/// How long a notice waits for the redeploy, so the CI job can show a failure.
const WAIT: Duration = Duration::from_secs(4 * 60);

fn get(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
        row.get(0)
    })
    .optional()
}

fn put(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
        [key, value],
    )
    .map(|_| ())
}

/// Replace the token. The one before stops working at once.
fn issue(db: &Connection, now: i64) -> rusqlite::Result<String> {
    let bytes: [u8; 32] = rand::random();
    let token = format!("{TOKEN_PREFIX}{}", hex::encode(bytes));
    let shown: String = token.chars().take(TOKEN_PREFIX.len() + 6).collect();
    let tx = db.unchecked_transaction()?;
    put(&tx, KEY_HASH, &api_token::hash(&token))?;
    put(&tx, KEY_PREFIX, &shown)?;
    put(&tx, KEY_CREATED, &now.to_string())?;
    tx.execute("DELETE FROM settings WHERE key = ?1", [KEY_USED])?;
    tx.commit()?;
    Ok(token)
}

fn forget(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM settings WHERE key IN (?1, ?2, ?3, ?4)",
        [KEY_HASH, KEY_PREFIX, KEY_CREATED, KEY_USED],
    )
    .map(|_| ())
}

fn accepts(db: &Connection, token: &str) -> rusqlite::Result<bool> {
    let Some(stored) = get(db, KEY_HASH)? else {
        return Ok(false);
    };
    let given = api_token::hash(token);
    Ok(bool::from(stored.as_bytes().ct_eq(given.as_bytes())))
}

/// The images a compose file names.
fn compose_images(yaml: &str) -> Vec<&str> {
    yaml.lines()
        .filter_map(|line| line.trim().strip_prefix("image:"))
        .filter_map(|value| value.split_whitespace().next())
        .map(|value| value.trim_matches(['"', '\'']))
        .collect()
}

struct Target {
    id: String,
    name: String,
    remote: bool,
}

/// Services that use `image`. One that was stopped on purpose stays stopped;
/// one whose last version failed gets the new one.
fn targets(db: &Connection, image: &str) -> rusqlite::Result<Vec<Target>> {
    let wanted = split_reference(image);
    let mut stmt = db.prepare(
        "SELECT id, name, compose_content FROM services
         WHERE compose_content IS NOT NULL
           AND COALESCE(git_repo_url, '') = ''
           AND status IN ('running', 'failed', 'deploying')
         ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (id, name, yaml) = row?;
        if compose_images(&yaml)
            .into_iter()
            .any(|used| split_reference(used) == wanted)
        {
            let remote = super::resources::service_on_remote_server(db, &id);
            found.push(Target { id, name, remote });
        }
    }
    Ok(found)
}

/// Make the Traefik route match whether a token exists.
pub fn sync_route(state: &SharedState) -> anyhow::Result<()> {
    let active = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        get(&db, KEY_HASH)?.is_some()
    };
    let target = active.then(|| {
        let (scheme, insecure) = match state.config.tls_mode {
            crate::config::TlsMode::SelfSigned => ("https", true),
            crate::config::TlsMode::Off => ("http", false),
        };
        let url = format!("{scheme}://host.docker.internal:{}", state.config.port);
        (url, insecure)
    });
    crate::proxy::config::write_image_notice_config(
        &state.config.data_dir,
        target
            .as_ref()
            .map(|(url, insecure)| (url.as_str(), *insecure)),
        PUBLIC_PATH,
        API_PATH,
    )
}

/// GET /api/v1/settings/image-notice
pub async fn status(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let number = |key| -> rusqlite::Result<Option<i64>> {
        Ok(get(&db, key)?.and_then(|value| value.parse().ok()))
    };
    let domain: Option<String> = db
        .query_row(
            "SELECT domain FROM domains WHERE ssl_status = 'active' ORDER BY domain LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(Json(serde_json::json!({
        "configured": get(&db, KEY_HASH)?.is_some(),
        "prefix": get(&db, KEY_PREFIX)?,
        "created_at": number(KEY_CREATED)?,
        "last_used_at": number(KEY_USED)?,
        "path": PUBLIC_PATH,
        "url": domain.map(|domain| format!("https://{domain}{PUBLIC_PATH}")),
    })))
}

/// POST /api/v1/settings/image-notice: create the token, or replace it. The
/// answer is the only time it is shown.
pub async fn rotate(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
) -> AppResult<impl IntoResponse> {
    let token = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        issue(&db, chrono::Utc::now().timestamp())?
    };
    record(&state, &user, addr, &headers, "issued");
    sync_route(&state)?;
    Ok(Json(serde_json::json!({ "token": token })))
}

/// DELETE /api/v1/settings/image-notice: no notice is accepted any more.
pub async fn disable(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(user): Extension<AuthUser>,
    headers: HeaderMap,
) -> AppResult<impl IntoResponse> {
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        forget(&db)?;
    }
    record(&state, &user, addr, &headers, "removed");
    sync_route(&state)?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

fn record(
    state: &SharedState,
    user: &AuthUser,
    addr: SocketAddr,
    headers: &HeaderMap,
    action: &str,
) {
    audit::log(
        state,
        AuthEvent::ImageNoticeToken,
        Some(&user.id),
        Some(addr.ip()),
        headers.get(USER_AGENT).and_then(|v| v.to_str().ok()),
        Some(serde_json::json!({ "action": action })),
    );
}

#[derive(Deserialize)]
pub struct Notice {
    pub image: String,
}

/// POST /api/v1/webhooks/image: public, needs the token. Answers once the
/// services run the new image, or with the reason they do not.
pub async fn receive(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(notice): Json<Notice>,
) -> AppResult<impl IntoResponse> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    let image = notice.image.trim().to_string();
    let found = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        if !accepts(&db, token)? {
            return Err(AppError::Unauthorized);
        }
        put(&db, KEY_USED, &chrono::Utc::now().timestamp().to_string())?;
        targets(&db, &image)?
    };
    if found.is_empty() {
        return Err(AppError::NotFound(te_args(
            "errors.image_notice.no_service",
            &[("image", &image)],
        )));
    }
    // To its end even when the CI job gives up waiting.
    let updated = crate::i18n::to_the_end(async move {
        let mut updated = Vec::new();
        for target in found {
            update(&state, &image, &target).await?;
            updated.push(target.name);
        }
        Ok::<_, AppError>(updated)
    })
    .await??;
    Ok(Json(serde_json::json!({ "ok": true, "services": updated })))
}

/// Pull first, so a failed pull leaves the running version alone.
async fn update(state: &SharedState, image: &str, target: &Target) -> AppResult<()> {
    if !target.remote {
        let auth = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            crate::docker::auth::auth_map_for_service(&db, &target.id)?
        };
        let auth = (!auth.is_empty()).then_some(auth);
        if let Err(e) = crate::docker::pull::pull_newest(&state.config, image, &auth).await {
            tracing::warn!("Image notice: pulling {image} for {}: {e}", target.name);
            return Err(AppError::OperationFailed(te_args(
                "errors.image_notice.pull_failed",
                &[("image", image)],
            )));
        }
    }
    // On another server its agent pulls, which "no cache" asks for.
    let _ =
        super::resources::start_redeploy(state.clone(), target.id.clone(), target.remote).await?;
    let started = std::time::Instant::now();
    while started.elapsed() < WAIT {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status: String = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            db.query_row(
                "SELECT status FROM services WHERE id = ?1",
                [&target.id],
                |row| row.get(0),
            )?
        };
        match status.as_str() {
            "deploying" => {}
            "failed" => break,
            _ => {
                tracing::info!("Image notice: {} now runs {image}", target.name);
                return Ok(());
            }
        }
    }
    Err(AppError::OperationFailed(te_args(
        "errors.image_notice.deploy_failed",
        &[("name", &target.name)],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE servers (id TEXT PRIMARY KEY, is_local INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE services (id TEXT PRIMARY KEY, name TEXT, server_id TEXT,
                 status TEXT, git_repo_url TEXT, compose_content TEXT);",
        )
        .unwrap();
        db
    }

    #[test]
    fn only_the_last_token_is_accepted() {
        let db = db();
        assert!(!accepts(&db, "").unwrap());
        let first = issue(&db, 1).unwrap();
        assert!(first.starts_with(TOKEN_PREFIX));
        assert!(accepts(&db, &first).unwrap());
        let second = issue(&db, 2).unwrap();
        assert!(!accepts(&db, &first).unwrap());
        assert!(accepts(&db, &second).unwrap());
        // The token itself is nowhere in the database.
        let stored: i64 = db
            .query_row(
                "SELECT count(*) FROM settings WHERE value = ?1",
                [&second],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0);
        forget(&db).unwrap();
        assert!(!accepts(&db, &second).unwrap());
    }

    #[test]
    fn images_are_read_from_compose() {
        let yaml = "services:\n  a:\n    image: \"ghcr.io/o/app:latest\"\n  b:\n    image: redis:7 # cache\n    environment:\n      X: image\n";
        assert_eq!(compose_images(yaml), ["ghcr.io/o/app:latest", "redis:7"]);
    }

    #[test]
    fn only_services_in_use_with_that_image_are_updated() {
        let db = db();
        let add = |id: &str, status: &str, image: &str, git: Option<&str>| {
            db.execute(
                "INSERT INTO services (id, name, status, git_repo_url, compose_content)
                 VALUES (?1, ?1, ?2, ?3, ?4)",
                rusqlite::params![
                    id,
                    status,
                    git,
                    format!("services:\n  app:\n    image: {image}\n")
                ],
            )
            .unwrap();
        };
        add("app", "running", "ghcr.io/o/app:latest", None);
        add("broken", "failed", "ghcr.io/o/app", None);
        add("stopped", "stopped", "ghcr.io/o/app:latest", None);
        add("pinned", "running", "ghcr.io/o/app:sha-1", None);
        add("other", "running", "ghcr.io/o/app-two:latest", None);
        add(
            "from-git",
            "running",
            "ghcr.io/o/app:latest",
            Some("https://x"),
        );
        let names: Vec<_> = targets(&db, "ghcr.io/o/app:latest")
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert_eq!(names, ["app", "broken"]);
        assert!(targets(&db, "").unwrap().is_empty());
    }
}
