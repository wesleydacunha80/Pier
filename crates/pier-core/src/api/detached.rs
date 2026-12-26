//! Servers that were promoted to a panel of their own and left this one.
//!
//! The agent only says that the promotion started, and the new panel has the
//! data once somebody enters the transfer password on it. Until the operator
//! removes the server, its services therefore stay here, tied to it, and this
//! panel leaves them alone: `servers.detached_at` is set, agent calls and
//! changes are refused, and their backups are not run.

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rusqlite::{Connection, OptionalExtension};

use crate::error::{AppError, AppResult};
use crate::state::SharedState;

/// Refuse to use a server that left this panel.
pub(crate) fn require_attached(db: &Connection, server_id: &str) -> AppResult<()> {
    let name = db
        .query_row(
            "SELECT name FROM servers WHERE id = ?1 AND detached_at IS NOT NULL",
            [server_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    refuse(name)
}

/// Refuse to change a service whose server left this panel.
pub(crate) fn require_service_attached(db: &Connection, service_id: &str) -> AppResult<()> {
    refuse(server_of(db, service_id)?)
}

/// The detached server a service is on, by name. `services.server_id` is
/// enough: a server is not detached while a service is only partly on it.
pub(crate) fn server_of(db: &Connection, service_id: &str) -> rusqlite::Result<Option<String>> {
    db.query_row(
        "SELECT sv.name FROM services s JOIN servers sv ON sv.id = s.server_id
         WHERE s.id = ?1 AND sv.detached_at IS NOT NULL",
        [service_id],
        |row| row.get(0),
    )
    .optional()
}

fn refuse(server_name: Option<String>) -> AppResult<()> {
    match server_name {
        None => Ok(()),
        Some(name) => Err(AppError::Conflict(crate::i18n::te_args(
            "errors.servers.server_detached",
            &[("name", &name)],
        ))),
    }
}

/// Refuse to detach a server that shares a service with another one: only the
/// services wholly on it go to the new panel.
pub(super) fn require_whole_services(db: &Connection, server_id: &str) -> AppResult<()> {
    let names = shared_services(db, server_id)?;
    if names.is_empty() {
        return Ok(());
    }
    Err(AppError::Conflict(crate::i18n::te_args(
        "errors.promote.shared_services",
        &[("names", &names.join(", "))],
    )))
}

/// Refuse to detach a server while the data one of its services had before a
/// move is still on another server: nobody could remove it from here any more.
pub(super) fn require_no_old_copies(db: &Connection, server_id: &str) -> AppResult<()> {
    let service = db
        .query_row(
            "SELECT s.name FROM services s
             JOIN service_moves m ON m.service_id = s.id AND m.old_copy = 1
             JOIN servers v ON v.id = m.from_server
             WHERE s.server_id = ?1 AND m.from_server <> ?1
             ORDER BY s.name LIMIT 1",
            [server_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match service {
        None => Ok(()),
        Some(name) => Err(AppError::Conflict(crate::i18n::te_args(
            "errors.promote.old_copies",
            &[("name", &name)],
        ))),
    }
}

fn shared_services(db: &Connection, server_id: &str) -> rusqlite::Result<Vec<String>> {
    Ok(services_using(db, server_id)?
        .into_iter()
        .filter(|service| {
            let servers = crate::deploy::placement::servers_of(db, &service.id);
            service.server_id != server_id || servers.iter().any(|s| s != server_id)
        })
        .map(|service| service.name)
        .collect())
}

pub(super) struct ServiceRef {
    id: String,
    pub(super) name: String,
    /// Empty for this server.
    server_id: String,
}

/// The services with anything recorded on a server: themselves, a replica or a
/// cluster node.
pub(super) fn services_using(
    db: &Connection,
    server_id: &str,
) -> rusqlite::Result<Vec<ServiceRef>> {
    db.prepare(
        "SELECT s.id, s.name, COALESCE(s.server_id, '') FROM services s
         WHERE s.server_id = ?1
            OR EXISTS (SELECT 1 FROM service_replicas r
                       WHERE r.service_id = s.id AND r.server_id = ?1)
            OR instr(COALESCE(s.cluster_config_json, ''), '\"' || ?1 || '\"') > 0
         ORDER BY s.name",
    )?
    .query_map([server_id], |row| {
        Ok(ServiceRef {
            id: row.get(0)?,
            name: row.get(1)?,
            server_id: row.get(2)?,
        })
    })?
    .collect()
}

pub(super) fn mark(db: &Connection, server_id: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE servers SET detached_at = datetime('now'), updated_at = datetime('now')
         WHERE id = ?1 AND is_local = 0",
        [server_id],
    )?;
    Ok(())
}

/// End what [`mark`] began, once it is known whether the agent accepted.
pub(super) fn settle(db: &Connection, server_id: &str, accepted: bool) -> rusqlite::Result<()> {
    if accepted {
        // It is no longer a node of this panel's mesh.
        db.execute(
            "DELETE FROM wireguard_peers WHERE server_id = ?1",
            [server_id],
        )?;
    } else {
        unmark(db, server_id)?;
    }
    Ok(())
}

fn unmark(db: &Connection, server_id: &str) -> rusqlite::Result<usize> {
    db.execute(
        "UPDATE servers SET detached_at = NULL, updated_at = datetime('now') WHERE id = ?1",
        [server_id],
    )
}

/// Delete what this panel still has of a detached server's services, when the
/// server is removed. Containers, volumes and backup files belong to the new
/// panel now and are not touched. Does nothing for any other server. Returns
/// the ids of the deleted services.
pub(super) fn delete_services(db: &Connection, server_id: &str) -> anyhow::Result<Vec<String>> {
    let ids = db
        .prepare(
            "SELECT s.id FROM services s JOIN servers sv ON sv.id = s.server_id
             WHERE sv.id = ?1 AND sv.detached_at IS NOT NULL",
        )?
        .query_map([server_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in &ids {
        super::backups::drop_unified_for_service(db, id)?;
        db.execute("DELETE FROM services WHERE id = ?1", [id])?;
        crate::deploy::start_first::set_enabled(db, id, false)?;
        crate::healing::forget_service(db, id);
    }
    Ok(ids)
}

/// POST /api/v1/servers/{id}/reattach: manage the server from here again,
/// after a promotion that did not work out.
pub async fn reattach(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    if unmark(&db, &id)? == 0 {
        return Err(AppError::NotFound(crate::i18n::te_args(
            "errors.servers.server_not_found",
            &[("id", &id)],
        )));
    }
    Ok(Json(serde_json::json!({"ok": true})))
}

/// Router layer: refuse every change to a service of a detached server.
pub(super) async fn guard(
    State(state): State<SharedState>,
    req: Request,
    next: Next,
) -> AppResult<Response> {
    if let Some((sql, id)) = service_changed(req.method(), req.uri().path()) {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let service = db
            .query_row(sql, [id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        if let Some(service) = service {
            require_service_attached(&db, &service)?;
        }
    }
    Ok(next.run(req).await)
}

/// The service a request changes: the query that finds it, and the id for it.
/// An export only reads.
fn service_changed<'a>(method: &Method, path: &'a str) -> Option<(&'static str, &'a str)> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return None;
    }
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let mut parts = path.trim_start_matches('/').split('/');
    let (kind, id) = (parts.next()?, parts.next()?);
    let sql = match kind {
        "resources" | "services" | "stacks" if parts.next() != Some("export") => {
            "SELECT id FROM services WHERE id = ?1"
        }
        "backups" => "SELECT service_id FROM backups WHERE id = ?1",
        "domains" => "SELECT service_id FROM domains WHERE id = ?1",
        _ => return None,
    };
    Some((sql, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This server and the agents `a` and `b`, with a service on each.
    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        for (id, local) in [("local", 1), ("a", 0), ("b", 0)] {
            db.execute(
                "INSERT OR REPLACE INTO servers (id, name, host, agent_token, is_local)
                 VALUES (?1, 'srv-' || ?1, '10.0.0.2', 't', ?2)",
                rusqlite::params![id, local],
            )
            .unwrap();
        }
        add_service(&db, "here", None);
        add_service(&db, "on-a", Some("a"));
        add_service(&db, "on-b", Some("b"));
        db
    }

    fn add_service(db: &Connection, id: &str, server: Option<&str>) {
        db.execute(
            "INSERT INTO services (id, name, service_type, server_id)
             VALUES (?1, ?1, 'docker', ?2)",
            rusqlite::params![id, server],
        )
        .unwrap();
    }

    fn make_cluster(db: &Connection, id: &str, servers: &[&str]) {
        let nodes: Vec<_> = servers
            .iter()
            .map(|s| serde_json::json!({"server_id": s}))
            .collect();
        db.execute(
            "UPDATE services SET cluster_mode = 'cluster', cluster_config_json = ?2 WHERE id = ?1",
            rusqlite::params![id, serde_json::json!({"nodes": nodes}).to_string()],
        )
        .unwrap();
    }

    fn count(db: &Connection, sql: &str) -> i64 {
        db.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn data_left_elsewhere_by_a_move_stops_the_detach() {
        let db = db();
        db.execute(
            "INSERT INTO service_moves
                 (id, service_id, stack_name, from_server, to_server, phase, old_copy)
             VALUES ('m', 'on-a', 'pier-on-a', 'local', 'a', 'done', 1)",
            [],
        )
        .unwrap();
        assert!(matches!(
            require_no_old_copies(&db, "a"),
            Err(AppError::Conflict(_))
        ));
        assert!(require_no_old_copies(&db, "b").is_ok());

        db.execute("UPDATE service_moves SET old_copy = 0", [])
            .unwrap();
        assert!(require_no_old_copies(&db, "a").is_ok());
    }

    #[test]
    fn only_a_service_on_several_servers_stops_the_detach() {
        let db = db();
        assert!(require_whole_services(&db, "a").is_ok());

        make_cluster(&db, "on-a", &["a"]);
        assert!(require_whole_services(&db, "a").is_ok());

        make_cluster(&db, "on-a", &["a", "b"]);
        assert_eq!(shared_services(&db, "a").unwrap(), ["on-a"]);
        assert_eq!(shared_services(&db, "b").unwrap(), ["on-a"]);
        assert!(matches!(
            require_whole_services(&db, "a"),
            Err(AppError::Conflict(_))
        ));
    }

    #[test]
    fn a_node_of_another_servers_service_stops_the_detach_too() {
        let db = db();
        make_cluster(&db, "here", &["local", "a"]);
        assert_eq!(shared_services(&db, "a").unwrap(), ["here"]);
        // Wholly on it, but not recorded as its own: the bundle leaves it out.
        make_cluster(&db, "here", &["a"]);
        assert_eq!(shared_services(&db, "a").unwrap(), ["here"]);
        assert!(shared_services(&db, "b").unwrap().is_empty());
    }

    #[test]
    fn a_detached_server_keeps_its_services_and_refuses_changes() {
        let db = db();
        mark(&db, "a").unwrap();
        assert!(matches!(
            require_attached(&db, "a"),
            Err(AppError::Conflict(_))
        ));
        assert!(require_attached(&db, "b").is_ok());
        assert_eq!(server_of(&db, "on-a").unwrap().as_deref(), Some("srv-a"));
        assert!(require_service_attached(&db, "on-a").is_err());
        assert!(require_service_attached(&db, "on-b").is_ok());
        assert!(require_service_attached(&db, "here").is_ok());

        assert_eq!(unmark(&db, "a").unwrap(), 1);
        assert!(require_attached(&db, "a").is_ok());
        assert!(require_service_attached(&db, "on-a").is_ok());
        assert_eq!(unmark(&db, "gone").unwrap(), 0);

        mark(&db, "local").unwrap();
        assert!(require_attached(&db, "local").is_ok());
    }

    #[test]
    fn a_server_the_agent_did_not_promote_stays() {
        let db = db();
        let mesh = "SELECT COUNT(*) FROM wireguard_peers";
        db.execute(
            "INSERT INTO wireguard_peers (server_id, assigned_ip, endpoint)
             VALUES ('a', '10.42.0.2', '10.0.0.2:51820')",
            [],
        )
        .unwrap();
        mark(&db, "a").unwrap();
        settle(&db, "a", false).unwrap();
        assert!(require_attached(&db, "a").is_ok());
        assert_eq!(count(&db, mesh), 1);

        mark(&db, "a").unwrap();
        settle(&db, "a", true).unwrap();
        assert!(require_attached(&db, "a").is_err());
        assert_eq!(count(&db, mesh), 0);
    }

    fn promotion() -> crate::api::promote::PromoteRequest {
        serde_json::from_value(serde_json::json!({
            "transfer_password": "vK9#mQ2$xLp7!wRz",
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_shared_service_stops_the_promotion_before_the_agent_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::healing::wake::layer_tests::state(dir.path());
        let db = db();
        make_cluster(&db, "on-a", &["a", "b"]);
        *state.db.lock().unwrap() = db;
        let user = crate::auth::middleware::AuthUser {
            id: "u".into(),
            username: "u".into(),
            role: "admin".into(),
            global_role: crate::auth::rbac::GlobalRole::Owner,
            session_id: String::new(),
            is_peer: false,
        };
        let refused = crate::api::promote::trigger(
            State(state.clone()),
            axum::Extension(user),
            Path("a".to_string()),
            Json(promotion()),
        )
        .await
        .err();
        // An agent that was asked and is not there gives a `BadRequest`.
        assert!(matches!(refused, Some(AppError::Conflict(_))));
        assert!(require_attached(&state.db.lock().unwrap(), "a").is_ok());
    }

    #[tokio::test]
    async fn the_router_refuses_changes_to_a_detached_service() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let state = crate::healing::wake::layer_tests::state(dir.path());
        let db = db();
        mark(&db, "a").unwrap();
        *state.db.lock().unwrap() = db;
        let inner = axum::Router::new()
            .route("/resources/{id}", axum::routing::any(|| async { "ok" }))
            .route_layer(axum::middleware::from_fn_with_state(state.clone(), guard));
        let app: axum::Router = axum::Router::new().nest("/api/v1", inner);
        for (method, id, status) in [
            ("DELETE", "on-a", 409),
            ("GET", "on-a", 200),
            ("DELETE", "on-b", 200),
            ("DELETE", "gone", 200),
        ] {
            let req = axum::http::Request::builder()
                .method(method)
                .uri(format!("/api/v1/resources/{id}"))
                .body(axum::body::Body::empty())
                .unwrap();
            let got = app.clone().oneshot(req).await.unwrap().status().as_u16();
            assert_eq!(got, status, "{method} {id}");
        }
    }

    #[test]
    fn removing_a_detached_server_leaves_no_service_behind() {
        let db = db();
        db.execute_batch(
            "INSERT INTO s3_storages (id, name, endpoint, region, bucket, access_key, secret_key)
                 VALUES ('s3', 's3', 'e', 'r', 'b', 'k', 's');
             INSERT INTO backup_schedules (id, service_id, s3_storage_id)
                 VALUES ('bk-a', 'on-a', 's3'), ('bk-b', 'on-b', 's3');
             INSERT INTO schedules (id, name, cron_expression, action_type, action_config)
                 VALUES ('sched-bk-bk-a', 'a', '0 3 * * *', 'backup', '{}'),
                        ('sched-bk-bk-b', 'b', '0 3 * * *', 'backup', '{}');",
        )
        .unwrap();

        assert!(delete_services(&db, "a").unwrap().is_empty());
        mark(&db, "a").unwrap();
        assert_eq!(delete_services(&db, "a").unwrap(), ["on-a"]);
        db.execute("DELETE FROM servers WHERE id = 'a'", [])
            .unwrap();

        assert_eq!(count(&db, "SELECT COUNT(*) FROM services"), 2);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM services WHERE server_id IS NULL"),
            1,
            "nothing of the removed server counts as this server's"
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM backup_schedules"), 1);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM schedules WHERE id LIKE 'sched-bk-bk-%'"
            ),
            1
        );
    }

    #[test]
    fn changes_to_a_service_are_told_from_the_rest() {
        let id = |method: Method, path: &'static str| service_changed(&method, path).map(|t| t.1);
        assert_eq!(id(Method::POST, "/resources/x/redeploy"), Some("x"));
        assert_eq!(id(Method::DELETE, "/api/v1/resources/x"), Some("x"));
        assert_eq!(id(Method::POST, "/services/x/deploy"), Some("x"));
        assert_eq!(id(Method::PUT, "/stacks/x"), Some("x"));
        assert_eq!(id(Method::POST, "/backups/x/restore"), Some("x"));
        assert_eq!(id(Method::DELETE, "/domains/x"), Some("x"));

        assert_eq!(id(Method::GET, "/resources/x"), None);
        assert_eq!(id(Method::POST, "/resources/x/export"), None);
        assert_eq!(id(Method::POST, "/resources"), None);
        assert_eq!(id(Method::DELETE, "/servers/x"), None);
    }
}
