//! Long and large work for the panel: image builds, compose stacks with their
//! source, and commands with input and output.
//!
//! Protocol (all under `/api/v1/agent/jobs/{id}`, `id` chosen by the panel):
//!
//! * `PUT  …/input`  — the raw body goes to disk; answers its size and SHA-256.
//! * `POST …/start`  — a [`Spec`]; answers 202 and runs it.
//! * `GET  …?offset=N` — state, exit code, the log from byte `N` on.
//! * `GET  …/output` — the file the job produced.
//! * `POST …/cancel` — ends the job's process group.
//! * `DELETE …`      — the same, and removes its files.
//!
//! Everything a job writes sits in `{data}/jobs/{id}`, readable by root only.
//! Jobs live as long as the agent: the folder is emptied when it starts.

use std::collections::{HashMap, VecDeque};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::{require_auth, stack, stack_copy, SharedState};

const MAX_LOG: usize = 5 * 1024 * 1024;
/// How long a finished or never started job is kept.
const KEEP: Duration = Duration::from_secs(60 * 60);
/// Lines kept once the log is full.
const TAIL: usize = 50;
/// Longest a job may run.
const MAX_RUN: Duration = Duration::from_secs(6 * 60 * 60);
/// Space an upload has to leave on the disk.
const DISK_RESERVE: u64 = 1024 * 1024 * 1024;

pub type Jobs = Mutex<HashMap<String, Arc<Job>>>;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Waiting,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Waiting => "waiting",
            Phase::Running => "running",
            Phase::Done => "done",
            Phase::Failed => "failed",
            Phase::Cancelled => "cancelled",
        }
    }
}

pub struct Job {
    dir: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    phase: Phase,
    /// Leader of the running step's process group.
    pid: Option<u32>,
    log: String,
    error: Option<String>,
    /// SHA-256 of the input, once it is all here.
    input: Option<String>,
    size: u64,
    sha256: String,
    /// The end of what `log` had no more room for. Errors come last.
    tail: VecDeque<String>,
    /// The stack a compose job is for.
    stack: Option<String>,
    /// Compose is replacing containers: stopped now, the service would be
    /// left without any.
    no_way_back: bool,
    /// When the job was last used, or ended.
    touched: Instant,
}

/// What a job does. The panel sends secrets in here, never in a file name or
/// an argument.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Spec {
    /// Build an image from the input, a gzipped tar of the build context.
    Build {
        image: String,
        dockerfile: String,
        #[serde(default)]
        no_cache: bool,
        #[serde(default)]
        build_args: HashMap<String, String>,
        /// BuildKit secrets, by id.
        #[serde(default)]
        secrets: HashMap<String, String>,
        #[serde(default)]
        registry_auth: HashMap<String, String>,
        /// Build in a BuildKit container instead of in the Docker daemon,
        /// which cannot merge layers with its older image store. Railpack's
        /// images need that.
        #[serde(default)]
        own_builder: bool,
    },
    /// Bring a stack up. The input, when there is one, is a gzipped tar of the
    /// files that go next to its compose file.
    Compose(stack::Deploy),
    /// Run a command in a container: the input is its stdin, the output its
    /// stdout.
    Exec {
        container: String,
        argv: Vec<String>,
    },
    /// Remove the images of a repository, but the tags in `keep`.
    PruneImages {
        repository: String,
        keep: Vec<String>,
    },
    /// Part of moving a stack to or from this server.
    Move {
        stack_name: String,
        step: stack_copy::Step,
        #[serde(default)]
        registry_auth: HashMap<String, String>,
    },
}

impl Job {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, line: &str) {
        let mut inner = self.lock();
        if inner.log.len() + line.len() < MAX_LOG {
            inner.log.push_str(line);
            inner.log.push('\n');
        } else {
            if inner.tail.len() == TAIL {
                inner.tail.pop_front();
            }
            inner.tail.push_back(line.to_string());
        }
    }

    /// Tell which stack the job is for.
    pub fn for_stack(&self, stack: &str) {
        self.lock().stack = Some(stack.to_string());
    }

    pub fn is_running(&self) -> bool {
        self.lock().phase == Phase::Running
    }

    /// From here on the job ends by itself, unless its stack is stopped.
    pub fn no_way_back(&self) -> Result<(), String> {
        let mut inner = self.lock();
        if inner.phase != Phase::Running {
            return Err("cancelled".into());
        }
        inner.no_way_back = true;
        Ok(())
    }

    fn input(&self) -> Option<PathBuf> {
        let path = self.dir.join("input");
        path.exists().then_some(path)
    }

    /// Start `cmd` as the leader of its own process group, unless the job was
    /// cancelled meanwhile.
    fn spawn(&self, cmd: &mut Command) -> Result<tokio::process::Child, String> {
        cmd.kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        // Held across the spawn, so a cancel sees either no process or its pid.
        let mut inner = self.lock();
        if inner.phase != Phase::Running {
            return Err("cancelled".into());
        }
        let child = cmd.spawn().map_err(|e| format!("start: {e}"))?;
        inner.pid = child.id();
        Ok(child)
    }

    async fn wait(&self, mut child: tokio::process::Child) -> Result<(), String> {
        let status = child.wait().await;
        self.lock().pid = None;
        match status {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("ended with {status}")),
            Err(e) => Err(format!("wait: {e}")),
        }
    }

    /// Run a command, with its output in the job's log.
    pub async fn step(&self, cmd: &mut Command) -> Result<(), String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self.spawn(cmd)?;
        let (out, err) = (child.stdout.take(), child.stderr.take());
        tokio::join!(self.follow(out), self.follow(err));
        self.wait(child).await
    }

    async fn follow(&self, stream: Option<impl tokio::io::AsyncRead + Unpin>) {
        let Some(stream) = stream else { return };
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line).await.unwrap_or(0) > 0 {
            self.log(String::from_utf8_lossy(&line).trim_end());
            line.clear();
        }
    }

    /// Run a command with `input` as its stdin. Its stdout goes to `output`
    /// when given, and is measured either way.
    async fn pipe(
        &self,
        cmd: &mut Command,
        input: Option<&FsPath>,
        output: Option<&FsPath>,
    ) -> Result<(), String> {
        let stdin = match input {
            Some(path) => std::fs::File::open(path)
                .map(Stdio::from)
                .map_err(|e| format!("open input: {e}"))?,
            None => Stdio::null(),
        };
        let mut file = match output {
            Some(path) => Some(create_private(path).await?),
            None => None,
        };
        cmd.stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self.spawn(cmd)?;
        let (out, err) = (child.stdout.take(), child.stderr.take());

        let measure = async {
            let mut hasher = Sha256::new();
            let mut size = 0u64;
            let Some(mut out) = out else {
                return Ok::<(u64, Sha256), String>((size, hasher));
            };
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = out.read(&mut buf).await.map_err(|e| format!("read: {e}"))?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                size += n as u64;
                if let Some(file) = &mut file {
                    file.write_all(&buf[..n])
                        .await
                        .map_err(|e| format!("write output: {e}"))?;
                }
            }
            if let Some(file) = &mut file {
                file.flush()
                    .await
                    .map_err(|e| format!("write output: {e}"))?;
            }
            Ok((size, hasher))
        };
        let (measured, ()) = tokio::join!(measure, self.follow(err));
        if measured.is_err() {
            // Nobody reads its output any more: it would wait for ever.
            let _ = child.start_kill();
        }
        let ended = self.wait(child).await;
        let (size, hasher) = measured?;
        ended?;
        let mut inner = self.lock();
        inner.size = size;
        inner.sha256 = hex::encode(hasher.finalize());
        Ok(())
    }
}

impl stack_copy::Runner for Job {
    async fn run(
        &self,
        cmd: &mut Command,
        input: Option<&FsPath>,
        output: Option<&FsPath>,
    ) -> Result<(), String> {
        if input.is_none() && output.is_none() {
            self.step(cmd).await
        } else {
            self.pipe(cmd, input, output).await
        }
    }
}

/// `docker` talking to registries with these credentials, which are only on
/// disk in `dir`, for as long as the caller keeps it.
pub async fn docker_with_auth(
    dir: &FsPath,
    auth: &HashMap<String, String>,
) -> Result<Command, String> {
    let mut cmd = Command::new("docker");
    // Plain lines instead of a redrawn screen. Not flags: the classic builder
    // and older compose releases refuse them.
    cmd.env("BUILDKIT_PROGRESS", "plain")
        .env("COMPOSE_ANSI", "never");
    if auth.is_empty() {
        return Ok(cmd);
    }
    let config = dir.join("docker");
    create_private_dir(&config).await?;
    let own = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let own = PathBuf::from(own).join(".docker");
    let base = tokio::fs::read(own.join("config.json"))
        .await
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let text = merge_logins(base, auth).to_string();
    crate::write_private(
        &config.join("config.json").to_string_lossy(),
        text.as_bytes(),
    )
    .await
    .map_err(|e| format!("write registry credentials: {e}"))?;
    // Another config folder also hides the plugins installed in root's own.
    #[cfg(unix)]
    if own.join("cli-plugins").is_dir() {
        let _ = tokio::fs::symlink(own.join("cli-plugins"), config.join("cli-plugins")).await;
    }
    cmd.env("DOCKER_CONFIG", &config);
    Ok(cmd)
}

/// The server's own docker config with the panel's logins over it.
fn merge_logins(base: serde_json::Value, auth: &HashMap<String, String>) -> serde_json::Value {
    let mut config = match base {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let mut auths = match config.remove("auths") {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    let mut helpers = match config.remove("credHelpers") {
        Some(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    // A store answers for every registry and would hide the logins below; asked
    // only for the ones it knows, both work.
    if let Some(store) = config.remove("credsStore") {
        for host in auths.keys() {
            helpers.entry(host.clone()).or_insert(store.clone());
        }
    }
    for (host, auth) in auth {
        // The name docker itself looks Docker Hub up under.
        let host = match host.as_str() {
            "docker.io" | "index.docker.io" | "registry-1.docker.io" => {
                "https://index.docker.io/v1/"
            }
            other => other,
        };
        helpers.remove(host);
        auths.insert(host.to_string(), serde_json::json!({ "auth": auth }));
    }
    config.insert("auths".into(), auths.into());
    if !helpers.is_empty() {
        config.insert("credHelpers".into(), helpers.into());
    }
    config.into()
}

pub async fn create_private_dir(path: &FsPath) -> Result<(), String> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| format!("mkdir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(|e| format!("chmod: {e}"))?;
    }
    Ok(())
}

async fn create_private(path: &FsPath) -> Result<tokio::fs::File, String> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
        .open(path)
        .await
        .map_err(|e| format!("create file: {e}"))
}

/// On the images built here, to find those that lost their tag to a newer one.
const REPOSITORY_LABEL: &str = "pier.repository";

static BUILDER_TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The BuildKit container for images the Docker daemon cannot build.
const BUILDER: &str = "pier";

/// Where buildx remembers it. Not in the docker config folder: that one is
/// another for each build with credentials.
fn buildx_dir(data_dir: &str) -> PathBuf {
    FsPath::new(data_dir).join("buildx")
}

async fn own_builder_ready(job: &Job, data_dir: &str) -> Result<(), String> {
    let dir = buildx_dir(data_dir);
    create_private_dir(&dir).await?;
    let known = Command::new("docker")
        .args(["buildx", "inspect", BUILDER])
        .env("BUILDX_CONFIG", &dir)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("docker: {e}"))?;
    if known.status.success() {
        return Ok(());
    }
    job.step(
        Command::new("docker")
            .args(["buildx", "create", "--name", BUILDER])
            .args(["--driver", "docker-container"])
            .env("BUILDX_CONFIG", &dir),
    )
    .await
    .map_err(|e| format!("this build needs docker buildx: {e}"))
}

/// Unpack a gzipped tar. GNU tar strips a leading `/`, refuses `..`, and makes
/// links that point outside only once every file is written.
pub async fn unpack(job: &Job, archive: &FsPath, into: &FsPath) -> Result<(), String> {
    tokio::fs::create_dir_all(into)
        .await
        .map_err(|e| format!("mkdir: {e}"))?;
    job.step(
        Command::new("tar")
            .args(["--no-same-owner", "-xzf"])
            .arg(archive)
            .arg("-C")
            .arg(into),
    )
    .await
    .map_err(|e| format!("unpack: {e}"))
}

async fn run(job: &Job, spec: Spec, state: &SharedState) -> Result<(), String> {
    match spec {
        Spec::Build {
            image,
            dockerfile,
            no_cache,
            build_args,
            secrets,
            registry_auth,
            own_builder,
        } => {
            let input = job.input().ok_or("no build context was sent")?;
            let context = job.dir.join("context");
            unpack(job, &input, &context).await?;
            // Twice the source on the disk is no use to the build.
            let _ = tokio::fs::remove_file(&input).await;

            // A link in the repository must not have a file of this server read
            // as the Dockerfile.
            let file = tokio::fs::canonicalize(context.join(&dockerfile)).await;
            let root = tokio::fs::canonicalize(&context)
                .await
                .map_err(|e| format!("build context: {e}"))?;
            let file = file
                .ok()
                .filter(|f| f.starts_with(&root))
                .ok_or_else(|| format!("{dockerfile} not found in the repository"))?;

            // They take all the memory they get: one after the other.
            let _turn = if own_builder {
                Some(BUILDER_TURN.lock().await)
            } else {
                None
            };
            let repository = image
                .rsplit_once(':')
                .map_or(image.as_str(), |(name, _)| name);
            let mut cmd = docker_with_auth(&job.dir, &registry_auth).await?;
            if own_builder {
                own_builder_ready(job, &state.data_dir).await?;
                cmd.env("BUILDX_CONFIG", buildx_dir(&state.data_dir)).args([
                    "buildx",
                    "build",
                    "--builder",
                    BUILDER,
                    "--load",
                ]);
            } else {
                cmd.env("BUILDX_BUILDER", "default").arg("build");
            }
            cmd.arg("--label")
                .arg(format!("{REPOSITORY_LABEL}={repository}"))
                .args(["-t", &image, "-f"])
                .arg(file);
            if no_cache {
                cmd.args(["--no-cache", "--pull"]);
            }
            for (key, value) in &build_args {
                cmd.arg("--build-arg").arg(format!("{key}={value}"));
            }
            if !secrets.is_empty() {
                let dir = job.dir.join("secrets");
                create_private_dir(&dir).await?;
                // From files and under made up names: as environment variables
                // they could be `PATH` or `DOCKER_HOST`.
                for (n, (id, value)) in secrets.iter().enumerate() {
                    if id.contains([',', '=', '"', '\n']) {
                        return Err(format!("invalid variable name: {id}"));
                    }
                    let path = dir.join(n.to_string());
                    crate::write_private(&path.to_string_lossy(), value.as_bytes())
                        .await
                        .map_err(|e| format!("write secret: {e}"))?;
                    cmd.arg("--secret")
                        .arg(format!("id={id},src={}", path.display()));
                }
            }
            job.step(cmd.arg(&context)).await
        }
        Spec::Compose(deploy) => stack::up(job, &job.dir, job.input(), &deploy, state).await,
        Spec::Exec { container, argv } => {
            if container.starts_with('-') || argv.is_empty() {
                return Err("invalid command".into());
            }
            let input = job.input();
            let mut cmd = Command::new("docker");
            cmd.arg("exec");
            if input.is_some() {
                cmd.arg("-i");
            }
            cmd.arg(container).args(argv);
            job.pipe(&mut cmd, input.as_deref(), Some(&job.dir.join("output")))
                .await
        }
        Spec::PruneImages { repository, keep } => {
            if !repository.starts_with("pier-") {
                return Err("not an image of a Pier service".into());
            }
            let listed = Command::new("docker")
                .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
                .arg(&repository)
                .stdin(Stdio::null())
                .output()
                .await
                .map_err(|e| format!("docker: {e}"))?;
            for image in String::from_utf8_lossy(&listed.stdout).lines() {
                // `ls` takes a pattern, and a name may look like one.
                let ours = image
                    .rsplit_once(':')
                    .is_some_and(|(name, tag)| name == repository && tag != "<none>");
                if !ours || keep.iter().any(|k| k == image) {
                    continue;
                }
                // Without force: one in use stays.
                let _ = job
                    .step(Command::new("docker").args(["image", "rm", image]))
                    .await;
            }
            drop_untagged(job, REPOSITORY_LABEL, &repository).await;
            Ok(())
        }
        Spec::Move {
            stack_name,
            step,
            registry_auth,
        } => {
            // So that stopping the stack ends this too.
            job.for_stack(&stack_name);
            if matches!(step, stack_copy::Step::Halt { .. }) {
                // From here on the move decides when it runs.
                let _guard = stack::lock(state, &stack_name).await;
                crate::healing::release(state, &stack_name).await;
            }
            let input = job.input();
            let (output, scratch) = (job.dir.join("output"), job.dir.join("scratch"));
            let desk = stack_copy::Desk {
                input: input.as_deref(),
                output: &output,
                scratch: &scratch,
                docker: docker_with_auth(&job.dir, &registry_auth).await?,
            };
            if let Some(content) = stack_copy::carry_out(job, &step, desk).await? {
                let mut inner = job.lock();
                inner.size = content.bytes;
                inner.sha256 = content.sha256;
            }
            Ok(())
        }
    }
}

/// Remove the images with this label that no tag and no container has.
pub async fn drop_untagged(job: &Job, label: &str, value: &str) {
    let _ = job
        .step(
            Command::new("docker")
                .args(["image", "prune", "-f", "--filter"])
                .arg(format!("label={label}={value}")),
        )
        .await;
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

fn failure(status: StatusCode, error: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": error.to_string() })),
    )
        .into_response()
}

fn id_ok(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn find(state: &SharedState, id: &str) -> Option<Arc<Job>> {
    let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    jobs.get(id).cloned()
}

/// The job, made on first use.
async fn open(state: &SharedState, id: &str) -> Result<Arc<Job>, String> {
    if !id_ok(id) {
        return Err("invalid job id".into());
    }
    let dir = FsPath::new(&state.data_dir).join("jobs").join(id);
    create_private_dir(&dir).await?;
    let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let job = jobs.entry(id.to_string()).or_insert_with(|| {
        Arc::new(Job {
            dir,
            inner: Mutex::new(Inner {
                phase: Phase::Waiting,
                pid: None,
                log: String::new(),
                error: None,
                input: None,
                tail: VecDeque::new(),
                stack: None,
                no_way_back: false,
                size: 0,
                sha256: String::new(),
                touched: Instant::now(),
            }),
        })
    });
    Ok(job.clone())
}

/// Bytes free where the agent keeps its data.
fn free_space(dir: &str) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    disks
        .iter()
        .filter(|d| FsPath::new(dir).starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

fn has_room(dir: &str, bytes: u64) -> bool {
    free_space(dir).is_none_or(|free| free >= bytes.saturating_add(DISK_RESERVE))
}

pub async fn put_input(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    require_auth!(headers, state);
    let length: u64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if !has_room(&state.data_dir, length) {
        return failure(
            StatusCode::INSUFFICIENT_STORAGE,
            "not enough free disk space on the server",
        );
    }
    let job = match open(&state, &id).await {
        Ok(job) => job,
        Err(e) => return failure(StatusCode::BAD_REQUEST, e),
    };
    if job.lock().phase != Phase::Waiting {
        return failure(StatusCode::CONFLICT, "the job already started");
    }

    let received = async {
        let partial = job.dir.join("input.part");
        let mut file = create_private(&partial).await?;
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("receive: {e}"))?;
            hasher.update(&chunk);
            size += chunk.len() as u64;
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("write: {e}"))?;
            // A long upload is a job in use.
            job.lock().touched = Instant::now();
        }
        file.flush().await.map_err(|e| format!("write: {e}"))?;
        tokio::fs::rename(&partial, job.dir.join("input"))
            .await
            .map_err(|e| format!("write: {e}"))?;
        Ok::<_, String>((size, hex::encode(hasher.finalize())))
    }
    .await;
    match received {
        Ok((size, sha256)) => {
            job.lock().input = Some(sha256.clone());
            Json(serde_json::json!({ "size": size, "sha256": sha256 })).into_response()
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(job.dir.join("input.part")).await;
            failure(StatusCode::INTERNAL_SERVER_ERROR, e)
        }
    }
}

#[derive(Deserialize)]
pub struct Sent {
    /// SHA-256 of the input the panel sent before.
    #[serde(default)]
    input: Option<String>,
}

pub async fn start(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(sent): Query<Sent>,
    Json(spec): Json<Spec>,
) -> Response {
    require_auth!(headers, state);
    let job = match open(&state, &id).await {
        Ok(job) => job,
        Err(e) => return failure(StatusCode::BAD_REQUEST, e),
    };
    {
        let mut inner = job.lock();
        if inner.phase != Phase::Waiting {
            return failure(StatusCode::CONFLICT, "the job already started");
        }
        // Lost in a restart, it would run on nothing: a restore from an empty
        // dump ends well.
        if inner.input != sent.input {
            return failure(
                StatusCode::CONFLICT,
                "what was sent for this job is gone: the agent restarted",
            );
        }
        inner.phase = Phase::Running;
    }
    tokio::spawn(async move {
        let result = match tokio::time::timeout(MAX_RUN, run(&job, spec, &state)).await {
            Ok(result) => result,
            Err(_) => {
                stop_process(&job).await;
                Err("took too long".into())
            }
        };
        // Credentials and sources are of no use once it ended; the output is.
        for name in ["docker", "secrets", "context"] {
            let _ = tokio::fs::remove_dir_all(job.dir.join(name)).await;
        }
        for name in ["input", "scratch"] {
            let _ = tokio::fs::remove_file(job.dir.join(name)).await;
        }
        let mut inner = job.lock();
        inner.touched = Instant::now();
        inner.pid = None;
        if inner.phase != Phase::Running {
            return;
        }
        match result {
            Ok(()) => inner.phase = Phase::Done,
            Err(mut e) => {
                for line in std::mem::take(&mut inner.tail) {
                    e.push('\n');
                    e.push_str(&line);
                }
                inner.phase = Phase::Failed;
                inner.error = Some(e);
            }
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "ok": true })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct Since {
    #[serde(default)]
    offset: usize,
}

pub async fn get(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(since): Query<Since>,
) -> Response {
    require_auth!(headers, state);
    let Some(job) = find(&state, &id) else {
        return failure(StatusCode::NOT_FOUND, "job not found");
    };
    let inner = job.lock();
    Json(serde_json::json!({
        "state": inner.phase.name(),
        "error": inner.error,
        "log": inner.log.get(since.offset..).unwrap_or(""),
        "next": inner.log.len(),
        "size": inner.size,
        "sha256": inner.sha256,
    }))
    .into_response()
}

pub async fn output(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    require_auth!(headers, state);
    let Some(job) = find(&state, &id) else {
        return failure(StatusCode::NOT_FOUND, "job not found");
    };
    if job.lock().phase != Phase::Done {
        return failure(StatusCode::CONFLICT, "the job has no output yet");
    }
    let file = match tokio::fs::File::open(job.dir.join("output")).await {
        Ok(file) => file,
        Err(e) => return failure(StatusCode::NOT_FOUND, format!("no output: {e}")),
    };
    let size = job.lock().size;
    let chunks = futures_util::stream::unfold((file, job), |(mut file, job)| async move {
        let mut buf = vec![0u8; 64 * 1024];
        job.lock().touched = Instant::now();
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), (file, job)))
            }
            Err(e) => Some((Err(e), (file, job))),
        }
    });
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, size.to_string()),
        ],
        Body::from_stream(chunks),
    )
        .into_response()
}

pub async fn cancel(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    require_auth!(headers, state);
    let Some(job) = find(&state, &id) else {
        return failure(StatusCode::NOT_FOUND, "job not found");
    };
    end(&job).await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

pub async fn delete(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    require_auth!(headers, state);
    if let Some(job) = find(&state, &id) {
        end(&job).await;
        // One that goes on needs its files; the loop below collects it later.
        if !job.is_running() {
            {
                let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
                jobs.remove(&id);
            }
            let _ = tokio::fs::remove_dir_all(&job.dir).await;
        }
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

/// End what is being done to a stack that is to be stopped. The stop would
/// wait for it, longer than the panel waits for the stop.
pub async fn end_for_stack(state: &SharedState, stack: &str) {
    let jobs: Vec<Arc<Job>> = {
        let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.values()
            .filter(|job| job.lock().stack.as_deref() == Some(stack))
            .cloned()
            .collect()
    };
    for job in jobs {
        job.lock().no_way_back = false;
        end(&job).await;
    }
}

async fn end(job: &Job) {
    {
        let mut inner = job.lock();
        if !matches!(inner.phase, Phase::Waiting | Phase::Running) || inner.no_way_back {
            return;
        }
        inner.phase = Phase::Cancelled;
        inner.touched = Instant::now();
    }
    stop_process(job).await;
}

/// Whether something is running or being sent: a restart would lose it.
pub fn busy(state: &SharedState) -> bool {
    let jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
    jobs.values().any(|job| {
        let inner = job.lock();
        match inner.phase {
            Phase::Running => true,
            // Done: its output may still be on the way to the panel.
            Phase::Waiting | Phase::Done => inner.touched.elapsed() < Duration::from_secs(300),
            _ => false,
        }
    })
}

/// TERM to the whole group, so compose's and buildx's children end too, and
/// KILL when that was not enough.
async fn stop_process(job: &Job) {
    for (signal, wait) in [("-TERM", 10u32), ("-KILL", 3)] {
        let Some(pid) = job.lock().pid else { return };
        let _ = Command::new("kill")
            .args([signal, "--", &format!("-{pid}")])
            .stderr(Stdio::null())
            .status()
            .await;
        for _ in 0..wait * 5 {
            if job.lock().pid.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// Drop what an earlier run of the agent left, then what nobody collected.
pub fn start_gc_loop(state: SharedState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(300)).await;
            let old: Vec<Arc<Job>> = {
                let mut jobs = state.jobs.lock().unwrap_or_else(|e| e.into_inner());
                let ids: Vec<String> = jobs
                    .iter()
                    .filter(|(_, job)| {
                        let inner = job.lock();
                        inner.phase != Phase::Running && inner.touched.elapsed() > KEEP
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.iter().filter_map(|id| jobs.remove(id)).collect()
            };
            for job in old {
                let _ = tokio::fs::remove_dir_all(&job.dir).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_cannot_leave_the_folder() {
        assert!(id_ok("0b9c2f64-6f5e-4c0e-9a43-0d5f6a1f2b3c"));
        for bad in ["", "short", "../../../../etc/passwd", "aaaaaaaaaaaaaaaa/b"] {
            assert!(!id_ok(bad), "{bad}");
        }
    }

    #[test]
    fn panel_logins_go_over_the_servers_own() {
        let base = serde_json::json!({
            "auths": { "ghcr.io": {}, "example.com": { "auth": "old" } },
            "credsStore": "pass",
        });
        let auth = HashMap::from([
            ("docker.io".to_string(), "hub".to_string()),
            ("example.com".to_string(), "new".to_string()),
        ]);
        let got = merge_logins(base, &auth);
        assert_eq!(got["auths"]["https://index.docker.io/v1/"]["auth"], "hub");
        assert_eq!(got["auths"]["example.com"]["auth"], "new");
        assert!(got.get("credsStore").is_none());
        assert_eq!(got["credHelpers"]["ghcr.io"], "pass");
        assert!(got["credHelpers"].get("example.com").is_none());
    }

    #[test]
    fn specs_are_read_by_kind() {
        let spec: Spec = serde_json::from_str(
            r#"{"kind":"compose","stack_name":"pier-web","compose_yaml":"services:\n"}"#,
        )
        .unwrap();
        assert!(matches!(spec, Spec::Compose(d) if d.stack_name == "pier-web"));
        let spec: Spec =
            serde_json::from_str(r#"{"kind":"exec","container":"pier-db","argv":["psql"]}"#)
                .unwrap();
        assert!(matches!(spec, Spec::Exec { container, .. } if container == "pier-db"));
        let spec: Spec = serde_json::from_str(
            r#"{"kind":"move","stack_name":"pier-db","step":{"do":"halt","containers":["a"]}}"#,
        )
        .unwrap();
        assert!(matches!(
            spec,
            Spec::Move { step: stack_copy::Step::Halt { containers }, .. } if containers == ["a"]
        ));
        assert!(serde_json::from_str::<Spec>(r#"{"kind":"anything"}"#).is_err());
    }
}
