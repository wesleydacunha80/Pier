//! Services that run on another server: talking to its agent about more than a
//! compose file.
//!
//! An agent answers `GET /api/v1/agent/info` with what it can do. One from
//! before that answers 404 and gets only what it always got: `deploy` and
//! `stop`. Everything else goes through its jobs (`pier-agent/src/jobs.rs`):
//! send a file, start, follow the log, fetch a file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::api::servers::AgentConn;
use crate::state::{AppState, SharedState};

const ASK: Duration = Duration::from_secs(15);
/// Whole time a file may take to go over. A dead connection ends sooner: the
/// system gives up on it.
const TRANSFER: Duration = Duration::from_secs(6 * 60 * 60);
/// How long a transfer may bring nothing.
const STALLED: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(1500);
/// How long the agent may be out of reach while a job runs there.
const LOST: Duration = Duration::from_secs(120);

fn url(conn: &AgentConn, path: &str) -> String {
    format!(
        "https://{}/api/v1/agent/{path}",
        crate::network::address::authority(&conn.host, conn.port)
    )
}

fn request(
    conn: &AgentConn,
    method: reqwest::Method,
    path: &str,
    timeout: Duration,
) -> Result<reqwest::RequestBuilder> {
    let client =
        crate::network::agent_client::build_agent_client(conn.tls_fingerprint.as_deref(), timeout)?;
    Ok(client
        .request(method, url(conn, path))
        .header("Authorization", format!("Bearer {}", conn.token)))
}

fn unreachable(conn: &AgentConn, error: &reqwest::Error) -> anyhow::Error {
    anyhow::anyhow!(crate::i18n::te_args(
        "api_messages.agent_unreachable",
        &[("host", &conn.host), ("error", &error.to_string())],
    ))
}

/// Send and read a JSON answer; an error answer becomes an error with its text.
async fn answer(conn: &AgentConn, request: reqwest::RequestBuilder) -> Result<Value> {
    let resp = request.send().await.map_err(|e| unreachable(conn, &e))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| unreachable(conn, &e))?;
    // One from before this endpoint has nothing to say about it.
    if status == reqwest::StatusCode::NOT_FOUND && text.trim().is_empty() {
        return Err(too_old(conn));
    }
    if !status.is_success() {
        bail!("{}", super::placement::agent_error(&text));
    }
    Ok(serde_json::from_str(&text).unwrap_or_default())
}

/// Whether the agent knows jobs. An error means it did not answer.
pub(crate) async fn has_jobs(conn: &AgentConn) -> Result<bool> {
    can(conn, "jobs").await
}

async fn can(conn: &AgentConn, what: &str) -> Result<bool> {
    Ok(info(conn).await?.is_some_and(|info| {
        info["capabilities"]
            .as_array()
            .is_some_and(|list| list.iter().any(|c| c == what))
    }))
}

/// What the agent says about itself. `None` from one too old to be asked.
pub(crate) async fn info(conn: &AgentConn) -> Result<Option<Value>> {
    let resp = request(conn, reqwest::Method::GET, "info", ASK)?
        .send()
        .await
        .map_err(|e| unreachable(conn, &e))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let resp = resp.error_for_status().map_err(|e| unreachable(conn, &e))?;
    Ok(Some(resp.json().await.unwrap_or_default()))
}

/// What auto-healing decides on (`healing::far`). `None` from an agent too old
/// for it.
pub(crate) async fn healing_look(conn: &AgentConn, limit: Duration) -> Result<Option<Value>> {
    let resp = request(conn, reqwest::Method::GET, "healing", limit)?
        .send()
        .await
        .map_err(|e| unreachable(conn, &e))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let text = resp.text().await.map_err(|e| unreachable(conn, &e))?;
    if !status.is_success() {
        bail!("{}", super::placement::agent_error(&text));
    }
    let look = serde_json::from_str(&text).context("the agent's answer is not JSON")?;
    Ok(Some(look))
}

/// Have the agent do something for auto-healing.
pub(crate) async fn healing(
    conn: &AgentConn,
    path: &str,
    body: Value,
    limit: Duration,
) -> Result<Value> {
    let request = request(conn, reqwest::Method::POST, path, limit)?.json(&body);
    answer(conn, request).await
}

/// Bytes a container on the agent's server sent since it started.
pub(crate) async fn healing_traffic(conn: &AgentConn, container: &str) -> Result<Option<u64>> {
    let request = request(conn, reqwest::Method::GET, "healing/traffic", ASK)?
        .query(&[("container", container)]);
    Ok(answer(conn, request).await?["sent"].as_u64())
}

/// The images and containers of the agent's server, as Docker lists them.
pub(crate) async fn images(conn: &AgentConn) -> Result<Value> {
    let request = request(conn, reqwest::Method::GET, "healing/images", ASK * 4)?;
    answer(conn, request).await
}

/// How a command on the agent's server ended.
pub(crate) struct ShellRun {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run a script with bash on the agent's server, as root, to its end.
pub(crate) async fn shell(
    conn: &AgentConn,
    script: &str,
    env: Value,
    limit: Duration,
) -> Result<ShellRun> {
    let start = request(conn, reqwest::Method::POST, "shell", ASK)?.json(&json!({
        "command": script,
        "timeout_sec": limit.as_secs(),
        "env": env,
    }));
    let started = answer(conn, start).await?;
    let id = started["run_id"]
        .as_str()
        .context("the agent did not start the command")?;
    let since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let ask = request(conn, reqwest::Method::GET, &format!("shell/{id}"), ASK)?;
        let run = answer(conn, ask).await?;
        let status = run["status"].as_str().unwrap_or_default();
        if status != "running" {
            let text = |name: &str| run[name].as_str().unwrap_or_default().to_string();
            return Ok(ShellRun {
                success: status == "success",
                stdout: text("stdout"),
                stderr: text("stderr"),
            });
        }
        if since.elapsed() > limit + ASK {
            bail!("the command on {} did not end", conn.host);
        }
    }
}

/// Refuse with what to do about it when the agent is too old.
pub(crate) async fn require_jobs(conn: &AgentConn) -> Result<()> {
    if has_jobs(conn).await? {
        return Ok(());
    }
    Err(too_old(conn))
}

/// The same for moving a service with its data.
pub(crate) async fn require_moves(conn: &AgentConn) -> Result<()> {
    if can(conn, "moves").await? {
        return Ok(());
    }
    Err(too_old(conn))
}

/// What the agent's server has, before a service moves to or from it.
pub(crate) async fn survey(
    conn: &AgentConn,
    ask: &crate::docker::stack_copy::Ask,
) -> Result<crate::docker::stack_copy::Survey> {
    // Measuring large volumes takes a while.
    let request = request(conn, reqwest::Method::POST, "survey", ASK * 12)?.json(ask);
    Ok(serde_json::from_value(answer(conn, request).await?)?)
}

/// Every container on the agent's server, stopped ones too.
pub(crate) async fn all_containers(conn: &AgentConn) -> Result<Value> {
    let resp = request(conn, reqwest::Method::GET, "status", ASK)?
        .send()
        .await
        .map_err(|e| unreachable(conn, &e))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| unreachable(conn, &e))?;
    if wants_a_stack(status, &text) {
        return Err(too_old(conn));
    }
    if !status.is_success() {
        bail!("{}", super::placement::agent_error(&text));
    }
    serde_json::from_str(&text).context("the agent's answer is not JSON")
}

/// An older agent lists one stack at a time, and refuses a request that names
/// none in plain text: "missing field `stack_name`".
fn wants_a_stack(status: reqwest::StatusCode, text: &str) -> bool {
    status == reqwest::StatusCode::BAD_REQUEST && text.contains("stack_name")
}

pub(crate) fn too_old(conn: &AgentConn) -> anyhow::Error {
    anyhow::anyhow!(crate::i18n::te_args(
        "errors.resources.agent_too_old",
        &[("host", &conn.host)],
    ))
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// What a finished job left.
#[derive(Debug, Default, Clone)]
pub(crate) struct Outcome {
    pub size: u64,
    pub sha256: String,
}

/// Where a job's log lines go, and whether anybody still wants it.
pub(crate) trait Watch: Send {
    fn log(&mut self, text: &str);
    fn cancelled(&self) -> bool {
        false
    }
    /// A line of Pier's own.
    fn step(&mut self, line: &str) {
        self.log(&format!("{line}\n"));
    }
}

/// Keeps the log and passes it on, line by line, when somebody listens.
#[derive(Default)]
pub(crate) struct Kept {
    pub text: String,
    pub listener: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl Watch for Kept {
    fn log(&mut self, text: &str) {
        self.text.push_str(text);
        if let Some(listener) = &self.listener {
            for line in text.lines() {
                let _ = listener.send(line.to_string());
            }
        }
    }
}

/// One job on an agent. Its files there go away with this value.
pub(crate) struct Job {
    conn: AgentConn,
    id: String,
    /// SHA-256 of the input, once it was sent.
    sent: std::sync::OnceLock<String>,
}

impl Drop for Job {
    fn drop(&mut self) {
        let (conn, path) = (self.conn.clone(), format!("jobs/{}", self.id));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // Asked again while there is no answer: a job given up because
                // the server was out of reach still runs there.
                for _ in 0..20 {
                    let Ok(request) = request(&conn, reqwest::Method::DELETE, &path, ASK * 2)
                    else {
                        return;
                    };
                    if request.send().await.is_ok() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            });
        }
    }
}

impl Job {
    pub(crate) fn new(conn: &AgentConn) -> Self {
        Self {
            conn: conn.clone(),
            id: uuid::Uuid::new_v4().to_string(),
            sent: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    fn path(&self, action: &str) -> String {
        format!("jobs/{}{action}", self.id)
    }

    /// Send the job's input and check that it arrived whole.
    pub(crate) async fn send_file(&self, file: &Path) -> Result<Outcome> {
        let sha256 = hash_file(file).await?;
        let size = tokio::fs::metadata(file).await?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(
            tokio::fs::File::open(file).await?,
        ));
        self.send(body, size, sha256).await
    }

    pub(crate) async fn send_bytes(&self, bytes: Vec<u8>) -> Result<Outcome> {
        let sha256 = hex::encode(Sha256::digest(&bytes));
        let size = bytes.len() as u64;
        self.send(bytes.into(), size, sha256).await
    }

    async fn send(&self, body: reqwest::Body, size: u64, sha256: String) -> Result<Outcome> {
        let request = request(
            &self.conn,
            reqwest::Method::PUT,
            &self.path("/input"),
            TRANSFER,
        )?
        .header(reqwest::header::CONTENT_LENGTH, size)
        .body(body);
        let got = answer(&self.conn, request).await?;
        if got["sha256"].as_str() != Some(sha256.as_str()) {
            bail!("the file arrived damaged on {}", self.conn.host);
        }
        let _ = self.sent.set(sha256.clone());
        Ok(Outcome { size, sha256 })
    }

    /// Start the job and follow it to its end.
    pub(crate) async fn run(&self, spec: &Value, watch: &mut dyn Watch) -> Result<Outcome> {
        // The agent refuses when it no longer has it.
        let sent: Vec<(&str, &str)> = self
            .sent
            .get()
            .map(|sha256| ("input", sha256.as_str()))
            .into_iter()
            .collect();
        let start = request(
            &self.conn,
            reqwest::Method::POST,
            &self.path("/start"),
            ASK * 4,
        )?
        .query(&sent)
        .json(spec);
        answer(&self.conn, start).await?;

        let mut pause = Duration::from_millis(150);
        let mut offset = 0u64;
        let mut heard = Instant::now();
        let mut told = false;
        loop {
            if !told && watch.cancelled() {
                let cancel = request(
                    &self.conn,
                    reqwest::Method::POST,
                    &self.path("/cancel"),
                    ASK * 2,
                )?;
                // Followed on to its end: two builds of one service must not
                // run at once.
                told = answer(&self.conn, cancel).await.is_ok();
            }
            let path = self.path(&format!("?offset={offset}"));
            let resp = request(&self.conn, reqwest::Method::GET, &path, ASK)?
                .send()
                .await;
            let state = match resp {
                // Jobs do not outlive the agent.
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    bail!(crate::i18n::te_args(
                        "errors.resources.agent_restarted",
                        &[("host", &self.conn.host)],
                    ))
                }
                Ok(resp) => match resp.error_for_status() {
                    Ok(resp) => resp.json::<Value>().await,
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            let state = match state {
                Ok(state) => state,
                Err(e) if heard.elapsed() > LOST => return Err(unreachable(&self.conn, &e)),
                Err(_) => {
                    tokio::time::sleep(POLL).await;
                    continue;
                }
            };
            heard = Instant::now();
            offset = state["next"].as_u64().unwrap_or(offset);
            if let Some(text) = state["log"].as_str().filter(|t| !t.is_empty()) {
                watch.log(text);
            }
            match state["state"].as_str() {
                Some("done") => {
                    return Ok(Outcome {
                        size: state["size"].as_u64().unwrap_or(0),
                        sha256: state["sha256"].as_str().unwrap_or_default().to_string(),
                    })
                }
                Some("failed") => bail!("{}", state["error"].as_str().unwrap_or("failed")),
                Some("cancelled") => bail!("cancelled"),
                _ => {}
            }
            // Many jobs are over at once.
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(POLL);
        }
    }

    /// Fetch what the job produced, checked against what the agent measured.
    pub(crate) async fn fetch(&self, expected: &Outcome, into: &Path) -> Result<()> {
        let resp = request(
            &self.conn,
            reqwest::Method::GET,
            &self.path("/output"),
            TRANSFER,
        )?
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| unreachable(&self.conn, &e))?;
        let mut file = create_private(into).await?;
        let mut hasher = Sha256::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = tokio::time::timeout(STALLED, stream.next())
            .await
            .with_context(|| format!("{} stopped sending", self.conn.host))?
        {
            let chunk = chunk.map_err(|e| unreachable(&self.conn, &e))?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if hex::encode(hasher.finalize()) != expected.sha256 {
            bail!("the file from {} arrived damaged", self.conn.host);
        }
        Ok(())
    }
}

/// Run a job that needs nothing sent and leaves nothing to fetch. On failure
/// the error ends with what the job last said.
pub(crate) async fn run_quietly(conn: &AgentConn, spec: Value) -> Result<Outcome> {
    let mut log = Kept::default();
    let result = Job::new(conn).run(&spec, &mut log).await;
    result.map_err(|e| with_tail(e, &log.text))
}

pub(crate) fn with_tail(error: anyhow::Error, log: &str) -> anyhow::Error {
    let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(15)..].join("\n");
    if tail.is_empty() {
        error
    } else {
        anyhow::anyhow!("{error}\n{tail}")
    }
}

pub(crate) async fn create_private(path: &Path) -> Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    Ok(options.open(path).await?)
}

pub(crate) async fn hash_file(path: &Path) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

// ---------------------------------------------------------------------------
// What runs there
// ---------------------------------------------------------------------------

/// `{present, containers: [...]}` for a stack: see `pier-agent/src/stack.rs`.
pub(crate) async fn containers(conn: &AgentConn, stack_name: &str) -> Result<Value> {
    let request = request(conn, reqwest::Method::GET, "containers", ASK)?
        .query(&[("stack_name", stack_name)]);
    answer(conn, request).await
}

/// The last lines of a container's log, each with its timestamp.
pub(crate) async fn logs(
    conn: &AgentConn,
    stack_name: &str,
    container: &str,
    tail: u64,
    since: &str,
) -> Result<Vec<String>> {
    let tail = tail.to_string();
    let request = request(conn, reqwest::Method::GET, "containers/logs", ASK * 2)?.query(&[
        ("stack_name", stack_name),
        ("container", container),
        ("tail", tail.as_str()),
        ("since", since),
    ]);
    let got = answer(conn, request).await?;
    Ok(serde_json::from_value(got["lines"].clone()).unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Bringing a service up there
// ---------------------------------------------------------------------------

/// Catalog entries whose compose file is the user's or made by a build. The
/// others are generated for the server they run on.
const APP_KINDS: [&str; 6] = [
    "docker-compose",
    "dockerfile",
    "railpack",
    "git-public",
    "git-private-key",
    "git-github-app",
];

pub(crate) fn is_app_kind(catalog_id: &str) -> bool {
    APP_KINDS.contains(&catalog_id)
}

pub(crate) fn is_app(state: &AppState, service_id: &str) -> bool {
    state.db.lock().is_ok_and(|db| is_app_in(&db, service_id))
}

pub(crate) fn is_app_in(db: &rusqlite::Connection, service_id: &str) -> bool {
    db.query_row(
        "SELECT COALESCE(catalog_id, ''), COALESCE(git_repo_url, '') FROM services WHERE id = ?1",
        [service_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    )
    .is_ok_and(|(kind, repo)| is_app_kind(&kind) || !repo.is_empty())
}

/// How to bring a stack up.
#[derive(Default)]
pub(crate) struct Up {
    /// Files that go next to the compose file, as a gzipped tar.
    pub source: Option<PathBuf>,
    pub no_cache: bool,
    pub fresh: bool,
    /// The image is there: `source` only goes along for the next build.
    pub built: bool,
    /// Build and do not start.
    pub build_only: bool,
    /// The host port asked for, when the stack declares none.
    pub host_port: Option<u16>,
}

/// Registry logins for the hosts `text` names. The others stay here.
pub(crate) fn logins_for(
    state: &AppState,
    service_id: &str,
    text: &str,
) -> HashMap<String, String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let all = state
        .db
        .lock()
        .ok()
        .and_then(|db| crate::docker::auth::auth_map_for_service(&db, service_id).ok())
        .unwrap_or_default();
    all.into_iter()
        // An image without a host is on Docker Hub, and says nothing.
        .filter(|(host, _)| host.contains("docker.io") || text.contains(host.as_str()))
        .map(|(host, login)| {
            let user = login.username.unwrap_or_default();
            let password = login.password.unwrap_or_default();
            (host, STANDARD.encode(format!("{user}:{password}")))
        })
        .collect()
}

fn env_file(state: &AppState, service_id: &str) -> String {
    let stored: Option<String> = state.db.lock().ok().and_then(|db| {
        db.query_row(
            "SELECT env_json FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .ok()
        .flatten()
    });
    super::env_json_to_env_content(stored.as_deref())
}

/// Declared ports without a row, because another service of this panel has the
/// host port. They would vanish from the file without a word.
fn ports_taken(state: &AppState, service_id: &str, yaml: &str) -> Vec<String> {
    let env = super::load_env_map(state, service_id);
    let services = super::parse_compose_services(yaml, &env);
    let Ok(db) = state.db.lock() else {
        return Vec::new();
    };
    services
        .iter()
        .flat_map(|s| s.ports.iter())
        .filter(|(host, _)| {
            db.query_row(
                "SELECT service_id <> ?1 FROM port_allocations WHERE host_port = ?2",
                rusqlite::params![service_id, *host as i64],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
        })
        .map(|(host, _)| host.to_string())
        .collect()
}

/// The user's compose file as Pier runs it on another server: the same rewrites
/// as on this one, but `pier-net` is the only network there.
pub(crate) fn prepare(state: &AppState, service_id: &str, yaml: &str) -> String {
    let yaml = super::apply_pier_networks(yaml, super::PIER_NET);
    let yaml = if super::has_port_rows(state, service_id) {
        super::backfill_orphan_ports(state, service_id, &yaml);
        super::inject_ports_from_db(state, service_id, &super::strip_compose_ports(&yaml))
    } else {
        yaml
    };
    with_mesh(state, &yaml)
}

pub(crate) fn with_mesh(state: &AppState, yaml: &str) -> String {
    let hosts = super::mesh_hosts_for_inject(state);
    super::inject_mesh_extra_hosts_into_services(yaml, &hosts)
}

async fn compose(
    conn: &AgentConn,
    stack_name: &str,
    yaml: &str,
    env: Option<String>,
    logins: &HashMap<String, String>,
    up: &Up,
    watch: &mut dyn Watch,
) -> Result<()> {
    let job = Job::new(conn);
    if let Some(source) = &up.source {
        job.send_file(source).await?;
    }
    let mut spec = json!({
        "kind": "compose",
        "stack_name": stack_name,
        "compose_yaml": yaml,
        "registry_auth": logins,
        "build": up.source.is_some() && !up.built,
        "build_only": up.build_only,
        "no_cache": up.no_cache,
        "fresh": up.fresh,
    });
    if let Some(env) = env {
        spec["env_file"] = env.into();
    }
    // Asked again: sending the files can have taken minutes.
    if watch.cancelled() {
        bail!("cancelled");
    }
    job.run(&spec, watch).await.map(drop)
}

/// Bring up a stack as it is, without a word to the database: whether it stays
/// there is not decided yet.
pub(crate) async fn trial_up(
    state: &AppState,
    conn: &AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    up: &Up,
    watch: &mut dyn Watch,
) -> Result<()> {
    let env = env_file(state, service_id);
    let named = format!("{}\n{env}", login_text(yaml, up).await);
    let logins = logins_for(state, service_id, &named);
    compose(conn, stack_name, yaml, Some(env), &logins, up, watch).await
}

/// Bring up a catalog service whose image needs a login. Its file is already
/// made for that server.
pub(crate) async fn catalog_up(
    state: &AppState,
    conn: &AgentConn,
    stack_name: &str,
    yaml: &str,
    logins: &HashMap<String, String>,
    fresh: bool,
    watch: &mut dyn Watch,
) -> Result<()> {
    let up = Up {
        fresh,
        ..Default::default()
    };
    let yaml = with_mesh(state, yaml);
    compose(conn, stack_name, &yaml, None, logins, &up, watch).await
}

/// Bring up a user's stack, record the container and the ports it turned out
/// to have. Returns the compose file that runs.
pub(crate) async fn app_up(
    state: &SharedState,
    conn: &AgentConn,
    service_id: &str,
    stack_name: &str,
    yaml: &str,
    up: &Up,
    watch: &mut dyn Watch,
) -> Result<String> {
    require_jobs(conn).await?;
    if up.source.is_none() {
        if let Some(name) = service_that_builds(yaml) {
            // From a paste there are no files; from a repository they are
            // already on the server, and so is the image.
            let from_git = state.db.lock().is_ok_and(|db| {
                db.query_row(
                    "SELECT COALESCE(git_repo_url, '') <> '' FROM services WHERE id = ?1",
                    [service_id],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false)
            });
            if !from_git {
                bail!(crate::i18n::te_args(
                    "errors.resources.remote_compose_build",
                    &[("service", &name)],
                ));
            }
        }
    }
    let scaled = state
        .db
        .lock()
        .is_ok_and(|db| super::build::scaled_replica_slots(&db, service_id).is_some());
    if !scaled {
        let taken = ports_taken(state, service_id, yaml);
        if !taken.is_empty() {
            bail!(crate::i18n::te_args(
                "errors.resources.remote_port_taken",
                &[("ports", &taken.join(", "))],
            ));
        }
        super::update_ports_from_compose(state, service_id, yaml);
    }

    let env = env_file(state, service_id);
    // The host of an image can come from a variable.
    let named = format!("{}\n{env}", login_text(yaml, up).await);
    let logins = logins_for(state, service_id, &named);
    let mut ready = prepare(state, service_id, yaml);
    compose(
        conn,
        stack_name,
        &ready,
        Some(env.clone()),
        &logins,
        up,
        watch,
    )
    .await?;

    let running = containers(conn, stack_name).await.unwrap_or_default();
    remember_container(state, service_id, &running);
    if super::allocate_exposed_ports(
        state,
        service_id,
        exposed_ports(&running),
        up.host_port,
        false,
    ) {
        // They could not be known before: publishing them takes one more `up`.
        ready = prepare(state, service_id, yaml);
        let again = Up::default();
        compose(conn, stack_name, &ready, Some(env), &logins, &again, watch).await?;
    }
    Ok(ready)
}

/// Every place an image is named: the compose file and the Dockerfiles sent.
async fn login_text(yaml: &str, up: &Up) -> String {
    let mut text = yaml.to_string();
    if let Some(archive) = up.source.clone() {
        let others: Vec<String> = yaml
            .lines()
            .filter_map(|line| line.trim().strip_prefix("dockerfile:"))
            .filter_map(|path| path.trim().trim_matches(['"', '\'']).rsplit('/').next())
            .map(str::to_lowercase)
            .collect();
        let named = tokio::task::spawn_blocking(move || dockerfiles_in(&archive, &others)).await;
        text.push_str(&named.ok().and_then(Result::ok).unwrap_or_default());
    }
    text
}

/// The text of every Dockerfile in a gzipped tar, and of the files called like
/// one of `others`.
pub(crate) fn dockerfiles_in(archive: &Path, others: &[String]) -> Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut text = String::new();
    for entry in tar.entries()? {
        let entry = entry?;
        let named = entry.path()?.file_name().is_some_and(|n| {
            let name = n.to_string_lossy().to_lowercase();
            name.contains("dockerfile") || others.contains(&name)
        });
        if named && entry.header().entry_type().is_file() {
            let mut raw = Vec::new();
            entry.take(256 * 1024).read_to_end(&mut raw)?;
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&raw));
        }
    }
    Ok(text)
}

/// The first service of the file with a `build:`.
pub(crate) fn service_that_builds(yaml: &str) -> Option<String> {
    let mut in_services = false;
    // Indent and name of the service, and the indent of its own keys.
    let mut name: Option<(usize, String)> = None;
    let mut keys: Option<usize> = None;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 {
            in_services = trimmed == "services:";
            name = None;
            continue;
        }
        if !in_services {
            continue;
        }
        match &name {
            Some((level, service)) if indent > *level => {
                if indent == *keys.get_or_insert(indent)
                    && (trimmed == "build:" || trimmed.starts_with("build: "))
                {
                    return Some(service.clone());
                }
            }
            _ => {
                keys = None;
                let key = trimmed.split(':').next().unwrap_or_default();
                name = Some((indent, key.trim_matches(['"', '\'']).to_string()));
            }
        }
    }
    None
}

fn listed(running: &Value) -> impl Iterator<Item = &Value> {
    running["containers"].as_array().into_iter().flatten()
}

fn exposed_ports(running: &Value) -> Vec<u16> {
    let entries: Vec<String> = listed(running)
        .flat_map(|c| c["exposed_ports"].as_array().into_iter().flatten())
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    super::tcp_ports_from_exposed(&entries)
}

/// The name a domain without a service of its own is routed to.
fn remember_container(state: &AppState, service_id: &str, running: &Value) {
    let Some(name) = listed(running).find_map(|c| c["name"].as_str()) else {
        return;
    };
    if let Ok(db) = state.db.lock() {
        let _ = db.execute(
            "UPDATE services SET container_id = ?1 WHERE id = ?2",
            rusqlite::params![name, service_id],
        );
    }
}

/// Write `dir` to a gzipped tar. Links are written as links: followed, one in
/// a repository could carry any file of this server to another.
pub(crate) fn pack(dir: &Path, extra: &[(PathBuf, String)], into: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let gz = flate2::write::GzEncoder::new(options.open(into)?, flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    tar.follow_symlinks(false);
    let extra_names: Vec<&str> = extra.iter().map(|(_, name)| name.as_str()).collect();
    add_dir(&mut tar, dir, Path::new(""), &extra_names)?;
    for (file, name) in extra {
        tar.append_path_with_name(file, name)?;
    }
    tar.into_inner()?.finish()?;
    Ok(())
}

fn add_dir<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    root: &Path,
    rel: &Path,
    skip: &[&str],
) -> Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let name = rel.join(entry.file_name());
        if name.to_str().is_some_and(|n| skip.contains(&n)) {
            continue;
        }
        // Of the entry itself, not of what a link points at.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            tar.append_path_with_name(entry.path(), &name)?;
            add_dir(tar, root, &name, skip)?;
        } else if kind.is_file() || kind.is_symlink() {
            tar.append_path_with_name(entry.path(), &name)?;
        }
    }
    Ok(())
}

/// A path for a file on its way to or from an agent.
pub(crate) fn temp_file(state: &AppState, suffix: &str) -> Result<PathBuf> {
    temp_in(&state.config.data_dir, suffix)
}

pub(crate) fn temp_in(data_dir: &Path, suffix: &str) -> Result<PathBuf> {
    let dir = data_dir.join("tmp");
    std::fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}{suffix}", uuid::Uuid::new_v4())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_service_that_builds() {
        let built = "services:\n  db:\n    image: postgres\n  web:\n    build: .\n";
        assert_eq!(service_that_builds(built).as_deref(), Some("web"));
        let block = "services:\n    api:\n        build:\n            context: ./api\n";
        assert_eq!(service_that_builds(block).as_deref(), Some("api"));
        // Not a key of a service: an image, a variable, another section.
        let ready = "services:\n  build:\n    image: x\n    environment:\n      build: 1\nx-a:\n  b:\n    build: .\n";
        assert_eq!(service_that_builds(ready), None);
    }

    #[test]
    fn user_stacks_are_told_from_generated_ones() {
        assert!(is_app_kind("docker-compose"));
        assert!(is_app_kind("git-github-app"));
        assert!(!is_app_kind("docker-image"));
        assert!(!is_app_kind("postgresql"));
    }

    #[test]
    fn an_agent_that_lists_one_stack_at_a_time_is_old() {
        use reqwest::StatusCode;
        let refusal = "Failed to deserialize query string: missing field `stack_name`";
        assert!(wants_a_stack(StatusCode::BAD_REQUEST, refusal));
        assert!(!wants_a_stack(StatusCode::OK, "{\"containers\":[]}"));
        assert!(!wants_a_stack(StatusCode::UNAUTHORIZED, ""));
    }

    #[test]
    fn the_error_carries_the_end_of_the_log() {
        let log: String = (0..40).map(|n| format!("line {n}\n")).collect();
        let text = with_tail(anyhow::anyhow!("failed"), &log).to_string();
        assert!(text.starts_with("failed\nline 25\n"));
        assert!(text.ends_with("line 39"));
    }

    #[test]
    fn exposed_ports_come_from_every_container() {
        let running = json!({"containers": [
            {"name": "a", "exposed_ports": ["80/tcp", "53/udp"]},
            {"name": "b", "exposed_ports": ["3000/tcp"]},
        ]});
        assert_eq!(exposed_ports(&running), [80, 3000]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_packed_as_a_link() {
        let root = tempfile::tempdir().unwrap();
        let (repo, secret) = (root.path().join("repo"), root.path().join("secret"));
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(&secret, "the panel's key").unwrap();
        std::fs::write(repo.join("Dockerfile"), "FROM ghcr.io/a/b\n").unwrap();
        std::fs::write(repo.join("src/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink(&secret, repo.join("leak")).unwrap();

        let archive = root.path().join("a.tgz");
        pack(&repo, &[(secret.clone(), "src/a.txt".into())], &archive).unwrap();

        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(
            std::fs::File::open(&archive).unwrap(),
        ));
        let mut seen = 0;
        for entry in tar.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap().to_path_buf();
            if path == Path::new("leak") {
                assert!(entry.header().entry_type().is_symlink());
                seen += 1;
            }
            // Given by the panel instead of taken from the repository.
            if path == Path::new("src/a.txt") {
                assert_eq!(entry.header().size().unwrap(), 15);
                seen += 1;
            }
        }
        assert_eq!(seen, 2);
        assert!(dockerfiles_in(&archive, &[])
            .unwrap()
            .contains("ghcr.io/a/b"));
    }
}
