use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::State;
use axum::response::IntoResponse;
use axum::Json;
use rusqlite::OptionalExtension;
use serde::Deserialize;

use crate::error::{AppError, AppResult};
use crate::proxy::options::{self, ProxyOptions};
use crate::state::SharedState;

#[derive(Deserialize)]
pub struct ProxySettingsRequest {
    pub acme_email: Option<String>,
    pub dashboard: Option<bool>,
    pub wildcard_domain: Option<String>,
    pub platform_domain: Option<String>,
    /// `http` (default) or `dns`.
    pub acme_challenge: Option<String>,
    pub dns_provider: Option<String>,
    /// Variable to value. `null` keeps the saved value; the ones not listed are
    /// removed. Values are write-only, see `dns_env_names` in the status.
    pub dns_env: Option<BTreeMap<String, Option<String>>>,
    /// Comma separated.
    pub dns_resolvers: Option<String>,
    pub dns_delay: Option<u32>,
    pub dns_skip_checks: Option<bool>,
    pub dns_remote: Option<bool>,
    pub http_port: Option<u16>,
    pub https_port: Option<u16>,
}

/// POST /api/v1/proxy/enable
///
/// Also the panel's "Restart" button. The redeploy stops the very Traefik the
/// request usually travels through, so the work runs in its own task: if the
/// connection drops, the deploy and the `proxy.enabled` write still finish.
pub async fn enable(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let version = read_traefik_version(&state)?;
    let task_state = state.clone();
    tokio::spawn(async move {
        crate::proxy::redeploy_from_settings(&task_state, &version)
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Deploy Traefik: {e}")))?;
        let db = task_state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.enabled', 'true')",
            [],
        )?;
        Ok::<_, AppError>(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("Traefik enable task failed: {e}"))??;

    Ok(Json(
        serde_json::json!({"ok": true, "message": crate::i18n::te("api_messages.proxy_enabled")}),
    ))
}

/// POST /api/v1/proxy/disable
pub async fn disable(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    crate::proxy::stop_traefik(&state.docker)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Stop Traefik: {e}")))?;

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.enabled', 'false')",
        [],
    )?;

    Ok(Json(
        serde_json::json!({"ok": true, "message": crate::i18n::te("api_messages.proxy_disabled")}),
    ))
}

/// GET /api/v1/proxy/status
pub async fn status(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let traefik = crate::proxy::traefik_status(&state.docker)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Traefik status: {e}")))?;

    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let enabled = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.enabled'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_else(|_| "false".to_string())
        == "true";

    let acme_email = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.acme_email'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    let wildcard_domain = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.wildcard_domain'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    let platform_domain = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.platform_domain'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    let server_ip = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'server.public_ip'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    let domain_count: i32 = db
        .query_row("SELECT COUNT(*) FROM domains", [], |row| row.get(0))
        .unwrap_or(0);

    let active_certs: i32 = db
        .query_row(
            "SELECT COUNT(*) FROM domains WHERE ssl_status = 'active'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let options = ProxyOptions::load(&db);
    let dns = options::load_dns(&db);
    let settings_error = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.settings_error'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap_or_default();

    // The platform domain router is "active" when its dynamic config file
    // exists AND embeds the currently configured (normalized) host. This is
    // what Traefik actually loads — useful as a quick UI sanity check.
    let platform_domain_active = !platform_domain.is_empty()
        && crate::proxy::config::platform_domain_router_present(
            &state.config.data_dir,
            &platform_domain,
        );

    Ok(Json(serde_json::json!({
        "enabled": enabled,
        "traefik": traefik,
        "acme_email": acme_email,
        "wildcard_domain": wildcard_domain,
        "platform_domain": platform_domain,
        "platform_domain_active": platform_domain_active,
        "server_ip": server_ip,
        "domain_count": domain_count,
        "active_certs": active_certs,
        "acme_challenge": if options.dns.is_some() { "dns" } else { "http" },
        "dns_provider": dns.provider,
        // Names only: every signed-in user can read this.
        "dns_env_names": dns.env.keys().collect::<Vec<_>>(),
        "dns_resolvers": dns.resolvers.join(", "),
        "dns_delay": dns.delay_secs,
        "dns_skip_checks": dns.skip_checks,
        "dns_remote": dns.remote,
        "http_port": options.http_port,
        "https_port": options.https_port,
        "applying": APPLYING.load(Ordering::SeqCst),
        "settings_error": settings_error,
    })))
}

/// Reject contacts Let's Encrypt will not accept.
///
/// The failure this guards against is specific: an address on a reserved
/// suffix — `admin@pier.local` is Pier's own fallback — makes the ACME account
/// registration fail outright with "Domain name does not end with a valid
/// public suffix (TLD)", and Traefik then issues no certificates at all. The
/// only trace is a line in the Traefik container log, so the operator is left
/// with a panel that saved successfully and HTTPS that never works.
///
/// Deliberately not a full RFC 5322 validator: the goal is to catch the
/// address that cannot possibly work, not to argue about exotic-but-legal ones.
fn validate_acme_email(email: &str) -> Result<(), AppError> {
    let email = email.trim();
    if email.is_empty() {
        return Ok(()); // clearing the setting is allowed
    }
    let reject = |reason: &str| {
        Err(AppError::BadRequest(crate::i18n::te_args(
            "api_messages.acme_email_rejected",
            &[
                ("email", email),
                (
                    "reason",
                    &crate::i18n::te(&format!("api_messages.{reason}")),
                ),
            ],
        )))
    };
    let Some((local, domain)) = email.split_once('@') else {
        return reject("acme_not_an_email");
    };
    if local.is_empty() || domain.is_empty() {
        return reject("acme_not_an_email");
    }
    if !domain.contains('.') {
        return reject("acme_no_public_suffix");
    }
    const RESERVED: &[&str] = &[
        ".local",
        ".localdomain",
        ".internal",
        ".lan",
        ".home",
        ".test",
    ];
    let lower = domain.to_ascii_lowercase();
    if RESERVED.iter().any(|s| lower.ends_with(s)) {
        return reject("acme_reserved_suffix");
    }
    Ok(())
}

/// PUT /api/v1/proxy/settings
pub async fn update_settings(
    State(state): State<SharedState>,
    Json(body): Json<ProxySettingsRequest>,
) -> AppResult<impl IntoResponse> {
    if let Some(email) = &body.acme_email {
        validate_acme_email(email)?;
    }

    // All DB writes happen in this scope so the guard is released before any
    // file I/O or Docker work below. `std::sync::Mutex` is not reentrant, and
    // deploying Traefik takes seconds — holding the lock across it would stall
    // every other handler.
    let platform_domain = body
        .platform_domain
        .as_deref()
        .map(crate::proxy::config::normalize_domain);

    // Held until the redeploy is over: a second save in between would take the
    // half-applied settings for the ones to go back to.
    let applying = Applying::start()?;

    let previous = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

        let before = ProxyOptions::load(&db);
        let snapshot = options::snapshot(&db)?;
        // Dropped without a commit on any error below, so a refused value
        // leaves nothing half saved.
        let tx = db.unchecked_transaction()?;

        if let Some(email) = &body.acme_email {
            options::set(&tx, "proxy.acme_email", email.trim())?;
        }
        if let Some(dashboard) = body.dashboard {
            options::set(&tx, "proxy.dashboard", options::bool_str(dashboard))?;
        }
        if let Some(wildcard) = &body.wildcard_domain {
            options::set(&tx, "proxy.wildcard_domain", wildcard)?;
        }
        if let Some(domain) = &platform_domain {
            options::set(&tx, "proxy.platform_domain", domain)?;
        }
        save_challenge(&tx, &body)?;
        for (key, port) in [
            ("proxy.http_port", body.http_port),
            ("proxy.https_port", body.https_port),
        ] {
            if let Some(port) = port {
                options::set(&tx, key, &port.to_string())?;
            }
        }
        // Checked as a whole, and before `load` turns a 0 into the default.
        let mut after = ProxyOptions::load(&tx);
        after.http_port = body.http_port.unwrap_or(after.http_port);
        after.https_port = body.https_port.unwrap_or(after.https_port);
        if (after.http_port, after.https_port) != (before.http_port, before.https_port) {
            options::validate_ports(&after, state.config.port).map_err(AppError::BadRequest)?;
            check_ports_free(&tx, &before, &after)?;
        }
        if after.dashboard && !before.dashboard {
            options::validate_dashboard(&after).map_err(AppError::BadRequest)?;
        }
        options::set(&tx, "proxy.settings_error", "")?;
        tx.commit()?;

        // Re-saving the same values must not bounce Traefik, and neither must
        // the dashboard switch, which waits for the "Restart" button.
        after.dashboard = before.dashboard;
        let enabled = db
            .query_row(
                "SELECT value FROM settings WHERE key = 'proxy.enabled'",
                [],
                |row| row.get::<_, String>(0),
            )
            .map_or(true, |v| v != "false");
        (enabled && after != before).then_some(snapshot)
    };

    // Handle platform domain (Traefik DYNAMIC config — a watched directory, so
    // this one does take effect without a restart).
    if let Some(domain) = &platform_domain {
        let domain = domain.clone();
        if domain.is_empty() {
            let _ = crate::proxy::config::remove_platform_domain_config(&state.config.data_dir);
            tracing::info!("Platform domain cleared (Traefik dynamic config removed)");
        } else {
            let (scheme, insecure) = match state.config.tls_mode {
                crate::config::TlsMode::SelfSigned => ("https", true),
                crate::config::TlsMode::Off => ("http", false),
            };
            let target = format!("{scheme}://host.docker.internal:{}", state.config.port);
            crate::proxy::config::write_platform_domain_config(
                &state.config.data_dir,
                &domain,
                &target,
                insecure,
            )
            .map_err(|e| AppError::Internal(anyhow::anyhow!("Platform domain config: {e}")))?;
            tracing::info!(
                "Platform domain bound: {domain} -> {target} (Traefik dynamic config written)"
            );
        }
    }

    // These options live in Traefik's STATIC config and in its container, so
    // they need a new container; only the dynamic directory is watched.
    //
    // Redeploying stops and restarts the Traefik container, and the operator is
    // almost always talking to the panel *through* Traefik — so doing it inside
    // the request kills the very connection carrying it. axum then drops the
    // handler future mid-redeploy and Traefik stays down: saving an unrelated
    // setting would take the whole panel offline. The task owns the work, so it
    // finishes whether or not the client survives the blip.
    let redeploying = previous.is_some();
    if let Some(previous) = previous {
        let version = read_traefik_version(&state)?;
        let state = state.clone();
        tokio::spawn(async move {
            let _applying = applying;
            apply_or_go_back(&state, &version, &previous).await;
        });
    }

    Ok(Json(
        serde_json::json!({"ok": true, "redeploying": redeploying}),
    ))
}

/// Set while saved settings are being applied to Traefik.
static APPLYING: AtomicBool = AtomicBool::new(false);

struct Applying;

impl Applying {
    fn start() -> AppResult<Self> {
        if APPLYING.swap(true, Ordering::SeqCst) {
            return Err(AppError::Conflict(
                "The previous proxy settings are still being applied, try again in a moment".into(),
            ));
        }
        Ok(Self)
    }
}

impl Drop for Applying {
    fn drop(&mut self) {
        APPLYING.store(false, Ordering::SeqCst);
    }
}

/// Recreate Traefik with the saved settings. When it does not start (a port
/// somebody else holds, for one) every site is offline and the watchdog would
/// only repeat the mistake, so the previous settings come back.
async fn apply_or_go_back(
    state: &SharedState,
    version: &str,
    previous: &[(&'static str, Option<String>)],
) {
    let Err(error) = crate::proxy::redeploy_from_settings(state, version).await else {
        tracing::info!("Proxy settings applied; Traefik redeployed");
        return;
    };
    tracing::error!("Traefik did not start with the new proxy settings, going back: {error}");
    let restored = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))
        .and_then(|db| {
            options::restore(&db, previous)?;
            options::set(&db, "proxy.settings_error", &error.to_string())?;
            Ok(())
        });
    if let Err(e) = restored {
        tracing::error!("Previous proxy settings could not be restored: {e}");
        return;
    }
    if let Err(e) = crate::proxy::redeploy_from_settings(state, version).await {
        tracing::error!("Traefik did not start with the previous settings either: {e}");
    }
}

/// Merge the challenge fields of the request into what is saved.
fn save_challenge(db: &rusqlite::Connection, body: &ProxySettingsRequest) -> AppResult<()> {
    let challenge = body.acme_challenge.as_deref();
    if !matches!(challenge, None | Some("http") | Some("dns")) {
        return Err(AppError::BadRequest(
            "acme_challenge must be 'http' or 'dns'".into(),
        ));
    }
    let mut dns = options::load_dns(db);
    let saved = dns.clone();
    if let Some(provider) = &body.dns_provider {
        dns.provider = provider.clone();
    }
    if let Some(wanted) = &body.dns_env {
        dns.env = merge_env(wanted, || options::load_env(db)).map_err(AppError::BadRequest)?;
    }
    if let Some(resolvers) = &body.dns_resolvers {
        dns.resolvers = resolvers.split(',').map(str::to_string).collect();
    }
    if let Some(delay) = body.dns_delay {
        dns.delay_secs = delay;
    }
    if let Some(skip) = body.dns_skip_checks {
        dns.skip_checks = skip;
    }
    if let Some(remote) = body.dns_remote {
        dns.remote = remote;
    }

    let in_use = match challenge {
        Some(challenge) => challenge == "dns",
        None => ProxyOptions::load(db).dns.is_some(),
    };
    // With HTTP-01 the DNS part may be left empty, not wrong.
    if in_use || !dns.provider.trim().is_empty() || !dns.env.is_empty() {
        options::validate_dns(&mut dns).map_err(AppError::BadRequest)?;
    }
    // An untouched, unreadable credential must not be overwritten.
    if dns != saved || body.dns_env.is_some() {
        options::save_dns(db, &dns)?;
    }
    if let Some(challenge) = challenge {
        options::set(db, "proxy.acme_challenge", challenge)?;
    }
    Ok(())
}

/// `null` keeps the saved value, which the panel never gets to see; a name that
/// is missing is removed.
fn merge_env(
    wanted: &BTreeMap<String, Option<String>>,
    saved: impl FnOnce() -> Result<BTreeMap<String, String>, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut saved = if wanted.values().any(Option::is_none) {
        saved()?
    } else {
        BTreeMap::new()
    };
    wanted
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Some(value) => value.trim().to_string(),
                None => saved
                    .remove(name)
                    .ok_or_else(|| format!("{name} has no value"))?,
            };
            Ok((name.trim().to_string(), value))
        })
        .collect()
}

/// Refuse a port that something else on this server uses, before Traefik goes
/// down for it. Ports Traefik holds itself are fine.
fn check_ports_free(
    db: &rusqlite::Connection,
    before: &ProxyOptions,
    after: &ProxyOptions,
) -> AppResult<()> {
    for port in [after.http_port, after.https_port] {
        if [before.http_port, before.https_port].contains(&port) {
            continue;
        }
        let service: Option<String> = db
            .query_row(
                "SELECT s.name FROM port_allocations p
                 JOIN services s ON s.id = p.service_id
                 LEFT JOIN servers sv ON sv.id = s.server_id
                 WHERE COALESCE(sv.is_local, 1) = 1
                   AND (p.host_port = ?1 OR (p.is_public = 1 AND p.public_port = ?1))
                 LIMIT 1",
                [port],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(service) = service {
            return Err(AppError::BadRequest(format!(
                "Port {port} is used by the service '{service}'"
            )));
        }
        if !crate::db::ports::host_port_free(port) {
            return Err(AppError::BadRequest(format!(
                "Port {port} is already in use on this server"
            )));
        }
    }
    Ok(())
}

/// Read the configured Traefik version, falling back to the baked-in default.
pub(crate) fn read_traefik_version(state: &SharedState) -> AppResult<String> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let v: String = db
        .query_row(
            "SELECT value FROM settings WHERE key = 'proxy.traefik_version'",
            [],
            |row| row.get(0),
        )
        .ok()
        .filter(|v: &String| !v.is_empty())
        .unwrap_or_else(|| crate::proxy::DEFAULT_TRAEFIK_VERSION.to_string());
    Ok(v)
}

/// GET /api/v1/proxy/version — current Traefik tag + latest upstream release.
pub async fn version(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let current = read_traefik_version(&state)?;

    // Latest from GitHub Releases. Soft-fail: if network is down, just report current.
    let latest = fetch_latest_traefik_version().await.unwrap_or_else(|e| {
        tracing::debug!("Traefik latest fetch failed: {e}");
        current.clone()
    });

    let update_available = version_is_newer(&latest, &current);

    Ok(Json(serde_json::json!({
        "current": current,
        "latest": latest,
        "update_available": update_available,
    })))
}

async fn fetch_latest_traefik_version() -> anyhow::Result<String> {
    crate::updates::latest_release("traefik/traefik")
        .await
        .map_err(anyhow::Error::msg)
}

/// Rough semver comparison — both tags look like "v3.3" or "v3.4.1".
pub(crate) fn version_is_newer(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Vec<u32> {
        s.trim_start_matches('v')
            .split('.')
            .filter_map(|p| p.parse().ok())
            .collect()
    };
    let av = parse(a);
    let bv = parse(b);
    for i in 0..av.len().max(bv.len()) {
        let x = *av.get(i).unwrap_or(&0);
        let y = *bv.get(i).unwrap_or(&0);
        if x > y {
            return true;
        }
        if x < y {
            return false;
        }
    }
    false
}

/// POST /api/v1/proxy/update — pull latest Traefik image and recreate container.
///
/// Resilient: if the new version fails to start (e.g. breaking change in a
/// Traefik release crashes on this server's config), automatically rolls back
/// to the previously running version so the platform stays online.
///
/// The whole update-or-rollback sequence runs in a detached task. The panel is
/// normally reached through the Traefik being replaced, so the request dies the
/// moment the old container stops; were the work tied to the handler, axum
/// would drop it there and leave the node with no proxy at all.
pub async fn update(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    // A Docker update restarts Traefik too; the two must not overlap.
    crate::api::system::refuse_if_busy().await?;
    let latest = fetch_latest_traefik_version().await.map_err(|e| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.proxy.fetch_latest_version_failed",
            &[("v", &e.to_string())],
        ))
    })?;

    let version = tokio::spawn(run_update(state.clone(), latest))
        .await
        .map_err(|e| anyhow::anyhow!("Traefik update task failed: {e}"))??;
    // The header badge and the Updates page must not keep offering it.
    tokio::spawn(async move { crate::updates::refresh(&state).await });
    Ok(Json(serde_json::json!({"ok": true, "version": version})))
}

async fn run_update(state: SharedState, latest: String) -> AppResult<String> {
    // Snapshot the currently running version, persist it as `previous` so we
    // can roll back if the new deploy fails. Then write the new version.
    let previous: String = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let current: String = db
            .query_row(
                "SELECT value FROM settings WHERE key = 'proxy.traefik_version'",
                [],
                |row| row.get(0),
            )
            .ok()
            .filter(|v: &String| !v.is_empty())
            .unwrap_or_else(|| crate::proxy::DEFAULT_TRAEFIK_VERSION.to_string());
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.traefik_version_previous', ?1)",
            [&current],
        )?;
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.traefik_version', ?1)",
            [&latest],
        )?;
        current
    };

    let deploy_err = match crate::proxy::redeploy_from_settings(&state, &latest).await {
        Ok(()) => return Ok(latest),
        Err(e) => e,
    };
    tracing::error!("Traefik {latest} failed to start: {deploy_err}; rolling back to {previous}");

    // Roll back the version setting so subsequent restarts use the old image
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.traefik_version', ?1)",
            [&previous],
        )?;
    }

    // Single rollback attempt — no retry loop (the watchdog covers the rest)
    match crate::proxy::redeploy_from_settings(&state, &previous).await {
        Ok(()) => {
            tracing::info!("Rollback to Traefik {previous} succeeded");
            Err(AppError::BadRequest(crate::i18n::te_args(
                "errors.proxy.update_failed_rolled_back",
                &[
                    ("latest", &latest),
                    ("err", &deploy_err.to_string()),
                    ("previous", &previous),
                ],
            )))
        }
        Err(rollback_err) => Err(AppError::Internal(anyhow::anyhow!(
            "Update to Traefik {latest} failed: {deploy_err}. Rollback to {previous} ALSO failed: {rollback_err}. Manual recovery required."
        ))),
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    fn db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE users (email TEXT, role TEXT);
             CREATE TABLE servers (id TEXT, is_local INTEGER);
             CREATE TABLE services (id TEXT, name TEXT, server_id TEXT);
             CREATE TABLE port_allocations (service_id TEXT, host_port INTEGER,
                                            is_public INTEGER, public_port INTEGER);
             INSERT INTO servers VALUES ('local', 1), ('far', 0);
             INSERT INTO services VALUES ('a', 'near-app', 'local'), ('b', 'far-app', 'far');
             INSERT INTO port_allocations VALUES
                ('a', 41001, 1, 41002), ('b', 41003, 0, NULL);",
        )
        .unwrap();
        db
    }

    fn save(db: &rusqlite::Connection, json: serde_json::Value) -> Result<(), String> {
        let body = serde_json::from_value(json).unwrap();
        save_challenge(db, &body).map_err(|e| e.to_string())
    }

    #[test]
    fn saved_credentials_are_kept_replaced_or_removed() {
        let db = db();
        save(
            &db,
            serde_json::json!({"acme_challenge": "dns", "dns_provider": "route53",
                "dns_env": {"AWS_REGION": "x", "AWS_KEY": "old"}}),
        )
        .unwrap();
        save(
            &db,
            serde_json::json!({"dns_env": {"AWS_KEY": null, "NEW": "n"}}),
        )
        .unwrap();
        let env = ProxyOptions::load(&db).dns.unwrap().env;
        let expected =
            [("AWS_KEY", "old"), ("NEW", "n")].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(env, BTreeMap::from(expected));
        assert!(save(&db, serde_json::json!({"dns_env": {"OTHER": null}})).is_err());
    }

    #[test]
    fn clients_that_know_nothing_of_the_challenge_change_nothing() {
        let db = db();
        save(&db, serde_json::json!({"acme_email": "a@example.com"})).unwrap();
        assert_eq!(ProxyOptions::load(&db).dns, None);
        save(
            &db,
            serde_json::json!({"acme_challenge": "dns", "dns_provider": "cloudflare",
                "dns_env": {"T": "x"}}),
        )
        .unwrap();
        let before = options::snapshot(&db).unwrap();
        save(&db, serde_json::json!({"acme_email": "a@example.com"})).unwrap();
        assert_eq!(options::snapshot(&db).unwrap(), before);
    }

    #[test]
    fn dns_needs_a_provider_and_http_does_not() {
        let db = db();
        assert!(save(&db, serde_json::json!({"acme_challenge": "dns"})).is_err());
        assert!(save(&db, serde_json::json!({"acme_challenge": "tls"})).is_err());
        save(
            &db,
            serde_json::json!({"acme_challenge": "http", "dns_provider": "", "dns_env": {}}),
        )
        .unwrap();
        assert_eq!(ProxyOptions::load(&db).dns, None);
    }

    #[test]
    fn credentials_can_be_erased() {
        let db = db();
        save(
            &db,
            serde_json::json!({"acme_challenge": "dns", "dns_provider": "cloudflare",
                "dns_env": {"T": "x"}}),
        )
        .unwrap();
        save(
            &db,
            serde_json::json!({"acme_challenge": "http", "dns_provider": "", "dns_env": {}}),
        )
        .unwrap();
        assert_eq!(options::load_dns(&db), Default::default());
        assert!(options::load_env(&db).unwrap().is_empty());
    }

    #[test]
    fn ports_of_local_services_are_refused() {
        let db = db();
        let before = ProxyOptions::new("a@example.com", false);
        let check = |port| {
            let mut after = before.clone();
            after.https_port = port;
            check_ports_free(&db, &before, &after).map_err(|e| e.to_string())
        };
        assert!(check(41001).unwrap_err().contains("near-app"));
        assert!(check(41002).unwrap_err().contains("near-app"));
        // On another server, and Traefik's own.
        assert!(check(41003).is_ok());
        assert!(check(443).is_ok());
        let holder = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(check(holder.local_addr().unwrap().port()).is_err());
    }
}
