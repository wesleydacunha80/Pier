//! Auto-healing: Pier fixes on its own what an operator would otherwise do by
//! hand.
//!
//! * [`crash`] brings back services that crashed and that Docker does not
//!   recover by itself.
//! * [`disk`] cleans Docker's leftovers when the disk fills up.
//! * [`ssl`] has Traefik retry certificates that are about to expire.
//! * [`sleep`] stops idle services that opted in; [`wake`] starts them again
//!   on the next request.
//!
//! [`far`] is the same for the services on other servers, through their agents.
//!
//! State lives in `settings` rows rather than in tables: migrations are
//! numbered by position, and one added here would take the number of the next
//! one upstream.

pub mod crash;
pub mod disk;
pub mod events;
pub mod far;
pub mod gate;
pub mod guard;
pub mod settings;
pub mod sleep;
pub mod ssl;
pub mod usage;
pub mod wake;

use std::time::Duration;

use rusqlite::Connection;

use crate::docker::containers::ContainerInfo;
use crate::state::SharedState;

/// Spawn the loops. Called once at start, after the services left at
/// `deploying` were settled.
pub fn start(state: SharedState) {
    crash::start(state.clone());
    sleep::start(state.clone());

    let disk_state = state.clone();
    crate::supervise::spawn("healing_disk", move || {
        let state = disk_state.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(300)).await;
            loop {
                if let Err(e) = disk::tick_all(&state).await {
                    tracing::warn!("Auto-healing, disk: {e}");
                }
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
        }
    });

    crate::supervise::spawn("healing_ssl", move || {
        let state = state.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(600)).await;
            loop {
                if let Err(e) = ssl::tick(&state, false).await {
                    tracing::warn!("Auto-healing, certificates: {e}");
                }
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
    });
}

/// Drop everything stored about a deleted service.
pub(crate) fn forget_service(db: &Connection, service_id: &str) {
    for key in [
        crash::state_key(service_id),
        sleep::minutes_key(service_id),
        sleep::fast_key(service_id),
        sleep::asleep_key(service_id),
    ] {
        let _ = settings::remove(db, &key);
    }
}

/// What the healers need to know about a service.
#[derive(Clone, Debug)]
pub(crate) struct ServiceRow {
    pub id: String,
    pub name: String,
    pub status: String,
    pub container_id: Option<String>,
    pub database: bool,
    pub migrating: bool,
    /// On another server, which is `server_id`.
    pub remote: bool,
    pub server_id: String,
    pub updated_at: String,
    /// Seconds since `updated_at`.
    pub age: i64,
}

/// Every service, or only `id`.
pub(crate) fn services(db: &Connection, id: Option<&str>) -> rusqlite::Result<Vec<ServiceRow>> {
    let mut stmt = db.prepare(
        "SELECT s.id, s.name, s.status, s.container_id,
                COALESCE(s.category, '') = 'database' OR s.service_type = 'database',
                COALESCE(s.migration_in_progress, 0) <> 0,
                COALESCE(s.server_id, '') NOT IN ('', 'local') AND COALESCE(sv.is_local, 1) = 0,
                s.updated_at,
                COALESCE(CAST(strftime('%s', 'now') AS INTEGER)
                       - CAST(strftime('%s', s.updated_at) AS INTEGER), 0),
                COALESCE(s.server_id, '')
         FROM services s LEFT JOIN servers sv ON sv.id = s.server_id
         WHERE ?1 IS NULL OR s.id = ?1",
    )?;
    let rows = stmt.query_map([id], |r| {
        Ok(ServiceRow {
            id: r.get(0)?,
            name: r.get(1)?,
            status: r.get(2)?,
            container_id: r.get(3)?,
            database: r.get(4)?,
            migrating: r.get(5)?,
            remote: r.get(6)?,
            updated_at: r.get(7)?,
            age: r.get(8)?,
            server_id: r.get(9)?,
        })
    })?;
    rows.collect()
}

/// The name of a service's stack.
pub(crate) fn stack_of(service_name: &str) -> String {
    format!("pier-{}", service_name.to_lowercase().replace(' ', "-"))
}

/// One service, read under a fresh lock.
pub(crate) fn service(state: &SharedState, id: &str) -> Option<ServiceRow> {
    let db = state.db.lock().ok()?;
    services(&db, Some(id)).ok()?.pop()
}

/// The containers of a service, found the way `docker::recreate` finds them:
/// by Pier's label, by the stored name or id, or by the compose project.
/// Containers of git stacks carry no Pier label.
pub(crate) fn containers_of<'a>(
    list: &'a [ContainerInfo],
    service: &ServiceRow,
) -> Vec<&'a ContainerInfo> {
    let own = |c: &&ContainerInfo| !c.labels.contains_key("pier.temporary.for");
    let labelled: Vec<_> = list
        .iter()
        .filter(own)
        .filter(|c| c.labels.get("pier.service.id") == Some(&service.id))
        .collect();
    if !labelled.is_empty() {
        return labelled;
    }
    let project = stack_of(&service.name);
    let in_project: Vec<_> = list
        .iter()
        .filter(own)
        .filter(|c| c.labels.get("com.docker.compose.project") == Some(&project))
        .collect();
    if !in_project.is_empty() {
        return in_project;
    }
    let Some(stored) = service.container_id.as_deref().filter(|s| s.len() >= 3) else {
        return Vec::new();
    };
    list.iter()
        .filter(own)
        .filter(|c| c.name == stored || c.id.starts_with(stored))
        .collect()
}

/// Whether its owner stopped the service. Stop does not wait for long work, so
/// whoever starts containers asks this when done.
pub(crate) fn is_stopped(state: &SharedState, id: &str) -> bool {
    state.db.lock().is_ok_and(|db| stopped(&db, id))
}

fn stopped(db: &rusqlite::Connection, id: &str) -> bool {
    db.query_row("SELECT status FROM services WHERE id = ?1", [id], |r| {
        r.get::<_, String>(0)
    })
    .is_ok_and(|status| status == "stopped")
}

/// Take down again a stack that came up after its owner stopped the service.
pub(crate) async fn undo_if_stopped(state: &SharedState, id: &str, stack_name: &str) -> bool {
    if !is_stopped(state, id) {
        return false;
    }
    tracing::info!("{stack_name} was stopped while it was starting, taking it down");
    if let Err(e) = crate::deploy::placement::stop(state, id, stack_name).await {
        tracing::error!("Taking {stack_name} down after a stop: {e}");
    }
    true
}

/// Bring a service's stack up from its stored compose file, for when its
/// containers are gone.
pub(crate) async fn bring_up(state: &SharedState, id: &str) -> anyhow::Result<String> {
    let (name, yaml): (String, Option<String>) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT name, compose_content FROM services WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    };
    let yaml = yaml
        .filter(|y| !y.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("no compose file stored for this service"))?;
    let out = crate::api::resources::start_stack(state, id, &name, &yaml).await?;
    let stack_name = stack_of(&name);
    if undo_if_stopped(state, id, &stack_name).await {
        anyhow::bail!("stopped while it was starting");
    }
    let elsewhere = state
        .db
        .lock()
        .is_ok_and(|db| crate::deploy::placement::only_elsewhere(&db, id));
    if !elsewhere {
        crate::deploy::persist_container_name(state, id, &stack_name).await;
        crate::proxy::reconcile_service_networks(state, id).await;
    }
    Ok(out)
}

/// Record a healing action in the event list and, for a service, in its
/// Action History, which keeps plain text: that one is written in the language
/// of the alerts. Takes the DB lock.
pub(crate) fn record(
    state: &SharedState,
    kind: &str,
    service: Option<(&str, &str)>,
    ok: bool,
    note: events::Note,
) {
    let text = note.render(&crate::alerts::text::alert_locale(state));
    let Ok(db) = state.db.lock() else {
        return;
    };
    events::push(
        &db,
        events::Event {
            at: chrono::Utc::now().to_rfc3339(),
            kind: kind.to_string(),
            // A cleanup names a server and no service.
            service_id: service
                .map(|(id, _)| id.to_string())
                .filter(|id| !id.is_empty()),
            service: service.map(|(_, name)| name.to_string()),
            ok,
            note,
        },
    );
    let action = match kind {
        "crash" => "auto-restart",
        "sleep" => "auto-sleep",
        "wake" => "auto-wake",
        _ => return,
    };
    if let Some((id, _)) = service {
        let status = if ok { "success" } else { "failed" };
        crate::api::resources::record_deployment_log(&db, id, action, status, &text);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;

    pub(crate) fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db
    }

    pub(crate) fn add_service(db: &Connection, id: &str, status: &str) {
        db.execute(
            "INSERT INTO services (id, name, status) VALUES (?1, ?1, ?2)",
            [id, status],
        )
        .unwrap();
    }

    fn container(id: &str, name: &str, labels: &[(&str, &str)]) -> ContainerInfo {
        ContainerInfo {
            id: id.into(),
            name: name.into(),
            image: String::new(),
            status: String::new(),
            state: "running".into(),
            ports: Vec::new(),
            created: 0,
            labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn a_stopped_service_is_told_apart() {
        let db = db();
        add_service(&db, "off", "stopped");
        add_service(&db, "on", "deploying");
        assert!(stopped(&db, "off"));
        assert!(!stopped(&db, "on"));
        assert!(!stopped(&db, "gone"));
    }

    #[test]
    fn services_are_read_with_their_flags() {
        let db = db();
        add_service(&db, "web", "running");
        add_service(&db, "pg", "running");
        db.execute(
            "UPDATE services SET category = 'database', updated_at = datetime('now', '-10 minutes')
             WHERE id = 'pg'",
            [],
        )
        .unwrap();
        assert_eq!(services(&db, None).unwrap().len(), 2);
        let web = services(&db, Some("web")).unwrap().pop().unwrap();
        assert!(!web.database && !web.remote && !web.migrating && web.age < 60);
        let pg = services(&db, Some("pg")).unwrap().pop().unwrap();
        assert!(pg.database && pg.age >= 600);
    }

    #[test]
    fn containers_are_found_by_label_project_or_stored_name() {
        let db = db();
        add_service(&db, "web", "running");
        let mut service = services(&db, Some("web")).unwrap().pop().unwrap();
        let list = [
            container("aaaa1111", "x", &[("pier.service.id", "web")]),
            container(
                "bbbb2222",
                "y",
                &[("com.docker.compose.project", "pier-web")],
            ),
            container("cccc3333", "z", &[]),
            container(
                "dddd4444",
                "pier-web-next",
                &[
                    ("pier.temporary.for", "web"),
                    ("com.docker.compose.project", "pier-web"),
                ],
            ),
        ];
        let ids = |list: &[ContainerInfo], s: &ServiceRow| -> Vec<String> {
            containers_of(list, s)
                .iter()
                .map(|c| c.id.clone())
                .collect()
        };
        assert_eq!(ids(&list, &service), ["aaaa1111"]);
        assert_eq!(ids(&list[1..], &service), ["bbbb2222"]);
        assert!(ids(&list[2..], &service).is_empty());
        service.container_id = Some("cccc33".into());
        assert_eq!(ids(&list[2..], &service), ["cccc3333"]);
        service.container_id = Some("z".into());
        assert!(ids(&list[2..], &service).is_empty(), "too short to be safe");
    }

    #[test]
    fn a_deleted_service_leaves_nothing_behind_and_others_keep_theirs() {
        let db = db();
        for id in ["a", "b"] {
            for key in [
                crash::state_key(id),
                sleep::minutes_key(id),
                sleep::asleep_key(id),
            ] {
                settings::put(&db, &key, "1").unwrap();
            }
        }
        forget_service(&db, "a");
        assert!(settings::get(&db, &sleep::minutes_key("a")).is_none());
        assert!(settings::get(&db, &sleep::asleep_key("a")).is_none());
        assert!(settings::get(&db, &crash::state_key("a")).is_none());
        assert!(settings::get(&db, &sleep::minutes_key("b")).is_some());
    }
}
