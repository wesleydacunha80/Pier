//! Auto-healing on this server, for the panel that manages it: what it needs to
//! see, and the services that sleep here.
//!
//! The panel decides when a service sleeps. From then on it is this agent that
//! holds it: the service's route, in the Traefik of this server, leads here, and
//! the request that comes by it is what starts the container again. The panel
//! may be down, or unreachable from here, all the while; it asks later what
//! happened (`look`).
//!
//! What sleeps is kept in a file, so a restart of the agent or of the server
//! loses nothing.

use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use bollard::query_parameters as params;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::gate::{self, Phase, StartError, Texts};
use crate::{require_auth, stack, SharedState};

const TRAEFIK: &str = "pier-traefik";
const NETWORK: &str = "pier-net";
/// Between two looks at the services that sleep here.
const CHECK: Duration = Duration::from_secs(60);
/// The same while Docker or Traefik is still coming up.
const CHECK_SOON: Duration = Duration::from_secs(5);
/// How long the panel is kept waiting for a service it asked to wake.
const WAKE_WAIT: Duration = Duration::from_secs(100);
/// A handover that has not ended this agent by then has failed.
const HANDOVER: Duration = Duration::from_secs(1800);

/// A service that sleeps.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Asleep {
    stack_name: String,
    container: String,
    port: u16,
    token: String,
    paused: bool,
    forward: bool,
    /// Its route file while it is up, and while it sleeps. The second leads to
    /// [`gate::AGENT`], which is filled in when it is written.
    awake: String,
    asleep: String,
    /// Why it could not be woken, at the last try.
    #[serde(default)]
    error: Option<String>,
}

/// How a sleep ended, for the panel to tell.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Woken {
    token: String,
    /// How long it took. `None` when nothing answers on its port.
    seconds: Option<String>,
    port: u16,
}

#[derive(Serialize, Deserialize, Default)]
struct Store {
    /// By service id.
    #[serde(default)]
    sleeping: BTreeMap<String, Asleep>,
    #[serde(default)]
    woken: BTreeMap<String, Woken>,
    /// The waiting page, by language.
    #[serde(default)]
    texts: BTreeMap<String, Texts>,
    /// Since when this server is being handed over: nothing may go to sleep.
    #[serde(skip)]
    handed_over: Option<Instant>,
}

pub struct Healing {
    file: PathBuf,
    routes: PathBuf,
    /// Where this agent listens.
    port: u16,
    store: Mutex<Store>,
}

impl Healing {
    pub fn load(data_dir: &str, port: u16) -> Self {
        let file = FsPath::new(data_dir).join("healing.json");
        let store = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                tracing::error!("{} cannot be read: {e}", file.display());
                Store::default()
            }),
            Err(_) => Store::default(),
        };
        Self {
            file,
            routes: FsPath::new(data_dir).join("traefik").join("dynamic"),
            port,
            store: Mutex::new(store),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, id: &str) -> Option<Asleep> {
        self.lock().sleeping.get(id).cloned()
    }

    /// The record of the sleep `token`, if the service is still in it.
    fn still(&self, id: &str, token: &str) -> Option<Asleep> {
        self.get(id).filter(|entry| entry.token == token)
    }

    fn all(&self) -> Vec<(String, Asleep)> {
        let store = self.lock();
        let all = store.sleeping.iter();
        all.map(|(id, entry)| (id.clone(), entry.clone())).collect()
    }

    /// Change what is kept. The second value says whether the disk has it too.
    fn change<T>(&self, change: impl FnOnce(&mut Store) -> T) -> (T, std::io::Result<()>) {
        let mut store = self.lock();
        let result = change(&mut store);
        let saved = serde_json::to_vec(&*store)
            .map_err(std::io::Error::other)
            .and_then(|text| write_whole(&self.file, &text));
        if let Err(e) = &saved {
            tracing::error!("{} was not saved: {e}", self.file.display());
        }
        (result, saved)
    }

    fn write_route(&self, id: &str, text: &str) -> std::io::Result<()> {
        let path = self.routes.join(format!("{id}.yml"));
        // A service without domains has no route.
        if text.is_empty() {
            return match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            };
        }
        if std::fs::read(&path).is_ok_and(|now| now == text.as_bytes()) {
            return Ok(());
        }
        std::fs::create_dir_all(&self.routes)?;
        write_whole(&path, text.as_bytes())
    }

    /// The end of a sleep: its record goes and the service gets its route back.
    /// `woken` says how it went when it was woken.
    fn end(&self, id: &str, woken: Option<Woken>) {
        let ((), _) = self.change(|store| {
            let Some(entry) = store.sleeping.remove(id) else {
                return;
            };
            store.woken.remove(id);
            if let Some(woken) = woken {
                store.woken.insert(id.to_string(), woken);
            }
            gate::note_woken(id);
            // Still under the lock: a change of its domains at this moment
            // must not write over it what it was while it slept.
            if let Err(e) = self.write_route(id, &entry.awake) {
                tracing::error!("Route of {id} not restored after waking it: {e}");
            }
        });
    }
}

/// Write a file in one step, readable by its owner only. Traefik watches the
/// folder of the routes and would read a half-written one; it does not load the
/// name used meanwhile.
fn write_whole(path: &FsPath, contents: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&tmp)?;
    std::io::Write::write_all(&mut file, contents)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn failure(status: StatusCode, error: impl std::fmt::Display) -> Response {
    let body = Json(serde_json::json!({ "error": error.to_string() }));
    (status, body).into_response()
}

// ---------------------------------------------------------------------------
// GET /api/v1/agent/healing: everything the panel decides on
// ---------------------------------------------------------------------------

pub async fn look(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    require_auth!(headers, state);
    // First: a service that wakes while Docker is asked shows as asleep with
    // its container up, never as awake with its container down.
    let (sleeping, woken) = {
        let store = state.healing.lock();
        let sleeping: Vec<_> = store
            .sleeping
            .iter()
            .map(|(id, entry)| {
                serde_json::json!({
                    "service_id": id,
                    "token": entry.token,
                    "error": entry.error,
                })
            })
            .collect();
        (sleeping, store.woken.clone())
    };
    let options = params::ListContainersOptions {
        all: true,
        ..Default::default()
    };
    let list = match state.docker.list_containers(Some(options)).await {
        Ok(list) => list,
        Err(e) => return failure(StatusCode::INTERNAL_SERVER_ERROR, format!("docker: {e}")),
    };
    let mut containers = Vec::new();
    for c in list {
        let labels = c.labels.clone().unwrap_or_default();
        let mut shown = crate::listed(c);
        shown["labels"] = serde_json::json!(labels);
        let plain = shown["state"] == "running"
            && !shown["status"]
                .as_str()
                .is_some_and(|s| s.contains("(unhealthy)"));
        if !plain {
            let id = shown["id"].as_str().unwrap_or_default().to_string();
            // Gone since the list was made, or Docker is in trouble: nothing can
            // be told about it, so it is not mentioned as crashed either.
            let Ok(info) = state.docker.inspect_container(&id, None).await else {
                shown["unknown"] = true.into();
                containers.push(shown);
                continue;
            };
            let policy = info.host_config.and_then(|h| h.restart_policy);
            let policy = policy.and_then(|p| p.name).map(|n| n.to_string());
            let run = info.state.unwrap_or_default();
            shown["policy"] = policy.unwrap_or_default().into();
            shown["exit_code"] = run.exit_code.unwrap_or(0).into();
            shown["oom_killed"] = run.oom_killed.unwrap_or(false).into();
            shown["error"] = run.error.unwrap_or_default().into();
        }
        containers.push(shown);
    }
    let data_dir = PathBuf::from(&state.data_dir);
    let disk = tokio::task::spawn_blocking(move || crate::usage::used_percent(&data_dir)).await;
    Json(serde_json::json!({
        "containers": containers,
        "sleeping": sleeping,
        "woken": woken,
        "disk": disk.ok().flatten(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// GET /api/v1/agent/healing/images: what the panel needs to tell which images
// nothing uses any more. As Docker lists them.
// ---------------------------------------------------------------------------

pub async fn images(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    require_auth!(headers, state);
    let images = state.docker.list_images(Some(params::ListImagesOptions {
        all: false,
        shared_size: true,
        ..Default::default()
    }));
    let containers = state
        .docker
        .list_containers(Some(params::ListContainersOptions {
            all: true,
            ..Default::default()
        }));
    match tokio::try_join!(images, containers) {
        Ok((images, containers)) => {
            Json(serde_json::json!({ "images": images, "containers": containers })).into_response()
        }
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, format!("docker: {e}")),
    }
}

// ---------------------------------------------------------------------------
// GET /api/v1/agent/healing/traffic?container=
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct TrafficQuery {
    container: String,
}

pub async fn traffic(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(q): Query<TrafficQuery>,
) -> Response {
    require_auth!(headers, state);
    Json(serde_json::json!({ "sent": bytes_sent(&state, &q.container).await })).into_response()
}

async fn bytes_sent(state: &SharedState, container: &str) -> Option<u64> {
    use futures_util::StreamExt;
    let options = params::StatsOptions {
        stream: false,
        one_shot: true,
    };
    let mut stats = state.docker.stats(container, Some(options));
    let networks = stats.next().await?.ok()?.networks?;
    Some(networks.values().filter_map(|n| n.tx_bytes).sum())
}

// ---------------------------------------------------------------------------
// POST /api/v1/agent/healing/restart
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct Restart {
    stack_name: String,
    containers: Vec<String>,
}

pub async fn restart(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Restart>,
) -> Response {
    require_auth!(headers, state);
    let Some(_guard) = stack::try_lock(&state, &body.stack_name) else {
        return failure(StatusCode::CONFLICT, "something else is being done with it");
    };
    let options = params::RestartContainerOptions {
        t: Some(10),
        signal: None,
    };
    for id in &body.containers {
        let restarted = state.docker.restart_container(id, Some(options.clone()));
        if let Err(e) = restarted.await {
            return failure(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

// ---------------------------------------------------------------------------
// POST /api/v1/agent/healing/sleep
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct Sleep {
    service_id: String,
    stack_name: String,
    container: String,
    port: u16,
    token: String,
    paused: bool,
    forward: bool,
    awake: String,
    asleep: String,
    /// Bytes it had sent when it was found idle. Absent when its owner asks:
    /// traffic of the last moment, which may be their own page, does not call
    /// it off then.
    #[serde(default)]
    sent: Option<u64>,
    /// Host ports open to other machines that do not keep it awake.
    #[serde(default)]
    known_ports: Vec<String>,
    texts: BTreeMap<String, Texts>,
}

/// Why a service stays awake.
#[derive(Clone, Copy, Debug)]
enum Stays {
    /// Not running, being worked on, or somebody just came by.
    Busy,
    /// It can be reached past Traefik.
    Port,
    /// Traefik does not reach this agent.
    Traefik,
}

impl Stays {
    fn key(self) -> &'static str {
        match self {
            Stays::Busy => "busy",
            Stays::Port => "port",
            Stays::Traefik => "traefik",
        }
    }
}

pub async fn sleep(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Sleep>,
) -> Response {
    require_auth!(headers, state);
    // The id becomes a file name and both go into a header.
    if gate::parse(&format!("{}.{}", body.service_id, body.token)).is_none() {
        return failure(StatusCode::BAD_REQUEST, "invalid service");
    }
    // Detached: a panel that gives up must not leave it halfway.
    let work = tokio::spawn(async move { put_to_sleep(&state, body).await });
    match work.await {
        Ok(Ok(None)) => Json(serde_json::json!({ "asleep": true })).into_response(),
        Ok(Ok(Some(why))) => {
            Json(serde_json::json!({ "asleep": false, "reason": why.key() })).into_response()
        }
        Ok(Err(e)) => failure(StatusCode::INTERNAL_SERVER_ERROR, e),
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn put_to_sleep(state: &SharedState, ask: Sleep) -> Result<Option<Stays>, String> {
    let (healing, docker) = (&state.healing, &state.docker);
    let id = ask.service_id.as_str();
    let Some(_guard) = stack::try_lock(state, &ask.stack_name) else {
        return Ok(Some(Stays::Busy));
    };
    if healing.get(id).is_some() {
        return Ok(Some(Stays::Busy));
    }
    let info = docker
        .inspect_container(&ask.container, None)
        .await
        .map_err(|e| e.to_string())?;
    let up = info.state.as_ref().is_some_and(plainly_running);
    if !up {
        return Ok(Some(Stays::Busy));
    }
    if gate::reachable_directly(info, &ask.known_ports) {
        return Ok(Some(Stays::Port));
    }
    let Some(me) = own_address(state).await else {
        return Ok(Some(Stays::Traefik));
    };
    if !traefik_reaches(&me).await {
        return Ok(Some(Stays::Traefik));
    }

    let entry = Asleep {
        stack_name: ask.stack_name,
        container: ask.container,
        port: ask.port,
        token: ask.token,
        paused: ask.paused,
        forward: ask.forward,
        awake: ask.awake,
        asleep: ask.asleep,
        error: None,
    };
    let (taken, saved) = healing.change(|store| {
        if store.handed_over.is_some_and(|at| at.elapsed() < HANDOVER) {
            return false;
        }
        store.texts = ask.texts;
        store.sleeping.insert(id.to_string(), entry.clone());
        true
    });
    if !taken {
        return Ok(Some(Stays::Busy));
    }
    let route = entry.asleep.replace(gate::AGENT, &me);
    if let Err(e) = saved.and_then(|()| healing.write_route(id, &route)) {
        healing.end(id, None);
        return Err(format!("route: {e}"));
    }
    tokio::time::sleep(gate::ROUTE_SETTLES).await;

    // Somebody came by at the last moment.
    let used = match ask.sent {
        None => false,
        Some(before) => bytes_sent(state, &entry.container)
            .await
            .is_none_or(|now| now.abs_diff(before) > gate::NOISE),
    };
    // Its domains may have changed meanwhile.
    let changed = healing.still(id, &entry.token).is_none();
    if used || changed || gate::pending(id) {
        // It never stopped, so the requests held meanwhile are passed on to it.
        if entry.forward {
            if let Some(to) = gate::listening(docker, &entry.container, entry.port).await {
                gate::remember_route(id, to, &entry.token);
            }
        }
        healing.end(id, None);
        return Ok(Some(Stays::Busy));
    }
    let stopped = if entry.paused {
        docker.pause_container(&entry.container).await
    } else {
        let options = params::StopContainerOptions {
            t: Some(10),
            signal: None,
        };
        docker
            .stop_container(&entry.container, Some(options))
            .await
            .map(|_| ())
    };
    if let Err(e) = stopped {
        healing.end(id, None);
        return Err(e.to_string());
    }
    tracing::info!("{} is idle and was put to sleep", entry.container);
    Ok(None)
}

fn plainly_running(run: &bollard::models::ContainerState) -> bool {
    run.running == Some(true) && run.paused != Some(true) && run.restarting != Some(true)
}

/// This agent as the containers on Pier's network reach it: by the address the
/// server itself has there.
async fn own_address(state: &SharedState) -> Option<String> {
    let info = state.docker.inspect_container(TRAEFIK, None).await.ok()?;
    let mut networks = info.network_settings?.networks?;
    let gateway = networks.remove(NETWORK)?.gateway?;
    let gateway: std::net::IpAddr = gateway.parse().ok()?;
    let address = std::net::SocketAddr::new(gateway, state.healing.port);
    Some(format!("https://{address}"))
}

/// Ask for this agent from inside Traefik. A firewall in between would leave a
/// sleeping service unreachable for good.
async fn traefik_reaches(me: &str) -> bool {
    Command::new("docker")
        .args(["exec", TRAEFIK, "wget", "-q", "-T", "3"])
        .args(["--no-check-certificate", "-O", "/dev/null"])
        .arg(format!("{me}/health"))
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .is_ok_and(|out| out.status.success())
}

// ---------------------------------------------------------------------------
// POST /api/v1/agent/healing/route: the domains of a service changed while it
// may be sleeping
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct Routes {
    service_id: String,
    awake: String,
    asleep: String,
    /// The sleep that `asleep` was made for.
    token: String,
}

pub async fn route(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Routes>,
) -> Response {
    require_auth!(headers, state);
    let id = body.service_id.as_str();
    if gate::parse(&format!("{id}.{}", body.token)).is_none() {
        return failure(StatusCode::BAD_REQUEST, "invalid service");
    }
    let me = own_address(&state).await;
    let healing = &state.healing;
    // Written under the lock, so that a service that wakes meanwhile keeps the
    // route it gets then.
    let (written, saved) = healing.change(|store| match store.sleeping.get_mut(id) {
        Some(entry) if entry.token == body.token => {
            entry.awake = body.awake.clone();
            entry.asleep = body.asleep.clone();
            match &me {
                Some(me) => healing.write_route(id, &body.asleep.replace(gate::AGENT, me)),
                // Without the address the next check writes it.
                None => Ok(()),
            }
        }
        _ => healing.write_route(id, &body.awake),
    });
    match saved.and(written) {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, format!("write: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Waking
// ---------------------------------------------------------------------------

/// Answer the requests for services that sleep here; let every other one
/// through. The secret in the header stands for them: without it nothing starts.
pub async fn layer(State(state): State<SharedState>, req: Request, next: Next) -> Response {
    let Some(value) = req.headers().get(gate::HEADER) else {
        return next.run(req).await;
    };
    let parsed = value.to_str().ok().and_then(gate::parse);
    let Some((id, token)) = parsed.map(|(id, token)| (id.to_string(), token.to_string())) else {
        return gate::refused();
    };
    let asleep = state.healing.get(&id).map(|entry| gate::Sleep {
        token: entry.token,
        forward: entry.forward,
    });
    let texts = texts_for(req.headers(), &state.healing.lock().texts);
    let begin = || gate::begin(&id, wake(state.clone(), id.clone()));
    gate::answer(&id, &token, asleep, &texts, req, begin).await
}

/// The waiting page in the first language of the visitor there is one for.
fn texts_for(headers: &HeaderMap, texts: &BTreeMap<String, Texts>) -> Texts {
    let wanted = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let primary = |tag: &str| tag.split('-').next().unwrap_or_default().to_lowercase();
    wanted
        .split(',')
        .filter_map(|part| part.split(';').next())
        .map(str::trim)
        .find_map(|tag| {
            let exact = texts.iter().find(|(l, _)| l.eq_ignore_ascii_case(tag));
            exact.or_else(|| texts.iter().find(|(l, _)| primary(l) == primary(tag)))
        })
        .map(|(_, found)| found)
        .or_else(|| texts.get("en"))
        .cloned()
        .unwrap_or_default()
}

async fn wake(state: SharedState, id: String) -> Phase {
    let woken = || Phase::Woken(Instant::now());
    let (healing, docker, id) = (&state.healing, &state.docker, id.as_str());
    let Some(entry) = healing.get(id) else {
        return woken();
    };
    let guard = stack::lock(&state, &entry.stack_name).await;
    // Whoever had the stack may have settled it.
    let Some(entry) = healing.still(id, &entry.token) else {
        return woken();
    };
    let started = Instant::now();
    let result = match gate::start(docker, &entry.container, entry.paused).await {
        Ok(()) => Ok(()),
        Err(StartError::Gone) => stack::bring_back(&state, &entry.stack_name).await,
        Err(StartError::Failed(e)) => Err(e),
    };
    if let Err(e) = result {
        tracing::error!("{} could not be woken: {e}", entry.container);
        let ((), _) = healing.change(|store| {
            if let Some(entry) = store.sleeping.get_mut(id) {
                entry.error = Some(e);
            }
        });
        return Phase::Failed(Instant::now());
    }
    // Not kept while it starts: it may have to be stopped again, or deployed.
    // Either ends the sleep, and with it this wait.
    drop(guard);

    let mut at = None;
    while at.is_none() && started.elapsed() < gate::START_DEADLINE {
        if healing.still(id, &entry.token).is_none() {
            return woken();
        }
        at = gate::listening(docker, &entry.container, entry.port).await;
        if at.is_none() {
            tokio::time::sleep(gate::step(started.elapsed())).await;
        }
    }
    let took = gate::seconds(started.elapsed());
    let _guard = stack::lock(&state, &entry.stack_name).await;
    let Some(entry) = healing.still(id, &entry.token) else {
        return woken();
    };
    // Before the requests held for it are let go.
    match at.filter(|_| entry.forward) {
        Some(to) => gate::remember_route(id, to, &entry.token),
        None => gate::forget_route(id),
    }
    tracing::info!("{} was woken in {took} s", entry.container);
    // Also when it does not answer: from here on it is an ordinary service with
    // a problem, and visitors get its own error.
    let end = Woken {
        token: entry.token,
        seconds: at.map(|_| took),
        port: entry.port,
    };
    healing.end(id, Some(end));
    woken()
}

#[derive(Deserialize)]
pub struct Wake {
    service_id: String,
}

/// POST /api/v1/agent/healing/wake: wake a service and say how it went.
pub async fn wake_now(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<Wake>,
) -> Response {
    require_auth!(headers, state);
    let id = body.service_id;
    let Some(entry) = state.healing.get(&id) else {
        return Json(serde_json::json!({ "state": "awake" })).into_response();
    };
    gate::begin(&id, wake(state.clone(), id.clone()));
    let since = Instant::now();
    while gate::pending(&id) && since.elapsed() < WAKE_WAIT {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let left = state.healing.still(&id, &entry.token);
    let answer = match left {
        None => serde_json::json!({ "state": "awake" }),
        Some(_) if gate::pending(&id) => serde_json::json!({ "state": "waking" }),
        Some(entry) => serde_json::json!({ "state": "failed", "error": entry.error }),
    };
    Json(answer).into_response()
}

// ---------------------------------------------------------------------------
// Other work on a stack that sleeps. The caller holds the stack's lock.
// ---------------------------------------------------------------------------

/// Let the frozen containers of a stack run again: Compose is not asked to work
/// on them as they are.
pub async fn thaw(state: &SharedState, stack: &str) {
    let all = state.healing.all().into_iter();
    for (_, entry) in all.filter(|(_, e)| e.stack_name == stack && e.paused) {
        if let Err(e) = state.docker.unpause_container(&entry.container).await {
            tracing::info!("{} was not frozen: {e}", entry.container);
        }
    }
}

/// The stack was brought up, or is about to be stopped for good: it no longer
/// sleeps.
pub async fn release(state: &SharedState, stack: &str) {
    thaw(state, stack).await;
    let all = state.healing.all().into_iter();
    for (id, _) in all.filter(|(_, e)| e.stack_name == stack) {
        state.healing.end(&id, None);
    }
}

/// Start everything that sleeps here, before this server is handed over to
/// somebody who does not know of it.
pub async fn release_all(state: &SharedState) {
    let ((), _) = state
        .healing
        .change(|store| store.handed_over = Some(Instant::now()));
    for (id, entry) in state.healing.all() {
        let _guard = stack::lock(state, &entry.stack_name).await;
        if state.healing.still(&id, &entry.token).is_none() {
            continue;
        }
        let started = gate::start(&state.docker, &entry.container, entry.paused).await;
        if let Err(e) = started {
            tracing::error!("{} could not be woken: {e:?}", entry.container);
        }
        state.healing.end(&id, None);
    }
}

/// Keep what sleeps here in line with what happened to it: started by hand, or
/// by Docker after the server was restarted. And its route with the address of
/// this server on Pier's network, which can change.
pub fn start(state: SharedState) {
    tokio::spawn(async move {
        loop {
            let wait = if check(&state).await {
                CHECK
            } else {
                CHECK_SOON
            };
            tokio::time::sleep(wait).await;
        }
    });
}

/// `false` when Docker or Traefik was not there to ask.
async fn check(state: &SharedState) -> bool {
    let all = state.healing.all();
    if all.is_empty() {
        return true;
    }
    let me = own_address(state).await;
    for (id, entry) in all {
        let Some(_guard) = stack::try_lock(state, &entry.stack_name) else {
            continue;
        };
        let Some(entry) = state.healing.still(&id, &entry.token) else {
            continue;
        };
        if gate::pending(&id) {
            continue;
        }
        let run = match state.docker.inspect_container(&entry.container, None).await {
            Ok(info) => info.state.unwrap_or_default(),
            // Removed while it slept: the next visit brings it back.
            Err(e) if gate::is_not_found(&e) => Default::default(),
            Err(_) => return false,
        };
        if run.running == Some(true) && run.paused != Some(true) {
            tracing::info!("{} runs again and no longer sleeps", entry.container);
            state.healing.end(&id, None);
            continue;
        }
        if let Some(me) = &me {
            let text = entry.asleep.replace(gate::AGENT, me);
            if let Err(e) = state.healing.write_route(&id, &text) {
                tracing::warn!("Route of sleeping service {id}: {e}");
            }
        }
    }
    me.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A folder of its own for each test, removed with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("pier-{name}-{}", rand::random::<u64>()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn load(&self) -> Healing {
            Healing::load(self.0.to_str().unwrap(), 3001)
        }

        fn route(&self) -> Option<String> {
            std::fs::read_to_string(self.0.join("traefik/dynamic/web.yml")).ok()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry() -> Asleep {
        Asleep {
            stack_name: "pier-web".into(),
            container: "pier-web".into(),
            port: 80,
            token: TOKEN.into(),
            paused: false,
            forward: false,
            awake: "up".into(),
            asleep: format!("to {}", gate::AGENT),
            error: None,
        }
    }

    fn put(healing: &Healing) {
        let (_, saved) = healing.change(|store| store.sleeping.insert("web".into(), entry()));
        saved.unwrap();
        healing.write_route("web", "asleep").unwrap();
    }

    #[test]
    fn what_sleeps_outlives_the_agent() {
        let dir = Dir::new("outlives");
        put(&dir.load());
        let again = dir.load();
        assert!(again.still("web", TOKEN).is_some());
        assert!(again.still("web", "another").is_none());
        assert!(again.still("api", TOKEN).is_none());
    }

    #[test]
    fn the_end_of_a_sleep_restores_the_route_and_is_told_once() {
        let dir = Dir::new("end");
        let healing = dir.load();
        put(&healing);
        let woken = || Woken {
            token: TOKEN.into(),
            seconds: Some("0.4".into()),
            port: 80,
        };
        healing.end("web", Some(woken()));
        assert_eq!(dir.route().as_deref(), Some("up"));
        assert_eq!(dir.load().lock().woken["web"].token, TOKEN);

        // It is awake: nothing to end, and its route is not touched.
        healing.write_route("web", "newer").unwrap();
        healing.end("web", Some(woken()));
        assert_eq!(dir.route().as_deref(), Some("newer"));

        // What was told of an earlier sleep does not stand for this one.
        put(&healing);
        healing.end("web", None);
        assert!(healing.lock().woken.is_empty());
    }

    #[test]
    fn a_service_without_domains_has_no_route_file() {
        let dir = Dir::new("routes");
        let healing = dir.load();
        healing.write_route("web", "").unwrap();
        healing.write_route("web", "up").unwrap();
        assert_eq!(dir.route().as_deref(), Some("up"));
        healing.write_route("web", "").unwrap();
        assert_eq!(dir.route(), None);
    }

    #[test]
    fn a_damaged_file_does_not_keep_the_agent_down() {
        let dir = Dir::new("damaged");
        std::fs::write(dir.0.join("healing.json"), "{").unwrap();
        assert!(dir.load().all().is_empty());
    }

    #[test]
    fn the_page_is_in_the_language_of_the_visitor() {
        let text = |title: &str| Texts {
            title: title.into(),
            ..Default::default()
        };
        let texts: BTreeMap<String, Texts> = ["en", "pt-BR", "de"]
            .into_iter()
            .map(|l| (l.to_string(), text(l)))
            .collect();
        let title = |wanted: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_LANGUAGE, wanted.parse().unwrap());
            texts_for(&headers, &texts).title
        };
        assert_eq!(title("pt-BR,pt;q=0.9,en;q=0.8"), "pt-BR");
        assert_eq!(title("pt-PT"), "pt-BR");
        assert_eq!(title("xx, de-AT;q=0.5"), "de");
        assert_eq!(title("xx"), "en");
        assert_eq!(texts_for(&HeaderMap::new(), &texts).title, "en");
        assert_eq!(texts_for(&HeaderMap::new(), &BTreeMap::new()).title, "");
    }

    #[test]
    fn only_a_container_that_plainly_runs_is_put_to_sleep() {
        let run = |running, paused, restarting| bollard::models::ContainerState {
            running: Some(running),
            paused: Some(paused),
            restarting: Some(restarting),
            ..Default::default()
        };
        assert!(plainly_running(&run(true, false, false)));
        assert!(!plainly_running(&run(true, true, false)));
        assert!(!plainly_running(&run(true, false, true)));
        assert!(!plainly_running(&run(false, false, false)));
    }
}
