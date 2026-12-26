//! Put idle services to sleep (opt-in, per service).
//!
//! An idle service has its route pointed at Pier and its container stopped.
//! The next request reaches Pier, which starts the container and gives the
//! route back (see [`super::wake`]).
//!
//! `services.status` stays `running` meanwhile: the service is up as far as its
//! owner is concerned. Being asleep is a `settings` row, so it survives a
//! restart of Pier, and the panel shows it through `live_problem`.
//!
//! Idle is measured by the bytes the container sends. Any answered request
//! sends more than [`NOISE`]; received bytes would count the chatter of the
//! Docker network. A service that calls out on its own therefore stays awake,
//! and work that uses no network at all goes unnoticed.
//!
//! With the fast wake of a service on, its container is frozen where it would
//! be stopped. It keeps its memory, uses no CPU and runs again in milliseconds,
//! and the request that wakes it is held and passed on (see [`super::wake`]).
//!
//! A service on another server is measured, stopped and woken by the agent there
//! (see [`super::far`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::gate::{self, NOISE, ROUTE_SETTLES};
use super::{events::Note, far, guard, settings, wake, ServiceRow};
use crate::config::{PierConfig, TlsMode};
use crate::docker::containers::{self, ContainerInfo};
use crate::error::AppResult;
use crate::proxy::config::DomainTarget;
use crate::state::{AppState, SharedState};

/// Idle times that can be chosen, in minutes.
pub const MINUTES: [u32; 6] = [15, 30, 60, 240, 720, 1440];
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// A service somebody just worked on is left alone this long.
const GRACE: i64 = 300;
/// Waits, in seconds, between the tries Pier makes on its own to wake a service
/// that does not start. As many tries as waits; after them it is left for a
/// visit or its owner.
const WAKE_WAITS: [i64; 5] = [60, 300, 900, 1800, 3600];

const MINUTES_PREFIX: &str = "auto_sleep.minutes.";
const ASLEEP_PREFIX: &str = "auto_sleep.asleep.";
const FAST_PREFIX: &str = "auto_sleep.fast.";

pub(crate) fn minutes_key(service_id: &str) -> String {
    format!("{MINUTES_PREFIX}{service_id}")
}

pub(crate) fn asleep_key(service_id: &str) -> String {
    format!("{ASLEEP_PREFIX}{service_id}")
}

pub(crate) fn fast_key(service_id: &str) -> String {
    format!("{FAST_PREFIX}{service_id}")
}

/// A sleeping service.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Asleep {
    pub since: String,
    pub container: String,
    pub port: u16,
    /// Proves that a request to wake it came through its own route.
    pub token: String,
    /// A failure to wake it was already reported.
    #[serde(default)]
    pub alerted: bool,
    /// Tries Pier made on its own to wake it.
    #[serde(default)]
    pub tries: u32,
    /// Earliest time of the next of those.
    #[serde(default)]
    pub next_try: i64,
    /// The container is frozen, not stopped.
    #[serde(default)]
    pub paused: bool,
    /// Pier can pass the request that wakes it on to the container.
    #[serde(default)]
    pub forward: bool,
}

/// Minutes of idleness after which the service sleeps; 0 is never.
pub(crate) fn minutes(db: &Connection, service_id: &str) -> u32 {
    settings::get(db, &minutes_key(service_id))
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

pub(crate) fn set_minutes(db: &Connection, service_id: &str, minutes: u32) -> rusqlite::Result<()> {
    let key = minutes_key(service_id);
    if minutes == 0 {
        settings::remove(db, &key)
    } else {
        settings::put(db, &key, &minutes.to_string())
    }
}

/// Whether the service is frozen where it would be stopped.
pub(crate) fn fast(db: &Connection, service_id: &str) -> bool {
    settings::get(db, &fast_key(service_id)).is_some()
}

pub(crate) fn set_fast(db: &Connection, service_id: &str, fast: bool) -> rusqlite::Result<()> {
    let key = fast_key(service_id);
    if fast {
        settings::put(db, &key, "1")
    } else {
        settings::remove(db, &key)
    }
}

pub(crate) fn asleep(db: &Connection, service_id: &str) -> Option<Asleep> {
    settings::get_json(db, &asleep_key(service_id))
}

fn ids_with(db: &Connection, prefix: &str) -> Vec<String> {
    let Ok(mut stmt) = db.prepare("SELECT key FROM settings WHERE substr(key, 1, ?2) = ?1") else {
        return Vec::new();
    };
    let keys = stmt.query_map(rusqlite::params![prefix, prefix.len() as i64], |r| {
        r.get::<_, String>(0)
    });
    keys.map(|rows| {
        rows.filter_map(Result::ok)
            .map(|k| k[prefix.len()..].to_string())
            .collect()
    })
    .unwrap_or_default()
}

pub(crate) fn asleep_ids(db: &Connection) -> HashSet<String> {
    ids_with(db, ASLEEP_PREFIX).into_iter().collect()
}

/// Everything that decides whether a service may sleep.
#[derive(Default, Clone, Debug)]
pub struct SleepFacts {
    /// On another server that has no agent of this panel.
    pub remote: bool,
    /// The agent there does not know how.
    pub agent_old: bool,
    pub database: bool,
    pub cluster: bool,
    pub scaled: bool,
    pub compose_services: usize,
    pub active_domains: i64,
    pub public_port: bool,
    pub needed_by_others: bool,
    pub scheduled: bool,
    pub migrating: bool,
}

/// Why a service cannot sleep, `None` when it can.
pub fn blocked(f: &SleepFacts) -> Option<&'static str> {
    [
        (f.remote, "remote"),
        (f.agent_old, "agent_old"),
        (f.database, "database"),
        (f.cluster, "cluster"),
        (f.scaled, "scaled"),
        (f.compose_services > 1, "multi_container"),
        // Only a request through Traefik can wake it.
        (f.active_domains == 0, "no_domain"),
        (f.public_port, "public_port"),
        (f.needed_by_others, "dependency"),
        (f.scheduled, "scheduled"),
        (f.migrating, "migrating"),
    ]
    .into_iter()
    .find_map(|(is, reason)| is.then_some(reason))
}

pub(crate) fn facts(db: &Connection, service_id: &str) -> rusqlite::Result<SleepFacts> {
    let Some(row) = super::services(db, Some(service_id))?.pop() else {
        return Err(rusqlite::Error::QueryReturnedNoRows);
    };
    let (cluster, compose): (bool, Option<String>) = db.query_row(
        "SELECT COALESCE(cluster_mode, '') <> '', compose_content FROM services WHERE id = ?1",
        [service_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let count = |sql: &str| db.query_row(sql, [service_id], |r| r.get::<_, i64>(0));
    // Every service has one row in `service_replicas`, scaled or not.
    let replicas = count("SELECT COUNT(*) FROM service_replicas WHERE service_id = ?1")?;
    let compose_services = compose
        .map(|yaml| crate::deploy::parse_compose_services(&yaml, &HashMap::new()).len())
        .unwrap_or(0);
    Ok(SleepFacts {
        remote: row.remote && !far::has_agent(db, &row.server_id),
        agent_old: row.remote && far::is_too_old(&row.server_id),
        database: row.database,
        cluster,
        scaled: replicas > 1
            || crate::deploy::build::scaled_replica_slots(db, service_id).is_some(),
        compose_services,
        active_domains: count(
            "SELECT COUNT(*) FROM domains WHERE service_id = ?1 AND is_active = 1",
        )?,
        public_port: count(
            "SELECT COUNT(*) FROM port_allocations WHERE service_id = ?1 AND is_public = 1",
        )? > 0,
        needed_by_others: count(
            "SELECT COUNT(*) FROM service_dependencies WHERE depends_on_service_id = ?1",
        )? > 0,
        scheduled: used_by_schedule(db, &row)?,
        migrating: row.migrating,
    })
}

/// Whether a scheduled task needs the service's container. The schedule names
/// only the task template, so it is the command and its variables that are read.
fn used_by_schedule(db: &Connection, service: &ServiceRow) -> rusqlite::Result<bool> {
    let stack = format!("pier-{}", service.name.to_lowercase().replace(' ', "-"));
    let stored = service.container_id.as_deref().filter(|s| s.len() >= 3);
    let mut stmt = db.prepare(
        "SELECT t.command || ' ' || t.default_env_json
         FROM schedules s JOIN task_templates t ON instr(s.action_config, t.id) > 0
         WHERE s.enabled = 1 AND s.action_type = 'task'",
    )?;
    let tasks = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for task in tasks {
        let task = task?;
        if mentions(&task, &stack) || stored.is_some_and(|name| mentions(&task, name)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `text` names the container `name`, and not a longer one that only
/// begins or ends with it.
fn mentions(text: &str, name: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.match_indices(name).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + name.len()..]);
        !before.ends_with(part) && !after.starts_with(part)
    })
}

/// What was last seen of a service's traffic.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Activity {
    pub tx: u64,
    pub idle_since: i64,
}

/// Take in a new reading of the bytes sent so far.
pub fn observe(prev: Option<Activity>, tx: u64, now: i64) -> Activity {
    match prev {
        // A lower count means the container was restarted.
        Some(p) if tx >= p.tx && tx - p.tx <= NOISE => Activity {
            tx,
            idle_since: p.idle_since,
        },
        _ => Activity {
            tx,
            idle_since: now,
        },
    }
}

pub fn idle_enough(a: &Activity, minutes: u32, now: i64) -> bool {
    minutes > 0 && now - a.idle_since >= i64::from(minutes) * 60
}

/// Pier as Traefik reaches it.
pub(crate) fn pier_upstream(cfg: &PierConfig) -> String {
    upstream(&cfg.tls_mode, cfg.port)
}

fn upstream(tls: &TlsMode, port: u16) -> String {
    let scheme = match tls {
        TlsMode::SelfSigned => "https",
        TlsMode::Off => "http",
    };
    format!("{scheme}://host.docker.internal:{port}")
}

/// The domains of a service, all leading to who answers for it while it sleeps.
pub(super) fn asleep_targets(
    targets: &[DomainTarget],
    forward: bool,
    upstream: &str,
) -> Vec<DomainTarget> {
    let asleep = targets.iter().map(|t| DomainTarget {
        domain: t.domain.clone(),
        use_tls: t.use_tls,
        compose_service: None,
        target_url: upstream.to_string(),
        // The waiting page reloads the address it was asked for; a request
        // passed on has to reach the container as its own route sends it.
        strip_prefix: forward && t.strip_prefix,
        extra_upstreams: Vec::new(),
        sticky_cookie: None,
    });
    asleep.collect()
}

/// Write the route of a sleeping service: its domains lead to Pier. Returns
/// `false`, writing nothing, for a service that is awake or whose route is on
/// another server.
pub(crate) fn write_route(state: &AppState, service_id: &str) -> AppResult<bool> {
    let row = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        asleep(&db, service_id)
    };
    let Some(row) = row.filter(|_| !far::is_there(state, service_id)) else {
        return Ok(false);
    };
    let targets = crate::api::domains::build_domain_targets(state, service_id)?;
    let targets = asleep_targets(&targets, row.forward, &pier_upstream(&state.config));
    crate::proxy::config::write_sleeping_config(
        &state.config.data_dir,
        service_id,
        &targets,
        gate::HEADER,
        &format!("{service_id}.{}", row.token),
    )
    .map_err(|e| anyhow::anyhow!("Write Traefik config: {e}"))?;
    Ok(true)
}

/// Let the container of a service that sleeps frozen run again, for whoever
/// is about to work on it. The record is settled by them or by the next check.
/// An agent does this by itself.
pub(crate) async fn thaw(state: &AppState, service_id: &str) {
    let entry = state.db.lock().ok().and_then(|db| asleep(&db, service_id));
    let Some(entry) = entry.filter(|e| e.paused && !far::is_there(state, service_id)) else {
        return;
    };
    let thawed = containers::unpause_container(&state.docker, &entry.container).await;
    if thawed.is_ok() {
        tracing::info!(
            "{} was frozen by auto-sleep and runs again",
            entry.container
        );
    }
}

/// Whether Pier can pass requests on by itself: every domain leads to the same
/// plain-HTTP address.
pub(crate) fn forwardable(urls: &[&str]) -> bool {
    let Some(first) = urls.first() else {
        return false;
    };
    first.starts_with("http://") && urls.iter().all(|u| u == first)
}

/// Forget that the service sleeps and give it its route back. Does nothing for
/// one that is awake. On another server the agent restored it already. Takes the
/// DB lock.
pub(crate) fn mark_awake(state: &AppState, service_id: &str) {
    let was_asleep = state.db.lock().is_ok_and(|db| {
        let was = asleep(&db, service_id).is_some();
        let _ = settings::remove(&db, &asleep_key(service_id));
        was
    });
    if !was_asleep || far::is_there(state, service_id) {
        return;
    }
    gate::note_woken(service_id);
    if let Err(e) = crate::api::domains::regenerate_for_service(state, service_id) {
        tracing::error!("Route of {service_id} not restored after waking it: {e}");
    }
}

/// Services already reported as not put to sleep, to say it once.
static REFUSED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) fn start(state: SharedState) {
    crate::supervise::spawn("healing_sleep", move || {
        let state = state.clone();
        async move {
            // The panel's port or TLS mode may have changed since.
            let sleeping = state.db.lock().map(|db| asleep_ids(&db));
            for id in sleeping.unwrap_or_default() {
                if let Err(e) = write_route(&state, &id) {
                    tracing::warn!("Route of sleeping service {id}: {e}");
                }
            }
            let mut seen: HashMap<String, Activity> = HashMap::new();
            loop {
                tokio::time::sleep(CHECK_INTERVAL).await;
                if let Err(e) = tick(&state, &mut seen).await {
                    tracing::warn!("Auto-sleep: {e}");
                }
            }
        }
    });
}

async fn tick(state: &SharedState, seen: &mut HashMap<String, Activity>) -> anyhow::Result<()> {
    let (opted_in, sleeping, places, servers) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        // The server of each service that is not on this one.
        let places: HashMap<String, String> = super::services(&db, None)?
            .into_iter()
            .filter(|s| s.remote)
            .map(|s| (s.id, s.server_id))
            .collect();
        (
            ids_with(&db, MINUTES_PREFIX),
            asleep_ids(&db),
            places,
            far::servers(&db)?,
        )
    };
    seen.retain(|id, _| opted_in.contains(id));
    // Every server with services: one may hold a service Pier lost sight of.
    let asked: BTreeSet<String> = servers
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| places.values().any(|server| server == id))
        .collect();
    let looks = far::looks(state, asked).await;
    let here = |id: &String| !places.contains_key(id);
    let list = if opted_in.iter().any(here) || sleeping.iter().any(here) {
        // Nothing can be told about the services here without it.
        containers::list_containers(&state.docker, true)
            .await
            .inspect_err(|e| tracing::warn!("Auto-sleep: {e}"))
            .ok()
    } else {
        None
    };
    // The containers where the service is, if they are known.
    let around = |id: &String| match places.get(id) {
        Some(server) => looks.get(server).map(|look| look.containers.as_slice()),
        None => list.as_deref(),
    };

    for id in &sleeping {
        seen.remove(id);
        let checked = match places.get(id).map(|server| looks.get(server)) {
            Some(Some(look)) => far::reconcile(state, id, look).await,
            // It sleeps or it does not: the agent keeps it either way.
            Some(None) => Ok(()),
            None => match &list {
                Some(list) => check_sleeping(state, id, list),
                None => Ok(()),
            },
        };
        if let Err(e) = checked {
            tracing::warn!("Sleeping service {id}: {e}");
        }
    }
    for (server, look) in &looks {
        far::wake_strays(state, server, look).await;
    }
    let mut idle = Vec::new();
    for id in opted_in.iter().filter(|id| !sleeping.contains(*id)) {
        let Some(list) = around(id) else {
            // How long it is idle cannot be told across the gap.
            seen.remove(id);
            continue;
        };
        match check_awake(state, id, list, seen).await {
            Ok(found) => idle.extend(found),
            Err(e) => tracing::warn!("Auto-sleep of {id}: {e}"),
        }
    }
    // Together: each one waits a few seconds for Traefik.
    futures_util::future::join_all(idle.iter().map(|i| async {
        if let Err(e) = put_to_sleep(state, &i.row, &i.container, i.tx, false).await {
            tracing::warn!("Auto-sleep of {}: {e}", i.row.name);
        }
    }))
    .await;
    Ok(())
}

/// Status, idle time and obstacle of a service, read together. `None` when
/// it was deleted; an error says nothing about it.
#[allow(clippy::type_complexity)]
pub(super) fn read(
    state: &SharedState,
    id: &str,
) -> anyhow::Result<Option<(ServiceRow, u32, Option<&'static str>)>> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let Some(row) = super::services(&db, Some(id))?.pop() else {
        return Ok(None);
    };
    let facts = facts(&db, id)?;
    Ok(Some((row, minutes(&db, id), blocked(&facts))))
}

/// What to do about a service recorded as sleeping.
#[derive(PartialEq, Eq, Debug)]
pub(super) enum Upkeep {
    Keep,
    Wake,
    /// It is up, or stopped on purpose: only the record is out of date.
    Settle,
}

pub(super) fn upkeep(status: &str, started: bool, may_sleep: bool) -> Upkeep {
    match status {
        "deploying" => Upkeep::Keep,
        // After a failed deploy the container of before is still there, and
        // stopped. Dropping the record would leave the site down, with nothing
        // to start it again on a visit.
        "running" | "failed" if !started => {
            if may_sleep {
                Upkeep::Keep
            } else {
                Upkeep::Wake
            }
        }
        _ => Upkeep::Settle,
    }
}

/// Keep the record in line with what happened to the service by other ways.
fn check_sleeping(state: &SharedState, id: &str, list: &[ContainerInfo]) -> anyhow::Result<()> {
    let Some((row, minutes, blocked)) = read(state, id)? else {
        if let Ok(db) = state.db.lock() {
            settings::remove(&db, &asleep_key(id))?;
        }
        return Ok(());
    };
    // Whoever is working on it settles the record.
    let Some(_guard) = guard::try_lock(id) else {
        return Ok(());
    };
    let started = super::containers_of(list, &row)
        .iter()
        .any(|c| c.state == "running");
    match upkeep(&row.status, started, minutes > 0 && blocked.is_none()) {
        Upkeep::Keep => {}
        Upkeep::Wake => {
            if is_try_due(state, id)? {
                wake::begin(state, id);
            }
        }
        Upkeep::Settle => mark_awake(state, id),
    }
    Ok(())
}

/// [`take_try`] at this moment.
pub(super) fn is_try_due(state: &SharedState, service_id: &str) -> anyhow::Result<bool> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    take_try(&db, service_id, chrono::Utc::now().timestamp())
}

/// Count one more try to wake a sleeping service on Pier's own account. `false`
/// when the next one is not due yet or there were enough.
fn take_try(db: &Connection, service_id: &str, now: i64) -> anyhow::Result<bool> {
    let Some(mut entry) = asleep(db, service_id) else {
        return Ok(false);
    };
    let Some(wait) = WAKE_WAITS.get(entry.tries as usize) else {
        return Ok(false);
    };
    if now < entry.next_try {
        return Ok(false);
    }
    entry.tries += 1;
    entry.next_try = now + wait;
    settings::put_json(db, &asleep_key(service_id), &entry)?;
    Ok(true)
}

/// An idle service that can be put to sleep now.
struct Idle {
    row: ServiceRow,
    container: ContainerInfo,
    tx: u64,
}

async fn check_awake(
    state: &SharedState,
    id: &str,
    list: &[ContainerInfo],
    seen: &mut HashMap<String, Activity>,
) -> anyhow::Result<Option<Idle>> {
    let last = seen.remove(id);
    let Some((row, minutes, blocked)) = read(state, id)? else {
        return Ok(None);
    };
    let own = super::containers_of(list, &row);
    let [container] = own.as_slice() else {
        return Ok(None);
    };
    let rollout = crate::deploy::start_first::temporary_upstream(id).is_some();
    if row.status != "running" || blocked.is_some() || rollout || container.state != "running" {
        return Ok(None);
    }
    let Some(tx) = traffic(state, &row, &container.id).await else {
        return Ok(None);
    };
    let now = chrono::Utc::now().timestamp();
    let activity = observe(last, tx, now);
    if row.age < GRACE || !idle_enough(&activity, minutes, now) {
        seen.insert(id.to_string(), activity);
        return Ok(None);
    }
    let container = (*container).clone();
    Ok(Some(Idle { row, container, tx }))
}

/// Bytes the container of a service sent so far, wherever it is.
async fn traffic(state: &SharedState, row: &ServiceRow, container: &str) -> Option<u64> {
    if row.remote {
        far::bytes_sent(state, &row.server_id, container).await
    } else {
        bytes_sent(state, container).await
    }
}

async fn bytes_sent(state: &SharedState, container: &str) -> Option<u64> {
    containers::container_stats(&state.docker, container)
        .await
        .ok()?
        .get("network_tx")?
        .as_u64()
}

/// Ask for Pier from inside Traefik. A firewall in between would leave a
/// sleeping service unreachable for good.
async fn traefik_reaches_pier(state: &SharedState) -> bool {
    let url = format!("{}/health", pier_upstream(&state.config));
    crate::docker::docker_cmd(state)
        .args([
            "exec",
            crate::proxy::TRAEFIK_CONTAINER,
            "wget",
            "-q",
            "-T",
            "3",
            "--no-check-certificate",
            "-O",
            "/dev/null",
            &url,
        ])
        .output()
        .await
        .is_ok_and(|out| out.status.success())
}

/// Leave a word on why an idle service stays awake.
pub(super) fn refuse(state: &SharedState, row: &ServiceRow, note: &str) {
    let first = REFUSED.lock().is_ok_and(|mut s| s.insert(row.id.clone()));
    if first {
        let who = Some((row.id.as_str(), row.name.as_str()));
        super::record(state, "sleep", who, false, Note::new(note, &[]));
    }
}

/// Text for a service that cannot be put to sleep at this moment.
pub(super) const BUSY: &str = "errors.healing.sleep_busy";

/// Put a service to sleep now, idle or not, at its owner's request. `Some` is
/// the catalog key of the reason it stays awake.
pub(crate) async fn force(state: &SharedState, id: &str) -> anyhow::Result<Option<String>> {
    let busy = || Ok(Some(BUSY.to_string()));
    let Some((row, _, _)) = read(state, id)? else {
        return busy();
    };
    let list = if row.remote {
        far::look(state, &row.server_id).await?.containers
    } else {
        containers::list_containers(&state.docker, true).await?
    };
    let own = super::containers_of(&list, &row);
    let [container] = own.as_slice() else {
        return busy();
    };
    let rollout = crate::deploy::start_first::temporary_upstream(id).is_some();
    if rollout || container.state != "running" {
        return busy();
    }
    let Some(tx) = traffic(state, &row, &container.id).await else {
        return busy();
    };
    put_to_sleep(state, &row, container, tx, true).await
}

/// The record of a service that goes to sleep. `None` when its route leads to no
/// port to wait for.
pub(super) fn new_entry(container: &str, targets: &[DomainTarget], paused: bool) -> Option<Asleep> {
    let urls: Vec<&str> = targets.iter().map(|t| t.target_url.as_str()).collect();
    let port = crate::deploy::compose_scale::url_port(urls.first()?)?;
    let token: [u8; 32] = rand::random();
    Some(Asleep {
        since: chrono::Utc::now().to_rfc3339(),
        container: container.to_string(),
        port,
        token: hex::encode(token),
        alerted: false,
        tries: 0,
        next_try: 0,
        paused,
        forward: paused && forwardable(&urls),
    })
}

pub(super) fn note_asleep(state: &SharedState, row: &ServiceRow, paused: bool) {
    tracing::info!("{} is idle and was put to sleep", row.name);
    let who = Some((row.id.as_str(), row.name.as_str()));
    let note = if paused { "sleep_paused" } else { "sleep_done" };
    super::record(state, "sleep", who, true, Note::new(note, &[]));
}

/// Put a service to sleep. `Some` is the catalog key of the reason it stays
/// awake. `forced` is its owner asking: traffic of the last moment, which may
/// be their own page, does not call it off.
async fn put_to_sleep(
    state: &SharedState,
    row: &ServiceRow,
    container: &ContainerInfo,
    tx: u64,
    forced: bool,
) -> anyhow::Result<Option<String>> {
    let id = row.id.as_str();
    let busy = || Ok(Some(BUSY.to_string()));
    let Some(_guard) = guard::try_lock(id) else {
        return busy();
    };
    match read(state, id)? {
        Some((fresh, minutes, blocked))
            if fresh.status == "running" && fresh.updated_at == row.updated_at =>
        {
            // Pier would wake it at its next check.
            if minutes == 0 {
                return Ok(Some("errors.healing.sleep_off".to_string()));
            }
            if let Some(reason) = blocked {
                let key = format!("resources_detail.auto_sleep_blocked_{reason}");
                return Ok(Some(key));
            }
        }
        _ => return busy(),
    }
    if row.remote {
        return far::put_to_sleep(state, row, container, (!forced).then_some(tx)).await;
    }
    let info = containers::inspect_container(&state.docker, &container.id).await?;
    if gate::reachable_directly(info, &[]) {
        refuse(state, row, "sleep_refused_port");
        return Ok(Some("healing_events.sleep_refused_port".to_string()));
    }
    let targets = crate::api::domains::build_domain_targets(state, id)?;
    let paused = state.db.lock().is_ok_and(|db| fast(&db, id));
    let Some(entry) = new_entry(&container.name, &targets, paused) else {
        return busy();
    };
    if !traefik_reaches_pier(state).await {
        refuse(state, row, "sleep_refused_traefik");
        return Ok(Some("healing_events.sleep_refused_traefik".to_string()));
    }

    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        settings::put_json(&db, &asleep_key(id), &entry)?;
    }
    if let Err(e) = crate::api::domains::regenerate_for_service(state, id) {
        mark_awake(state, id);
        return Err(anyhow::anyhow!("route: {e}"));
    }
    tokio::time::sleep(ROUTE_SETTLES).await;

    // Somebody came by at the last moment.
    let sent = bytes_sent(state, &container.id).await;
    let used = !forced && sent.is_none_or(|now| now.abs_diff(tx) > NOISE);
    // A deploy does not wait for the guard.
    let changed = super::service(state, id)
        .is_none_or(|s| s.status != "running" || s.updated_at != row.updated_at);
    if used || changed || gate::pending(id) {
        wake::keep_route(state, id, &entry).await;
        mark_awake(state, id);
        return busy();
    }
    let stopped = if paused {
        containers::pause_container(&state.docker, &container.id).await
    } else {
        containers::stop_container(&state.docker, &container.id).await
    };
    if let Err(e) = stopped {
        mark_awake(state, id);
        return Err(e);
    }
    note_asleep(state, row, paused);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::healing::tests::{add_service, db};

    fn may_sleep() -> SleepFacts {
        SleepFacts {
            compose_services: 1,
            active_domains: 1,
            ..Default::default()
        }
    }

    #[test]
    fn every_obstacle_is_named() {
        assert_eq!(blocked(&may_sleep()), None);
        type Change = fn(&mut SleepFacts);
        let cases: [(Change, &str); 11] = [
            (|f| f.remote = true, "remote"),
            (|f| f.agent_old = true, "agent_old"),
            (|f| f.database = true, "database"),
            (|f| f.cluster = true, "cluster"),
            (|f| f.scaled = true, "scaled"),
            (|f| f.compose_services = 2, "multi_container"),
            (|f| f.active_domains = 0, "no_domain"),
            (|f| f.public_port = true, "public_port"),
            (|f| f.needed_by_others = true, "dependency"),
            (|f| f.scheduled = true, "scheduled"),
            (|f| f.migrating = true, "migrating"),
        ];
        for (change, reason) in cases {
            let mut f = may_sleep();
            change(&mut f);
            assert_eq!(blocked(&f), Some(reason));
            // The panel explains it with this text.
            let key = format!("resources_detail.auto_sleep_blocked_{reason}");
            for locale in ["en", "pt-BR"] {
                assert_ne!(crate::i18n::tr(locale, &key, &[]), key);
            }
        }
    }

    #[test]
    fn facts_come_from_the_database() {
        let db = db();
        add_service(&db, "web", "running");
        add_service(&db, "api", "running");
        let reason = |id: &str| blocked(&facts(&db, id).unwrap());
        assert_eq!(reason("web"), Some("no_domain"));
        db.execute(
            "INSERT INTO domains (id, domain, service_id, is_active) VALUES ('d', 'a.example', 'web', 1)",
            [],
        )
        .unwrap();
        assert_eq!(reason("web"), None);

        // One replica row is what every service has.
        let replica = |idx: i64| {
            db.execute(
                "INSERT INTO service_replicas (id, service_id, replica_idx, host_port)
                 VALUES (?1, 'web', ?2, ?3)",
                rusqlite::params![format!("r{idx}"), idx, 10_000 + idx],
            )
            .unwrap();
        };
        db.execute("DELETE FROM service_replicas", []).unwrap();
        replica(1);
        assert_eq!(reason("web"), None);
        replica(2);
        assert_eq!(reason("web"), Some("scaled"));
        db.execute("DELETE FROM service_replicas", []).unwrap();

        db.execute(
            "INSERT INTO service_dependencies (id, service_id, depends_on_service_id)
             VALUES ('x', 'api', 'web')",
            [],
        )
        .unwrap();
        assert_eq!(reason("web"), Some("dependency"));
        db.execute("DELETE FROM service_dependencies", []).unwrap();

        // A scheduled task names its template, not the service.
        db.execute(
            "INSERT INTO task_templates (id, name, command, created_by)
             VALUES ('t', 't', 'docker exec pier-web-api true', 'u')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO schedules (id, name, cron_expression, action_type, action_config)
             VALUES ('s', 's', '* * * * *', 'task', '{\"template_id\":\"t\",\"server_id\":\"local\"}')",
            [],
        )
        .unwrap();
        assert_eq!(reason("web"), None, "another container");
        let command = |command: &str| {
            db.execute("UPDATE task_templates SET command = ?1", [command])
                .unwrap();
        };
        command("docker exec pier-web ./cron.sh");
        assert_eq!(reason("web"), Some("scheduled"));
        // The name its compose file gave the container.
        db.execute(
            "UPDATE services SET container_id = 'shop' WHERE id = 'web'",
            [],
        )
        .unwrap();
        command("docker restart \"shop\"");
        assert_eq!(reason("web"), Some("scheduled"));
        db.execute("UPDATE schedules SET enabled = 0", []).unwrap();
        assert_eq!(reason("web"), None);
        assert!(facts(&db, "nobody").is_err());
    }

    #[test]
    fn a_service_that_does_not_start_is_tried_a_few_times() {
        let db = db();
        let entry = Asleep {
            since: String::new(),
            container: "pier-web".into(),
            port: 3000,
            token: String::new(),
            alerted: true,
            tries: 0,
            next_try: 0,
            paused: false,
            forward: false,
        };
        settings::put_json(&db, &asleep_key("web"), &entry).unwrap();
        let mut now = 1_000;
        for wait in WAKE_WAITS {
            assert!(take_try(&db, "web", now).unwrap());
            assert!(!take_try(&db, "web", now + wait - 1).unwrap());
            now += wait;
        }
        assert!(!take_try(&db, "web", now + 1_000_000).unwrap());
        assert!(!take_try(&db, "awake", now).unwrap());
    }

    #[test]
    fn a_failed_deploy_does_not_strand_a_sleeping_service() {
        assert_eq!(upkeep("failed", false, true), Upkeep::Keep);
        assert_eq!(upkeep("failed", false, false), Upkeep::Wake);
        assert_eq!(upkeep("failed", true, true), Upkeep::Settle);
    }

    #[test]
    fn a_sleeping_service_is_kept_woken_or_settled() {
        assert_eq!(upkeep("running", false, true), Upkeep::Keep);
        assert_eq!(upkeep("running", false, false), Upkeep::Wake);
        assert_eq!(upkeep("running", true, true), Upkeep::Settle);
        assert_eq!(upkeep("deploying", true, false), Upkeep::Keep);
        // Stopped by its owner: a visit must not start it.
        assert_eq!(upkeep("stopped", false, true), Upkeep::Settle);
    }

    #[test]
    fn only_traffic_restarts_the_idle_time() {
        let first = observe(None, 5_000, 100);
        assert_eq!(first.idle_since, 100, "no earlier reading to compare");
        let noise = observe(Some(first), 5_000 + NOISE, 160);
        assert_eq!(noise.idle_since, 100);
        let traffic = observe(Some(noise), noise.tx + NOISE + 1, 220);
        assert_eq!(traffic.idle_since, 220);
        let restarted = observe(Some(traffic), 10, 280);
        assert_eq!(restarted.idle_since, 280);
    }

    #[test]
    fn sleeps_after_the_chosen_time_and_never_when_off() {
        let a = Activity {
            tx: 0,
            idle_since: 0,
        };
        assert!(!idle_enough(&a, 15, 15 * 60 - 1));
        assert!(idle_enough(&a, 15, 15 * 60));
        assert!(!idle_enough(&a, 0, i64::MAX));
    }

    #[test]
    fn the_idle_time_is_stored_and_removed() {
        let db = db();
        assert_eq!(minutes(&db, "web"), 0);
        set_minutes(&db, "web", 30).unwrap();
        assert_eq!(minutes(&db, "web"), 30);
        assert_eq!(ids_with(&db, MINUTES_PREFIX), ["web"]);
        set_minutes(&db, "web", 0).unwrap();
        assert!(ids_with(&db, MINUTES_PREFIX).is_empty());
    }

    #[test]
    fn the_fast_wake_is_stored_and_removed() {
        let db = db();
        assert!(!fast(&db, "web"));
        set_fast(&db, "web", true).unwrap();
        assert!(fast(&db, "web") && !fast(&db, "api"));
        set_fast(&db, "web", false).unwrap();
        assert!(!fast(&db, "web"));
    }

    #[test]
    fn a_record_written_before_the_fast_wake_is_still_read() {
        let old = r#"{"since":"","container":"pier-web","port":3000,"token":"t"}"#;
        let entry: Asleep = serde_json::from_str(old).unwrap();
        assert!(!entry.paused && !entry.forward);
    }

    #[test]
    fn requests_are_passed_on_only_to_one_plain_address() {
        assert!(forwardable(&["http://pier-web:3000"]));
        assert!(forwardable(&[
            "http://pier-web:3000",
            "http://pier-web:3000"
        ]));
        assert!(!forwardable(&[]));
        assert!(!forwardable(&["https://pier-web:8443"]));
        assert!(!forwardable(&[
            "http://pier-web:3000",
            "http://pier-web:9000"
        ]));
    }

    #[test]
    fn traefik_reaches_the_panel_in_either_tls_mode() {
        assert_eq!(
            upstream(&TlsMode::SelfSigned, 8443),
            "https://host.docker.internal:8443"
        );
        assert_eq!(
            upstream(&TlsMode::Off, 8080),
            "http://host.docker.internal:8080"
        );
    }
}
