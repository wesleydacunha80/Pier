//! Moving a service, with what is in its volumes, between this server and one
//! that runs an agent.
//!
//! 1. Look at both servers and refuse what cannot work. Nothing is touched.
//! 2. Get the images to the new server while the service still runs.
//! 3. Stop its containers without removing them.
//! 4. Copy each volume into a new one and compare what is in both.
//! 5. Start the copy and watch it.
//! 6. Only then write the new server to the database, in one transaction.
//!
//! Until that transaction any failure removes the copy and starts the same
//! containers again. After it the old containers go and their volumes stay,
//! until somebody has them removed: see [`remove_old_copy`]. Nothing else here
//! removes a volume that this module did not make.
//!
//! What is under way is in `service_moves` too, for a Pier that ended in the
//! middle: [`run_on_boot`].

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use tokio::process::Command;

use super::remote::{self, Outcome, Watch};
use super::remote_build::{self, Temp};
use super::{build, placement};
use crate::api::servers::AgentConn;
use crate::docker::stack_copy::{self, Ask, Container, Image, Mount, Step, Survey};
use crate::docker::{self, compose};
use crate::error::{AppError, AppResult};
use crate::i18n::{te, te_args};
use crate::state::SharedState;

/// Space that stays free on every disk that takes part.
const RESERVE: u64 = 2 * 1024 * 1024 * 1024;
/// How long the copy may take to come up, and has to run without a restart.
const START: Duration = Duration::from_secs(5 * 60);
const STEADY: Duration = Duration::from_secs(20);
const LOOK: Duration = Duration::from_secs(3);
const MAX_LOG: usize = 512 * 1024;

// ---------------------------------------------------------------------------
// What is under way
// ---------------------------------------------------------------------------

/// A move as the page sees it.
pub(crate) struct Live {
    cancel: AtomicBool,
    /// Decided: it cannot be cancelled any more.
    settled: AtomicBool,
    /// Only looks or cleans up: the service goes on as usual.
    aside: AtomicBool,
    log: Mutex<String>,
    servers: [String; 2],
}

impl Live {
    fn new(from: &str, to: &str) -> Arc<Self> {
        Arc::new(Self {
            cancel: AtomicBool::new(false),
            settled: AtomicBool::new(false),
            aside: AtomicBool::new(false),
            log: Mutex::new(String::new()),
            servers: [from.to_string(), to.to_string()],
        })
    }

    fn text(&self) -> MutexGuard<'_, String> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add(&self, text: &str) {
        let mut log = self.text();
        if log.len() + text.len() < MAX_LOG {
            log.push_str(text);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    async fn until_cancelled(&self) {
        while !self.cancelled() {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    async fn follow(&self, stream: Option<impl tokio::io::AsyncRead + Unpin>) {
        use tokio::io::AsyncBufReadExt;
        let Some(stream) = stream else { return };
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).await.unwrap_or(0) > 0 {
            self.add(&format!("{}\n", String::from_utf8_lossy(&line).trim_end()));
            line.clear();
        }
    }
}

static MOVING: LazyLock<Mutex<HashMap<String, Arc<Live>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn under_way() -> MutexGuard<'static, HashMap<String, Arc<Live>>> {
    MOVING.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn is_moving(service_id: &str) -> bool {
    under_way()
        .get(service_id)
        .is_some_and(|live| !live.aside.load(Ordering::SeqCst))
}

/// Whether a server is one end of a move.
pub(crate) fn uses_server(server_id: &str) -> bool {
    under_way()
        .values()
        .any(|live| live.servers.iter().any(|s| s == server_id))
}

/// Keeps a service in [`MOVING`].
struct Entry(String);

impl Entry {
    /// None while another one is under way: two would count on the same free
    /// space.
    fn first(service_id: &str, live: &Arc<Live>) -> Option<Self> {
        let mut map = under_way();
        if !map.is_empty() {
            return None;
        }
        map.insert(service_id.to_string(), live.clone());
        Some(Self(service_id.to_string()))
    }

    /// The same for work that leaves the running service alone.
    fn aside(service_id: &str, live: &Arc<Live>) -> Option<Self> {
        live.aside.store(true, Ordering::SeqCst);
        Self::first(service_id, live)
    }

    fn left_over(service_id: &str, live: &Arc<Live>) -> Self {
        under_way().insert(service_id.to_string(), live.clone());
        Self(service_id.to_string())
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        under_way().remove(&self.0);
    }
}

/// Passes on what an agent's job says.
struct Progress<'a> {
    live: &'a Live,
    /// Undoing a move is not to be cancelled.
    stoppable: bool,
}

impl Watch for Progress<'_> {
    fn log(&mut self, text: &str) {
        self.live.add(text);
    }

    fn cancelled(&self) -> bool {
        self.stoppable && self.live.cancelled()
    }
}

/// Runs the steps on this server.
struct Here<'a> {
    live: &'a Live,
    stoppable: bool,
}

impl stack_copy::Runner for Here<'_> {
    async fn run(
        &self,
        cmd: &mut Command,
        input: Option<&Path>,
        output: Option<&Path>,
    ) -> Result<(), String> {
        let stdin = match input {
            Some(path) => std::fs::File::open(path)
                .map(Stdio::from)
                .map_err(|e| format!("open copy: {e}"))?,
            None => Stdio::null(),
        };
        let stdout = match output {
            Some(path) => {
                let file = remote::create_private(path)
                    .await
                    .map_err(|e| format!("create copy: {e}"))?;
                Stdio::from(file.into_std().await)
            }
            None => Stdio::piped(),
        };
        cmd.stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| format!("start: {e}"))?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        let work = async {
            tokio::join!(self.live.follow(out), self.live.follow(err));
            child.wait().await
        };
        let status = tokio::select! {
            status = work => status.map_err(|e| format!("wait: {e}"))?,
            () = self.live.until_cancelled(), if self.stoppable => {
                return Err("cancelled".into());
            }
        };
        if status.success() {
            Ok(())
        } else {
            Err(format!("ended with {status}"))
        }
    }
}

// ---------------------------------------------------------------------------
// The two ends
// ---------------------------------------------------------------------------

/// One end of a move: this server, or one with an agent.
#[derive(Clone)]
struct End {
    id: String,
    agent: Option<AgentConn>,
}

fn local_id(db: &Connection) -> String {
    db.query_row(
        "SELECT id FROM servers WHERE is_local = 1 ORDER BY created_at ASC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .unwrap_or_default()
}

fn end_of(state: &SharedState, server_id: &str) -> AppResult<End> {
    let local = {
        let db = lock(state)?;
        (!placement::is_remote(&db, server_id)).then(|| local_id(&db))
    };
    if let Some(id) = local {
        return Ok(End { id, agent: None });
    }
    let conn = crate::api::servers::get_server_info(state, server_id)?;
    if conn.kind != "agent" {
        return Err(AppError::BadRequest(te(
            "errors.resources.server_not_an_agent",
        )));
    }
    Ok(End {
        id: server_id.to_string(),
        agent: Some(conn),
    })
}

fn lock(state: &SharedState) -> anyhow::Result<MutexGuard<'_, Connection>> {
    state.db.lock().map_err(|e| anyhow!("DB lock: {e}"))
}

/// What the database knows about the service.
#[derive(Clone)]
struct Facts {
    name: String,
    yaml: String,
    status: String,
    catalog_id: String,
    git: bool,
    strategy: String,
    sha: String,
    network: String,
    /// Its compose file is made by a generator, which writes the address the
    /// ports are opened on.
    generated: bool,
    is_app: bool,
    /// Scaled, a cluster, or run by another panel.
    spread: bool,
    public_port: bool,
    ports: Vec<u16>,
    domains: Vec<String>,
}

fn stack_of(name: &str) -> String {
    format!("pier-{}", name.to_lowercase().replace(' ', "-"))
}

fn facts(state: &SharedState, service_id: &str) -> AppResult<Facts> {
    let db = lock(state)?;
    let missing = || {
        AppError::NotFound(te_args(
            "errors.resources.resource_not_found",
            &[("id", service_id)],
        ))
    };
    let mut facts = db
        .query_row(
            "SELECT s.name, COALESCE(s.compose_content, ''), s.status, COALESCE(s.catalog_id, ''),
                    COALESCE(s.git_repo_url, '') <> '', COALESCE(s.build_strategy, 'dockerfile'),
                    COALESCE(s.last_deployed_sha, ''), COALESCE(n.name, ''),
                    COALESCE(s.cluster_mode, '') = 'cluster' OR s.owner_server_id IS NOT NULL
             FROM services s LEFT JOIN networks n ON n.id = s.network_id WHERE s.id = ?1",
            [service_id],
            |row| {
                Ok(Facts {
                    name: row.get(0)?,
                    yaml: row.get(1)?,
                    status: row.get(2)?,
                    catalog_id: row.get(3)?,
                    git: row.get(4)?,
                    strategy: row.get(5)?,
                    sha: row.get(6)?,
                    network: row.get(7)?,
                    spread: row.get(8)?,
                    generated: false,
                    is_app: false,
                    public_port: false,
                    ports: Vec::new(),
                    domains: Vec::new(),
                })
            },
        )
        .optional()?
        .ok_or_else(missing)?;
    facts.is_app = remote::is_app_in(&db, service_id);
    facts.spread |= build::scaled_replica_slots(&db, service_id).is_some()
        || placement::remote_servers_in(&db, service_id).len() > 1;
    facts.generated = state
        .catalog
        .iter()
        .find(|item| item.meta.id == facts.catalog_id)
        .is_some_and(|item| item.compose.is_none() && item.docker.is_some());
    let mut stmt = db.prepare(
        "SELECT host_port, is_public, protocol FROM port_allocations WHERE service_id = ?1",
    )?;
    let ports = stmt.query_map([service_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)? != 0,
            row.get::<_, String>(2)?,
        ))
    })?;
    for port in ports {
        let (port, public, protocol) = port?;
        facts.public_port |= public;
        if !protocol.eq_ignore_ascii_case("udp") {
            facts.ports.push(port as u16);
        }
    }
    let mut stmt =
        db.prepare("SELECT domain FROM domains WHERE service_id = ?1 AND is_generated = 0")?;
    for domain in stmt.query_map([service_id], |row| row.get(0))? {
        facts.domains.push(domain?);
    }
    Ok(facts)
}

/// What was found out before anything is touched.
pub(crate) struct Plan {
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    /// With their size, where Docker says it.
    pub volumes: Vec<(String, Option<u64>)>,
    source: Survey,
    target: Survey,
    /// Images that were built, and have to be built again over there.
    rebuild: bool,
    /// The agent had a folder for a stack of this name already.
    folder_there: bool,
}

/// A service on its way from one server to the other.
struct Move {
    id: String,
    state: SharedState,
    service_id: String,
    stack: String,
    facts: Facts,
    from: End,
    to: End,
    live: Arc<Live>,
}

impl Move {
    fn new(state: &SharedState, service_id: &str, to: &str) -> AppResult<Self> {
        let facts = facts(state, service_id)?;
        let from = {
            let db = lock(state)?;
            db.query_row(
                "SELECT COALESCE(server_id, '') FROM services WHERE id = ?1",
                [service_id],
                |row| row.get::<_, String>(0),
            )?
        };
        let (from, to) = (end_of(state, &from)?, end_of(state, to)?);
        // One of them is this server: volumes go through it either way.
        if from.agent.is_some() == to.agent.is_some() {
            return Err(AppError::BadRequest(te("errors.move.servers")));
        }
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            state: state.clone(),
            service_id: service_id.to_string(),
            stack: stack_of(&facts.name),
            live: Live::new(&from.id, &to.id),
            facts,
            from,
            to,
        })
    }

    fn say(&self, line: &str) {
        self.live.add(&format!("{line}\n"));
        self.save_log();
    }

    fn save_log(&self) {
        let log = self.live.text().clone();
        if let Ok(db) = self.state.db.lock() {
            let _ = db.execute(
                "UPDATE service_moves SET log = ?1 WHERE id = ?2",
                params![log, self.id],
            );
        }
    }

    /// Write one column of this move's row. An error stops the move: what is
    /// not written down cannot be undone after a crash.
    fn note(&self, column: &str, value: &dyn rusqlite::ToSql) -> Result<()> {
        let changed = lock(&self.state)?.execute(
            &format!("UPDATE service_moves SET {column} = ?1 WHERE id = ?2"),
            params![value, self.id],
        )?;
        if changed != 1 {
            bail!("the record of this move is gone");
        }
        Ok(())
    }

    fn progress(&self, stoppable: bool) -> Progress<'_> {
        Progress {
            live: &self.live,
            stoppable,
        }
    }

    fn still_wanted(&self) -> Result<()> {
        if self.live.cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }

    fn project(&self) -> String {
        stack_copy::project_of(&self.stack)
    }

    async fn survey(&self, end: &End, ask: &Ask) -> Result<Survey> {
        match &end.agent {
            Some(conn) => remote::survey(conn, ask).await,
            None => stack_copy::survey(ask, &self.state.config.data_dir)
                .await
                .map_err(|e| anyhow!(e)),
        }
    }

    async fn containers(&self, end: &End) -> Result<Vec<Container>> {
        let ask = Ask {
            project: self.project(),
            ..Default::default()
        };
        Ok(self.survey(end, &ask).await?.containers)
    }

    /// Carry out a step on one end. An error ends with what the step last said.
    async fn step(
        &self,
        end: &End,
        step: Step,
        input: Option<&Path>,
        output: Option<&Path>,
        stoppable: bool,
    ) -> Result<Outcome> {
        let before = self.live.text().len();
        let result = match &end.agent {
            Some(conn) => self.step_there(conn, &step, input, output, stoppable).await,
            None => self.step_here(&step, input, output, stoppable).await,
        };
        result.map_err(|e| {
            let log = self.live.text();
            remote::with_tail(e, log.get(before..).unwrap_or_default())
        })
    }

    async fn step_there(
        &self,
        conn: &AgentConn,
        step: &Step,
        input: Option<&Path>,
        output: Option<&Path>,
        stoppable: bool,
    ) -> Result<Outcome> {
        let job = remote::Job::new(conn);
        if let Some(file) = input {
            job.send_file(file).await?;
        }
        let logins = match step {
            Step::ImageFetch { digest, .. } => {
                remote::logins_for(&self.state, &self.service_id, digest)
            }
            _ => HashMap::new(),
        };
        let spec = serde_json::json!({
            "kind": "move",
            "stack_name": self.stack,
            "step": step,
            "registry_auth": logins,
        });
        let outcome = job.run(&spec, &mut self.progress(stoppable)).await?;
        if let Some(file) = output {
            job.fetch(&outcome, file).await?;
        }
        Ok(outcome)
    }

    async fn step_here(
        &self,
        step: &Step,
        input: Option<&Path>,
        output: Option<&Path>,
        stoppable: bool,
    ) -> Result<Outcome> {
        let scratch = Temp(remote::temp_file(&self.state, ".tar")?);
        let mut command = docker::docker_cmd(&self.state);
        let logins = self.logins_here();
        let config = logins
            .as_ref()
            .and_then(|map| docker::auth::write_docker_config(map).ok().flatten());
        if let (Step::ImageFetch { .. }, Some(dir)) = (step, &config) {
            command.env("DOCKER_CONFIG", dir.path());
        }
        let runner = Here {
            live: &self.live,
            stoppable,
        };
        let desk = stack_copy::Desk {
            input,
            output: output.unwrap_or(&scratch.0),
            scratch: &scratch.0,
            docker: command,
        };
        let content = stack_copy::carry_out(&runner, step, desk)
            .await
            .map_err(|e| anyhow!(e))?;
        Ok(content.map_or_else(Outcome::default, |c| Outcome {
            size: c.bytes,
            sha256: c.sha256,
        }))
    }

    fn logins_here(&self) -> compose::ComposeAuth {
        let db = self.state.db.lock().ok()?;
        docker::auth::auth_map_for_service(&db, &self.service_id)
            .ok()
            .filter(|map| !map.is_empty())
    }

    // -----------------------------------------------------------------------
    // 1. Looking
    // -----------------------------------------------------------------------

    async fn plan(&self) -> Result<Plan> {
        for end in [&self.from, &self.to] {
            if let Some(conn) = &end.agent {
                remote::require_moves(conn).await?;
            }
        }
        let project = self.project();
        let source = self
            .survey(
                &self.from,
                &Ask {
                    project: project.clone(),
                    sizes: true,
                    ..Default::default()
                },
            )
            .await?;
        let mut blockers = Vec::new();
        let mut warnings = Vec::new();
        let facts = &self.facts;
        if facts.spread {
            blockers.push(te("errors.move.spread"));
        }
        if facts.public_port {
            blockers.push(te("errors.move.public_port"));
        }
        if project.is_empty()
            || facts.yaml.trim().is_empty()
            || facts.yaml.lines().any(|line| line.starts_with("name:"))
        {
            blockers.push(te("errors.move.no_compose"));
        }
        if !source.containers.iter().any(|c| c.running) {
            blockers.push(te("errors.move.not_running"));
        }
        let volumes = examine(&source, &project, &mut blockers);
        let taken = crate::api::resources::check_stack_name(
            &self.state,
            &self.service_id,
            &self.stack,
            &[self.to.id.as_str()],
            true,
        );
        if let Err(AppError::Conflict(reason)) = taken {
            blockers.push(reason);
        }

        let target = self
            .survey(
                &self.to,
                &Ask {
                    project,
                    volumes: volumes.clone(),
                    names: source.containers.iter().map(|c| c.name.clone()).collect(),
                    ports: facts.ports.clone(),
                    images: source.containers.iter().map(|c| c.image.clone()).collect(),
                    sizes: false,
                },
            )
            .await?;
        conflicts(&target, &volumes, &mut blockers);
        let others = other_images(&source, &target, &self.project());
        if !others.is_empty() {
            blockers.push(te_args(
                "errors.move.image_there",
                &[("names", &others.join(", "))],
            ));
        }

        let folder_there = match &self.to.agent {
            Some(conn) => remote::containers(conn, &self.stack).await?["present"] == true,
            None => true,
        };
        let rebuild = self.rebuild(&source, &target, &mut blockers);
        let sizes: Vec<(String, Option<u64>)> = volumes
            .into_iter()
            .map(|name| {
                let size = source.volumes.get(&name).and_then(|v| v.size);
                (name, size)
            })
            .collect();
        let unknown: Vec<&str> = sizes
            .iter()
            .filter(|(_, size)| size.is_none())
            .map(|(name, _)| name.as_str())
            .collect();
        if !unknown.is_empty() {
            blockers.push(te_args(
                "errors.move.no_size",
                &[("names", &unknown.join(", "))],
            ));
        }
        self.room(&source, &target, &sizes, &mut blockers);
        if !sizes.is_empty() {
            warnings.push(te("errors.move.warn_attributes"));
        }

        if !facts.domains.is_empty() {
            warnings.push(te_args(
                "errors.move.warn_domains",
                &[("domains", &facts.domains.join(", "))],
            ));
        }
        if facts.generated && self.to.agent.is_some() && !facts.ports.is_empty() {
            let ports: Vec<String> = facts.ports.iter().map(u16::to_string).collect();
            warnings.push(te_args(
                "errors.move.warn_ports",
                &[("ports", &ports.join(", "))],
            ));
        }
        warnings.push(te("errors.move.warn_names"));
        Ok(Plan {
            blockers,
            warnings,
            volumes: sizes,
            source,
            target,
            rebuild,
            folder_there,
        })
    }

    /// Whether images have to be built again, for another processor.
    fn rebuild(&self, source: &Survey, target: &Survey, blockers: &mut Vec<String>) -> bool {
        let project = self.project();
        let built: BTreeSet<&str> = source
            .containers
            .iter()
            .filter(|c| was_built(&c.image, &project))
            .map(|c| c.image.as_str())
            .collect();
        if source.arch == target.arch || built.is_empty() {
            return false;
        }
        let facts = &self.facts;
        let from_git = facts.git
            && matches!(facts.strategy.as_str(), "dockerfile" | "railpack")
            && !facts.sha.is_empty();
        let pasted = !facts.git && facts.catalog_id == "dockerfile";
        if built.len() > 1 || !(from_git || pasted) {
            blockers.push(te_args(
                "errors.move.other_processor",
                &[("from", &source.arch), ("to", &target.arch)],
            ));
        }
        true
    }

    /// Refuse what would fill a disk. Each volume passes through this server's
    /// disk and the agent's, one at a time.
    fn room(
        &self,
        source: &Survey,
        target: &Survey,
        sizes: &[(String, Option<u64>)],
        blockers: &mut Vec<String>,
    ) {
        let volumes: u64 = sizes.iter().filter_map(|(_, size)| *size).sum();
        let largest = sizes.iter().filter_map(|(_, size)| *size).max();
        let mut seen = BTreeSet::new();
        let images: u64 = source
            .containers
            .iter()
            .filter(|c| seen.insert(c.image_id.as_str()))
            .map(|c| c.image_size)
            .sum();
        // The copy on its way, and the one read back to compare.
        let passing = largest.unwrap_or(0).saturating_mul(2).max(images);
        for (survey, kept) in [(source, 0), (target, volumes.saturating_add(images))] {
            if let Some((need, free)) = short(survey, kept, passing) {
                let key = if std::ptr::eq(survey, target) {
                    "errors.move.no_room_there"
                } else {
                    "errors.move.no_room_here"
                };
                blockers.push(te_args(key, &[("need", &gb(need)), ("free", &gb(free))]));
            }
        }
    }

    // -----------------------------------------------------------------------
    // 2. Images
    // -----------------------------------------------------------------------

    async fn images(&self, plan: &Plan) -> Result<()> {
        let same_arch = plan.source.arch == plan.target.arch;
        let project = self.project();
        let mut seen = BTreeSet::new();
        let mut whole: Vec<String> = Vec::new();
        for container in &plan.source.containers {
            let image = &container.image;
            if !seen.insert(image.as_str()) {
                continue;
            }
            self.still_wanted()?;
            let there = plan.target.images.get(image);
            if there.is_some_and(|i| is_image_of(i, container)) {
                self.say(&format!("{image} is there already."));
                continue;
            }
            let built = was_built(image, &project);
            if built && plan.rebuild {
                self.build(image).await?;
                continue;
            }
            if let Some(digest) = container.digests.first().filter(|_| !built) {
                self.say(&format!("Getting {image}..."));
                let fetch = Step::ImageFetch {
                    digest: digest.clone(),
                    reference: image.clone(),
                    arch: plan.target.arch.clone(),
                };
                let got = self.step(&self.to, fetch, None, None, true).await;
                self.still_wanted()?;
                let Err(e) = got else { continue };
                self.say(&format!("Not found by its digest: {e}"));
            }
            if same_arch && container.current && !image.contains('@') {
                whole.push(image.clone());
            } else {
                // Not whatever its name means today: that can be a version
                // which converts the data, or cannot read it.
                bail!(
                    "the version of {image} that runs cannot be got for the new server. \
                     Deploy the service again first."
                );
            }
        }
        if whole.is_empty() {
            return Ok(());
        }
        self.say(&format!("Copying {}...", whole.join(", ")));
        let file = Temp(remote::temp_file(&self.state, ".tar")?);
        let out = Step::ImagesOut { images: whole };
        self.step(&self.from, out, None, Some(&file.0), true)
            .await?;
        self.still_wanted()?;
        self.step(&self.to, Step::ImagesIn, Some(&file.0), None, true)
            .await?;
        Ok(())
    }

    async fn build(&self, image: &str) -> Result<()> {
        self.say(&format!("Building {image} for the other processor..."));
        if self.facts.git {
            self.build_from_git(image).await
        } else {
            self.build_pasted().await
        }
    }

    async fn build_pasted(&self) -> Result<()> {
        let (yaml, _) = self.yaml().await;
        if let Some(conn) = &self.to.agent {
            return self.up_there(conn, &yaml, true).await;
        }
        let dir = self.state.config.data_dir.join("stacks").join(&self.stack);
        tokio::fs::write(dir.join("docker-compose.yml"), &yaml).await?;
        let mut cmd = Command::new("docker");
        cmd.args(["compose", "-f", "docker-compose.yml", "build"])
            .current_dir(&dir)
            .env("BUILDKIT_PROGRESS", "plain");
        let runner = Here {
            live: &self.live,
            stoppable: true,
        };
        stack_copy::Runner::run(&runner, &mut cmd, None, None)
            .await
            .map_err(|e| anyhow!("build: {e}"))
    }

    /// From the commit that runs, and no other: its data may not fit a newer
    /// version of the app.
    async fn build_from_git(&self, image: &str) -> Result<()> {
        let state = &self.state;
        let svc = super::service_info(state, &self.service_id).context("the service is gone")?;
        let url = super::resolve_clone_url(state, &svc).await?;
        let branch = svc
            .git_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .unwrap_or("main");
        let repo = Folder(remote::temp_file(state, "-source")?);
        let key = super::deploy_key_path_for(state, &self.stack);
        build::clone_repo(&url, branch, &repo.0, key.as_deref()).await?;
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo.0)
            .output()
            .await?;
        if String::from_utf8_lossy(&head.stdout).trim() != self.facts.sha {
            bail!(te("errors.move.newer_commit"));
        }

        if let Some(conn) = &self.to.agent {
            let run = remote_build::Run {
                state,
                conn,
                service_id: &self.service_id,
                svc: &svc,
                stack_name: &self.stack,
                image_tag: image,
                repo_dir: &repo.0,
                no_cache: false,
            };
            return run.image(&mut self.progress(true)).await;
        }
        let context = super::service_context_dir(&repo.0, svc.root_path.as_deref())?;
        if self.facts.strategy == "railpack" {
            let _permit = state
                .railpack_build_semaphore
                .clone()
                .acquire_owned()
                .await?;
            let vars = build::parse_kv_lines(svc.build_env_vars.as_deref());
            let live = self.live.clone();
            let log = move |line: Option<&str>| {
                if let Some(line) = line {
                    live.add(&format!("{line}\n"));
                }
            };
            return build::railpack_build(
                &context,
                image,
                &vars,
                svc.start_cmd.as_deref(),
                false,
                log,
            )
            .await;
        }
        let log = build::docker_build(
            &state.docker,
            &context,
            "Dockerfile",
            image,
            self.logins_here(),
            false,
        )
        .await?;
        self.live.add(&log);
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 3 and 4. The data
    // -----------------------------------------------------------------------

    /// Copy one volume into a new one, and read that back.
    async fn volume(&self, name: &str, plan: &Plan) -> Result<()> {
        let container = plan
            .source
            .containers
            .iter()
            .find(|c| c.mounts.iter().any(|m| m.name == name))
            // Any image will do to hold it.
            .or(plan.source.containers.first())
            .context("no container has the volume")?;
        self.say(&format!("Copying the volume {name}..."));
        let file = Temp(remote::temp_file(&self.state, ".tar")?);
        let out = Step::VolumeOut {
            volume: name.to_string(),
            image: container.image_id.clone(),
        };
        self.step(&self.from, out, None, Some(&file.0), true)
            .await?;
        self.still_wanted()?;
        let sent = stack_copy::content_of(&file.0)
            .await
            .map_err(|e| anyhow!(e))?;

        // By name: ids are not the same on every server.
        let image = container.image.clone();
        let labels = plan
            .source
            .volumes
            .get(name)
            .map(|v| v.labels.clone())
            .unwrap_or_default();
        let take = Step::VolumeIn {
            volume: name.to_string(),
            image: image.clone(),
            labels,
            move_id: self.id.clone(),
        };
        self.step(&self.to, take, Some(&file.0), None, true).await?;
        drop(file);
        self.still_wanted()?;
        let read = Step::VolumeContent {
            volume: name.to_string(),
            image,
        };
        let got = self.step(&self.to, read, None, None, true).await?;
        if got.sha256 != sent.sha256 {
            bail!("the copy of {name} is not the same as the original");
        }
        self.say(&format!(
            "{name}: {} files and folders, {} bytes. Names, owners, permissions and content are \
             the same on both servers.",
            sent.entries, sent.bytes
        ));
        Ok(())
    }

    /// Nothing may have written to the originals while they were copied.
    async fn source_still_stopped(&self, plan: &Plan, stopped: &[Container]) -> Result<()> {
        let ask = Ask {
            project: self.project(),
            volumes: plan.volumes.iter().map(|(name, _)| name.clone()).collect(),
            ..Default::default()
        };
        let now = self.survey(&self.from, &ask).await?;
        for before in stopped {
            let same = now.containers.iter().find(|c| c.id == before.id);
            if same.is_none_or(|c| c.running || c.started_at != before.started_at) {
                bail!("{} was started or removed during the copy", before.name);
            }
        }
        let known: BTreeSet<&str> = stopped.iter().map(|c| c.id.as_str()).collect();
        for (name, _) in &plan.volumes {
            let volume = now.volumes.get(name).context("a volume is gone")?;
            if volume.used_by.iter().any(|id| !known.contains(id.as_str())) {
                bail!("another container took the volume {name} during the copy");
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 5. The copy runs
    // -----------------------------------------------------------------------

    /// The compose file for the new server: what runs, and what is stored.
    async fn yaml(&self) -> (String, String) {
        let state = &self.state;
        let yaml = &self.facts.yaml;
        if self.to.agent.is_none() {
            return docker::prepare_arriving_stack(
                state,
                &self.service_id,
                &self.stack,
                yaml,
                &self.facts.network,
            )
            .await;
        }
        if self.facts.is_app {
            let yaml = remote::prepare(state, &self.service_id, yaml);
            return (yaml.clone(), yaml);
        }
        let yaml = super::apply_pier_networks(yaml, super::PIER_NET);
        let yaml = if self.facts.generated {
            open_ports(&yaml)
        } else {
            yaml
        };
        (remote::with_mesh(state, &yaml), yaml)
    }

    async fn up_there(&self, conn: &AgentConn, yaml: &str, build_only: bool) -> Result<()> {
        let source = placement::pasted_source(&self.state, &self.service_id, &self.stack)?;
        let source = source.map(Temp);
        let up = remote::Up {
            source: source.as_ref().map(|file| file.0.clone()),
            built: !build_only,
            build_only,
            ..Default::default()
        };
        let before = self.live.text().len();
        remote::trial_up(
            &self.state,
            conn,
            &self.service_id,
            &self.stack,
            yaml,
            &up,
            &mut self.progress(true),
        )
        .await
        .map_err(|e| {
            let log = self.live.text();
            remote::with_tail(e, log.get(before..).unwrap_or_default())
        })
    }

    async fn start_copy(&self, yaml: &str) -> Result<()> {
        if let Some(conn) = &self.to.agent {
            return self.up_there(conn, yaml, false).await;
        }
        let auth = self.logins_here();
        let log = compose::deploy_stack(&self.stack, yaml, &self.state.config, auth).await?;
        self.live.add(&log);
        Ok(())
    }

    /// Wait until the copy does what the original did. Returns the name of its
    /// first container.
    async fn watch_copy(&self, plan: &Plan) -> Result<String> {
        let wanted: Vec<&Container> = plan
            .source
            .containers
            .iter()
            .filter(|c| c.running)
            .collect();
        let volumes: BTreeSet<&str> = plan.volumes.iter().map(|(name, _)| name.as_str()).collect();
        let begun = Instant::now();
        let mut steady: Option<(Instant, Vec<String>)> = None;
        let mut last = String::from("no answer");
        while begun.elapsed() < START {
            self.still_wanted()?;
            // One question without an answer is no verdict.
            match self.containers(&self.to).await {
                Ok(found) => match judge(&wanted, &found, &volumes) {
                    Verdict::Runs(starts) => {
                        let since = match &steady {
                            Some((since, before)) if *before == starts => *since,
                            _ => Instant::now(),
                        };
                        if since.elapsed() >= STEADY {
                            let name = found
                                .iter()
                                .find(|c| c.running)
                                .map(|c| c.name.clone())
                                .unwrap_or_default();
                            return Ok(name);
                        }
                        steady = Some((since, starts));
                    }
                    Verdict::NotYet(reason) => {
                        steady = None;
                        last = reason;
                    }
                    Verdict::Never(reason) => bail!(reason),
                },
                Err(e) => last = e.to_string(),
            }
            tokio::time::sleep(LOOK).await;
        }
        bail!("the service did not come up on the new server: {last}")
    }

    // -----------------------------------------------------------------------
    // 6. The decision
    // -----------------------------------------------------------------------

    fn commit(&self, yaml: &str, container: &str, plan: &Plan) -> Result<()> {
        let db = lock(&self.state)?;
        // With the lock held: whoever cancels later is told it is too late.
        self.still_wanted()?;
        // One can have become a panel of its own meanwhile.
        for end in [&self.from, &self.to] {
            crate::api::detached::require_attached(&db, &end.id).map_err(|e| anyhow!("{e}"))?;
        }
        let tx = db.unchecked_transaction()?;
        let to = Some(self.to.id.as_str()).filter(|id| !id.is_empty());
        let service = tx.execute(
            "UPDATE services SET server_id = ?1, compose_content = ?2, container_id = ?3,
                    status = 'running', updated_at = datetime('now') WHERE id = ?4",
            params![to, yaml, container, self.service_id],
        )?;
        let row = tx.execute(
            "UPDATE service_moves SET phase = 'moved', dirty = 0, old_copy = ?1 WHERE id = ?2",
            params![!plan.volumes.is_empty(), self.id],
        )?;
        if service != 1 || row != 1 {
            bail!("the service was deleted during the move");
        }
        tx.commit()?;
        self.live.settled.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Everything up to the decision. `Err` means the service still belongs to
    /// the old server, and what was done has to be undone.
    async fn carry(&self, plan: &Plan) -> Result<()> {
        self.note("dirty", &if plan.folder_there { 2 } else { 1 })?;
        self.images(plan).await?;
        self.still_wanted()?;

        let running: Vec<String> = plan
            .source
            .containers
            .iter()
            .filter(|c| c.running)
            .map(|c| c.id.clone())
            .collect();
        self.note("containers", &serde_json::to_string(&running)?)?;
        self.say("Stopping the service. It is down from here on.");
        let halt = Step::Halt {
            containers: running,
        };
        self.step(&self.from, halt, None, None, false).await?;
        // From now on nothing about them may change.
        let after = Ask {
            project: self.project(),
            sizes: true,
            ..Default::default()
        };
        let after = self.survey(&self.from, &after).await?;
        // The images took a while, and it ran until now.
        let mut found = Vec::new();
        let volumes = examine(&after, &self.project(), &mut found);
        if !found.is_empty() {
            bail!(found.join("\n"));
        }
        if !volumes.iter().eq(plan.volumes.iter().map(|(name, _)| name)) {
            bail!("the volumes of the service changed before it was stopped");
        }
        let stopped = after.containers;
        let same = stopped.len() == plan.source.containers.len()
            && plan
                .source
                .containers
                .iter()
                .all(|before| stopped.iter().any(|c| c.id == before.id && !c.running));
        if !same {
            bail!("the containers of the service changed before they were stopped");
        }

        for (name, _) in &plan.volumes {
            self.still_wanted()?;
            self.volume(name, plan).await?;
        }
        self.source_still_stopped(plan, &stopped).await?;
        self.still_wanted()?;

        self.say("Starting the service on the new server...");
        let (yaml, stored) = self.yaml().await;
        self.start_copy(&yaml).await?;
        self.say("Checking that it runs...");
        let container = self.watch_copy(plan).await?;
        // A restart of the old server can have started them again.
        self.source_still_stopped(plan, &stopped).await?;
        self.commit(&stored, &container, plan)
    }

    async fn run(self, plan: Plan) {
        match self.carry(&plan).await {
            Ok(()) => self.finish().await,
            Err(e) => self.undo(&e.to_string(), true).await,
        }
    }

    // -----------------------------------------------------------------------
    // After it
    // -----------------------------------------------------------------------

    /// The service is on the new server. What is left does not decide anything:
    /// a failure is written down and the rest goes on.
    async fn finish(&self) {
        self.live.settled.store(true, Ordering::SeqCst);
        self.say("It runs there: the service belongs to the new server now.");
        if let Err(e) = self.point_domains().await {
            self.say(&format!("Updating the domains failed: {e}"));
        }
        self.drop_old_route().await;

        let mut down = Err(anyhow!("not tried"));
        for wait in [0, 5, 30] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            down = self.down_old().await;
            if down.is_ok() {
                break;
            }
        }
        if let Err(e) = down {
            self.say(&format!(
                "The old containers are stopped, but were not removed: {e}. Pier tries again later."
            ));
            if let Err(e) = self.note("old_up", &1) {
                tracing::error!("Old containers of {} stay: {e}", self.stack);
            }
        }
        if self.to.agent.is_none() {
            super::persist_container_name(&self.state, &self.service_id, &self.stack).await;
            crate::proxy::reconcile_service_networks(&self.state, &self.service_id).await;
        }
        crate::healing::sleep::mark_awake(&self.state, &self.service_id);
        self.say("Done. The data on the old server was not touched.");
        self.close("done", None);
    }

    async fn point_domains(&self) -> Result<()> {
        let ip = match &self.to.agent {
            // Not the address of the tunnel its agent may be reached at.
            Some(_) => lock(&self.state)?.query_row(
                "SELECT host FROM servers WHERE id = ?1",
                [&self.to.id],
                |row| row.get::<_, String>(0),
            )?,
            None => crate::api::domains::get_server_ip(&self.state)
                .await
                .map_err(|e| anyhow!("{e}"))?,
        };
        {
            let db = lock(&self.state)?;
            let mut stmt = db.prepare(
                "SELECT id, domain FROM domains WHERE service_id = ?1 AND is_generated = 1",
            )?;
            let rows: Vec<(String, String)> = stmt
                .query_map([&self.service_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            for (id, domain) in rows {
                if let Some(moved) = at_address(&domain, &ip) {
                    db.execute(
                        "UPDATE domains SET domain = ?1, ssl_status = 'pending',
                                updated_at = datetime('now') WHERE id = ?2",
                        params![moved, id],
                    )?;
                }
            }
        }
        let routed: i64 = lock(&self.state)?.query_row(
            "SELECT COUNT(*) FROM domains WHERE service_id = ?1",
            [&self.service_id],
            |row| row.get(0),
        )?;
        if routed > 0 {
            crate::api::domains::regenerate_for_service_routed(&self.state, &self.service_id)
                .await
                .map_err(|e| anyhow!("{e}"))?;
        }
        Ok(())
    }

    async fn drop_old_route(&self) {
        if let Err(e) = self.old_route_gone().await {
            self.say(&format!("The old route was not removed: {e}"));
        }
    }

    async fn old_route_gone(&self) -> Result<()> {
        match &self.from.agent {
            Some(conn) => {
                let path = format!("traefik/dynamic/{}.yml", self.service_id);
                crate::api::domains::agent_file_op(conn, &path, "", true)
                    .await
                    .map_err(|e| anyhow!("{e}"))
            }
            None => crate::proxy::config::remove_domain_config(
                &self.state.config.data_dir,
                &self.service_id,
            ),
        }
    }

    /// Remove the stopped containers. Their volumes stay.
    async fn down_old(&self) -> Result<()> {
        match &self.from.agent {
            Some(conn) => {
                placement::agent_down(conn, &self.stack)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
            }
            None => {
                compose::down_stack(&self.stack, &self.state.config).await?;
            }
        }
        let left = self.containers(&self.from).await?;
        if !left.is_empty() {
            bail!("{} containers are still there", left.len());
        }
        Ok(())
    }

    /// Wait until the old server answers: without it nothing can be started.
    async fn reach_source(&self) {
        let begun = Instant::now();
        let mut told = false;
        while begun.elapsed() < Duration::from_secs(60 * 60) {
            let asked = tokio::time::timeout(LOOK * 10, self.containers(&self.from)).await;
            if matches!(asked, Ok(Ok(_))) {
                return;
            }
            if !told {
                told = true;
                self.say("The old server does not answer. Waiting for it, up to an hour...");
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }

    /// Take the copy away and start the original again. `own`: by the process
    /// that made the copy, see [`Self::clean_target`].
    async fn undo(&self, reason: &str, own: bool) {
        self.live.settled.store(true, Ordering::SeqCst);
        self.say(&format!("Failed: {reason}"));
        self.say("Going back to the old server...");
        self.reach_source().await;
        if let Err(e) = self.clean_target(own).await {
            self.say(&format!(
                "A part of the copy may still be on the new server: {e}"
            ));
        }
        let back = self.start_original().await;
        if let Err(e) = &back {
            self.say(&format!("The service did not start again: {e}"));
        }
        self.say(if back.is_ok() {
            "The service is on the old server, as before."
        } else {
            "The service still belongs to the old server. Its data was not touched: start it there."
        });
        if let Ok(db) = self.state.db.lock() {
            let status = if back.is_ok() { "running" } else { "stopped" };
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![status, self.service_id],
            );
        }
        self.close("failed", Some(reason));
    }

    /// Remove what this move put on the new server, and nothing else: volumes
    /// only with its own label. Unless `own`, the record of the move can be
    /// older than what happened since: a restored backup of Pier.
    async fn clean_target(&self, own: bool) -> Result<()> {
        let (dirty, volumes): (i64, String) = lock(&self.state)?.query_row(
            "SELECT dirty, volumes FROM service_moves WHERE id = ?1",
            [&self.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if dirty == 0 {
            return Ok(());
        }
        if !own && !self.lives_here().await? {
            bail!("the old server has no containers of it, so what is there may be the only one");
        }
        match &self.to.agent {
            // Its folder may hold more than this move put there.
            Some(conn) if dirty == 2 => {
                placement::agent_down(conn, &self.stack)
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
            }
            Some(conn) => {
                crate::api::resources::agent_teardown(conn, &self.stack, &self.service_id, false)
                    .await?;
            }
            None => {
                // An error means there is no such stack.
                let _ = compose::down_stack(&self.stack, &self.state.config).await;
            }
        }
        let left = self.containers(&self.to).await?;
        if !left.is_empty() {
            bail!("{} containers are still there", left.len());
        }
        let drop = Step::VolumesDrop {
            volumes: serde_json::from_str(&volumes)?,
            move_id: Some(self.id.clone()),
        };
        self.step(&self.to, drop, None, None, false).await?;
        self.note("dirty", &0)
    }

    /// The service's containers by the name it has now: it can have got another
    /// since the move.
    async fn by_name(&self, end: &End) -> Result<Vec<Container>> {
        let ask = Ask {
            project: stack_copy::project_of(&stack_of(&self.facts.name)),
            ..Default::default()
        };
        Ok(self.survey(end, &ask).await?.containers)
    }

    /// Whether the old server has the service's containers. A move that was not
    /// finished only stops them: without them, its record is not the last word.
    async fn lives_here(&self) -> Result<bool> {
        let recorded: String = lock(&self.state)?.query_row(
            "SELECT CASE phase WHEN 'working' THEN containers ELSE '[]' END
             FROM service_moves WHERE id = ?1",
            [&self.id],
            |row| row.get(0),
        )?;
        let recorded: Vec<String> = serde_json::from_str(&recorded)?;
        let found = self.by_name(&self.from).await?;
        Ok(if recorded.is_empty() {
            !found.is_empty()
        } else {
            found.iter().any(|c| recorded.contains(&c.id))
        })
    }

    async fn start_original(&self) -> Result<()> {
        let stopped: String = lock(&self.state)?.query_row(
            "SELECT containers FROM service_moves WHERE id = ?1",
            [&self.id],
            |row| row.get(0),
        )?;
        let stopped: Vec<String> = serde_json::from_str(&stopped)?;
        if stopped.is_empty() {
            return Ok(());
        }
        let resume = Step::Resume {
            containers: stopped.clone(),
        };
        let started = self.step(&self.from, resume, None, None, false).await;
        if let Err(e) = started {
            // Somebody cleaned stopped containers up. The compose file makes
            // the same ones, with the same volumes.
            self.say(&format!("Starting it from its compose file: {e}"));
            match placement::of(&self.state, &self.service_id) {
                Some(place) => {
                    place
                        .up(&self.state, &self.service_id, &self.stack, false)
                        .await?;
                }
                None => {
                    docker::deploy_service_stack(
                        &self.state,
                        &self.service_id,
                        &self.stack,
                        &self.facts.yaml,
                        self.logins_here(),
                    )
                    .await?;
                }
            }
        }
        let now = self.containers(&self.from).await?;
        if !now.iter().any(|c| c.running) {
            bail!("no container of it runs");
        }
        Ok(())
    }

    fn close(&self, phase: &str, error: Option<&str>) {
        let log = self.live.text().clone();
        let Ok(db) = self.state.db.lock() else {
            return;
        };
        let _ = db.execute(
            "UPDATE service_moves SET phase = ?1, error = ?2, log = ?3,
                    finished_at = datetime('now') WHERE id = ?4",
            params![phase, error, log, self.id],
        );
        let _ = db.execute(
            "UPDATE services SET migration_in_progress = 0 WHERE id = ?1",
            [&self.service_id],
        );
    }

    /// Try again to clean up after failed moves of this service to the same
    /// server, which would be in the way.
    async fn clean_failed(&self) -> Result<()> {
        let failed: Vec<String> = {
            let db = lock(&self.state)?;
            let mut stmt = db.prepare(
                "SELECT id FROM service_moves WHERE service_id = ?1 AND to_server = ?2
                 AND phase = 'failed' AND dirty <> 0",
            )?;
            let rows = stmt.query_map(params![self.service_id, self.to.id], |row| row.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for id in failed {
            settle(&self.state, &id, self.live.clone()).await?;
        }
        Ok(())
    }
}

/// What a move that is over could not do then: remove the part of a failed copy
/// from the new server, or the stopped containers from the old one.
async fn settle(state: &SharedState, id: &str, live: Arc<Live>) -> Result<()> {
    let (service_id, stack, from, to, failed, home) = {
        let db = lock(state)?;
        let row: (String, String, String, String, bool, String) = db.query_row(
            "SELECT m.service_id, m.stack_name, m.from_server, m.to_server, m.phase = 'failed',
                    COALESCE(s.server_id, '')
             FROM service_moves m JOIN services s ON s.id = m.service_id WHERE m.id = ?1",
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )?;
        let place = if row.4 { &row.3 } else { &row.2 };
        // Replicas went there meanwhile.
        if placement::remote_servers_in(&db, &row.0).contains(place) {
            bail!("the service runs on that server now");
        }
        row
    };
    let end = |id: &str| end_of(state, id).map_err(|e| anyhow!("{e}"));
    let home = end(&home)?;
    let place = end(if failed { &to } else { &from })?;
    if home.id == place.id {
        bail!("the service lives on that server now");
    }
    // Its containers would be taken for those of the move.
    crate::api::resources::check_stack_name(state, &service_id, &stack, &[place.id.as_str()], true)
        .map_err(|e| anyhow!("{e}"))?;
    let (from, to) = if failed { (home, place) } else { (place, home) };
    let this = Move {
        id: id.to_string(),
        state: state.clone(),
        facts: facts(state, &service_id).map_err(|e| anyhow!("{e}"))?,
        service_id,
        stack,
        from,
        to,
        live,
    };
    // The other containers can be replicas by now.
    if this.facts.spread {
        bail!("the service is on several servers now");
    }
    if failed {
        return this.clean_target(false).await;
    }
    if this.by_name(&this.to).await?.is_empty() {
        bail!("the service has no containers where it should run, so the old ones stay");
    }
    this.old_route_gone().await?;
    this.down_old().await?;
    this.note("old_up", &0)
}

/// A folder that goes away with this value.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// Paths of the host that are the same on every server.
const SHARED_PATHS: [&str; 4] = [
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/etc/localtime",
    "/etc/timezone",
];

/// The volumes to copy, and why the service cannot be moved.
fn examine(source: &Survey, project: &str, blockers: &mut Vec<String>) -> Vec<String> {
    let own: BTreeSet<&str> = source.containers.iter().map(|c| c.id.as_str()).collect();
    let mut volumes = BTreeSet::new();
    let mut folders = BTreeSet::new();
    let mut foreign = BTreeSet::new();
    let mut unnamed = BTreeSet::new();
    let mounts: Vec<&Mount> = source.containers.iter().flat_map(|c| &c.mounts).collect();
    // Those of the project that no container has now.
    let loose: Vec<Mount> = source
        .volumes
        .keys()
        .filter(|name| !mounts.iter().any(|m| m.name == **name) && !is_unnamed(name))
        .map(|name| Mount {
            kind: "volume".into(),
            name: name.clone(),
            ..Default::default()
        })
        .collect();
    for mount in mounts.into_iter().chain(&loose) {
        if mount.kind == "bind" {
            if !SHARED_PATHS.contains(&mount.source.as_str()) {
                folders.insert(mount.source.as_str());
            }
            continue;
        }
        if mount.kind != "volume" {
            continue;
        }
        let name = mount.name.as_str();
        let Some(volume) = source.volumes.get(name) else {
            foreign.insert(name);
            continue;
        };
        let label = |key: &str| volume.labels.get(key).map(String::as_str);
        // The image asks for it and the compose file does not name it: the
        // copy would not find it again.
        if label("com.docker.compose.volume").is_none()
            && (volume.labels.contains_key("com.docker.volume.anonymous") || is_unnamed(name))
        {
            if volume.size != Some(0) {
                unnamed.insert(mount.destination.as_str());
            }
            continue;
        }
        let ours = label("com.docker.compose.project") == Some(project)
            && volume.driver == "local"
            && volume.options.is_empty()
            && volume.used_by.iter().all(|id| own.contains(id.as_str()));
        if ours {
            volumes.insert(name.to_string());
        } else {
            foreign.insert(name);
        }
    }
    for (key, names) in [
        ("errors.move.folders", folders),
        ("errors.move.foreign_volumes", foreign),
        ("errors.move.unnamed_volumes", unnamed),
    ] {
        if !names.is_empty() {
            let names: Vec<&str> = names.into_iter().collect();
            blockers.push(te_args(key, &[("names", &names.join(", "))]));
        }
    }
    volumes.into_iter().collect()
}

/// Whether an image is the one a container on the other server was made from.
fn is_image_of(image: &Image, container: &Container) -> bool {
    image.id == container.image_id || image.digests.iter().any(|d| container.digests.contains(d))
}

/// Images the new server has under the same name, but not the same ones. On
/// another version the data could be converted, and replacing it would change
/// what other services there start with next time.
fn other_images(source: &Survey, target: &Survey, project: &str) -> Vec<String> {
    let mut others = BTreeSet::new();
    for container in &source.containers {
        let there = target.images.get(&container.image);
        if there.is_some_and(|i| !is_image_of(i, container))
            && !was_built(&container.image, project)
        {
            others.insert(container.image.clone());
        }
    }
    others.into_iter().collect()
}

fn is_unnamed(volume: &str) -> bool {
    volume.len() == 64 && volume.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What the new server already has under the same names.
fn conflicts(target: &Survey, volumes: &[String], blockers: &mut Vec<String>) {
    let there: Vec<&str> = volumes
        .iter()
        .filter(|name| target.volumes.contains_key(*name))
        .map(String::as_str)
        .collect();
    if !there.is_empty() {
        blockers.push(te_args(
            "errors.move.volumes_there",
            &[("names", &there.join(", "))],
        ));
    }
    let mut names: BTreeSet<&str> = target.taken_names.iter().map(String::as_str).collect();
    names.extend(target.containers.iter().map(|c| c.name.as_str()));
    if !names.is_empty() {
        let names: Vec<&str> = names.into_iter().collect();
        blockers.push(te_args(
            "errors.move.names_there",
            &[("names", &names.join(", "))],
        ));
    }
    if !target.taken_ports.is_empty() {
        let ports: Vec<String> = target.taken_ports.iter().map(u16::to_string).collect();
        blockers.push(te_args(
            "errors.move.ports_there",
            &[("ports", &ports.join(", "))],
        ));
    }
}

/// Compose and Pier name what they build after the stack, without a registry.
fn was_built(image: &str, project: &str) -> bool {
    !image.contains(['/', '@'])
        && image
            .strip_prefix(project)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '-', '_']))
}

/// Bytes needed and free on the disk that has too little. `kept` stays where
/// Docker keeps its data, `passing` only passes through.
fn short(survey: &Survey, kept: u64, passing: u64) -> Option<(u64, u64)> {
    let needs = match (survey.free_docker, survey.free_data) {
        (Some(docker), Some(_)) if survey.one_disk => {
            vec![(kept.saturating_add(passing), docker)]
        }
        (docker, data) => {
            let docker = docker.filter(|_| kept > 0).map(|free| (kept, free));
            docker
                .into_iter()
                .chain(data.map(|free| (passing, free)))
                .collect()
        }
    };
    needs
        .into_iter()
        .map(|(need, free)| (need.saturating_add(RESERVE), free))
        .find(|(need, free)| need > free)
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// The generator opens ports to this server only; on another one the panel and
/// other services come from outside.
fn open_ports(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len());
    for line in yaml.lines() {
        let entry = line.trim_start().strip_prefix("- ").unwrap_or_default();
        let address = entry.trim_start_matches(['"', '\'']);
        if address.starts_with("127.0.0.1:") {
            out.push_str(&line.replacen("127.0.0.1:", "0.0.0.0:", 1));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// A generated domain with another server's address in it.
fn at_address(domain: &str, ip: &str) -> Option<String> {
    ip.parse::<std::net::Ipv4Addr>().ok()?;
    let rest = domain.strip_suffix(".sslip.io")?;
    let mut parts: Vec<&str> = rest.split('.').collect();
    let name = parts.len().checked_sub(4).filter(|n| *n > 0)?;
    let old = parts.split_off(name).join(".");
    old.parse::<std::net::Ipv4Addr>().ok()?;
    (old != ip).then(|| format!("{}.{ip}.sslip.io", parts.join(".")))
}

#[derive(Debug, PartialEq)]
enum Verdict {
    /// With when each container started: a change means it was restarted.
    Runs(Vec<String>),
    NotYet(String),
    Never(String),
}

/// Compare the copy with the containers that ran before.
fn judge(wanted: &[&Container], found: &[Container], volumes: &BTreeSet<&str>) -> Verdict {
    let mut starts = Vec::new();
    for before in wanted {
        let Some(now) = found.iter().find(|c| c.service == before.service) else {
            return Verdict::NotYet(format!("{} is not there", before.name));
        };
        // With another volume, or none, it would run on an empty one.
        for mount in &before.mounts {
            if volumes.contains(mount.name.as_str())
                && !now
                    .mounts
                    .iter()
                    .any(|m| m.name == mount.name && m.destination == mount.destination)
            {
                return Verdict::Never(format!(
                    "{} does not have the volume {} at {}",
                    now.name, mount.name, mount.destination
                ));
            }
        }
        if now.restarts >= 3 {
            return Verdict::Never(format!(
                "{} keeps ending with code {}",
                now.name, now.exit_code
            ));
        }
        if !now.running || now.restarting {
            return Verdict::NotYet(format!(
                "{} does not run (code {})",
                now.name, now.exit_code
            ));
        }
        if before.health == "healthy" && now.health != "healthy" {
            return Verdict::NotYet(format!("{} is {}", now.name, now.health));
        }
        starts.push(now.started_at.clone());
    }
    Verdict::Runs(starts)
}

// ---------------------------------------------------------------------------
// Asked for
// ---------------------------------------------------------------------------

fn failed(e: anyhow::Error) -> AppError {
    AppError::OperationFailed(e.to_string())
}

fn busy() -> AppError {
    AppError::Conflict(te("errors.move.busy"))
}

/// Say what moving the service to `to` takes, and what is in the way.
pub(crate) async fn check(state: &SharedState, service_id: &str, to: &str) -> AppResult<Plan> {
    let this = Move::new(state, service_id, to)?;
    let _entry = Entry::aside(service_id, &this.live).ok_or_else(busy)?;
    this.clean_failed().await.map_err(failed)?;
    this.plan().await.map_err(failed)
}

/// Start moving the service to `to`. Goes on in the background.
pub(crate) async fn start(state: &SharedState, service_id: &str, to: &str) -> AppResult<()> {
    let this = Move::new(state, service_id, to)?;
    let entry = Entry::first(service_id, &this.live).ok_or_else(busy)?;
    let deploying = || AppError::Conflict(te("errors.resources.service_is_deploying"));
    let guard = crate::healing::guard::try_lock(service_id).ok_or_else(deploying)?;
    // A deploy that was cancelled goes on to its end, and starts what it built.
    if super::pipeline_runs(service_id) {
        return Err(deploying());
    }
    if this.facts.status != "running" {
        return Err(if this.facts.status == "deploying" {
            deploying()
        } else {
            AppError::BadRequest(te("errors.move.not_running"))
        });
    }
    if this.from.agent.is_none() {
        crate::healing::sleep::thaw(state, service_id).await;
    }
    this.clean_failed().await.map_err(failed)?;
    let plan = this.plan().await.map_err(failed)?;
    if !plan.blockers.is_empty() {
        return Err(AppError::BadRequest(plan.blockers.join("\n")));
    }

    {
        let db = lock(state)?;
        let tx = db.unchecked_transaction()?;
        // A deploy can have begun meanwhile.
        let claimed = tx.execute(
            "UPDATE services SET migration_in_progress = 1, status = 'deploying',
                    updated_at = datetime('now')
             WHERE id = ?1 AND status = 'running' AND COALESCE(migration_in_progress, 0) = 0
               AND COALESCE(compose_content, '') = ?2",
            params![service_id, this.facts.yaml],
        )?;
        if claimed != 1 {
            return Err(deploying());
        }
        let volumes: Vec<&str> = plan.volumes.iter().map(|(name, _)| name.as_str()).collect();
        tx.execute(
            "INSERT INTO service_moves (id, service_id, stack_name, from_server, to_server, volumes)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                this.id,
                service_id,
                this.stack,
                this.from.id,
                this.to.id,
                serde_json::to_string(&volumes).map_err(|e| anyhow!(e))?,
            ],
        )?;
        tx.commit()?;
    }
    crate::i18n::in_background(async move {
        let _held = (entry, guard);
        this.run(plan).await;
    });
    Ok(())
}

/// Ask the move to stop and go back. False when it is too late.
pub(crate) fn cancel(state: &SharedState, service_id: &str) -> AppResult<bool> {
    // The decision is taken with this lock held.
    let _db = lock(state)?;
    let map = under_way();
    let Some(live) = map.get(service_id) else {
        return Ok(false);
    };
    if live.settled.load(Ordering::SeqCst) {
        return Ok(false);
    }
    live.cancel.store(true, Ordering::SeqCst);
    Ok(true)
}

/// What the page shows: where the service can go, the move under way or the
/// last one, and what is left on other servers.
pub(crate) fn status(state: &SharedState, service_id: &str) -> AppResult<serde_json::Value> {
    let live = under_way().get(service_id).cloned();
    let db = lock(state)?;
    let own: String = db
        .query_row(
            "SELECT COALESCE(server_id, '') FROM services WHERE id = ?1",
            [service_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let away = placement::is_remote(&db, &own);
    let mut stmt = db.prepare(
        "SELECT id, name FROM servers WHERE is_local = ?1 AND (is_local = 1 OR kind = 'agent')
           AND detached_at IS NULL
         ORDER BY name",
    )?;
    let targets: Vec<serde_json::Value> = stmt
        .query_map([away], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "name": row.get::<_, String>(1)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    let last = db
        .query_row(
            "SELECT phase, log, error, started_at, finished_at FROM service_moves
             WHERE service_id = ?1 ORDER BY started_at DESC, rowid DESC LIMIT 1",
            [service_id],
            |row| {
                Ok(serde_json::json!({
                    "phase": row.get::<_, String>(0)?,
                    "log": row.get::<_, String>(1)?,
                    "error": row.get::<_, Option<String>>(2)?,
                    "started_at": row.get::<_, String>(3)?,
                    "finished_at": row.get::<_, Option<String>>(4)?,
                }))
            },
        )
        .optional()?;
    let mut last = last.unwrap_or_default();
    let active = live.is_some() && matches!(last["phase"].as_str(), Some("working" | "moved"));
    if let (true, Some(live)) = (active, &live) {
        last["log"] = live.text().clone().into();
    }
    let mut stmt = db.prepare(
        "SELECT m.id, v.name, m.volumes, m.finished_at FROM service_moves m
         JOIN servers v ON v.id = m.from_server
         WHERE m.service_id = ?1 AND m.old_copy = 1 AND m.phase IN ('done', 'failed')
         ORDER BY m.started_at",
    )?;
    let copies: Vec<serde_json::Value> = stmt
        .query_map([service_id], |row| {
            let volumes: String = row.get(2)?;
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "server": row.get::<_, String>(1)?,
                "volumes": serde_json::from_str::<Vec<String>>(&volumes).unwrap_or_default(),
                "moved_at": row.get::<_, Option<String>>(3)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    Ok(serde_json::json!({
        "targets": targets,
        "active": active,
        "can_cancel": active
            && live.is_some_and(|l| !l.settled.load(Ordering::SeqCst) && !l.cancelled()),
        "last": last,
        "old_copies": copies,
    }))
}

/// Why the service cannot be deleted yet: a server Pier still has keeps data of
/// it from before a move, or a part of a failed one. Gives the text's key.
pub(crate) fn left_behind(
    db: &Connection,
    service_id: &str,
) -> rusqlite::Result<Option<&'static str>> {
    let count = |sql: &str| db.query_row(sql, [service_id], |row| row.get::<_, i64>(0));
    if count(
        "SELECT COUNT(*) FROM service_moves m JOIN servers v ON v.id = m.from_server
         WHERE m.service_id = ?1 AND m.old_copy = 1",
    )? > 0
    {
        return Ok(Some("errors.move.old_copy_left"));
    }
    let parts = count(
        "SELECT COUNT(*) FROM service_moves m JOIN servers v ON v.id = m.to_server
         WHERE m.service_id = ?1 AND m.phase = 'failed' AND m.dirty <> 0",
    )?;
    Ok((parts > 0).then_some("errors.move.copy_left"))
}

/// Whether a stack name stands for what a move of another service left on a
/// server, or is about to put there. Compose would give its volumes to whoever
/// takes the name.
pub(crate) fn holds_name(db: &Connection, stack: &str, service_id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT COUNT(*) FROM service_moves m JOIN services s ON s.id = m.service_id
         WHERE m.stack_name = ?1 AND m.service_id <> ?2
           AND (((m.old_copy = 1 OR m.old_up = 1) AND m.from_server IN (SELECT id FROM servers))
                OR m.phase IN ('working', 'moved')
                OR (m.phase = 'failed' AND m.dirty <> 0
                    AND m.to_server IN (SELECT id FROM servers)))",
        params![stack, service_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n > 0)
}

/// Remove the data that stayed on the old server. Only ever because somebody
/// asked for exactly this.
pub(crate) async fn remove_old_copy(
    state: &SharedState,
    service_id: &str,
    move_id: &str,
) -> AppResult<()> {
    let (stack, from, volumes, own) = {
        let db = lock(state)?;
        db.query_row(
            "SELECT m.stack_name, m.from_server, m.volumes, COALESCE(s.server_id, '')
             FROM service_moves m JOIN services s ON s.id = m.service_id
             WHERE m.id = ?1 AND m.service_id = ?2 AND m.old_copy = 1
               AND m.phase IN ('done', 'failed')",
            params![move_id, service_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(te("errors.move.no_old_copy")))?
    };
    let volumes: Vec<String> = serde_json::from_str(&volumes).map_err(|e| anyhow!(e))?;
    let (from, to) = (end_of(state, &from)?, end_of(state, &own)?);
    // Where the service lives is where its only data is.
    if from.id == to.id {
        return Err(AppError::Conflict(te("errors.move.in_use_there")));
    }
    let this = Move {
        id: move_id.to_string(),
        state: state.clone(),
        service_id: service_id.to_string(),
        facts: facts(state, service_id)?,
        live: Live::new(&from.id, &to.id),
        stack,
        from,
        to,
    };
    let _entry = Entry::aside(service_id, &this.live).ok_or_else(busy)?;
    // By now the name, and with it the volumes, can be another service's.
    crate::api::resources::check_stack_name(
        state,
        service_id,
        &this.stack,
        &[this.from.id.as_str()],
        true,
    )?;

    let ask = Ask {
        volumes: volumes.clone(),
        ..Default::default()
    };
    let new = this.survey(&this.to, &ask).await.map_err(failed)?;
    if volumes.iter().any(|name| !new.volumes.contains_key(name)) {
        return Err(AppError::Conflict(te("errors.move.new_copy_missing")));
    }
    // The move could not remove them, if any are left. They are stopped.
    let left = this.containers(&this.from).await.map_err(failed)?;
    if left.iter().any(|c| c.running) {
        return Err(AppError::Conflict(te("errors.move.in_use_there")));
    }
    if !left.is_empty() {
        this.down_old().await.map_err(failed)?;
    }
    if let Err(e) = this.old_route_gone().await {
        tracing::warn!("The old route of {} was not removed: {e}", this.stack);
    }
    // Nor when it does not run there: this may be the copy that is needed.
    let new = this.by_name(&this.to).await.map_err(failed)?;
    if !new.iter().any(|c| c.running) {
        return Err(AppError::Conflict(te("errors.move.not_running_there")));
    }
    let old = this.survey(&this.from, &ask).await.map_err(failed)?;
    if old.volumes.values().any(|v| !v.used_by.is_empty()) {
        return Err(AppError::Conflict(te("errors.move.in_use_there")));
    }
    let drop = Step::VolumesDrop {
        volumes,
        move_id: None,
    };
    this.step(&this.from, drop, None, None, false)
        .await
        .map_err(failed)?;
    this.note("old_copy", &0)?;
    // The compose file and the variables too.
    if let Some(conn) = &this.from.agent {
        let gone =
            crate::api::resources::agent_teardown(conn, &this.stack, service_id, false).await;
        if let Err(e) = gone {
            tracing::warn!("Files of {} stay on {}: {e}", this.stack, conn.host);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// After a restart of Pier
// ---------------------------------------------------------------------------

/// Make a database from a backup forget what its moves left to do. They have
/// ended since, one way or the other, and what they would clean up can be the
/// live service by now.
pub(crate) fn forget_unfinished(db: &Connection) -> rusqlite::Result<()> {
    let known: i64 = db.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'service_moves'",
        [],
        |row| row.get(0),
    )?;
    if known == 0 {
        return Ok(());
    }
    db.execute_batch(
        "BEGIN;
         UPDATE services SET migration_in_progress = 0,
                status = CASE status WHEN 'deploying' THEN 'stopped' ELSE status END
          WHERE id IN (SELECT service_id FROM service_moves WHERE phase IN ('working', 'moved'));
         UPDATE service_moves SET phase = 'failed', finished_at = datetime('now'),
                error = 'Pier was restored from a backup made during this move'
          WHERE phase = 'working';
         UPDATE service_moves SET phase = 'done', finished_at = datetime('now')
          WHERE phase = 'moved';
         UPDATE service_moves SET dirty = 0, old_up = 0;
         COMMIT;",
    )
}

/// Undo the moves the previous process did not decide, and finish the others.
/// The services are held from the first moment: see [`is_moving`].
pub(crate) fn run_on_boot(state: SharedState) {
    clear_files(&state.config.data_dir);
    tokio::spawn(stack_copy::clear_holders());
    let left: Vec<(String, String, String, String, String, bool)> = {
        let Ok(db) = state.db.lock() else { return };
        db.prepare(
            "SELECT id, service_id, stack_name, from_server, to_server, phase = 'moved'
             FROM service_moves WHERE phase IN ('working', 'moved')",
        )
        .and_then(|mut stmt| {
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?;
            rows.collect()
        })
        .unwrap_or_else(|e| {
            tracing::error!("Moves left by a previous process: {e}");
            Vec::new()
        })
    };
    for (id, service_id, stack, from, to, moved) in left {
        let live = Live::new(&from, &to);
        live.settled.store(true, Ordering::SeqCst);
        let entry = Entry::left_over(&service_id, &live);
        let state = state.clone();
        tokio::spawn(async move {
            let _entry = entry;
            let _guard = crate::healing::guard::lock(&service_id).await;
            let ends = facts(&state, &service_id)
                .and_then(|f| Ok((f, end_of(&state, &from)?, end_of(&state, &to)?)));
            let (facts, from, to) = match ends {
                Ok(found) => found,
                Err(e) => {
                    // Its service or its server is gone. Held for ever, the
                    // service could not even be deleted.
                    tracing::error!("Move {id} of {service_id} cannot be settled: {e}");
                    if let Ok(db) = state.db.lock() {
                        let _ = db.execute(
                            "UPDATE service_moves SET phase = 'failed', error = ?1,
                                    finished_at = datetime('now') WHERE id = ?2",
                            params![e.to_string(), id],
                        );
                        let _ = db.execute(
                            "UPDATE services SET migration_in_progress = 0,
                                    status = CASE status WHEN 'deploying' THEN 'stopped'
                                                         ELSE status END WHERE id = ?1",
                            [&service_id],
                        );
                    }
                    return;
                }
            };
            let this = Move {
                id,
                state,
                service_id,
                stack,
                facts,
                from,
                to,
                live,
            };
            this.live.add(&this.earlier_log());
            docker::wait_ready(&this.state.docker, Duration::from_secs(5)).await;
            if moved {
                if matches!(this.by_name(&this.to).await, Ok(found) if found.is_empty()) {
                    this.say("The new server has no containers of the service. Look at both.");
                    this.close("failed", Some("Pier does not know where the service runs"));
                    return;
                }
                this.finish().await;
                return;
            }
            // Its server may be starting too.
            this.reach_source().await;
            // Without an answer nothing is known: then `undo` removes nothing,
            // and the rest is done once that server is back.
            if matches!(this.lives_here().await, Ok(false)) {
                // As after restoring a backup of Pier made during a move that
                // was finished: undoing it would remove the live service, and
                // so would cleaning up later.
                this.say(
                    "The old server does not have the containers this move stopped, so the new \
                     one may have the only copy. Nothing was changed on either: look at both.",
                );
                if let Err(e) = this.note("dirty", &0) {
                    tracing::error!("Move of {}: {e}", this.stack);
                }
                if let Ok(db) = this.state.db.lock() {
                    let _ = db.execute(
                        "UPDATE services SET status = 'stopped' WHERE id = ?1",
                        [&this.service_id],
                    );
                }
                this.close("failed", Some("Pier does not know where the service runs"));
                return;
            }
            this.undo("Pier was restarted during the move", false).await;
        });
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
            clean_leftovers(&state).await;
        }
    });
}

/// The archives of a process that ended in the middle: whole volumes.
fn clear_files(data_dir: &Path) {
    for entry in std::fs::read_dir(data_dir.join("tmp"))
        .into_iter()
        .flatten()
    {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".tar") {
            let _ = std::fs::remove_file(entry.path());
        } else if name.ends_with("-source") {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Finish what servers that did not answer then left open: see [`settle`].
async fn clean_leftovers(state: &SharedState) {
    let rows: Vec<(String, String, String, String)> = {
        let Ok(db) = state.db.lock() else { return };
        db.prepare(
            "SELECT m.id, m.service_id, m.from_server, m.to_server FROM service_moves m
             JOIN services s ON s.id = m.service_id
             JOIN servers v ON v.id = CASE m.phase WHEN 'failed' THEN m.to_server
                                                   ELSE m.from_server END
             WHERE (m.phase = 'failed' AND m.dirty <> 0) OR (m.phase = 'done' AND m.old_up <> 0)",
        )
        .and_then(|mut stmt| {
            let rows = stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
            rows.collect()
        })
        .unwrap_or_default()
    };
    for (id, service_id, from, to) in rows {
        let live = Live::new(&from, &to);
        let Some(_guard) = crate::healing::guard::try_lock(&service_id) else {
            continue;
        };
        let Some(_entry) = Entry::aside(&service_id, &live) else {
            continue;
        };
        if let Err(e) = settle(state, &id, live).await {
            tracing::warn!("Move {id} of {service_id} left something behind: {e}");
        }
    }
}

impl Move {
    fn earlier_log(&self) -> String {
        let Ok(db) = self.state.db.lock() else {
            return String::new();
        };
        db.query_row(
            "SELECT log FROM service_moves WHERE id = ?1",
            [&self.id],
            |row| row.get(0),
        )
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker::stack_copy::Volume;

    fn volume(project: &str, key: &str, used_by: &[&str]) -> Volume {
        Volume {
            driver: "local".into(),
            labels: [
                ("com.docker.compose.project", project),
                ("com.docker.compose.volume", key),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into(),
            size: Some(1000),
            used_by: used_by.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn mount(name: &str, destination: &str) -> Mount {
        Mount {
            kind: "volume".into(),
            name: name.into(),
            source: format!("/var/lib/docker/volumes/{name}/_data"),
            destination: destination.into(),
        }
    }

    fn database() -> Container {
        Container {
            id: "c1".into(),
            name: "pier-db".into(),
            service: "postgresql".into(),
            image: "postgres:18".into(),
            running: true,
            health: "healthy".into(),
            started_at: "t1".into(),
            mounts: vec![mount("pier-db_data", "/var/lib/postgresql")],
            ..Default::default()
        }
    }

    fn server() -> Survey {
        Survey {
            containers: vec![database()],
            volumes: [(
                "pier-db_data".to_string(),
                volume("pier-db", "data", &["c1"]),
            )]
            .into(),
            ..Default::default()
        }
    }

    fn problems(survey: &Survey) -> (Vec<String>, usize) {
        let mut blockers = Vec::new();
        let volumes = examine(survey, "pier-db", &mut blockers);
        (volumes, blockers.len())
    }

    #[test]
    fn a_volume_no_container_has_goes_too() {
        let mut s = server();
        let loose = "pier-db_backups".to_string();
        s.volumes
            .insert(loose.clone(), volume("pier-db", "backups", &[]));
        let both = vec![loose, "pier-db_data".to_string()];
        assert_eq!(problems(&s), (both, 0));
        // An unnamed one nobody has is not known to be of any use.
        s.volumes
            .insert("a".repeat(64), volume("pier-db", "x", &[]));
        assert_eq!(problems(&s).0.len(), 2);
    }

    #[test]
    fn another_version_of_an_image_is_not_taken() {
        let mut s = server();
        s.containers[0].image = "postgres:18".into();
        s.containers[0].image_id = "sha256:a".into();
        s.containers[0].digests = vec!["postgres@sha256:1".into()];
        let with = |id: &str, digest: &str| Survey {
            images: [(
                "postgres:18".to_string(),
                Image {
                    id: id.into(),
                    digests: vec![digest.into()],
                },
            )]
            .into(),
            ..Default::default()
        };
        let others = |target: &Survey| other_images(&s, target, "pier-db").len();
        assert_eq!(others(&Survey::default()), 0);
        assert_eq!(others(&with("sha256:a", "postgres@sha256:2")), 0);
        // The same for another processor.
        assert_eq!(others(&with("sha256:b", "postgres@sha256:1")), 0);
        assert_eq!(others(&with("sha256:b", "postgres@sha256:2")), 1);
    }

    #[test]
    fn a_restored_backup_leaves_the_servers_alone() {
        let db = Connection::open_in_memory().unwrap();
        // Of a Pier that did not know moves yet.
        forget_unfinished(&db).unwrap();
        db.execute_batch(
            "CREATE TABLE services (id TEXT, status TEXT, migration_in_progress INTEGER);
             CREATE TABLE service_moves (service_id TEXT, phase TEXT, dirty INTEGER,
                 old_copy INTEGER, old_up INTEGER, error TEXT, finished_at TEXT);
             INSERT INTO services VALUES ('a', 'deploying', 1), ('b', 'running', 1),
                 ('c', 'deploying', 0);
             INSERT INTO service_moves VALUES ('a', 'working', 1, 0, 0, NULL, NULL),
                 ('b', 'moved', 0, 1, 0, NULL, NULL), ('c', 'done', 0, 1, 1, NULL, NULL),
                 ('c', 'failed', 2, 0, 0, NULL, NULL);",
        )
        .unwrap();
        forget_unfinished(&db).unwrap();
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        let todo = "SELECT COUNT(*) FROM service_moves
                    WHERE phase IN ('working', 'moved') OR dirty <> 0 OR old_up <> 0";
        assert_eq!(count(todo), 0);
        // What is left there is still known.
        assert_eq!(count("SELECT SUM(old_copy) FROM service_moves"), 2);
        let held = "SELECT COUNT(*) FROM services WHERE migration_in_progress = 1";
        assert_eq!(count(held), 0);
        let status = |id: &str| -> String {
            let sql = "SELECT status FROM services WHERE id = ?1";
            db.query_row(sql, [id], |r| r.get(0)).unwrap()
        };
        assert_eq!(status("a"), "stopped");
        assert_eq!(status("b"), "running");
        // One that was being deployed is settled elsewhere.
        assert_eq!(status("c"), "deploying");
    }

    #[test]
    fn what_a_move_left_keeps_its_name_and_its_service() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE services (id TEXT); CREATE TABLE servers (id TEXT);
             CREATE TABLE service_moves (service_id TEXT, stack_name TEXT, from_server TEXT,
                 to_server TEXT, phase TEXT, dirty INTEGER, old_copy INTEGER,
                 old_up INTEGER DEFAULT 0);
             INSERT INTO services VALUES ('a'), ('b'), ('c');
             INSERT INTO servers VALUES ('here'), ('there');
             INSERT INTO service_moves
                 (service_id, stack_name, from_server, to_server, phase, dirty, old_copy) VALUES
                 ('a', 'pier-a', 'here', 'there', 'done', 0, 1),
                 ('b', 'pier-b', 'here', 'there', 'failed', 1, 0),
                 ('c', 'pier-c', 'here', 'there', 'done', 0, 0),
                 ('gone', 'pier-gone', 'here', 'there', 'done', 0, 1);",
        )
        .unwrap();
        let held = |stack: &str, id: &str| holds_name(&db, stack, id).unwrap();
        assert!(held("pier-a", ""));
        assert!(!held("pier-a", "a"));
        assert!(held("pier-b", ""));
        assert!(!held("pier-c", ""));
        assert!(!held("pier-gone", ""));
        let left = |id: &str| left_behind(&db, id).unwrap();
        assert_eq!(left("a"), Some("errors.move.old_copy_left"));
        assert_eq!(left("b"), Some("errors.move.copy_left"));
        assert_eq!(left("c"), None);
    }

    #[test]
    fn a_plain_database_can_go() {
        assert_eq!(problems(&server()), (vec!["pier-db_data".to_string()], 0));
    }

    #[test]
    fn data_that_would_stay_behind_is_a_reason_to_refuse() {
        // A folder of the server.
        let mut s = server();
        s.containers[0].mounts.push(Mount {
            kind: "bind".into(),
            source: "/srv/data".into(),
            ..Default::default()
        });
        assert_eq!(problems(&s).1, 1);
        s.containers[0].mounts[1].source = "/var/run/docker.sock".into();
        assert_eq!(problems(&s).1, 0);

        // A volume nobody named, unless it is empty.
        let mut s = server();
        let name = "a".repeat(64);
        s.containers[0].mounts.push(mount(&name, "/data"));
        s.volumes.insert(
            name.clone(),
            Volume {
                driver: "local".into(),
                size: None,
                ..Default::default()
            },
        );
        assert_eq!(problems(&s), (vec!["pier-db_data".to_string()], 1));
        s.volumes.get_mut(&name).unwrap().size = Some(0);
        assert_eq!(problems(&s).1, 0);
    }

    #[test]
    fn a_volume_of_others_is_not_taken_along() {
        let changes: [fn(&mut Volume); 4] = [
            |v: &mut Volume| v.used_by.push("another".into()),
            |v: &mut Volume| v.driver = "nfs".into(),
            |v: &mut Volume| {
                v.options.insert("type".into(), "nfs".into());
            },
            |v: &mut Volume| {
                v.labels
                    .insert("com.docker.compose.project".into(), "pier-other".into());
            },
        ];
        for change in changes {
            let mut s = server();
            change(s.volumes.get_mut("pier-db_data").unwrap());
            assert_eq!(problems(&s), (Vec::new(), 1));
        }
    }

    #[test]
    fn names_in_use_there_are_conflicts() {
        let volumes = ["pier-db_data".to_string()];
        let mut found = Vec::new();
        conflicts(&Survey::default(), &volumes, &mut found);
        assert!(found.is_empty());
        let target = Survey {
            taken_ports: vec![10000],
            ..server()
        };
        conflicts(&target, &volumes, &mut found);
        assert_eq!(found.len(), 3, "{found:?}");
    }

    #[test]
    fn space_is_counted_once_for_each_disk() {
        let gib = 1024 * 1024 * 1024;
        let disk = |docker, data| Survey {
            free_docker: docker,
            free_data: data,
            one_disk: docker == data,
            ..Default::default()
        };
        // On one disk both parts have to fit together.
        assert_eq!(
            short(&disk(Some(9 * gib), Some(9 * gib)), 4 * gib, 3 * gib),
            None
        );
        assert_eq!(
            short(&disk(Some(8 * gib), Some(8 * gib)), 4 * gib, 3 * gib),
            Some((9 * gib, 8 * gib))
        );
        assert_eq!(
            short(&disk(Some(8 * gib), Some(7 * gib)), 4 * gib, 3 * gib),
            None
        );
        assert!(short(&disk(Some(5 * gib), Some(7 * gib)), 4 * gib, 3 * gib).is_some());
        assert_eq!(short(&disk(None, None), 4 * gib, 3 * gib), None);
    }

    #[test]
    fn built_images_are_told_from_pulled_ones() {
        for built in [
            "pier-web:1a2b",
            "pier-web",
            "pier-web-app",
            "pier-web-app:latest",
        ] {
            assert!(was_built(built, "pier-web"), "{built}");
        }
        for pulled in ["postgres:18", "ghcr.io/a/pier-web:1", "pier-website:1"] {
            assert!(!was_built(pulled, "pier-web"), "{pulled}");
        }
    }

    #[test]
    fn the_copy_has_to_do_what_the_original_did() {
        let before = database();
        let volumes: BTreeSet<&str> = ["pier-db_data"].into();
        let see = |change: fn(&mut Container)| {
            let mut now = Container {
                id: "c2".into(),
                started_at: "t2".into(),
                ..database()
            };
            change(&mut now);
            judge(&[&before], &[now], &volumes)
        };
        assert_eq!(see(|_| ()), Verdict::Runs(vec!["t2".into()]));
        assert!(matches!(
            see(|c| c.health = "starting".into()),
            Verdict::NotYet(_)
        ));
        assert!(matches!(see(|c| c.running = false), Verdict::NotYet(_)));
        assert!(matches!(see(|c| c.restarts = 3), Verdict::Never(_)));
        // An empty volume in its place looks just as healthy.
        assert!(matches!(
            see(|c| c.mounts[0].name = "pier-db_other".into()),
            Verdict::Never(_)
        ));
        assert!(matches!(see(|c| c.mounts.clear()), Verdict::Never(_)));
        assert!(matches!(
            judge(&[&before], &[], &volumes),
            Verdict::NotYet(_)
        ));
    }

    #[test]
    fn generated_domains_follow_the_server() {
        assert_eq!(
            at_address("web-1a2b3c4d.10.0.0.1.sslip.io", "10.0.0.2").as_deref(),
            Some("web-1a2b3c4d.10.0.0.2.sslip.io")
        );
        for (domain, ip) in [
            ("web-1a2b3c4d.10.0.0.1.sslip.io", "10.0.0.1"),
            ("web-1a2b3c4d.10.0.0.1.sslip.io", "server.example.com"),
            ("app.example.com", "10.0.0.2"),
            ("10.0.0.1.sslip.io", "10.0.0.2"),
        ] {
            assert_eq!(at_address(domain, ip), None, "{domain} {ip}");
        }
    }

    #[test]
    fn only_the_address_of_a_port_changes() {
        let yaml = "services:\n  db:\n    ports:\n      - \"127.0.0.1:10000:5432\"\n    \
                    environment:\n      URL: \"127.0.0.1:80\"\n";
        let got = open_ports(yaml);
        assert!(got.contains("- \"0.0.0.0:10000:5432\""));
        assert!(got.contains("URL: \"127.0.0.1:80\""));
    }
}
