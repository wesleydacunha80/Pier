//! The replicas of a catalog service scaled through the load balancer.
//!
//! `load_balance` generates one compose service per replica. The stored compose
//! has to list them too, or a redeploy brings the service back as a single
//! container while Traefik still routes to the replicas.

use std::collections::HashMap;

use crate::catalog::{CatalogItem, ReplicaSlot};
use crate::state::AppState;

/// Catalog id and replicas on this host of a catalog service that runs as
/// several here. `None` for a single container, a git service and a cluster.
pub(crate) fn local_replicas(
    db: &rusqlite::Connection,
    service_id: &str,
) -> Option<(String, Vec<ReplicaSlot>)> {
    let catalog_id: String = db
        .query_row(
            "SELECT catalog_id FROM services
             WHERE id = ?1 AND catalog_id IS NOT NULL
               AND COALESCE(git_repo_url, '') = ''
               AND COALESCE(cluster_mode, '') != 'cluster'",
            [service_id],
            |row| row.get(0),
        )
        .ok()?;
    let scaled = super::build::scaled_replica_slots(db, service_id)?;
    let (_, _, container_port, public_port) = scaled.first()?.1.first()?.clone();

    let mut stmt = db
        .prepare(
            "SELECT r.replica_idx, r.host_port
             FROM service_replicas r LEFT JOIN servers s ON s.id = r.server_id
             WHERE r.service_id = ?1 AND COALESCE(s.is_local, 1) = 1
             ORDER BY r.replica_idx",
        )
        .ok()?;
    let rows: Vec<(i64, i64)> = stmt
        .query_map([service_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    if rows.len() < 2 {
        return None;
    }
    let slots = rows
        .into_iter()
        .enumerate()
        .map(|(i, (idx, host_port))| {
            let public = if i == 0 { public_port } else { None };
            let port = (
                format!("replica_{idx}"),
                host_port as u16,
                container_port,
                public,
            );
            (idx, vec![port])
        })
        .collect();
    Some((catalog_id, slots))
}

/// Compose service of replica `idx`, as `build_compose_yaml_scaled` names it.
pub(crate) fn replica_service(catalog_id: &str, idx: i64) -> String {
    format!("{catalog_id}_{idx}")
}

/// Whether `yaml` has a compose service for every replica in `slots`.
pub(crate) fn lists_replicas(yaml: &str, catalog_id: &str, slots: &[ReplicaSlot]) -> bool {
    let services = super::parse_compose_services(yaml, &HashMap::new());
    slots.iter().all(|(idx, _)| {
        let key = replica_service(catalog_id, *idx);
        services.iter().any(|s| s.name == key)
    })
}

/// `yaml` generated again with the replicas it lacks. `None` when it lacks none.
fn with_missing_replicas(
    db: &rusqlite::Connection,
    catalog: &[CatalogItem],
    service_id: &str,
    name: &str,
    env: &HashMap<String, String>,
    network: &str,
    yaml: &str,
) -> Option<String> {
    let (catalog_id, slots) = local_replicas(db, service_id)?;
    if lists_replicas(yaml, &catalog_id, &slots) {
        return None;
    }
    let item = catalog.iter().find(|i| i.meta.id == catalog_id)?;
    item.docker.as_ref()?;
    Some(crate::catalog::build_compose_yaml_scaled(
        item,
        service_id,
        name,
        env,
        &slots,
        Some(network),
        false,
    ))
}

/// The compose of a scaled service whose stored one lost the replicas,
/// generated and stored again. `None` when `yaml` is right as it is.
pub(crate) fn restore_replicas(
    state: &AppState,
    service_id: &str,
    name: &str,
    yaml: &str,
) -> Option<String> {
    let network = super::build::service_network_name(state, service_id);
    let env = super::load_env_map(state, service_id);
    let db = state.db.lock().ok()?;
    let restored =
        with_missing_replicas(&db, &state.catalog, service_id, name, &env, &network, yaml)?;
    if let Err(e) = db.execute(
        "UPDATE services SET compose_content = ?1 WHERE id = ?2",
        rusqlite::params![restored, service_id],
    ) {
        tracing::warn!("Storing the replicas of {service_id}: {e}");
    }
    Some(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with_service(git: Option<&str>) -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        db.execute(
            "INSERT INTO services (id, name, service_type, catalog_id, git_repo_url)
             VALUES ('svc', 'web', 'compose', 'docker-image', ?1)",
            [git],
        )
        .unwrap();
        db.execute(
            "INSERT INTO servers (id, name, host, agent_token, is_local)
             VALUES ('far', 'far', '10.0.0.2', 't', 0)",
            [],
        )
        .unwrap();
        db.execute("DELETE FROM service_replicas", []).unwrap();
        db
    }

    fn add_replica(db: &rusqlite::Connection, n: i64, idx: i64, server: Option<&str>) {
        let host_port = 10000 + n;
        db.execute(
            "INSERT INTO port_allocations
                 (id, service_id, port_name, host_port, container_port, is_public, public_port)
             VALUES (?1, 'svc', ?2, ?3, 3000, 1, 9000)",
            rusqlite::params![format!("p{n}"), format!("replica_{n}"), host_port],
        )
        .unwrap();
        db.execute(
            "INSERT INTO service_replicas (id, service_id, server_id, replica_idx, host_port)
             VALUES (?1, 'svc', ?2, ?3, ?4)",
            rusqlite::params![format!("r{n}"), server, idx, host_port],
        )
        .unwrap();
    }

    #[test]
    fn local_replicas_leaves_out_other_servers() {
        let db = db_with_service(None);
        assert!(local_replicas(&db, "svc").is_none());
        add_replica(&db, 1, 1, None);
        assert!(local_replicas(&db, "svc").is_none());
        add_replica(&db, 2, 2, None);
        add_replica(&db, 3, 1, Some("far"));
        let (catalog_id, slots) = local_replicas(&db, "svc").unwrap();
        assert_eq!(catalog_id, "docker-image");
        let got: Vec<(i64, u16, u16, Option<u16>)> = slots
            .iter()
            .map(|(idx, p)| (*idx, p[0].1, p[0].2, p[0].3))
            .collect();
        assert_eq!(got, [(1, 10001, 3000, Some(9000)), (2, 10002, 3000, None)]);
    }

    /// A redeploy that starts other containers than the route names leaves the
    /// domain on 502 for good.
    #[test]
    fn a_redeploy_starts_the_containers_traefik_routes_to() {
        let db = db_with_service(None);
        let catalog = crate::catalog::load_catalog();
        let env = HashMap::from([("image".to_string(), "nginx:latest".to_string())]);
        let redeployed = |yaml: &str| {
            with_missing_replicas(&db, &catalog, "svc", "web", &env, "pier-net", yaml)
        };
        let consistent = |yaml: &str| {
            let started: Vec<String> = crate::deploy::parse_compose_services(yaml, &env)
                .into_iter()
                .map(|s| format!("http://{}:3000", s.container_name))
                .collect();
            let routed: Vec<String> =
                crate::api::domains::replica_upstreams(&db, "svc", "web", 3000)
                    .unwrap()
                    .into_iter()
                    .map(|u| u.url)
                    .collect();
            started == routed
        };
        let item = catalog
            .iter()
            .find(|i| i.meta.id == "docker-image")
            .unwrap();
        let single = crate::catalog::build_compose_yaml(item, "svc", "web", &env, &[], None);

        // One replica: the stored compose is right already.
        add_replica(&db, 1, 1, None);
        assert!(redeployed(&single).is_none());
        assert!(consistent(&single));

        // Scaled to two, with the compose stored for one.
        add_replica(&db, 2, 2, None);
        assert!(!consistent(&single));
        let restored = redeployed(&single).unwrap();
        assert!(consistent(&restored), "{restored}");
        assert!(redeployed(&restored).is_none());
    }

    #[test]
    fn local_replicas_ignores_git_services() {
        let db = db_with_service(Some("https://example.com/repo.git"));
        add_replica(&db, 1, 1, None);
        add_replica(&db, 2, 2, None);
        assert!(local_replicas(&db, "svc").is_none());
    }

    #[test]
    fn a_single_container_compose_does_not_list_the_replicas() {
        let item = crate::catalog::load_catalog()
            .into_iter()
            .find(|i| i.meta.id == "docker-image")
            .unwrap();
        let env = HashMap::from([("image".to_string(), "nginx:latest".to_string())]);
        let slots: Vec<ReplicaSlot> = (1..=2)
            .map(|n| {
                let port = (format!("replica_{n}"), 10000 + n as u16, 80, None);
                (n, vec![port])
            })
            .collect();
        let build = |slots: &[ReplicaSlot]| {
            crate::catalog::build_compose_yaml_scaled(&item, "svc", "web", &env, slots, None, false)
        };
        assert!(lists_replicas(&build(&slots), "docker-image", &slots));
        assert!(!lists_replicas(&build(&slots[..1]), "docker-image", &slots));
    }
}
