//! Redeploying a catalog service without taking it offline (opt-in).
//!
//! A single container is replaced with the help of a temporary one: the new
//! image is pulled, `<stack>-next` starts from it beside the running container,
//! and once it answers it takes the route. The service's own container is then
//! recreated out of the route, gets the route back, and the temporary one is
//! removed. The service ends as it always is, one container with its own name,
//! so nothing else in Pier has to know about a second one.
//!
//! A service scaled to several replicas has the others to carry the traffic, so
//! it is replaced one replica at a time instead (see [`super::rolling`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use crate::deploy::rolling::{self, Replica, Target};
use crate::docker::compose::ComposeAuth;
use crate::state::AppState;

/// Label of a temporary container, holding its service's id. It does not carry
/// `pier.service.id`: port sync, recreate and the Logs tab would take it for
/// the service's own container.
pub(crate) const TEMPORARY_LABEL: &str = "pier.temporary.for";

/// Compose file of the version being rolled out, beside `docker-compose.yml`.
const NEXT_FILE: &str = "docker-compose.next.yml";

/// Temporary container serving for a service, by service id.
static TEMPORARY: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// One rollout at a time per service: a second one would take the first one's
/// temporary container and rollback image for its own.
static ROLLOUTS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn rollout_lock(service_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    match ROLLOUTS.lock() {
        Ok(mut map) => map.entry(service_id.to_string()).or_default().clone(),
        Err(_) => Arc::default(),
    }
}

/// `settings` key of the opt-in. A settings row rather than a `services`
/// column: migrations are numbered by position, and one added here would take
/// the number of the next one upstream.
pub(crate) fn setting_key(service_id: &str) -> String {
    format!("zero_downtime.{service_id}")
}

/// Turn redeploys without downtime on or off for a service.
pub(crate) fn set_enabled(
    db: &rusqlite::Connection,
    service_id: &str,
    enabled: bool,
) -> rusqlite::Result<()> {
    let key = setting_key(service_id);
    if enabled {
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, 'true')",
            [key],
        )?;
    } else {
        db.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    Ok(())
}

pub(crate) fn is_enabled(db: &rusqlite::Connection, service_id: &str) -> bool {
    db.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        [setting_key(service_id)],
        |row| row.get::<_, String>(0),
    )
    .is_ok_and(|v| v == "true")
}

/// The temporary container that serves for `service_id` right now, if any.
pub(crate) fn temporary_upstream(service_id: &str) -> Option<String> {
    TEMPORARY.lock().ok()?.get(service_id).cloned()
}

fn set_temporary(service_id: &str, container: Option<&str>) {
    let Ok(mut map) = TEMPORARY.lock() else {
        return;
    };
    match container {
        Some(c) => map.insert(service_id.to_string(), c.to_string()),
        None => map.remove(service_id),
    };
}

fn temporary_name(stack_name: &str) -> String {
    format!("{stack_name}-next")
}

fn stack_dir(state: &AppState, stack_name: &str) -> PathBuf {
    state.config.data_dir.join("stacks").join(stack_name)
}

/// The compose file of the temporary container, from the one about to be
/// deployed. `None` when the stack is not one plain container: with a volume,
/// two processes would write to the same data.
fn temporary_compose(yaml: &str, stack_name: &str) -> Option<String> {
    let services = super::parse_compose_services(yaml, &HashMap::new());
    let [service] = services.as_slice() else {
        return None;
    };
    let unsafe_twice = yaml.lines().map(str::trim).any(|l| {
        ["volumes:", "network_mode:", "devices:"]
            .iter()
            .any(|key| l.starts_with(key))
    });
    if service.container_name != stack_name || unsafe_twice {
        return None;
    }
    // No host ports: the running container holds them, and Traefik reaches
    // this one by its name.
    let mut out = String::new();
    for line in super::strip_compose_ports(yaml).lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("container_name:") {
            let indent = &line[..line.len() - trimmed.len()];
            let name = temporary_name(stack_name);
            out.push_str(&format!("{indent}container_name: {name}"));
        } else {
            out.push_str(&line.replace("pier.service.id", TEMPORARY_LABEL));
        }
        out.push('\n');
    }
    Some(out)
}

/// What a redeploy without downtime replaces.
struct Plan {
    /// The service's own containers.
    replicas: Vec<Replica>,
    port: u16,
    /// Compose file of the temporary container; `None` when the replicas
    /// stand in for each other.
    temporary: Option<String>,
}

/// `None` when the service has to be redeployed the ordinary way: it did not
/// opt in, is not answering now, or cannot run twice.
async fn plan(state: &AppState, service_id: &str, stack_name: &str, yaml: &str) -> Option<Plan> {
    let (scaled, catalog_id) = {
        let db = state.db.lock().ok()?;
        if !is_enabled(&db, service_id) {
            return None;
        }
        let scaled = super::catalog_scale::local_replicas(&db, service_id);
        if scaled.is_none() && crate::api::resources::service_on_remote_server(&db, service_id) {
            return None;
        }
        let catalog_id: Option<String> = db
            .query_row(
                "SELECT catalog_id FROM services WHERE id = ?1",
                [service_id],
                |row| row.get(0),
            )
            .ok()?;
        (scaled, catalog_id)
    };

    if let Some((catalog_id, slots)) = scaled {
        if !super::catalog_scale::lists_replicas(yaml, &catalog_id, &slots) {
            return None;
        }
        let port = slots.first()?.1.first()?.2;
        let replicas: Vec<Replica> = slots
            .iter()
            .map(|(idx, _)| Replica {
                service: super::catalog_scale::replica_service(&catalog_id, *idx),
                container: format!("{stack_name}-{idx}"),
            })
            .collect();
        let mut answering = false;
        for r in &replicas {
            answering |= super::compose_scale::container_listens(&r.container, port).await;
        }
        return answering.then_some(Plan {
            replicas,
            port,
            temporary: None,
        });
    }

    if catalog_id.as_deref() != Some("docker-image") {
        return None;
    }
    let temporary = temporary_compose(yaml, stack_name)?;
    let url = crate::api::domains::build_target_url(state, service_id, None).ok()?;
    let port = super::compose_scale::url_port(&url)?;
    // With nothing answering there is no traffic to keep up, and the ordinary
    // way brings a broken service back sooner.
    if !super::compose_scale::container_listens(stack_name, port).await {
        return None;
    }
    // Counts the volumes the image itself declares, which the compose file
    // does not show: the temporary container would start with them empty.
    if rolling::inspect(stack_name, "{{len .Mounts}}")
        .await
        .as_deref()
        != Some("0")
    {
        return None;
    }
    // The name belongs to another service.
    let next = temporary_name(stack_name);
    if rolling::inspect(&next, "{{.Id}}").await.is_some() && !is_temporary(&next).await {
        return None;
    }
    let service = super::parse_compose_services(yaml, &HashMap::new())
        .into_iter()
        .next()?
        .name;
    Some(Plan {
        replicas: vec![Replica {
            service,
            container: stack_name.to_string(),
        }],
        port,
        temporary: Some(temporary),
    })
}

/// Redeploy `yaml` without downtime. `None`, with nothing touched, when the
/// service is to be redeployed the ordinary way instead (see [`plan`]).
///
/// The image is pulled again even when its tag is on the host already: the tag
/// may point at a newer image by now. A pull that fails, or a new version that
/// does not answer, leaves the running containers and their route as they are.
pub(crate) async fn redeploy(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    auth: &ComposeAuth,
) -> Option<anyhow::Result<String>> {
    let lock = rollout_lock(service_id);
    let _rollout = lock.lock().await;
    let yaml = match crate::docker::with_kept_volumes(state, service_id, yaml) {
        Ok(yaml) => yaml,
        Err(e) => return Some(Err(e)),
    };
    let yaml = crate::docker::prepare_service_stack(state, service_id, stack_name, &yaml).await;
    let stack_dir = stack_dir(state, stack_name);
    let Some(plan) = plan(state, service_id, stack_name, &yaml).await else {
        if wants_latest_image(state, service_id) {
            pull_ahead(state, service_id, &stack_dir, &yaml, auth).await;
        }
        return None;
    };
    let mut log = String::new();
    let result = roll_out(
        state, service_id, stack_name, &stack_dir, &yaml, &plan, auth, &mut log,
    )
    .await;
    let _ = tokio::fs::remove_file(stack_dir.join(NEXT_FILE)).await;
    Some(match result {
        Ok(()) => Ok(log),
        Err(e) => Err(anyhow::anyhow!("{log}{e}")),
    })
}

/// Whether an ordinary redeploy of the service should still get the newest
/// image of its tag: a Docker Image service that opted in, but is down now or
/// has a volume.
fn wants_latest_image(state: &AppState, service_id: &str) -> bool {
    state.db.lock().is_ok_and(|db| {
        is_enabled(&db, service_id)
            && !crate::api::resources::service_on_remote_server(&db, service_id)
            && db
                .query_row(
                    "SELECT catalog_id FROM services WHERE id = ?1",
                    [service_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .is_ok_and(|id| id.as_deref() == Some("docker-image"))
    })
}

/// Pull before an ordinary redeploy, which itself only pulls an image the host
/// does not have. When it fails, that redeploy goes on with the image at hand.
async fn pull_ahead(
    state: &AppState,
    service_id: &str,
    stack_dir: &Path,
    yaml: &str,
    auth: &ComposeAuth,
) {
    let next_file = stack_dir.join(NEXT_FILE);
    let pulled = match tokio::fs::write(&next_file, yaml).await {
        Ok(()) => {
            crate::docker::compose::pull_images(&state.config, stack_dir, &next_file, auth).await
        }
        Err(e) => Err(e.into()),
    };
    if let Err(e) = pulled {
        tracing::warn!("Redeploy of {service_id}: pulling the newest image: {e}");
    }
    let _ = tokio::fs::remove_file(&next_file).await;
}

#[allow(clippy::too_many_arguments)]
async fn roll_out(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    stack_dir: &Path,
    yaml: &str,
    plan: &Plan,
    auth: &ComposeAuth,
    log: &mut String,
) -> Result<(), String> {
    let compose_file = stack_dir.join("docker-compose.yml");
    let next_file = stack_dir.join(NEXT_FILE);
    let previous_yaml = tokio::fs::read_to_string(&compose_file).await.ok();
    tokio::fs::write(&next_file, plan.temporary.as_deref().unwrap_or(yaml))
        .await
        .map_err(|e| format!("Write compose file: {e}"))?;

    let mut previous = rolling::keep_previous(&plan.replicas).await;
    if previous.is_none() {
        previous = rolling::pinned_previous(previous_yaml.as_deref());
    }
    match crate::docker::compose::pull_images(&state.config, stack_dir, &next_file, auth).await {
        Ok(out) => log.push_str(&out),
        Err(e) => {
            rolling::forget(previous.as_ref()).await;
            return Err(format!("{e}\nNothing was replaced."));
        }
    }

    let temporary = temporary_name(stack_name);
    if plan.temporary.is_some() {
        log.push_str(&format!("Starting {temporary} beside {stack_name}\n"));
        if let Err(e) = start_temporary(&temporary, &next_file, plan.port).await {
            remove_container(&temporary).await;
            rolling::forget(previous.as_ref()).await;
            return Err(format!(
                "{e}\nThe new version did not start; {stack_name} was left running as it was."
            ));
        }
        log.push_str(&format!("{temporary} answers, moving traffic to it\n"));
        set_temporary(service_id, Some(&temporary));
    }

    let target = Target {
        state,
        service_id,
        stack_dir,
        stack_name,
        port: plan.port,
        force_recreate: true,
    };
    let result = match tokio::fs::write(&compose_file, yaml).await {
        Ok(()) => {
            rolling::replace_one_by_one(
                &target,
                &plan.replicas,
                previous.as_ref(),
                previous_yaml.as_deref(),
                &mut |line| log.push_str(line),
            )
            .await
        }
        Err(e) => {
            rolling::forget(previous.as_ref()).await;
            Err(format!("Write compose file: {e}"))
        }
    };
    if plan.temporary.is_some() {
        log.push_str(&retire_temporary(state, service_id, stack_name, plan.port).await);
    }
    result
}

/// Start the temporary container from `file` and wait until it answers. It is
/// a compose project of its own, so the service's project never sees it.
async fn start_temporary(name: &str, file: &Path, port: u16) -> Result<(), String> {
    // One left behind by an interrupted redeploy.
    remove_container(name).await;
    let file = file.to_string_lossy();
    rolling::docker(&["compose", "-p", name, "-f", &file, "up", "-d"])
        .await
        .map_err(|e| format!("Starting {name} failed:\n{e}"))?;
    rolling::wait_ready(name, port).await
}

/// Give the route back to the service's own container and remove the temporary
/// one. While the former does not answer, the latter stays and keeps serving.
async fn retire_temporary(
    state: &AppState,
    service_id: &str,
    stack_name: &str,
    port: u16,
) -> String {
    let temporary = temporary_name(stack_name);
    if let Err(e) = rolling::wait_ready(stack_name, port).await {
        rolling::set_draining(service_id, stack_name, true);
        rolling::regenerate_route(state, service_id);
        return format!("{e}\n{temporary} keeps serving until a redeploy succeeds.\n");
    }
    rolling::set_draining(service_id, stack_name, false);
    set_temporary(service_id, None);
    rolling::regenerate_route(state, service_id);
    tokio::time::sleep(rolling::DRAIN).await;
    remove_container(&temporary).await;
    format!("Traffic is back on {stack_name}; {temporary} removed\n")
}

/// After an ordinary redeploy: retire a temporary container that an earlier
/// failed one left serving. Nothing to do for any other service.
pub(crate) async fn settle(state: &AppState, service_id: &str, stack_name: &str) {
    if temporary_upstream(service_id).is_none() {
        return;
    }
    let port = crate::api::domains::build_target_url(state, service_id, None)
        .ok()
        .and_then(|url| super::compose_scale::url_port(&url));
    if let Some(port) = port {
        let outcome = retire_temporary(state, service_id, stack_name, port).await;
        tracing::info!("Redeploy of {service_id}: {}", outcome.trim());
    }
}

/// The service is being stopped or deleted: drop its temporary container.
pub(crate) async fn discard(service_id: &str, stack_name: &str) {
    if temporary_upstream(service_id).is_none() {
        return;
    }
    set_temporary(service_id, None);
    rolling::set_draining(service_id, stack_name, false);
    remove_container(&temporary_name(stack_name)).await;
}

/// Whether the container `name` was started by [`start_temporary`]. A service
/// may well be called `web-next` itself.
async fn is_temporary(name: &str) -> bool {
    let format = format!("{{{{index .Config.Labels \"{TEMPORARY_LABEL}\"}}}}");
    rolling::inspect(name, &format)
        .await
        .is_some_and(|label| !label.is_empty())
}

/// Stop the temporary container `name` (letting it finish its requests) and
/// remove it. Any other container is left alone.
async fn remove_container(name: &str) {
    if is_temporary(name).await {
        let _ = rolling::docker(&["stop", name]).await;
        let _ = rolling::docker(&["rm", "-f", name]).await;
    }
}

/// On boot: finish redeploys a stopped Pier left half way. The route may point
/// at the temporary container alone, so the service's own one has to answer
/// before the temporary one goes.
pub(crate) async fn recover(state: &AppState) {
    let filter = format!("label={TEMPORARY_LABEL}");
    let format = format!("{{{{.Names}}}} {{{{.Label \"{TEMPORARY_LABEL}\"}}}}");
    let Ok(out) = tokio::process::Command::new("docker")
        .args(["ps", "-a", "--filter", &filter, "--format", &format])
        .output()
        .await
    else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((name, service_id)) = line.trim().split_once(' ') else {
            continue;
        };
        let Some(stack_name) = name.strip_suffix("-next") else {
            continue;
        };
        tracing::info!("Finishing the interrupted redeploy of {stack_name}");
        set_temporary(service_id, Some(name));
        if !rolling::is_running(stack_name).await {
            let dir = stack_dir(state, stack_name);
            if let Err(e) = rolling::up_rest(&dir, stack_name).await {
                tracing::warn!("Starting {stack_name} again: {e}");
            }
        }
        settle(state, service_id, stack_name).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "services:
  docker-image:
    image: ghcr.io/org/app:latest
    container_name: pier-web
    ports:
      - \"0.0.0.0:9000:3000\"
    environment:
      TOKEN: \"x\"
    labels:
      pier.service.id: \"svc\"
      pier.catalog.id: \"docker-image\"
    networks:
      - pier-net
networks:
  pier-net:
    external: true
";

    #[test]
    fn temporary_compose_changes_name_label_and_ports_only() {
        let got = temporary_compose(PLAIN, "pier-web").unwrap();
        let want = PLAIN
            .replace("container_name: pier-web", "container_name: pier-web-next")
            .replace("    ports:\n      - \"0.0.0.0:9000:3000\"\n", "")
            .replace("pier.service.id", "pier.temporary.for");
        assert_eq!(got, want);
    }

    #[test]
    fn temporary_compose_refuses_what_cannot_run_twice() {
        let with_volume = PLAIN.replace(
            "    environment:",
            "    volumes:\n      - data:/data\n    environment:",
        );
        assert!(temporary_compose(&with_volume, "pier-web").is_none());
        // Another container name: Traefik and Pier would look for the wrong one.
        assert!(temporary_compose(PLAIN, "pier-api").is_none());
        let two = PLAIN.replace(
            "networks:\n  pier-net:",
            "  db:\n    image: x\nnetworks:\n  n:",
        );
        assert!(temporary_compose(&two, "pier-web").is_none());
    }

    #[test]
    fn opt_in_is_off_until_set() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        assert!(!is_enabled(&db, "svc"));
        set_enabled(&db, "svc", true).unwrap();
        assert!(is_enabled(&db, "svc"));
        assert!(!is_enabled(&db, "other"));
        set_enabled(&db, "svc", false).unwrap();
        assert!(!is_enabled(&db, "svc"));
    }

    #[test]
    fn temporary_takes_the_route_while_its_service_drains() {
        let id = "start-first-test-service";
        assert_eq!(temporary_upstream(id), None);
        set_temporary(id, Some("pier-web-next"));
        let urls = vec![
            "http://pier-web:3000".to_string(),
            format!("http://{}:3000", temporary_upstream(id).unwrap()),
        ];
        rolling::set_draining(id, "pier-web", true);
        assert_eq!(
            rolling::without_draining(id, urls, |u| u.as_str()),
            ["http://pier-web-next:3000"]
        );
        rolling::set_draining(id, "pier-web", false);
        set_temporary(id, None);
        assert_eq!(temporary_upstream(id), None);
    }
}
