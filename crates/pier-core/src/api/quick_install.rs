//! Quick Install: put `pier-agent` on a server over SSH, from the Servers page.
//!
//! Optional, next to the command an admin can still copy and run by hand. Both
//! run the same script ([`servers::render_install_script`]). Here it travels
//! over the SSH connection as the input of `bash`: it is not saved on the
//! server's disk. The script itself hands its tokens to `curl` as arguments.
//!
//! Two requests, so that a person decides whether to trust the server:
//!
//!   1. `POST /servers/quick-install/host-key` reads the server's host key.
//!      It takes no private key.
//!   2. `POST /servers/quick-install` takes the private key and the fingerprint
//!      the admin confirmed. Another host key ends it before the key is used.
//!
//! The install is a background task: it finishes, and its outcome is recorded
//! in the audit log, whether or not the browser is still there. The key and its
//! passphrase live in memory only, until the login is done.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header::USER_AGENT, HeaderMap};
use axum::response::IntoResponse;
use axum::Json;
use russh::keys::PrivateKey;
use serde::Deserialize;

use super::servers;
use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::auth::server_token;
use crate::error::{AppError, AppResult};
use crate::i18n::{te, te_args};
use crate::ssh::{self, Secret, SshError, Stream};
use crate::state::SharedState;

/// The port the install script gives the agent.
const AGENT_PORT: i64 = 3001;
/// Looking around on the server.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// The script: it may install Docker first, on a slow server.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Tries, 5 s apart, to reach the agent once it is installed.
const REACH_TRIES: u32 = 6;

/// Installs at the same time.
const MAX_RUNNING: usize = 5;
/// Installs remembered, finished ones included.
const MAX_JOBS: usize = 20;
/// Lines of output kept per install, and characters per line.
const MAX_LINES: usize = 500;
const MAX_LINE_CHARS: usize = 500;
/// A longer line without an end is cut here.
const MAX_LINE_BYTES: usize = 8 * 1024;

const MAX_KEY_BYTES: usize = 64 * 1024;
const MAX_PASSPHRASE_BYTES: usize = 1024;

/// Looks around on the server and changes nothing. The same text for every
/// server: nothing an admin typed is ever part of a command. In one line, as
/// the user's own shell reads it first and not every shell takes more.
const PROBE: &str = concat!(
    r#"sh -c 'echo "pier_arch=$(uname -m)"; "#,
    r#"if [ "$(id -u)" = 0 ]; then echo pier_root=user; "#,
    r#"elif sudo -n true >/dev/null 2>&1; then echo pier_root=sudo; "#,
    r#"else echo pier_root=no; fi; "#,
    r#"if [ -e /etc/systemd/system/pier.service ]; then echo pier_found=panel; fi; "#,
    r#"if [ -e /etc/systemd/system/pier-agent.service ]; then echo pier_found=agent; fi; "#,
    r#"for tool in bash curl openssl systemctl; do "#,
    r#"command -v "$tool" >/dev/null 2>&1 || echo "pier_missing=$tool"; done; "#,
    r#"echo pier_end=1'"#,
);

const RUN_AS_ROOT: &str = "bash -s";
const RUN_WITH_SUDO: &str = "sudo -n bash -s";

// ── Requests ────────────────────────────────────────────────

fn default_ssh_port() -> i64 {
    22
}

#[derive(Deserialize)]
pub struct HostKeyRequest {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: i64,
}

/// No `Debug`, on purpose: see [`Secret`].
#[derive(Deserialize)]
pub struct StartRequest {
    pub name: String,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: i64,
    pub user: String,
    pub private_key: Secret,
    #[serde(default)]
    pub passphrase: Option<Secret>,
    /// Fingerprint of the host key the admin confirmed.
    pub host_key: String,
}

/// Where to install, once checked.
#[derive(Clone)]
struct Target {
    name: String,
    host: String,
    port: u16,
    user: String,
}

fn bad_request(code: &str) -> AppError {
    AppError::BadRequest(message(code, ""))
}

/// An address or a host name, without brackets. Nothing else gets through:
/// no spaces, quotes, slashes or leading dashes.
fn check_host(host: &str) -> AppResult<String> {
    let host = crate::network::address::normalize_host(host);
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    let name = host.len() <= 253 && host.split('.').all(label);
    if name || host.parse::<IpAddr>().is_ok() {
        Ok(host)
    } else {
        Err(bad_request("invalid_host"))
    }
}

fn check_port(port: i64) -> AppResult<u16> {
    u16::try_from(port)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| bad_request("invalid_port"))
}

fn check_user(user: &str) -> AppResult<String> {
    let user = user.trim();
    let start = user.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
    let rest = user
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if start && rest && user.len() <= 32 {
        Ok(user.to_string())
    } else {
        Err(bad_request("invalid_user"))
    }
}

fn check_name(name: &str) -> AppResult<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest(te("errors.servers.name_required")));
    }
    if name.chars().count() > 100 || name.chars().any(char::is_control) {
        return Err(bad_request("invalid_name"));
    }
    Ok(name.to_string())
}

/// `SHA256:` and the 43 characters of an unpadded base64 digest.
fn check_fingerprint(fingerprint: &str) -> AppResult<String> {
    let fingerprint = fingerprint.trim();
    let digest = fingerprint.strip_prefix("SHA256:").unwrap_or("");
    let base64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/');
    if digest.len() == 43 && digest.bytes().all(base64) {
        Ok(fingerprint.to_string())
    } else {
        Err(bad_request("host_key_unconfirmed"))
    }
}

/// The router lets global admins in. That includes other panels this one gave
/// a token to; installing servers is for the people of this panel.
fn require_person(user: &AuthUser) -> AppResult<()> {
    if user.is_peer {
        return Err(AppError::Forbidden(message("person_only", "")));
    }
    Ok(())
}

// ── Failures ────────────────────────────────────────────────

/// Why an install failed: a name from the `quick_install.errors` catalog
/// section and a value for its text. Never holds text from the SSH library or
/// anything secret; it goes to the audit log.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    code: &'static str,
    detail: String,
}

impl Failure {
    fn new(code: &'static str) -> Self {
        Self::with(code, "")
    }

    fn with(code: &'static str, detail: &str) -> Self {
        Self {
            code,
            detail: detail.to_string(),
        }
    }
}

impl From<SshError> for Failure {
    fn from(e: SshError) -> Self {
        Self::new(e.code())
    }
}

impl From<AppError> for Failure {
    fn from(e: AppError) -> Self {
        tracing::error!("Quick Install: {e}");
        Self::new("internal")
    }
}

/// The text of a failure in the language of the request.
fn message(code: &str, detail: &str) -> String {
    te_args(
        &format!("quick_install.errors.{code}"),
        &[("detail", detail)],
    )
}

// ── Installs in progress and recent ones ────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Connecting,
    Checking,
    Installing,
    Verifying,
    Done,
}

impl Step {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Checking => "checking",
            Self::Installing => "installing",
            Self::Verifying => "verifying",
            Self::Done => "done",
        }
    }
}

struct Job {
    id: String,
    target: Target,
    started_at: i64,
    step: Step,
    /// Set together with [`Step::Done`].
    failure: Option<Failure>,
    /// The row in `servers`, once there is one to stay.
    server_id: Option<String>,
    lines: Vec<String>,
}

impl Job {
    fn view(&self, with_lines: bool) -> serde_json::Value {
        let done = self.step == Step::Done;
        let mut view = serde_json::json!({
            "id": self.id,
            "name": self.target.name,
            "host": self.target.host,
            "ssh_port": self.target.port,
            "user": self.target.user,
            "started_at": self.started_at,
            "step": self.step.as_str(),
            "running": !done,
            "ok": done && self.failure.is_none(),
            "error": self.failure.as_ref().map(|f| message(f.code, &f.detail)),
            "error_code": self.failure.as_ref().map(|f| f.code),
            "server_id": self.server_id,
        });
        if with_lines {
            view["lines"] = serde_json::json!(self.lines);
        }
        view
    }
}

/// In memory only: a restart of Pier ends the installs anyway, and the audit
/// log has their start and outcome.
static JOBS: Mutex<Vec<Job>> = Mutex::new(Vec::new());

fn jobs() -> MutexGuard<'static, Vec<Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_job(id: &str, change: impl FnOnce(&mut Job)) {
    if let Some(job) = jobs().iter_mut().find(|job| job.id == id) {
        change(job);
    }
}

fn set_step(id: &str, step: Step) {
    with_job(id, |job| job.step = step);
}

/// Note a new install, unless one for that server is running or too many are.
fn register(jobs: &mut Vec<Job>, target: &Target) -> AppResult<String> {
    let running = || jobs.iter().filter(|job| job.step != Step::Done);
    if running().any(|job| job.target.host == target.host && job.target.port == target.port) {
        return Err(AppError::Conflict(message("already_running", "")));
    }
    if running().count() >= MAX_RUNNING {
        return Err(AppError::Conflict(message("too_many", "")));
    }
    if jobs.len() >= MAX_JOBS {
        if let Some(oldest) = jobs.iter().position(|job| job.step == Step::Done) {
            jobs.remove(oldest);
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    jobs.push(Job {
        id: id.clone(),
        target: target.clone(),
        started_at: chrono::Utc::now().timestamp(),
        step: Step::Connecting,
        failure: None,
        server_id: None,
        lines: Vec::new(),
    });
    Ok(id)
}

// ── Output of the server ────────────────────────────────────

/// Cuts what a command prints into lines fit to show.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    /// The current line is too long; the rest of it is skipped.
    skipping: bool,
}

impl Lines {
    fn push(&mut self, data: &[u8], mut line: impl FnMut(String)) {
        for &byte in data {
            // A carriage return redraws the line: progress bars.
            if byte == b'\n' || byte == b'\r' {
                self.finish(&mut line);
                self.skipping = false;
            } else if !self.skipping {
                self.pending.push(byte);
                if self.pending.len() >= MAX_LINE_BYTES {
                    self.finish(&mut line);
                    self.skipping = true;
                }
            }
        }
    }

    /// The last line may have no end.
    fn finish(&mut self, mut line: impl FnMut(String)) {
        let text = printable(&String::from_utf8_lossy(&self.pending));
        self.pending.clear();
        if !text.trim().is_empty() {
            line(text);
        }
    }
}

/// Text from the server without colors, control characters or Pier tokens.
/// The script prints no token; this holds even if it one day does.
fn printable(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // `ESC [ … letter`: colors and cursor moves.
            if chars.next_if_eq(&'[').is_some() {
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
        } else if c == '\t' {
            plain.push(' ');
        } else if !c.is_control() {
            plain.push(c);
        }
    }
    for prefix in [server_token::BOOTSTRAP_PREFIX, server_token::AGENT_PREFIX] {
        plain = hide_after(&plain, prefix);
    }
    if plain.chars().count() > MAX_LINE_CHARS {
        plain = plain.chars().take(MAX_LINE_CHARS).collect();
        plain.push('…');
    }
    plain
}

/// Replace the word characters after every `prefix` by `***`.
fn hide_after(text: &str, prefix: &str) -> String {
    let mut parts = text.split(prefix);
    let mut hidden = parts.next().unwrap_or("").to_string();
    for part in parts {
        hidden.push_str(prefix);
        hidden.push_str("***");
        hidden.push_str(part.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_'));
    }
    hidden
}

// ── The install ─────────────────────────────────────────────

/// What [`PROBE`] found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Facts {
    arch: String,
    root: String,
    found: Vec<String>,
    missing: Vec<String>,
}

impl Facts {
    /// `None` when the answer is not the probe's: no shell for this user, or
    /// a server that is no Linux.
    fn parse(lines: &[String]) -> Option<Self> {
        let mut facts = Self::default();
        let mut complete = false;
        for line in lines {
            match line.trim().split_once('=') {
                Some(("pier_arch", v)) => facts.arch = v.to_string(),
                Some(("pier_root", v)) => facts.root = v.to_string(),
                Some(("pier_found", v)) => facts.found.push(v.to_string()),
                Some(("pier_missing", v)) => facts.missing.push(v.to_string()),
                Some(("pier_end", _)) => complete = true,
                _ => {}
            }
        }
        complete.then_some(facts)
    }

    /// The command that runs the script as root, or why this server is not
    /// one to install on. `staged` tells for which processors there is an agent.
    fn command(&self, staged: impl Fn(&str) -> bool) -> Result<&'static str, Failure> {
        let arch = match self.arch.as_str() {
            "x86_64" | "amd64" => "amd64",
            "aarch64" | "arm64" => "arm64",
            other => {
                let other: String = other.chars().take(40).collect();
                return Err(Failure::with("unsupported_processor", &other));
            }
        };
        let command = match self.root.as_str() {
            "user" => RUN_AS_ROOT,
            "sudo" => RUN_WITH_SUDO,
            _ => return Err(Failure::new("no_root")),
        };
        if self.found.iter().any(|what| what == "panel") {
            return Err(Failure::new("is_panel"));
        }
        if self.found.iter().any(|what| what == "agent") {
            return Err(Failure::new("has_agent"));
        }
        for tool in ["bash", "curl", "openssl", "systemctl"] {
            if self.missing.iter().any(|missing| missing == tool) {
                return Err(Failure::with("missing_tool", tool));
            }
        }
        if !staged(arch) {
            return Err(Failure::with("agent_not_staged", arch));
        }
        Ok(command)
    }
}

/// The script as the input of `bash -s`.
///
/// In braces, `bash` reads it to the end before it runs any of it: a connection
/// that breaks while it is sent leaves the server as it was. Its commands get
/// no input, so none can swallow the rest of the script.
fn as_input(script: &str) -> Vec<u8> {
    format!("{{\n{script}\n}} </dev/null\n").into_bytes()
}

async fn install(
    state: &SharedState,
    job: &str,
    target: &Target,
    key: PrivateKey,
    host_key: &str,
) -> Result<(), Failure> {
    let session = ssh::login(&target.host, target.port, &target.user, key, host_key).await?;

    set_step(job, Step::Checking);
    let mut found = Vec::new();
    let (mut out, mut err) = (Lines::default(), Lines::default());
    let probe = session.run(PROBE, Vec::new(), |stream, data| {
        let lines = if stream == Stream::Stdout {
            &mut out
        } else {
            &mut err
        };
        lines.push(data, |line| {
            if found.len() < MAX_LINES {
                found.push(line);
            }
        });
    });
    tokio::time::timeout(PROBE_TIMEOUT, probe)
        .await
        .map_err(|_| Failure::new("timeout"))??;
    out.finish(|line| found.push(line));
    err.finish(|line| found.push(line));
    let Some(facts) = Facts::parse(&found) else {
        // Often says what is wrong: "Please login as the user ubuntu".
        with_job(job, |job| job.lines = found);
        return Err(Failure::new("unexpected_answer"));
    };
    let command = facts.command(servers::agent_staged)?;

    set_step(job, Step::Installing);
    let agent = servers::insert_agent(
        state,
        &target.name,
        &target.host,
        AGENT_PORT,
        Some(&target.user),
        target.port.into(),
    )?;
    let result = run_script(state, job, &session, command, &agent).await;
    session.close().await;
    // A server that never connected leaves no row behind, so trying again
    // starts clean. If its script still runs, its token is worthless now.
    if result.is_err() {
        servers::discard_pending_agent(state, &agent.id)?;
        // Gone now, or removed by an admin while the script ran.
        if servers::get_server_kind(state, &agent.id).is_err() {
            return result;
        }
    }
    with_job(job, |job| job.server_id = Some(agent.id.clone()));

    // After a failure too: the handshake already marked the server online.
    set_step(job, Step::Verifying);
    for attempt in 0..REACH_TRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        let test = servers::test_connection(State(state.clone()), Path(agent.id.clone()));
        if test.await.is_ok() {
            return result;
        }
    }
    servers::mark_agent_unreachable(state, &agent.id)?;
    result?;
    Err(Failure::with("agent_unreachable", &AGENT_PORT.to_string()))
}

async fn run_script(
    state: &SharedState,
    job: &str,
    session: &ssh::Session,
    command: &str,
    agent: &servers::PendingAgent,
) -> Result<(), Failure> {
    let script = servers::render_install_script(state, &agent.id, &agent.bootstrap_token)?;
    if script.contains(servers::UNKNOWN_PANEL_IP) {
        return Err(Failure::new("panel_address_unknown"));
    }
    let show = |line: String| {
        with_job(job, |job| {
            if job.lines.len() >= MAX_LINES {
                job.lines.remove(0);
            }
            job.lines.push(line);
        });
    };
    let (mut out, mut err) = (Lines::default(), Lines::default());
    let run = session.run(command, as_input(&script), |stream, data| {
        let lines = if stream == Stream::Stdout {
            &mut out
        } else {
            &mut err
        };
        lines.push(data, show);
    });
    let exit = tokio::time::timeout(INSTALL_TIMEOUT, run).await;
    out.finish(show);
    err.finish(show);
    match exit.map_err(|_| Failure::new("install_timeout"))?? {
        Some(0) => Ok(()),
        Some(code) => Err(Failure::with("script_failed", &code.to_string())),
        None => Err(Failure::new("connection_lost")),
    }
}

// ── Audit ───────────────────────────────────────────────────

/// Who asked, for the audit entries.
struct Actor {
    user_id: String,
    ip: Option<IpAddr>,
    user_agent: Option<String>,
}

fn record(state: &SharedState, actor: &Actor, target: &Target, host_key: &str, outcome: &str) {
    audit::log(
        state,
        AuthEvent::ServerQuickInstall,
        Some(&actor.user_id),
        actor.ip,
        actor.user_agent.as_deref(),
        Some(serde_json::json!({
            "outcome": outcome,
            "server": target.name,
            "host": target.host,
            "ssh_port": target.port,
            "ssh_user": target.user,
            "host_key": host_key,
        })),
    );
}

/// The whole install, to its recorded end.
async fn run(
    state: SharedState,
    job: String,
    target: Target,
    key: PrivateKey,
    host_key: String,
    actor: Actor,
) {
    let failure = install(&state, &job, &target, key, &host_key).await.err();
    let outcome = failure.as_ref().map_or("installed", |f| f.code);
    tracing::info!(server = %target.name, outcome, "Quick Install finished");
    record(&state, &actor, &target, &host_key, outcome);
    with_job(&job, |job| {
        job.failure = failure;
        job.step = Step::Done;
    });
}

// ── Handlers (all behind `require_global_admin`) ────────────

/// POST /api/v1/servers/quick-install/host-key
///
/// The host key of a server, for the admin to compare. Logs in nowhere.
pub async fn host_key(
    axum::Extension(user): axum::Extension<AuthUser>,
    Json(body): Json<HostKeyRequest>,
) -> AppResult<impl IntoResponse> {
    require_person(&user)?;
    let host = check_host(&body.host)?;
    let port = check_port(body.ssh_port)?;
    let host_key = ssh::fetch_host_key(&host, port)
        .await
        .map_err(|e| bad_request(e.code()))?;
    Ok(Json(serde_json::json!({
        "algorithm": host_key.algorithm,
        "fingerprint": host_key.fingerprint,
    })))
}

/// POST /api/v1/servers/quick-install
///
/// Starts an install and returns its id; `GET` on that id follows it.
pub async fn start(
    State(state): State<SharedState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    axum::Extension(user): axum::Extension<AuthUser>,
    Json(body): Json<StartRequest>,
) -> AppResult<impl IntoResponse> {
    require_person(&user)?;
    let target = Target {
        name: check_name(&body.name)?,
        host: check_host(&body.host)?,
        port: check_port(body.ssh_port)?,
        user: check_user(&body.user)?,
    };
    let host_key = check_fingerprint(&body.host_key)?;
    let (text, passphrase) = (body.private_key, body.passphrase);
    let passphrase = passphrase.filter(|p| !p.expose().is_empty());
    if text.expose().len() > MAX_KEY_BYTES
        || passphrase
            .as_ref()
            .is_some_and(|p| p.expose().len() > MAX_PASSPHRASE_BYTES)
    {
        return Err(bad_request("bad_key"));
    }
    let key = tokio::task::spawn_blocking(move || ssh::parse_key(&text, passphrase.as_ref()))
        .await
        .map_err(|_| bad_request("bad_key"))?
        .map_err(|e| bad_request(e.code()))?;

    let id = register(&mut jobs(), &target)?;
    let actor = Actor {
        user_id: user.id,
        ip: Some(addr.ip()),
        user_agent: headers
            .get(USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
    };
    record(&state, &actor, &target, &host_key, "started");
    // Detached from this request: it goes on when the browser goes away.
    tokio::spawn(run(state, id.clone(), target, key, host_key, actor));
    Ok(Json(serde_json::json!({ "ok": true, "id": id })))
}

/// GET /api/v1/servers/quick-install: running and recent installs, newest first.
pub async fn list(
    axum::Extension(user): axum::Extension<AuthUser>,
) -> AppResult<impl IntoResponse> {
    require_person(&user)?;
    let list: Vec<_> = jobs().iter().rev().map(|job| job.view(false)).collect();
    Ok(Json(list))
}

/// GET /api/v1/servers/quick-install/{id}: one install with its output.
pub async fn get(
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_person(&user)?;
    let view = jobs().iter().find(|job| job.id == id).map(|j| j.view(true));
    view.map(Json)
        .ok_or_else(|| AppError::NotFound(message("not_found", "")))
}

/// DELETE /api/v1/servers/quick-install/{id}: forget a finished install.
pub async fn dismiss(
    axum::Extension(user): axum::Extension<AuthUser>,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    require_person(&user)?;
    jobs().retain(|job| job.id != id || job.step != Step::Done);
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::tests::{fake_server, new_key, pem};
    use std::sync::Arc;

    fn target(host: &str, port: u16) -> Target {
        Target {
            name: "test".into(),
            host: host.into(),
            port,
            user: "ubuntu".into(),
        }
    }

    #[test]
    fn only_plain_addresses_ports_and_users_get_through() {
        for (given, kept) in [
            ("192.0.2.7", "192.0.2.7"),
            (" vps-2.example.com ", "vps-2.example.com"),
            ("[2001:db8::1]", "2001:db8::1"),
        ] {
            assert_eq!(check_host(given).ok().as_deref(), Some(kept));
        }
        let long = "a.".repeat(200);
        for host in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a;reboot",
            "$(id)",
            "a/b",
            "user@host",
            "host:22",
            "a..b",
            "fe80::1%eth0",
            "a\nb",
            &long,
        ] {
            assert!(check_host(host).is_err(), "{host:?}");
        }

        assert_eq!(check_port(22).ok(), Some(22));
        assert_eq!(check_port(65535).ok(), Some(65535));
        for port in [0, -1, 65536, i64::MAX] {
            assert!(check_port(port).is_err(), "{port}");
        }

        for user in ["root", "ubuntu", "_svc", "john.doe-2"] {
            assert_eq!(check_user(user).ok().as_deref(), Some(user));
        }
        for user in ["", "-l", "a b", "a;b", "a'b", "a$b", "a\nb", "ü", ".a"] {
            assert!(check_user(user).is_err(), "{user:?}");
        }
        assert!(check_user(&"a".repeat(33)).is_err());

        assert!(check_name(" web 1 ").is_ok());
        assert!(check_name("  ").is_err());
        assert!(check_name("a\nb").is_err());
    }

    #[test]
    fn a_fingerprint_has_to_be_a_whole_one() {
        let good = "SHA256:Nh0Me49Zh9fDw/VYUfq43IJmI1T+XrjiYONPND8GzaM";
        assert_eq!(check_fingerprint(good).ok().as_deref(), Some(good));
        for bad in ["", "SHA256:", "yes", &good[..40], &good[7..]] {
            assert!(check_fingerprint(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn one_install_per_server_and_a_few_at_once() {
        let mut jobs = Vec::new();
        let first = register(&mut jobs, &target("a", 22)).ok().unwrap();
        assert!(register(&mut jobs, &target("a", 22)).is_err());
        assert!(register(&mut jobs, &target("a", 2222)).is_ok());
        for host in ["b", "c", "d"] {
            assert!(register(&mut jobs, &target(host, 22)).is_ok());
        }
        assert!(register(&mut jobs, &target("e", 22)).is_err());

        jobs.iter_mut().for_each(|job| job.step = Step::Done);
        for i in 0..30 {
            let id = register(&mut jobs, &target("a", 22)).ok().unwrap();
            assert!(jobs.len() <= MAX_JOBS, "{i}");
            jobs.iter_mut().for_each(|job| job.step = Step::Done);
            assert_eq!(jobs.last().unwrap().id, id);
        }
        assert!(jobs.iter().all(|job| job.id != first));
    }

    #[test]
    fn output_is_cut_into_plain_lines() {
        let mut shown = Vec::new();
        let mut lines = Lines::default();
        // A character and a color split over two packets.
        for data in [
            &b"one\ntw"[..],
            b"o \xc3",
            b"\xa9\r\n\n\x1b[1;3",
            b"2mgreen\x1b[0m\x07 10%\r20%",
        ] {
            lines.push(data, |line| shown.push(line));
        }
        lines.finish(|line| shown.push(line));
        assert_eq!(shown, ["one", "two é", "green 10%", "20%"]);

        shown.clear();
        lines.push(&vec![b'x'; 3 * MAX_LINE_BYTES], |line| shown.push(line));
        lines.push(b"\nnext\n", |line| shown.push(line));
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[0].chars().count(), MAX_LINE_CHARS + 1);
        assert_eq!(shown[1], "next");
    }

    #[test]
    fn tokens_are_not_shown() {
        let agent = server_token::generate_agent().plaintext;
        let bootstrap = server_token::generate_bootstrap().plaintext;
        let line = printable(&format!(r#"{{"agent_token":"{agent}"}} {bootstrap}"#));
        assert_eq!(line, r#"{"agent_token":"pier_srv_***"} pier_boot_***"#);
    }

    fn facts(text: &str) -> Option<Facts> {
        Facts::parse(&text.lines().map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn the_probe_decides_how_and_whether_to_install() {
        let decide = |text: &str| {
            facts(&format!("Welcome!\n{text}\npier_end=1"))
                .unwrap()
                .command(|arch| arch == "amd64")
        };
        let code = |text: &str| decide(text).unwrap_err().code;
        assert_eq!(
            decide("pier_arch=x86_64\npier_root=user"),
            Ok("bash -s"),
            "root"
        );
        assert_eq!(
            decide("pier_arch=x86_64\npier_root=sudo"),
            Ok("sudo -n bash -s")
        );
        assert_eq!(code("pier_arch=x86_64\npier_root=no"), "no_root");
        assert_eq!(
            code("pier_arch=aarch64\npier_root=user"),
            "agent_not_staged"
        );
        assert_eq!(
            decide("pier_arch=riscv64\npier_root=user"),
            Err(Failure::with("unsupported_processor", "riscv64"))
        );
        let ready = "pier_arch=x86_64\npier_root=user\n";
        assert_eq!(code(&format!("{ready}pier_found=agent")), "has_agent");
        assert_eq!(code(&format!("{ready}pier_found=panel")), "is_panel");
        assert_eq!(
            decide(&format!("{ready}pier_missing=curl")),
            Err(Failure::with("missing_tool", "curl"))
        );
        // Cut off, or not the probe at all.
        assert_eq!(facts("pier_arch=x86_64\npier_root=user"), None);
        assert_eq!(facts("This account is not available."), None);
    }

    #[cfg(unix)]
    fn bash(args: &[&str], input: &[u8]) -> (bool, String) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("bash")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input);
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.success(), text)
    }

    #[cfg(unix)]
    #[test]
    fn the_script_runs_whole_or_not_at_all() {
        let input = as_input("set -e\necho one\ncat\necho two");
        // `cat` would swallow the rest of a script read line by line.
        assert_eq!(bash(&["-s"], &input), (true, "one\ntwo\n".into()));
        let cut = &input[..input.len() - 20];
        assert_eq!(bash(&["-s"], cut).1, "");
        assert!(!bash(&["-s"], &as_input("set -e\nfalse\necho no")).0);
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_is_a_valid_command() {
        let (_, output) = bash(&["-c", PROBE], b"");
        let facts = facts(&output).expect("a complete answer");
        assert!(!facts.arch.is_empty());
        assert!(["user", "sudo", "no"].contains(&facts.root.as_str()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_real_script_is_valid_inside_the_braces() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::healing::wake::layer_tests::state(dir.path());
        let script = servers::render_install_script(&state, "id", "pier_boot_00").unwrap();
        assert!(script.contains("BOOTSTRAP_TOKEN=\"pier_boot_00\""));
        assert!(bash(&["-n", "-s"], &as_input(&script)).0);
    }

    #[tokio::test]
    async fn only_an_unused_server_that_never_connected_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::healing::wake::layer_tests::state(dir.path());
        let add = || servers::insert_agent(&state, "a", "192.0.2.7", 3001, Some("root"), 22);
        let (pending, connected, used) = (add().unwrap(), add().unwrap(), add().unwrap());
        for (sql, id) in [
            (
                "UPDATE servers SET agent_token = 'x' WHERE id = ?1",
                &connected.id,
            ),
            (
                "INSERT INTO services (id, name, service_type, server_id)
                 VALUES ('s', 'pg', 'database', ?1)",
                &used.id,
            ),
        ] {
            state.db.lock().unwrap().execute(sql, [id]).unwrap();
        }
        assert!(servers::discard_pending_agent(&state, &pending.id).unwrap());
        assert!(!servers::discard_pending_agent(&state, &pending.id).unwrap());
        assert!(!servers::discard_pending_agent(&state, &connected.id).unwrap());
        assert!(!servers::discard_pending_agent(&state, &used.id).unwrap());
    }

    /// Runs an install against `answer` and returns its final view and what
    /// the audit log says.
    async fn attempt(
        answer: fn(&str, &[u8]) -> (String, u32),
        host_key: Option<&str>,
    ) -> (serde_json::Value, String, i64) {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::healing::wake::layer_tests::state(dir.path());
        let key = new_key();
        let secret_text = pem(&key);
        let server = fake_server(&key, answer).await;
        let target = target("127.0.0.1", server.port);
        let host_key = host_key.unwrap_or(&server.fingerprint).to_string();
        let id = register(&mut jobs(), &target).ok().unwrap();
        let actor = Actor {
            user_id: "u1".into(),
            ip: None,
            user_agent: None,
        };
        run(Arc::clone(&state), id.clone(), target, key, host_key, actor).await;
        let view = {
            let jobs = jobs();
            jobs.iter().find(|job| job.id == id).unwrap().view(true)
        };
        let db = state.db.lock().unwrap();
        let details: String = db
            .query_row("SELECT details FROM auth_events", [], |r| r.get(0))
            .unwrap();
        let servers: i64 = db
            .query_row("SELECT COUNT(*) FROM servers WHERE is_local = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        for line in secret_text.lines().filter(|l| !l.is_empty()) {
            assert!(!details.contains(line) && !view.to_string().contains(line));
        }
        (view, details, servers)
    }

    fn no_root(_: &str, _: &[u8]) -> (String, u32) {
        let answer = "pier_arch=x86_64\npier_root=no\npier_end=1\n";
        (answer.to_string(), 0)
    }

    fn refused(_: &str, _: &[u8]) -> (String, u32) {
        ("Please login as the user \"ubuntu\"\n".to_string(), 142)
    }

    #[tokio::test]
    async fn a_failed_install_ends_recorded_and_leaves_no_server() {
        let (view, details, servers) = attempt(no_root, None).await;
        assert_eq!(view["error_code"], "no_root");
        assert_eq!(view["running"], false);
        assert_eq!(view["ok"], false);
        assert!(details.contains(r#""outcome":"no_root""#), "{details}");
        assert_eq!(servers, 0);

        // What the server says instead of running the probe is passed on.
        let (view, _, _) = attempt(refused, None).await;
        assert_eq!(view["error_code"], "unexpected_answer");
        assert_eq!(view["lines"][0], "Please login as the user \"ubuntu\"");

        let other = "SHA256:Nh0Me49Zh9fDw/VYUfq43IJmI1T+XrjiYONPND8GzaM";
        let (view, details, _) = attempt(refused, Some(other)).await;
        assert_eq!(view["error_code"], "host_key_changed");
        assert_eq!(view["lines"], serde_json::json!([]));
        assert!(details.contains("host_key_changed"));
    }

    /// Every text is in every catalog, not left to the English fallback, with
    /// the values of the English one.
    #[test]
    fn texts_are_in_every_catalog() {
        const TEXTS: &str = "title button desc manual_note server_name address ssh_port user \
            user_hint private_key private_key_hint choose_file passphrase passphrase_hint \
            key_notice insecure next checking_host confirm_title confirm_desc confirm_howto confirm_check \
            back start step_connecting step_checking step_installing step_verifying done_ok \
            done_failed server_kept output close background_note recent running details dismiss \
            errors.unresolved errors.unreachable errors.timeout errors.no_handshake \
            errors.host_key_changed errors.login_refused errors.connection_lost errors.bad_key \
            errors.passphrase_needed errors.invalid_host errors.invalid_port errors.invalid_user \
            errors.invalid_name errors.host_key_unconfirmed errors.person_only errors.internal \
            errors.already_running errors.too_many errors.unsupported_processor errors.no_root \
            errors.is_panel errors.has_agent errors.missing_tool errors.agent_not_staged \
            errors.unexpected_answer errors.panel_address_unknown errors.install_timeout \
            errors.script_failed errors.agent_unreachable errors.not_found";
        let backend = crate::_rust_i18n_backend();
        for locale in rust_i18n::available_locales!() {
            let locale = locale.to_string();
            for name in TEXTS.split_whitespace() {
                let key = format!("quick_install.{name}");
                let english = backend.translate("en", &key).expect(&key);
                let text = backend.translate(&locale, &key);
                let text = text.unwrap_or_else(|| panic!("{locale}: {key} is missing"));
                assert_eq!(
                    text.matches("%{detail}").count(),
                    english.matches("%{detail}").count(),
                    "{locale}: {key}"
                );
            }
            // The feature keeps its name in every language.
            for name in ["title", "button"] {
                let key = format!("quick_install.{name}");
                let text = backend.translate(&locale, &key).unwrap();
                assert_eq!(text, "Quick Install", "{locale}");
            }
        }
    }
}
