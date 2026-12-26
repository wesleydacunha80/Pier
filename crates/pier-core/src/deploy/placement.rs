//! Which servers a service runs on, and starting and stopping it there.
//!
//! A service lives on `services.server_id`, unless the load balancer spread
//! replicas over several servers or it is a cluster with nodes on them. Stop,
//! start, restart and redeploy have to reach all of those: on this server's
//! Docker alone they would miss the containers and start a second copy here.
//!
//! [`of`] is `None` for a service that runs only on this server. The callers
//! then do what they always did.

use std::time::Duration;

use rusqlite::Connection;

use crate::api::servers::AgentConn;
use crate::catalog::ReplicaSlot;
use crate::docker;
use crate::error::{AppError, AppResult};
use crate::state::SharedState;

/// First words of the line that opens a server's part in the stored compose of
/// a cluster spread over several.
const PART: &str = "# ---- server ";

/// `compose up` on an agent pulls the image first.
const UP_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub(crate) const DOWN_TIMEOUT: Duration = Duration::from_secs(120);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

/// Where a node's compose file comes from.
#[derive(Debug, Clone, PartialEq)]
enum Compose {
    Stored(String),
    /// Generated again on every server, so all replicas get the same settings:
    /// the stored one only describes those of this server.
    Replicas(String, Vec<ReplicaSlot>),
    Missing,
}

#[derive(Debug, Clone, PartialEq)]
struct Node {
    server_id: String,
    remote: bool,
    compose: Compose,
}

/// The servers of a service that does not run on this one alone.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Placement {
    nodes: Vec<Node>,
    /// The service's own server when its replicas are all on others. It may
    /// still have the container from before.
    leftover: Option<(String, bool)>,
}

/// Where the service runs, or `None` when that is only this server. Takes the
/// DB lock.
pub(crate) fn of(state: &SharedState, service_id: &str) -> Option<Placement> {
    let db = state.db.lock().ok()?;
    placement(&db, service_id)
}

/// The other servers a service has something on.
pub(crate) fn remote_servers(state: &SharedState, service_id: &str) -> Vec<String> {
    state
        .db
        .lock()
        .map(|db| remote_servers_in(&db, service_id))
        .unwrap_or_default()
}

pub(crate) fn remote_servers_in(db: &Connection, service_id: &str) -> Vec<String> {
    let nodes = placement(db, service_id).map(|p| p.nodes);
    nodes
        .unwrap_or_default()
        .into_iter()
        .filter(|node| node.remote)
        .map(|node| node.server_id)
        .collect()
}

/// The other server a service is on, when all of it is there.
pub(crate) fn single_remote(state: &SharedState, service_id: &str) -> Option<String> {
    let mut nodes = of(state, service_id)?.nodes;
    let node = nodes.pop()?;
    (nodes.is_empty() && node.remote).then_some(node.server_id)
}

/// The other server the service's one container is on, or `None` for this one.
/// Refused when there is none to speak of: `pier-<name>` here would then be
/// another service's.
pub(crate) fn container_server(state: &SharedState, service_id: &str) -> AppResult<Option<String>> {
    if let Some(server_id) = single_remote(state, service_id) {
        return Ok(Some(server_id));
    }
    let Some(placement) = of(state, service_id) else {
        return Ok(None);
    };
    let cluster = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT COALESCE(cluster_mode, '') = 'cluster' FROM services WHERE id = ?1",
            [service_id],
            |row| row.get::<_, bool>(0),
        )?
    };
    if cluster || placement.nodes.iter().all(|n| n.remote) {
        require_here(state, service_id)?;
    }
    Ok(None)
}

/// The remote server of a service that is a user's own stack or build.
pub(crate) fn app_server(state: &SharedState, service_id: &str) -> Option<String> {
    single_remote(state, service_id).filter(|_| super::remote::is_app(state, service_id))
}

/// Refuse what is only done with this server's Docker.
pub(crate) fn require_here(state: &SharedState, service_id: &str) -> AppResult<()> {
    if of(state, service_id).is_some() {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.resources.main_server_only",
        )));
    }
    Ok(())
}

/// Whether `yaml` holds the compose files of several servers.
pub(crate) fn is_split(yaml: &str) -> bool {
    yaml.lines().any(|line| line.starts_with(PART))
}

/// Refuse a restart that would stop the service and not bring it back, while
/// its status still says what it is doing.
pub(crate) async fn require_ready(state: &SharedState, service_id: &str) -> AppResult<()> {
    if let Some(placement) = of(state, service_id) {
        let name: String = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            db.query_row(
                "SELECT name FROM services WHERE id = ?1",
                [service_id],
                |row| row.get(0),
            )?
        };
        let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
        placement
            .check(state, service_id, &stack_name)
            .await
            .map_err(|e| AppError::OperationFailed(e.to_string()))?;
    }
    Ok(())
}

/// Whether every part of the service is on another server, so that finding no
/// container here says nothing about it.
pub(crate) fn only_elsewhere(db: &Connection, service_id: &str) -> bool {
    placement(db, service_id).is_some_and(|p| p.nodes.iter().all(|n| n.remote))
}

/// Every server a part of the service is on, or may have been left on. `""`
/// is this one.
pub(crate) fn servers_of(db: &Connection, service_id: &str) -> std::collections::BTreeSet<String> {
    let Some(placement) = placement(db, service_id) else {
        return [String::new()].into();
    };
    let nodes = placement.nodes.into_iter().map(|node| node.server_id);
    nodes.chain(placement.leftover.map(|(id, _)| id)).collect()
}

/// A cluster keeps the ids of servers that were removed. Those are not this
/// one: its nodes must not start here with empty volumes.
pub(crate) fn is_remote(db: &Connection, server_id: &str) -> bool {
    if matches!(server_id, "" | "local" | "localhost") {
        return false;
    }
    let local = db.query_row(
        "SELECT is_local FROM servers WHERE id = ?1",
        [server_id],
        |row| row.get::<_, bool>(0),
    );
    !local.unwrap_or(false)
}

fn placement(db: &Connection, service_id: &str) -> Option<Placement> {
    let (own, cluster, config, yaml): (String, bool, String, String) = db
        .query_row(
            "SELECT COALESCE(server_id, ''), COALESCE(cluster_mode, '') = 'cluster',
                    COALESCE(cluster_config_json, ''), COALESCE(compose_content, '')
             FROM services WHERE id = ?1",
            [service_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .ok()?;

    let mut nodes = if cluster {
        cluster_nodes(db, &config, &yaml)
    } else {
        replica_nodes(db, service_id)
    };
    if nodes.is_empty() {
        nodes.push(Node {
            remote: is_remote(db, &own),
            compose: stored(&yaml),
            server_id: own.clone(),
        });
    }
    let own_remote = is_remote(db, &own);
    let covered = nodes
        .iter()
        .any(|n| n.server_id == own || (!n.remote && !own_remote));
    let leftover = (!cluster && !covered).then_some((own, own_remote));

    let elsewhere = nodes.iter().any(|n| n.remote) || leftover.as_ref().is_some_and(|(_, r)| *r);
    elsewhere.then_some(Placement { nodes, leftover })
}

fn stored(yaml: &str) -> Compose {
    if yaml.trim().is_empty() {
        Compose::Missing
    } else {
        Compose::Stored(yaml.to_string())
    }
}

fn cluster_nodes(db: &Connection, config: &str, yaml: &str) -> Vec<Node> {
    let config: serde_json::Value = serde_json::from_str(config).unwrap_or_default();
    let servers: std::collections::BTreeSet<&str> = config["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["server_id"].as_str())
        .collect();
    let spread = servers.len() > 1;
    servers
        .into_iter()
        .map(|sid| Node {
            server_id: sid.to_string(),
            remote: is_remote(db, sid),
            compose: if spread {
                part_of(yaml, sid).map_or(Compose::Missing, Compose::Stored)
            } else {
                stored(yaml)
            },
        })
        .collect()
}

/// A server's own compose file in the stored one of a spread cluster.
fn part_of(yaml: &str, server_id: &str) -> Option<String> {
    let opening = format!("{PART}{server_id} ----");
    let mut lines = yaml.lines().skip_while(|line| line.trim_end() != opening);
    lines.next()?;
    let part: Vec<&str> = lines.take_while(|line| !line.starts_with(PART)).collect();
    let part = part.join("\n");
    (!part.trim().is_empty()).then(|| part + "\n")
}

/// Empty for a service that was never scaled.
fn replica_nodes(db: &Connection, service_id: &str) -> Vec<Node> {
    let Some((container_port, public_port)) = super::build::scaled_replica_slots(db, service_id)
        .and_then(|slots| slots.first()?.1.first().map(|port| (port.2, port.3)))
    else {
        return Vec::new();
    };
    let catalog_id: String = db
        .query_row(
            "SELECT COALESCE(catalog_id, '') FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .unwrap_or_default();
    let rows: Vec<(String, i64, i64)> = db
        .prepare(
            "SELECT COALESCE(server_id, ''), replica_idx, host_port
             FROM service_replicas WHERE service_id = ?1 ORDER BY rowid",
        )
        .and_then(|mut stmt| {
            let rows = stmt.query_map([service_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect()
        })
        .unwrap_or_default();

    let mut nodes: Vec<Node> = Vec::new();
    for (server_id, idx, host_port) in rows {
        let name = format!("replica_{idx}");
        let slot = |public| (idx, vec![(name, host_port as u16, container_port, public)]);
        if let Some(node) = nodes.iter_mut().find(|n| n.server_id == server_id) {
            if let Compose::Replicas(_, slots) = &mut node.compose {
                slots.push(slot(None));
            }
            continue;
        }
        let remote = is_remote(db, &server_id);
        // The public port is bound once, by the first replica of this server.
        let public = if remote { None } else { public_port };
        nodes.push(Node {
            compose: Compose::Replicas(catalog_id.clone(), vec![slot(public)]),
            server_id,
            remote,
        });
    }
    nodes
}

impl Placement {
    /// Whether every server runs a compose file that is stored as it is. One
    /// made again from the service's name on each start cannot be told which
    /// volumes it had under another name.
    pub(crate) fn one_file_each(&self) -> bool {
        self.nodes
            .iter()
            .all(|node| matches!(node.compose, Compose::Stored(_)))
    }

    /// Bring the service up on each of its servers. `fresh` pulls the images
    /// again and replaces the containers even when nothing changed.
    ///
    /// Goes on when whoever asked goes away, like `restart`: a closed tab must
    /// not leave the service halfway.
    pub(crate) async fn up(
        &self,
        state: &SharedState,
        service_id: &str,
        stack_name: &str,
        fresh: bool,
    ) -> anyhow::Result<String> {
        let (this, state) = (self.clone(), state.clone());
        let (service_id, stack_name) = (service_id.to_string(), stack_name.to_string());
        crate::i18n::to_the_end(async move {
            this.bring_up(&state, &service_id, &stack_name, fresh).await
        })
        .await?
    }

    async fn bring_up(
        &self,
        state: &SharedState,
        service_id: &str,
        stack_name: &str,
        fresh: bool,
    ) -> anyhow::Result<String> {
        let mut report = Report::default();
        for node in &self.nodes {
            let result = node.up(state, service_id, stack_name, fresh).await;
            report.add(state, &node.server_id, result);
        }
        report.finish()
    }

    /// Take the service down on each of its servers, keeping its volumes.
    pub(crate) async fn down(
        &self,
        state: &SharedState,
        stack_name: &str,
    ) -> anyhow::Result<String> {
        let mut report = Report::default();
        for node in &self.nodes {
            let result = down_on(state, &node.server_id, node.remote, stack_name).await;
            report.add(state, &node.server_id, result);
        }
        if let Some((server_id, remote)) = &self.leftover {
            if let Err(e) = down_on(state, server_id, *remote, stack_name).await {
                tracing::warn!("{stack_name} on {server_id}, where it no longer runs: {e}");
            }
        }
        report.finish()
    }

    /// Down, then up. Nothing is touched when a server does not answer or its
    /// compose file is missing: the others would go down and not come back.
    pub(crate) async fn restart(
        &self,
        state: &SharedState,
        service_id: &str,
        stack_name: &str,
        fresh: bool,
    ) -> anyhow::Result<String> {
        self.check(state, service_id, stack_name).await?;
        let (this, state) = (self.clone(), state.clone());
        let (service_id, stack_name) = (service_id.to_string(), stack_name.to_string());
        crate::i18n::to_the_end(async move {
            this.down(&state, &stack_name).await?;
            this.bring_up(&state, &service_id, &stack_name, fresh).await
        })
        .await?
    }

    /// Whether each server can start its part again.
    async fn check(
        &self,
        state: &SharedState,
        service_id: &str,
        stack_name: &str,
    ) -> anyhow::Result<String> {
        let mut report = Report::default();
        for node in &self.nodes {
            let mut result = node.yaml(state, service_id).map(|_| String::new());
            if result.is_ok() && node.remote {
                result = agent_answers(state, &node.server_id).await;
            }
            // Its Dockerfile, for one that was pasted.
            if let (Ok(_), Some(file)) = (&result, pasted_file(state, service_id, stack_name)) {
                if node.remote && !file.exists() {
                    result = Err(AppError::OperationFailed(crate::i18n::te(
                        "errors.resources.server_compose_missing",
                    )));
                }
            }
            report.add(state, &node.server_id, result);
        }
        report.finish()
    }

    /// What a redeploy does once the containers are up: the names and networks
    /// of those on this server, and the routes.
    pub(crate) async fn settle(&self, state: &SharedState, service_id: &str, stack_name: &str) {
        if self.nodes.iter().any(|n| !n.remote) {
            super::persist_container_name(state, service_id, stack_name).await;
            crate::proxy::reconcile_service_networks(state, service_id).await;
        }
        crate::healing::sleep::mark_awake(state, service_id);
        let routed = state.db.lock().is_ok_and(|db| {
            db.query_row(
                "SELECT COUNT(*) FROM domains WHERE service_id = ?1",
                [service_id],
                |row| row.get::<_, i64>(0),
            )
            .is_ok_and(|n| n > 0)
        });
        if !routed {
            return;
        }
        let routes = crate::api::domains::regenerate_for_service_routed(state, service_id).await;
        if let Err(e) = routes {
            tracing::warn!("Regenerating the routes of {service_id} failed: {e:?}");
        }
    }
}

/// Stop the service wherever it runs, keeping its volumes.
pub(crate) async fn stop(
    state: &SharedState,
    service_id: &str,
    stack_name: &str,
) -> anyhow::Result<String> {
    match of(state, service_id) {
        Some(placement) => placement.down(state, stack_name).await,
        None => docker::compose::down_stack(stack_name, &state.config).await,
    }
}

impl Node {
    async fn up(
        &self,
        state: &SharedState,
        service_id: &str,
        stack_name: &str,
        fresh: bool,
    ) -> AppResult<String> {
        let yaml = self.yaml(state, service_id)?;
        if self.remote {
            let conn = crate::api::servers::get_server_info(state, &self.server_id)?;
            return agent_up(state, &conn, service_id, stack_name, &yaml, fresh, None).await;
        }
        let auth = state
            .db
            .lock()
            .ok()
            .and_then(|db| docker::auth::auth_map_for_service(&db, service_id).ok())
            .filter(|auth| !auth.is_empty());
        let result = if fresh {
            docker::deploy_service_stack_no_cache(state, service_id, stack_name, &yaml, auth).await
        } else {
            docker::deploy_service_stack(state, service_id, stack_name, &yaml, auth).await
        };
        result.map_err(|e| AppError::OperationFailed(e.to_string()))
    }

    fn yaml(&self, state: &SharedState, service_id: &str) -> AppResult<String> {
        let missing = || {
            AppError::OperationFailed(crate::i18n::te("errors.resources.server_compose_missing"))
        };
        match &self.compose {
            Compose::Stored(yaml) => Ok(yaml.clone()),
            Compose::Missing => Err(missing()),
            Compose::Replicas(catalog_id, slots) => {
                let item = state
                    .catalog
                    .iter()
                    .find(|i| i.meta.id == *catalog_id && i.docker.is_some())
                    .ok_or_else(missing)?;
                let name: String = {
                    let db = state
                        .db
                        .lock()
                        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
                    db.query_row(
                        "SELECT name FROM services WHERE id = ?1",
                        [service_id],
                        |row| row.get(0),
                    )?
                };
                // An agent only has `pier-net`.
                let network = super::build::service_network_name(state, service_id);
                Ok(crate::catalog::build_compose_yaml_scaled(
                    item,
                    service_id,
                    &name,
                    &super::load_env_map(state, service_id),
                    slots,
                    (!self.remote).then_some(network.as_str()),
                    self.remote,
                ))
            }
        }
    }
}

async fn down_on(
    state: &SharedState,
    server_id: &str,
    remote: bool,
    stack_name: &str,
) -> AppResult<String> {
    if remote {
        let conn = crate::api::servers::get_server_info(state, server_id)?;
        return agent_down(&conn, stack_name).await;
    }
    // It only fails before running anything: there is no such stack here.
    match docker::compose::down_stack(stack_name, &state.config).await {
        Ok(out) => Ok(out),
        Err(e) => {
            tracing::info!("Nothing of {stack_name} to stop on this server: {e}");
            Ok(String::new())
        }
    }
}

/// Run a service's stack on a remote server through its agent.
///
/// A catalog service goes the way it always did, which every agent knows. One
/// whose image may need a registry login takes a job where the agent has them.
/// A user's own stack always does: it needs its `.env` and its files.
pub(crate) async fn agent_up(
    state: &SharedState,
    conn: &AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    fresh: bool,
    progress: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> AppResult<String> {
    use super::remote;
    // The volumes a renamed service kept, as on this server.
    let kept = super::rename::kept(state, service_id, yaml).map_err(|volume| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.resources.kept_volume_unreadable",
            &[("volume", &volume)],
        ))
    })?;
    let yaml = kept.as_str();
    let mut watch = remote::Kept {
        text: String::new(),
        listener: progress,
    };
    let failed = |e: anyhow::Error, log: &str| {
        AppError::OperationFailed(remote::with_tail(e, log).to_string())
    };

    if remote::is_app(state, service_id) {
        let up = remote::Up {
            source: pasted_source(state, service_id, stack_name)
                .map_err(|e| AppError::OperationFailed(e.to_string()))?,
            no_cache: fresh,
            fresh,
            ..Default::default()
        };
        let result =
            remote::app_up(state, conn, service_id, stack_name, yaml, &up, &mut watch).await;
        if let Some(file) = &up.source {
            let _ = tokio::fs::remove_file(file).await;
        }
        return result
            .map(|_| String::new())
            .map_err(|e| failed(e, &watch.text));
    }

    let logins = remote::logins_for(state, service_id, yaml);
    let logs_in = !logins.is_empty() && remote::has_jobs(conn).await.unwrap_or(false);
    if logs_in {
        return remote::catalog_up(state, conn, stack_name, yaml, &logins, fresh, &mut watch)
            .await
            .map(|_| String::new())
            .map_err(|e| failed(e, &watch.text));
    }
    agent_deploy(state, conn, stack_name, yaml, fresh)
        .await
        .map_err(|e| match e {
            // A login exists and did not go along: that may be the reason.
            AppError::BadRequest(reason) if !logins.is_empty() => AppError::BadRequest(format!(
                "{reason}\n{}",
                crate::i18n::te_args("errors.resources.agent_too_old", &[("host", &conn.host)])
            )),
            other => other,
        })
}

/// A pasted Dockerfile, which the panel keeps in the stack's folder, packed for
/// the server that builds it.
pub(super) fn pasted_source(
    state: &SharedState,
    service_id: &str,
    stack_name: &str,
) -> anyhow::Result<Option<std::path::PathBuf>> {
    let Some(file) = pasted_file(state, service_id, stack_name) else {
        return Ok(None);
    };
    let empty = tempfile::tempdir()?;
    let archive = super::remote::temp_file(state, ".tgz")?;
    super::remote::pack(empty.path(), &[(file, "Dockerfile".to_string())], &archive)?;
    Ok(Some(archive))
}

fn pasted_file(
    state: &SharedState,
    service_id: &str,
    stack_name: &str,
) -> Option<std::path::PathBuf> {
    let pasted = state.db.lock().is_ok_and(|db| {
        db.query_row(
            "SELECT catalog_id FROM services WHERE id = ?1",
            [service_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .is_ok_and(|kind| kind.as_deref() == Some("dockerfile"))
    });
    pasted.then(|| {
        state
            .config
            .data_dir
            .join("stacks")
            .join(stack_name)
            .join("Dockerfile")
    })
}

/// The agent's own `deploy`: a compose file and nothing else.
async fn agent_deploy(
    state: &SharedState,
    conn: &AgentConn,
    stack_name: &str,
    yaml: &str,
    fresh: bool,
) -> AppResult<String> {
    // The agent runs the file as it gets it, so the mesh names go in here.
    let hosts = super::mesh_hosts_for_inject(state);
    let yaml = super::inject_mesh_extra_hosts_into_services(yaml, &hosts);
    let body = serde_json::json!({
        "stack_name": stack_name,
        "compose_yaml": yaml,
        "fresh": fresh,
    });
    let (status, text) = agent_post(conn, "deploy", UP_TIMEOUT, &body).await?;
    if !status.is_success() {
        return Err(AppError::BadRequest(crate::i18n::te_args(
            "api_messages.agent_deploy_failed",
            &[
                ("status", &status.to_string()),
                ("error", &agent_error(&text)),
            ],
        )));
    }
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    Ok(answer["stdout"].as_str().unwrap_or("deployed").to_string())
}

pub(super) async fn agent_down(conn: &AgentConn, stack_name: &str) -> AppResult<String> {
    // Never the volumes: that is for deleting the service.
    let body = serde_json::json!({ "stack_name": stack_name, "delete_volumes": false });
    let (status, text) = agent_post(conn, "stop", DOWN_TIMEOUT, &body).await?;
    if status.is_success() || nothing_to_stop(&text) {
        return Ok(String::new());
    }
    Err(AppError::BadRequest(crate::i18n::te_args(
        "errors.resources.agent_stop_failed",
        &[
            ("status", &status.to_string()),
            ("error", &agent_error(&text)),
        ],
    )))
}

async fn agent_answers(state: &SharedState, server_id: &str) -> AppResult<String> {
    let conn = crate::api::servers::get_server_info(state, server_id)?;
    let url = format!(
        "https://{}/health",
        crate::network::address::authority(&conn.host, conn.port)
    );
    let client = crate::network::agent_client::build_agent_client(
        conn.tls_fingerprint.as_deref(),
        HEALTH_TIMEOUT,
    )
    .map_err(AppError::Internal)?;
    client
        .get(&url)
        .send()
        .await
        .and_then(|resp| resp.error_for_status())
        .map_err(|e| unreachable_agent(&conn, &e))?;
    Ok(String::new())
}

fn unreachable_agent(conn: &AgentConn, error: &reqwest::Error) -> AppError {
    AppError::BadRequest(crate::i18n::te_args(
        "api_messages.agent_unreachable",
        &[("host", &conn.host), ("error", &error.to_string())],
    ))
}

async fn agent_post(
    conn: &AgentConn,
    action: &str,
    timeout: Duration,
    body: &serde_json::Value,
) -> AppResult<(reqwest::StatusCode, String)> {
    let url = format!(
        "https://{}/api/v1/agent/{action}",
        crate::network::address::authority(&conn.host, conn.port)
    );
    let client =
        crate::network::agent_client::build_agent_client(conn.tls_fingerprint.as_deref(), timeout)
            .map_err(AppError::Internal)?;
    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", conn.token))
        .json(body)
        .send()
        .await
        .map_err(|e| unreachable_agent(conn, &e))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| unreachable_agent(conn, &e))?;
    Ok((status, text))
}

/// The reason in an agent's error answer.
pub(crate) fn agent_error(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| Some(v["error"].as_str()?.trim().to_string()))
        .unwrap_or_else(|| text.trim().to_string())
}

/// The stack was never on that server, or its folder is gone.
pub(crate) fn nothing_to_stop(text: &str) -> bool {
    let text = text.to_lowercase();
    text.contains("docker-compose.yml") && text.contains("no such file")
}

/// What each server answered.
#[derive(Default)]
struct Report {
    output: Vec<String>,
    errors: Vec<String>,
}

impl Report {
    fn add(&mut self, state: &SharedState, server_id: &str, result: AppResult<String>) {
        match result {
            Ok(out) if out.trim().is_empty() => {}
            Ok(out) => self.output.push(out),
            Err(e) => {
                let reason = match e {
                    AppError::NotFound(m)
                    | AppError::BadRequest(m)
                    | AppError::OperationFailed(m) => m,
                    other => other.to_string(),
                };
                let server = server_name(state, server_id);
                self.errors.push(format!("{server}: {reason}"));
            }
        }
    }

    fn finish(self) -> anyhow::Result<String> {
        if self.errors.is_empty() {
            Ok(self.output.join("\n"))
        } else {
            Err(anyhow::anyhow!(self.errors.join("\n")))
        }
    }
}

pub(crate) fn server_name(state: &SharedState, server_id: &str) -> String {
    let name = state.db.lock().ok().and_then(|db| {
        db.query_row(
            "SELECT name FROM servers WHERE id = ?1",
            [server_id],
            |row| row.get::<_, String>(0),
        )
        .ok()
    });
    name.unwrap_or_else(|| {
        if server_id.is_empty() {
            "local".to_string()
        } else {
            server_id.to_string()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service on `server`, with two agents to put it on.
    fn db_with(server: Option<&str>, yaml: &str) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        for (id, local) in [("local", 1), ("a", 0), ("b", 0)] {
            db.execute(
                "INSERT OR REPLACE INTO servers (id, name, host, agent_token, is_local)
                 VALUES (?1, ?1, '10.0.0.2', 't', ?2)",
                rusqlite::params![id, local],
            )
            .unwrap();
        }
        db.execute(
            "INSERT INTO services (id, name, service_type, catalog_id, server_id, compose_content)
             VALUES ('svc', 'web', 'compose', 'docker-image', ?1, ?2)",
            rusqlite::params![server, yaml],
        )
        .unwrap();
        db
    }

    fn add_replica(db: &Connection, n: i64, idx: i64, server: &str) {
        db.execute(
            "INSERT INTO port_allocations
                 (id, service_id, port_name, host_port, container_port)
             VALUES (?1, 'svc', ?2, ?3, 3000)",
            rusqlite::params![format!("p{n}"), format!("replica_{n}"), 10000 + n],
        )
        .unwrap();
        db.execute(
            "INSERT INTO service_replicas (id, service_id, server_id, replica_idx, host_port)
             VALUES (?1, 'svc', ?2, ?3, ?4)",
            rusqlite::params![format!("r{n}"), server, idx, 10000 + n],
        )
        .unwrap();
    }

    fn make_cluster(db: &Connection, servers: &[&str]) {
        let nodes: Vec<_> = servers
            .iter()
            .map(|s| serde_json::json!({ "server_id": s }))
            .collect();
        db.execute(
            "UPDATE services SET cluster_mode = 'cluster', cluster_config_json = ?1",
            [serde_json::json!({ "nodes": nodes }).to_string()],
        )
        .unwrap();
    }

    fn node(server_id: &str, remote: bool, compose: Compose) -> Node {
        Node {
            server_id: server_id.to_string(),
            remote,
            compose,
        }
    }

    fn replicas(slots: &[(i64, u16, Option<u16>)]) -> Compose {
        let slots = slots
            .iter()
            .map(|(idx, host, public)| {
                let port = (format!("replica_{idx}"), *host, 3000, *public);
                (*idx, vec![port])
            })
            .collect();
        Compose::Replicas("docker-image".to_string(), slots)
    }

    fn file(yaml: &str) -> Compose {
        Compose::Stored(yaml.to_string())
    }

    #[test]
    fn a_service_of_this_server_is_left_to_the_usual_way() {
        for server in [None, Some("local")] {
            let db = db_with(server, "services:");
            assert_eq!(placement(&db, "svc"), None);
            add_replica(&db, 1, 1, "local");
            add_replica(&db, 2, 2, "local");
            assert_eq!(placement(&db, "svc"), None);
        }
        let db = db_with(None, "services:");
        make_cluster(&db, &["localhost", "local"]);
        assert_eq!(placement(&db, "svc"), None);
        assert_eq!(placement(&db, "missing"), None);
    }

    #[test]
    fn a_remote_service_goes_to_its_server_with_the_stored_file() {
        let db = db_with(Some("a"), "services:");
        let found = placement(&db, "svc").unwrap();
        assert_eq!(found.nodes, vec![node("a", true, file("services:"))]);
        assert_eq!(found.leftover, None);

        db.execute("UPDATE services SET compose_content = NULL", [])
            .unwrap();
        let found = placement(&db, "svc").unwrap();
        assert_eq!(found.nodes, vec![node("a", true, Compose::Missing)]);
    }

    #[test]
    fn each_server_gets_its_own_replicas() {
        let db = db_with(None, "services:");
        add_replica(&db, 1, 1, "local");
        add_replica(&db, 2, 1, "a");
        add_replica(&db, 3, 2, "a");
        db.execute(
            "UPDATE port_allocations SET is_public = 1, public_port = 9000",
            [],
        )
        .unwrap();
        let found = placement(&db, "svc").unwrap();
        let here = node("local", false, replicas(&[(1, 10001, Some(9000))]));
        let on_a = node("a", true, replicas(&[(1, 10002, None), (2, 10003, None)]));
        assert_eq!(found.nodes, vec![here, on_a]);
        assert!(!only_elsewhere(&db, "svc"));
        assert_eq!(found.leftover, None);
    }

    #[test]
    fn a_server_the_replicas_left_is_stopped_too() {
        let db = db_with(Some("a"), "services:");
        add_replica(&db, 1, 1, "local");
        let found = placement(&db, "svc").unwrap();
        let here = node("local", false, replicas(&[(1, 10001, None)]));
        assert_eq!(found.nodes, vec![here]);
        assert_eq!(found.leftover, Some(("a".to_string(), true)));

        let db = db_with(None, "services:");
        add_replica(&db, 1, 1, "b");
        let found = placement(&db, "svc").unwrap();
        assert_eq!(found.nodes.len(), 1);
        assert_eq!(found.leftover, Some((String::new(), false)));
        assert!(only_elsewhere(&db, "svc"));
    }

    #[test]
    fn a_spread_cluster_is_split_by_server() {
        let yaml = "# ---- server a ----\nservices:\n  one:\n\n\
                    # ---- server local ----\nservices:\n  two:\n\n";
        let db = db_with(None, yaml);
        make_cluster(&db, &["local", "a", "b", "a"]);
        assert!(is_split(yaml));
        let found = placement(&db, "svc").unwrap();
        assert_eq!(
            found.nodes,
            vec![
                node("a", true, file("services:\n  one:\n\n")),
                node("b", true, Compose::Missing),
                node("local", false, file("services:\n  two:\n\n")),
            ]
        );
        assert_eq!(found.leftover, None);
    }

    #[test]
    fn a_cluster_on_one_remote_server_uses_the_whole_file() {
        let db = db_with(None, "services:");
        make_cluster(&db, &["b", "b", "b"]);
        let found = placement(&db, "svc").unwrap();
        assert_eq!(found.nodes, vec![node("b", true, file("services:"))]);
    }

    #[test]
    fn a_cluster_on_a_removed_server_does_not_move_here() {
        let db = db_with(Some("local"), "services:");
        make_cluster(&db, &["gone"]);
        let found = placement(&db, "svc").unwrap();
        assert_eq!(found.nodes, vec![node("gone", true, file("services:"))]);
    }

    #[test]
    fn only_a_missing_stack_counts_as_stopped() {
        let gone = r#"{"error":"open /x/docker-compose.yml: no such file or directory"}"#;
        assert!(nothing_to_stop(gone));
        let no_docker = r#"{"error":"No such file or directory (os error 2)"}"#;
        assert!(!nothing_to_stop(no_docker));
        assert_eq!(agent_error(r#"{"error":" busy\n"}"#), "busy");
        assert_eq!(agent_error("Bad Gateway"), "Bad Gateway");
    }
}
