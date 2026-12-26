//! Auto-healing of the services on other servers, through their agents.
//!
//! The rules are those of this server; only the eyes and hands are the agent's.
//! One look at a server brings all that is decided on. A server whose agent does
//! not answer, is too old for this or is being updated is left alone: nothing is
//! known about its services, least of all that they crashed or are idle.
//!
//! A service that sleeps there is held and woken by its agent, whether or not it
//! can reach Pier. Pier keeps a row for it like for one of its own and brings it
//! in line with what the agent says ([`reconcile`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::Deserialize;

use super::gate::{self, Phase, Texts};
use super::sleep::{self, Asleep, Upkeep};
use super::{events::Note, guard, settings, wake, ServiceRow};
use crate::api::servers::{get_server_info, AgentConn};
use crate::deploy::remote;
use crate::docker::containers::ContainerInfo;
use crate::error::{AppError, AppResult};
use crate::state::{AppState, SharedState};

/// A server that does not answer must not hold up the others for long.
const LOOK: Duration = Duration::from_secs(20);
/// The route settles and the container gets its time to stop.
const SLEEP: Duration = Duration::from_secs(60);
/// A little longer than the agent itself waits for the service.
const WAKE: Duration = Duration::from_secs(120);
/// Restarting a few containers, each with its time to stop.
const RESTART: Duration = Duration::from_secs(180);

// ---------------------------------------------------------------------------
// What is on a server
// ---------------------------------------------------------------------------

/// What the agent adds about a container that is not plainly running.
#[derive(Deserialize, Clone, Debug)]
pub(super) struct Detail {
    #[serde(default)]
    pub policy: String,
    #[serde(default)]
    pub exit_code: i64,
    #[serde(default)]
    pub oom_killed: bool,
    #[serde(default)]
    pub error: String,
}

#[derive(Deserialize)]
struct Seen {
    id: String,
    name: String,
    #[serde(default)]
    image: String,
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    labels: HashMap<String, String>,
    /// The agent could not look closer.
    #[serde(default)]
    unknown: bool,
    #[serde(flatten)]
    detail: Detail,
}

#[derive(Deserialize, Clone, Debug)]
struct SleepsThere {
    service_id: String,
    token: String,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
struct Woken {
    token: String,
    /// `None` when nothing answers on its port.
    seconds: Option<String>,
    port: u16,
}

#[derive(Deserialize)]
struct Answer {
    containers: Vec<Seen>,
    sleeping: Vec<SleepsThere>,
    #[serde(default)]
    woken: HashMap<String, Woken>,
    disk: Option<f64>,
}

/// One server as its agent sees it.
pub(crate) struct Look {
    /// When it was asked: what changed later is not in it.
    at: DateTime<Utc>,
    pub containers: Vec<ContainerInfo>,
    details: HashMap<String, Detail>,
    sleeping: Vec<SleepsThere>,
    woken: HashMap<String, Woken>,
    pub disk: Option<f64>,
}

impl Look {
    fn read(at: DateTime<Utc>, answer: serde_json::Value) -> anyhow::Result<Self> {
        let answer: Answer = serde_json::from_value(answer)?;
        let mut look = Self {
            at,
            containers: Vec::new(),
            details: HashMap::new(),
            sleeping: answer.sleeping,
            woken: answer.woken,
            disk: answer.disk,
        };
        for c in answer.containers {
            if !c.unknown {
                look.details.insert(c.id.clone(), c.detail);
            }
            look.containers.push(ContainerInfo {
                id: c.id,
                name: c.name,
                image: c.image,
                status: c.status,
                state: c.state,
                ports: Vec::new(),
                created: 0,
                labels: c.labels,
            });
        }
        Ok(look)
    }

    /// `None` when nothing more is known about the container.
    pub(super) fn detail(&self, container: &str) -> Option<&Detail> {
        self.details.get(container)
    }

    /// Its agent holds the service: it is down because it sleeps.
    pub(super) fn is_asleep(&self, service_id: &str) -> bool {
        self.sleeping.iter().any(|s| s.service_id == service_id)
    }

    fn holds(&self, service_id: &str, token: &str) -> Option<&SleepsThere> {
        self.sleeping
            .iter()
            .find(|s| s.service_id == service_id && s.token == token)
    }
}

/// Servers whose agent said it does not know auto-healing, for the pages: they
/// do not wait for an answer of theirs.
static TOO_OLD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn note_age(server_id: &str, too_old: bool) {
    let mut old = TOO_OLD.lock().unwrap_or_else(|e| e.into_inner());
    if too_old {
        old.insert(server_id.to_string());
    } else {
        old.remove(server_id);
    }
}

pub(super) fn is_too_old(server_id: &str) -> bool {
    let old = TOO_OLD.lock().unwrap_or_else(|e| e.into_inner());
    old.contains(server_id)
}

/// Whether the server has an agent and still belongs to this panel.
pub(super) fn has_agent(db: &Connection, server_id: &str) -> bool {
    servers(db).is_ok_and(|list| list.iter().any(|(id, _)| id == server_id))
}

/// Id and name of the servers with an agent that connected.
pub(crate) fn servers(db: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = db.prepare(
        "SELECT id, name FROM servers
         WHERE kind = 'agent' AND is_local = 0 AND detached_at IS NULL
           AND COALESCE(agent_token, '') <> ''
         ORDER BY name",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// Whether the service is on another server.
pub(super) fn is_there(state: &AppState, service_id: &str) -> bool {
    state.db.lock().is_ok_and(|db| {
        super::services(&db, Some(service_id))
            .ok()
            .and_then(|mut rows| rows.pop())
            .is_some_and(|row| row.remote)
    })
}

/// A connected server, to do something on as a whole.
pub(crate) struct Server {
    pub id: String,
    pub name: String,
    pub conn: AgentConn,
}

impl Server {
    pub(crate) fn get(state: &SharedState, id: &str) -> AppResult<Self> {
        let known = {
            let db = state
                .db
                .lock()
                .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
            servers(&db)?.into_iter().find(|(known, _)| known == id)
        };
        // Says what is wrong with the others.
        let conn = get_server_info(state, id)?;
        let Some((id, name)) = known else {
            return Err(AppError::BadRequest(crate::i18n::te(
                "errors.healing.not_an_agent",
            )));
        };
        Ok(Self { id, name, conn })
    }
}

fn conn(state: &SharedState, server_id: &str) -> anyhow::Result<AgentConn> {
    get_server_info(state, server_id).map_err(|e| anyhow::anyhow!("{e}"))
}

/// Ask a server's agent how things are. The error says what to do about one
/// that is too old.
pub(crate) async fn look(state: &SharedState, server_id: &str) -> anyhow::Result<Look> {
    let conn = conn(state, server_id)?;
    let at = Utc::now();
    let Some(answer) = remote::healing_look(&conn, LOOK).await? else {
        note_age(server_id, true);
        return Err(remote::too_old(&conn));
    };
    note_age(server_id, false);
    Look::read(at, answer)
}

/// The servers among `ids` that answer, all asked at once.
pub(super) async fn looks(state: &SharedState, ids: BTreeSet<String>) -> HashMap<String, Look> {
    let asked = ids.into_iter().map(|id| async move {
        if crate::api::agent_update::is_running(&id) {
            return None;
        }
        match look(state, &id).await {
            Ok(look) => Some((id, look)),
            Err(e) => {
                tracing::debug!("Auto-healing of server {id}: {e}");
                None
            }
        }
    });
    let answers = futures_util::future::join_all(asked).await;
    answers.into_iter().flatten().collect()
}

/// Refuse what the agent of the service's server cannot do, with the reason: too
/// old, or not answering. Nothing to refuse for a service of this server.
pub(crate) async fn require(state: &SharedState, service_id: &str) -> AppResult<()> {
    let Some(row) = super::service(state, service_id).filter(|row| row.remote) else {
        return Ok(());
    };
    let is_agent = state
        .db
        .lock()
        .is_ok_and(|db| has_agent(&db, &row.server_id));
    if !is_agent {
        return Ok(());
    }
    look(state, &row.server_id)
        .await
        .map(|_| ())
        .map_err(|e| AppError::OperationFailed(e.to_string()))
}

// ---------------------------------------------------------------------------
// Acting on a server
// ---------------------------------------------------------------------------

/// Servers something is being done on by auto-healing, and how many things.
static ACTING: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Keeps the agent of a server from being updated meanwhile. Only for as long
/// as the work lasts: a service that sleeps keeps nobody waiting.
pub(crate) struct Acting(String);

/// `None` while the agent is being updated: it is about to restart.
pub(crate) fn act_on(server_id: &str) -> Option<Acting> {
    let mut map = ACTING.lock().unwrap_or_else(|e| e.into_inner());
    *map.entry(server_id.to_string()).or_default() += 1;
    drop(map);
    // Noted first: an update asks for it after it began.
    let acting = Acting(server_id.to_string());
    (!crate::api::agent_update::is_running(server_id)).then_some(acting)
}

impl Drop for Acting {
    fn drop(&mut self) {
        let mut map = ACTING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                map.remove(&self.0);
            }
        }
    }
}

pub(crate) fn is_acting(server_id: &str) -> bool {
    let map = ACTING.lock().unwrap_or_else(|e| e.into_inner());
    map.contains_key(server_id)
}

/// Restart containers of a service on its server.
pub(super) async fn restart(
    state: &SharedState,
    server_id: &str,
    service_name: &str,
    containers: &[String],
) -> anyhow::Result<()> {
    let body = serde_json::json!({
        "stack_name": super::stack_of(service_name),
        "containers": containers,
    });
    let conn = conn(state, server_id)?;
    remote::healing(&conn, "healing/restart", body, RESTART).await?;
    Ok(())
}

pub(super) async fn bytes_sent(
    state: &SharedState,
    server_id: &str,
    container: &str,
) -> Option<u64> {
    let conn = conn(state, server_id).ok()?;
    remote::healing_traffic(&conn, container).await.ok()?
}

// ---------------------------------------------------------------------------
// Sleeping
// ---------------------------------------------------------------------------

/// The waiting page in every language: the agent has no catalog of its own.
fn texts() -> BTreeMap<String, Texts> {
    rust_i18n::available_locales!()
        .iter()
        .map(|locale| {
            let locale = locale.to_string();
            let texts = wake::texts(&locale);
            (locale, texts)
        })
        .collect()
}

/// Host ports of a remote service that are open to other machines only so that
/// Pier's servers can reach it. They do not keep it awake: a public port of the
/// owner's does, and is refused before.
fn known_ports(db: &Connection, service_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT host_port FROM port_allocations
         WHERE service_id = ?1 AND COALESCE(is_public, 0) = 0",
    )?;
    let rows = stmt.query_map([service_id], |r| r.get::<_, i64>(0))?;
    rows.map(|port| port.map(|p| p.to_string())).collect()
}

/// Put a service to sleep on its server. The caller has its turn and checked
/// that it may. `Some` is the catalog key of the reason it stays awake.
pub(super) async fn put_to_sleep(
    state: &SharedState,
    row: &ServiceRow,
    container: &ContainerInfo,
    sent: Option<u64>,
) -> anyhow::Result<Option<String>> {
    let id = row.id.as_str();
    let busy = || Ok(Some(sleep::BUSY.to_string()));
    let Some(_acting) = act_on(&row.server_id) else {
        return busy();
    };
    let conn = conn(state, &row.server_id)?;
    let targets = crate::api::domains::build_domain_targets(state, id)?;
    let paused = state.db.lock().is_ok_and(|db| sleep::fast(&db, id));
    let Some(mut entry) = sleep::new_entry(&container.name, &targets, paused) else {
        return busy();
    };
    let known = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        // Before the agent is asked: its answer may get lost.
        settings::put_json(&db, &sleep::asleep_key(id), &entry)?;
        known_ports(&db, id)?
    };
    let (awake, asleep) = route_files(id, &entry, &targets);
    let body = serde_json::json!({
        "service_id": id,
        "stack_name": super::stack_of(&row.name),
        "container": entry.container,
        "port": entry.port,
        "token": entry.token,
        "paused": entry.paused,
        "forward": entry.forward,
        "awake": awake,
        "asleep": asleep,
        "sent": sent,
        "known_ports": known,
        "texts": texts(),
    });
    // On an error it is not known how it ended: the next check asks.
    let answer = remote::healing(&conn, "healing/sleep", body, SLEEP).await?;
    if answer["asleep"].as_bool() == Some(true) {
        // From now: a look taken while the agent was at it does not show it yet.
        entry.since = Utc::now().to_rfc3339();
        if let Ok(db) = state.db.lock() {
            let _ = settings::put_json(&db, &sleep::asleep_key(id), &entry);
        }
        sleep::note_asleep(state, row, paused);
        return Ok(None);
    }
    forget(state, id);
    let note = match answer["reason"].as_str() {
        Some("port") => "sleep_refused_port",
        Some("traefik") => "sleep_refused_agent",
        _ => return busy(),
    };
    sleep::refuse(state, row, note);
    Ok(Some(format!("healing_events.{note}")))
}

/// The route file of a service while it is up and while it sleeps. Empty when
/// it has no domains.
fn route_files(
    service_id: &str,
    entry: &Asleep,
    targets: &[crate::proxy::config::DomainTarget],
) -> (String, String) {
    if targets.is_empty() {
        return (String::new(), String::new());
    }
    let asleep = sleep::asleep_targets(targets, entry.forward, gate::AGENT);
    let secret = format!("{service_id}.{}", entry.token);
    (
        crate::proxy::config::generate_dynamic_config_multi_target(service_id, targets),
        crate::proxy::config::sleeping_config(service_id, &asleep, gate::HEADER, &secret),
    )
}

/// What to tell the agent when the domains of a service there change while it
/// sleeps. `None` for one that is awake.
pub(crate) fn new_routes(
    state: &AppState,
    service_id: &str,
    targets: &[crate::proxy::config::DomainTarget],
) -> Option<serde_json::Value> {
    let entry = {
        let db = state.db.lock().ok()?;
        sleep::asleep(&db, service_id)?
    };
    let (awake, asleep) = route_files(service_id, &entry, targets);
    Some(serde_json::json!({
        "service_id": service_id,
        "awake": awake,
        "asleep": asleep,
        "token": entry.token,
    }))
}

fn forget(state: &AppState, service_id: &str) {
    if let Ok(db) = state.db.lock() {
        let _ = settings::remove(&db, &sleep::asleep_key(service_id));
    }
}

/// The service is awake: tell how that went, drop its row and give it a fresh
/// route, as its domains may have changed since the agent got the one it kept.
async fn woke(state: &SharedState, row: &ServiceRow, entry: &Asleep, look: &Look) {
    let id = row.id.as_str();
    let woken = look.woken.get(id).filter(|w| w.token == entry.token);
    forget(state, id);
    if let Some(woken) = woken {
        let note = match &woken.seconds {
            Some(seconds) => Note::new("wake_done", &[("seconds", seconds)]),
            None => Note::new("wake_silent", &[("port", &woken.port.to_string())]),
        };
        let who = Some((id, row.name.as_str()));
        super::record(state, "wake", who, woken.seconds.is_some(), note);
    }
    if let Err(e) = crate::api::domains::regenerate_for_service_routed(state, id).await {
        tracing::warn!("Route of {id} after waking it: {e}");
    }
    // Nobody holds it, and it is down: the agent lost its record.
    let own = super::containers_of(&look.containers, row);
    let down = own
        .iter()
        .all(|c| matches!(c.state.as_str(), "exited" | "paused"));
    if woken.is_none() && down && !own.is_empty() {
        let ids: Vec<String> = own.iter().map(|c| c.id.clone()).collect();
        if let Err(e) = restart(state, &row.server_id, &row.name, &ids).await {
            tracing::warn!("{} sleeps with nobody to wake it: {e}", row.name);
        }
    }
}

/// Bring the row of a service that sleeps there in line with its server.
pub(super) async fn reconcile(state: &SharedState, id: &str, look: &Look) -> anyhow::Result<()> {
    let Some((row, minutes, blocked)) = sleep::read(state, id)? else {
        forget(state, id);
        return Ok(());
    };
    // Whoever is working on it settles the record.
    let Some(_guard) = guard::try_lock(id) else {
        return Ok(());
    };
    let entry = state.db.lock().ok().and_then(|db| sleep::asleep(&db, id));
    let Some(entry) = entry else { return Ok(()) };
    let since = DateTime::parse_from_rfc3339(&entry.since);
    // Put to sleep after the look was taken.
    if row.status == "deploying" || since.is_ok_and(|since| since >= look.at) {
        return Ok(());
    }
    let Some(held) = look.holds(id, &entry.token) else {
        if matches!(row.status.as_str(), "running" | "failed") {
            woke(state, &row, &entry, look).await;
        } else {
            forget(state, id);
        }
        return Ok(());
    };
    if let Some(error) = &held.error {
        wake::tell_failure(state, &row, entry, error).await;
    }
    match sleep::upkeep(&row.status, false, minutes > 0 && blocked.is_none()) {
        Upkeep::Keep => {}
        Upkeep::Wake => {
            if sleep::is_try_due(state, id)? {
                wake::begin(state, id);
            }
        }
        Upkeep::Settle => forget(state, id),
    }
    Ok(())
}

/// Wake what an agent holds and this panel knows nothing of, such as after its
/// database was restored from a backup.
pub(super) async fn wake_strays(state: &SharedState, server_id: &str, look: &Look) {
    for held in &look.sleeping {
        let id = held.service_id.as_str();
        let Some(row) = super::service(state, id) else {
            continue;
        };
        let known = state
            .db
            .lock()
            .map_or(true, |db| sleep::asleep(&db, id).is_some());
        let ours = row.server_id == server_id
            && !row.migrating
            && matches!(row.status.as_str(), "running" | "failed");
        if known || !ours {
            continue;
        }
        let Some(_guard) = guard::try_lock(id) else {
            continue;
        };
        tracing::info!("{} sleeps there without Pier knowing of it", row.name);
        if let Err(e) = ask_to_wake(state, &row).await {
            tracing::warn!("Waking {}: {e}", row.name);
        }
    }
}

async fn ask_to_wake(state: &SharedState, row: &ServiceRow) -> anyhow::Result<serde_json::Value> {
    let Some(_acting) = act_on(&row.server_id) else {
        anyhow::bail!("the agent is being updated");
    };
    let conn = conn(state, &row.server_id)?;
    let body = serde_json::json!({ "service_id": row.id });
    remote::healing(&conn, "healing/wake", body, WAKE).await
}

/// Wake a service on its server without a visit. The caller has its turn.
pub(super) async fn wake(state: &SharedState, row: &ServiceRow, entry: Asleep) -> Phase {
    let failed = || Phase::Failed(Instant::now());
    let answer = match ask_to_wake(state, row).await {
        Ok(answer) => answer,
        // Says nothing about the service: no alert.
        Err(e) => {
            tracing::warn!("Waking {}: {e}", row.name);
            return failed();
        }
    };
    match answer["state"].as_str() {
        Some("awake") => {
            // Without it the next check settles the row.
            if let Ok(look) = look(state, &row.server_id).await {
                woke(state, row, &entry, &look).await;
            }
            Phase::Woken(Instant::now())
        }
        Some("failed") => {
            let error = answer["error"].as_str().unwrap_or("?");
            wake::tell_failure(state, row, entry, error).await;
            failed()
        }
        // It takes long; the agent goes on.
        _ => failed(),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::healing::tests::{add_service, db};
    use crate::healing::wake::layer_tests::state;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn add_server(db: &Connection, id: &str, kind: &str) {
        db.execute(
            "INSERT INTO servers (id, name, kind, host, port, agent_token, is_local)
             VALUES (?1, ?1, ?2, '127.0.0.1', 1, 't', 0)",
            [id, kind],
        )
        .unwrap();
    }

    fn answer() -> serde_json::Value {
        serde_json::json!({
            "containers": [
                {"id": "a", "name": "pier-web", "image": "nginx", "state": "running",
                 "status": "Up 2 minutes", "labels": {"pier.service.id": "web"}},
                {"id": "b", "name": "pier-api", "image": "api", "state": "exited",
                 "status": "Exited (1)", "labels": {}, "policy": "no", "exit_code": 1,
                 "oom_killed": false, "error": ""},
                {"id": "c", "name": "x", "state": "exited", "unknown": true},
            ],
            "sleeping": [{"service_id": "web", "token": TOKEN, "error": null}],
            "woken": {"api": {"token": TOKEN, "seconds": "0.4", "port": 80}},
            "disk": 71.5,
        })
    }

    pub(in crate::healing) fn look() -> Look {
        Look::read(Utc::now(), answer()).unwrap()
    }

    #[test]
    fn a_look_is_read_as_the_agent_sends_it() {
        let look = look();
        assert_eq!(look.containers.len(), 3);
        assert_eq!(look.containers[0].labels["pier.service.id"], "web");
        assert_eq!(look.detail("b").unwrap().exit_code, 1);
        assert!(look.detail("c").is_none(), "nothing is known about it");
        assert!(look.holds("web", TOKEN).is_some());
        assert!(look.holds("web", "another").is_none());
        assert_eq!(look.woken["api"].seconds.as_deref(), Some("0.4"));
        assert_eq!(look.disk, Some(71.5));
        assert!(Look::read(Utc::now(), serde_json::json!({})).is_err());
    }

    #[test]
    fn only_connected_agents_are_looked_at() {
        let db = db();
        add_server(&db, "far", "agent");
        add_server(&db, "peer", "peer");
        add_server(&db, "gone", "agent");
        db.execute(
            "UPDATE servers SET detached_at = datetime('now') WHERE id = 'gone'",
            [],
        )
        .unwrap();
        add_server(&db, "new", "agent");
        db.execute("UPDATE servers SET agent_token = '' WHERE id = 'new'", [])
            .unwrap();
        assert_eq!(
            servers(&db).unwrap(),
            [("far".to_string(), "far".to_string())]
        );
        assert!(has_agent(&db, "far") && !has_agent(&db, "peer"));
    }

    #[test]
    fn a_server_is_busy_only_while_something_is_done_there() {
        assert!(!is_acting("acting-test"));
        let one = act_on("acting-test").unwrap();
        let two = act_on("acting-test").unwrap();
        drop(one);
        assert!(is_acting("acting-test"));
        drop(two);
        assert!(!is_acting("acting-test"));
    }

    /// A service `web` on the server `far`, whose agent is out of reach, with a
    /// row that says it sleeps since `ago` seconds.
    fn asleep_there(state: &SharedState, ago: i64) {
        let db = state.db.lock().unwrap();
        add_server(&db, "far", "agent");
        add_service(&db, "web", "running");
        db.execute("UPDATE services SET server_id = 'far'", [])
            .unwrap();
        let entry = Asleep {
            since: (Utc::now() - chrono::Duration::seconds(ago)).to_rfc3339(),
            container: "pier-web".into(),
            port: 80,
            token: TOKEN.into(),
            alerted: false,
            tries: 0,
            next_try: 0,
            paused: false,
            forward: false,
        };
        settings::put_json(&db, &sleep::asleep_key("web"), &entry).unwrap();
        sleep::set_minutes(&db, "web", 15).unwrap();
        db.execute(
            "INSERT INTO domains (id, domain, service_id, is_active)
             VALUES ('d', 'a.example', 'web', 1)",
            [],
        )
        .unwrap();
    }

    fn still_asleep(state: &SharedState) -> bool {
        sleep::asleep(&state.db.lock().unwrap(), "web").is_some()
    }

    #[tokio::test]
    async fn a_row_follows_what_its_server_says() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        asleep_there(&state, 60);
        let held = look();
        reconcile(&state, "web", &held).await.unwrap();
        assert!(still_asleep(&state), "the agent holds it");

        let mut woken = answer();
        woken["sleeping"] = serde_json::json!([]);
        woken["woken"] = serde_json::json!({"web": {"token": TOKEN, "seconds": "0.4", "port": 80}});
        let mut look = Look::read(Utc::now(), woken).unwrap();
        // Asked before the service went to sleep: says nothing about it.
        look.at = Utc::now() - chrono::Duration::seconds(120);
        reconcile(&state, "web", &look).await.unwrap();
        assert!(still_asleep(&state));

        look.at = Utc::now();
        reconcile(&state, "web", &look).await.unwrap();
        assert!(!still_asleep(&state));
        let events = crate::healing::events::list(&state.db.lock().unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].kind.as_str(), events[0].ok), ("wake", true));
    }

    #[tokio::test]
    async fn an_agent_out_of_reach_is_no_failure_of_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        asleep_there(&state, 60);
        assert!(looks(&state, ["far".to_string()].into()).await.is_empty());
        let row = crate::healing::service(&state, "web").unwrap();
        let entry = sleep::asleep(&state.db.lock().unwrap(), "web").unwrap();
        assert!(matches!(wake(&state, &row, entry).await, Phase::Failed(_)));
        assert!(still_asleep(&state));
        assert!(crate::healing::events::list(&state.db.lock().unwrap()).is_empty());
    }

    #[tokio::test]
    async fn the_routes_of_a_sleeping_service_lead_to_its_agent() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        asleep_there(&state, 60);
        let targets = [crate::proxy::config::DomainTarget {
            domain: "a.example".into(),
            use_tls: true,
            compose_service: None,
            target_url: "http://pier-web:80".into(),
            strip_prefix: false,
            extra_upstreams: Vec::new(),
            sticky_cookie: None,
        }];
        let routes = new_routes(&state, "web", &targets).unwrap();
        let (awake, asleep) = (
            routes["awake"].as_str().unwrap(),
            routes["asleep"].as_str().unwrap(),
        );
        assert!(awake.contains("http://pier-web:80") && !awake.contains(TOKEN));
        assert!(asleep.contains(gate::AGENT) && asleep.contains(TOKEN));
        assert!(asleep.contains("insecureSkipVerify"), "{asleep}");
        assert_eq!(new_routes(&state, "web", &[]).unwrap()["awake"], "");
        forget(&state, "web");
        assert!(new_routes(&state, "web", &targets).is_none());
    }

    #[test]
    fn the_waiting_page_goes_along_in_every_language() {
        let texts = texts();
        assert!(texts.len() >= 8);
        assert_ne!(texts["en"].starting, texts["pt-BR"].starting);
        assert!(texts.values().all(|t| !t.failed.starts_with("wake_page")));
    }
}
