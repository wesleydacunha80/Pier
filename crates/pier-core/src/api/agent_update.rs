//! Bring `pier-agent` on other servers to the version this panel has.
//!
//! The panel holds the agent for both architectures, for enrolling servers.
//! That file goes to the server over the connection the panel already has,
//! and a script there puts it in place. Nothing is needed that an agent with
//! jobs does not have, so agents from before this can be updated too.
//!
//! The agent cannot replace itself: systemd ends all it started when it
//! restarts. The script runs as a unit of its own, and puts the old agent
//! back when the new one does not come up.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header::USER_AGENT, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;

use super::servers::{self, AgentConn};
use crate::auth::audit::{self, AuthEvent};
use crate::auth::middleware::AuthUser;
use crate::deploy::remote;
use crate::error::{AppError, AppResult};
use crate::i18n::te_args;
use crate::state::SharedState;

/// The script gives a new agent 45 seconds, and then the old one as long.
const SWAP_TIMEOUT: Duration = Duration::from_secs(150);
const STAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether the agent runs nothing. A restart ends whatever it started (a
/// deploy, a build, a task) and removes the files of its jobs, such as a dump
/// the panel is still fetching. `$1` its data, `$2` the job of this update.
const IDLE: &str = r#"set -u
idle() {
    local main group root file pid
    main=$(systemctl show -p MainPID --value pier-agent)
    group=$(systemctl show -p ControlGroup --value pier-agent)
    for file in "$1"/jobs/*/input.part "$1"/jobs/*/input "$1"/jobs/*/output; do
        if [ -e "$file" ] && [ "$file" != "$1/jobs/$2/input" ]; then return 1; fi
    done
    [ -n "$group" ] || return 1
    # cgroup v2, both together, and v1. Only builtins from here on: a command
    # would find itself.
    for root in /sys/fs/cgroup /sys/fs/cgroup/unified /sys/fs/cgroup/systemd; do
        [ -r "$root$group/cgroup.procs" ] || continue
        while read -r pid; do
            [ "$pid" = "$main" ] || [ "$pid" = "$$" ] || return 1
        done < "$root$group/cgroup.procs"
        return 0
    done
    return 1
}
# Looking at a container takes the agent a moment, too.
wait_idle() {
    for _ in 1 2 3 4 5; do
        if idle "$1" "$2"; then return 0; fi
        sleep 1
    done
    return 1
}
"#;

/// Checks the file the panel sent and starts [`SWAP`]. Changes nothing before
/// that. Runs as a child of the agent, with the agent's environment.
const STAGE: &str = r#"
fail() { echo "pier_update=$1"; exit 1; }
BIN=/opt/pier/bin/pier-agent
# One this panel no longer knows of, as it restarted: its files are in use.
if systemctl is-active --quiet pier-agent-update; then fail busy; fi
main=$(systemctl show -p MainPID --value pier-agent 2>/dev/null)
[ -f "$BIN" ] && [ "$main" = "$PPID" ] || fail not_a_service
command -v curl >/dev/null && command -v systemd-run >/dev/null || fail not_a_service
data=${PIER_AGENT_DATA_DIR:-/var/lib/pier-agent}
cp "$data/jobs/$PIER_UPDATE_JOB/input" "$BIN.new" && chmod 755 "$BIN.new" || fail not_written
[ "$(sha256sum < "$BIN.new" | cut -d' ' -f1)" = "$PIER_UPDATE_SHA256" ] || fail not_written
cp -p "$BIN" "$BIN.old" || fail not_written
wait_idle "$data" "$PIER_UPDATE_JOB" || fail busy
echo "running $PIER_UPDATE_JOB" > "$BIN.result" || fail not_written
# In a file: systemd would replace what looks like a variable in an argument.
printf '%s\n' "$PIER_UPDATE_SWAP" > "$BIN.swap" || fail not_written
case "${PIER_AGENT_BIND:-}" in ''|'[::]'|0.0.0.0) host=localhost ;; *) host=$PIER_AGENT_BIND ;; esac
systemd-run --quiet --collect --unit=pier-agent-update \
    bash "$BIN.swap" "$BIN" "$PIER_UPDATE_SHA256" "https://$host:${PIER_AGENT_PORT:-3001}/health" \
    "$data" "$PIER_UPDATE_JOB" || fail busy
"#;

/// `$1` the agent's file, `$2` SHA-256 of the new one, `$3` where it answers,
/// `$4` and `$5` as for [`IDLE`].
const SWAP: &str = r#"
trap 'rm -f "$1.swap"' EXIT
up() {
    good=0
    end=$((SECONDS + 45))
    while [ "$SECONDS" -lt "$end" ]; do
        sleep 1
        pid=$(systemctl show -p MainPID --value pier-agent)
        if [ "${pid:-0}" != 0 ] \
            && [ "$(sha256sum < "/proc/$pid/exe" | cut -d' ' -f1)" = "$1" ] \
            && curl -ksf --noproxy '*' --max-time 3 "$2" >/dev/null; then
            good=$((good + 1))
            [ "$good" -lt 5 ] || return 0
        else
            good=0
        fi
    done
    return 1
}
sleep 1
# Again, right before: something may have started meanwhile.
if ! wait_idle "$4" "$5"; then
    rm -f "$1.new" "$1.old"
    echo "busy $5" > "$1.result"
    exit 1
fi
mv -f "$1.new" "$1"
systemctl restart pier-agent
if up "$2" "$3"; then
    rm -f "$1.old"
    echo "ok $5" > "$1.result"
    exit 0
fi
old=$(sha256sum < "$1.old" | cut -d' ' -f1)
mv -f "$1.old" "$1"
systemctl reset-failed pier-agent
systemctl restart pier-agent
up "$old" "$3"
echo "back $5" > "$1.result"
"#;

const RESULT: &str = "cat /opt/pier/bin/pier-agent.result";

// ── Failures ────────────────────────────────────────────────

/// A name from `agent_update.errors` and a value for its text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    code: &'static str,
    detail: String,
}

impl Failure {
    fn new(code: &'static str) -> Self {
        Self {
            code,
            detail: String::new(),
        }
    }

    fn text(&self) -> String {
        te_args(
            &format!("agent_update.errors.{}", self.code),
            &[("detail", &self.detail)],
        )
    }
}

/// What the agent or the connection to it said.
impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Self {
            code: "other",
            detail: e.to_string(),
        }
    }
}

/// What [`STAGE`] stopped at.
fn stage_failure(run: &remote::ShellRun) -> Failure {
    let named = run
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("pier_update="));
    match named {
        Some("busy") => Failure::new("busy"),
        Some("not_a_service") => Failure::new("not_a_service"),
        Some("not_written") => Failure::new("not_written"),
        _ => anyhow::anyhow!("{}", run.stderr.trim()).into(),
    }
}

/// How the swap of `job` ended, from what [`RESULT`] prints. `None` while
/// it goes on.
fn swap_result(text: &str, job: &str) -> Option<Result<(), Failure>> {
    let (word, of) = text.trim().split_once(' ')?;
    match word {
        _ if of != job => None,
        "ok" => Some(Ok(())),
        "back" => Some(Err(Failure::new("put_back"))),
        "busy" => Some(Err(Failure::new("busy"))),
        _ => None,
    }
}

// ── Updates in progress and how the last ones ended ─────────

/// By server. `None` while one runs. In memory: the audit log keeps outcomes.
#[derive(Clone)]
enum Run {
    /// How much is done, in percent.
    Going(u8),
    Failed(Failure),
}

static RUNS: Mutex<Option<HashMap<String, Run>>> = Mutex::new(None);

fn runs() -> MutexGuard<'static, Option<HashMap<String, Run>>> {
    RUNS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the agent of that server is being updated: it restarts meanwhile.
pub(crate) fn is_running(id: &str) -> bool {
    let runs = runs();
    runs.as_ref()
        .is_some_and(|runs| matches!(runs.get(id), Some(Run::Going(_))))
}

/// False when an update of that server is running.
fn begin(id: &str) -> bool {
    let mut runs = runs();
    let runs = runs.get_or_insert_with(HashMap::new);
    if matches!(runs.get(id), Some(Run::Going(_))) {
        return false;
    }
    runs.insert(id.to_string(), Run::Going(5));
    true
}

fn progress(id: &str, percent: u8) {
    if let Some(Run::Going(now)) = runs().as_mut().and_then(|runs| runs.get_mut(id)) {
        *now = percent;
    }
}

fn end(id: &str, failure: Option<Failure>) {
    let mut runs = runs();
    let runs = runs.get_or_insert_with(HashMap::new);
    match failure {
        Some(failure) => runs.insert(id.to_string(), Run::Failed(failure)),
        None => runs.remove(id),
    };
}

// ── The panel's own copy ────────────────────────────────────

/// `uname -m` as Rust and the agent say it, to the name in a release.
fn release_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("amd64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// SHA-256 of the panel's agent file, read again only once it changed.
async fn staged_hash(file: PathBuf) -> Option<String> {
    type Seen = (SystemTime, u64, String);
    static SEEN: Mutex<Option<HashMap<PathBuf, Seen>>> = Mutex::new(None);
    let meta = tokio::fs::metadata(&file).await.ok()?;
    let (time, size) = (meta.modified().ok()?, meta.len());
    if let Some((t, s, hash)) = SEEN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|seen| seen.get(&file))
    {
        if (*t, *s) == (time, size) {
            return Some(hash.clone());
        }
    }
    let hash = remote::hash_file(&file).await.ok()?;
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(file, (time, size, hash.clone()));
    Some(hash)
}

// ── State of the agents ─────────────────────────────────────

/// How the agent that answered `info` compares to the panel's. An agent that
/// does not tell its hash is from before the panel could ask.
fn compare(info: &serde_json::Value, staged: Option<&str>) -> &'static str {
    match (info["sha256"].as_str(), staged) {
        (_, None) => "unavailable",
        (Some(own), Some(staged)) if own == staged => "current",
        _ => "outdated",
    }
}

async fn state_of(conn: &AgentConn) -> &'static str {
    let Ok(info) = remote::info(conn).await else {
        return "offline";
    };
    // One without `info` cannot take a file: updated by hand, once.
    let Some(info) = info else { return "manual" };
    let file = info["arch"]
        .as_str()
        .and_then(release_arch)
        .and_then(servers::staged_agent);
    let staged = match file {
        Some(file) => staged_hash(file).await,
        None => None,
    };
    compare(&info, staged.as_deref())
}

// ── The update ──────────────────────────────────────────────

/// Work of the panel on that server that a restart of its agent would break.
/// What only the agent knows of is looked for on the server.
pub(crate) fn in_use(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS (SELECT 1 FROM deployments d JOIN services s ON s.id = d.service_id
                         WHERE s.server_id = ?1 AND d.status IN ('building', 'pending'))
             OR EXISTS (SELECT 1 FROM service_moves
                         WHERE phase IN ('working', 'moved') AND ?1 IN (from_server, to_server))
             OR EXISTS (SELECT 1 FROM task_runs
                         WHERE server_id = ?1 AND status IN ('pending', 'running'))",
        [id],
        |row| row.get(0),
    )
}

async fn update(id: &str, conn: &AgentConn) -> Result<(), Failure> {
    let Some(info) = remote::info(conn).await? else {
        return Err(Failure::new("manual"));
    };
    let file = info["arch"]
        .as_str()
        .and_then(release_arch)
        .and_then(servers::staged_agent)
        .ok_or_else(|| Failure::new("unavailable"))?;

    let job = remote::Job::new(conn);
    progress(id, 10);
    let sha256 = job.send_file(&file).await?.sha256;
    progress(id, 45);
    let env = serde_json::json!({
        "PIER_UPDATE_JOB": job.id(),
        "PIER_UPDATE_SHA256": sha256,
        "PIER_UPDATE_SWAP": format!("{IDLE}{SWAP}"),
    });
    let stage = format!("{IDLE}{STAGE}");
    let lost = match remote::shell(conn, &stage, env, STAGE_TIMEOUT).await {
        Ok(staged) if !staged.success => return Err(stage_failure(&staged)),
        Ok(_) => None,
        // The agent may be restarting already: the result tells.
        Err(e) => Some(Failure::from(e)),
    };

    let started = Instant::now();
    while started.elapsed() < SWAP_TIMEOUT {
        // The new agent is watched for up to about 45 seconds.
        let waited = started.elapsed().as_secs().min(45);
        progress(id, 60 + (waited * 7 / 9) as u8);
        tokio::time::sleep(Duration::from_secs(3)).await;
        // No answer: it is restarting.
        let asked = remote::shell(conn, RESULT, serde_json::json!({}), Duration::from_secs(10));
        if let Ok(run) = asked.await {
            if let Some(end) = swap_result(&run.stdout, job.id()) {
                return end;
            }
        }
    }
    Err(lost.unwrap_or_else(|| Failure::new("no_answer")))
}

// ── Handlers (behind `require_global_admin`) ────────────────

/// GET /api/v1/servers/agents: every connected agent, by server.
pub async fn list(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let servers: Vec<(String, String)> = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let mut query = db.prepare("SELECT id, name FROM servers WHERE kind = 'agent'")?;
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let asked = servers.into_iter().filter_map(|(id, name)| {
        // Not one that left for its own panel, or is yet to connect.
        let conn = servers::get_server_info(&state, &id).ok()?;
        (!conn.token.is_empty()).then_some(async move {
            let last = runs().as_ref().and_then(|runs| runs.get(&id).cloned());
            let (now, percent, error) = match last {
                Some(Run::Going(percent)) => ("updating", Some(percent), None),
                Some(Run::Failed(failure)) => (state_of(&conn).await, None, Some(failure)),
                None => (state_of(&conn).await, None, None),
            };
            let error = error.filter(|_| now != "current").map(|f| f.text());
            let agent = serde_json::json!({
                "name": name,
                "host": conn.host,
                "state": now,
                "percent": percent,
                "error": error,
            });
            (id, agent)
        })
    });
    let agents: serde_json::Map<_, _> = futures_util::future::join_all(asked)
        .await
        .into_iter()
        .collect();
    Ok(Json(agents))
}

/// POST /api/v1/servers/{id}/agent-update: starts it, [`list`] tells the rest.
pub async fn start(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> AppResult<impl IntoResponse> {
    // The router lets another panel with a token in too.
    if user.is_peer {
        return Err(AppError::Forbidden(Failure::new("person_only").text()));
    }
    if servers::get_server_kind(&state, &id)? != servers::KIND_AGENT {
        return Err(AppError::BadRequest(Failure::new("not_an_agent").text()));
    }
    let conn = servers::get_server_info(&state, &id)?;
    let busy = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        in_use(&db, &id)?
    };
    if busy {
        return Err(AppError::Conflict(Failure::new("busy").text()));
    }
    if !begin(&id) {
        return Err(AppError::Conflict(Failure::new("already_running").text()));
    }
    // Asked after `begin`: from here on auto-healing starts nothing there.
    if crate::healing::far::is_acting(&id) {
        end(&id, None);
        return Err(AppError::Conflict(Failure::new("busy").text()));
    }
    let ip = addr.ip();
    let agent = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    tokio::spawn(async move {
        let failure = update(&id, &conn).await.err();
        let outcome = failure.as_ref().map_or("updated", |f| f.code);
        tracing::info!(server = %conn.host, outcome, "agent update finished");
        audit::log(
            &state,
            AuthEvent::ServerAgentUpdate,
            Some(&user.id),
            Some(ip),
            agent.as_deref(),
            Some(serde_json::json!({ "server_id": id, "host": conn.host, "outcome": outcome })),
        );
        end(&id, failure);
    });
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_is_current_only_with_the_panels_own_file() {
        let info = |sha: &str| serde_json::json!({ "sha256": sha });
        assert_eq!(compare(&info("a"), Some("a")), "current");
        assert_eq!(compare(&info("b"), Some("a")), "outdated");
        assert_eq!(compare(&serde_json::json!({}), Some("a")), "outdated");
        assert_eq!(compare(&info("a"), None), "unavailable");
    }

    #[test]
    fn only_the_result_of_this_update_counts() {
        assert_eq!(swap_result("ok abc\n", "abc"), Some(Ok(())));
        assert_eq!(
            swap_result("back abc", "abc"),
            Some(Err(Failure::new("put_back")))
        );
        assert_eq!(
            swap_result("busy abc", "abc"),
            Some(Err(Failure::new("busy")))
        );
        for text in ["", "running abc", "ok other", "back other", "ok"] {
            assert_eq!(swap_result(text, "abc"), None, "{text}");
        }
    }

    #[test]
    fn one_update_at_a_time_on_a_server() {
        assert!(begin("one"));
        assert!(!begin("one"));
        assert!(begin("two"));
        progress("two", 45);
        assert!(!begin("two"), "still running with progress");
        progress("none", 45);
        assert!(begin("none"), "progress starts nothing");
        end("none", None);
        end("one", Some(Failure::new("busy")));
        assert!(begin("one"));
        end("one", None);
        end("two", None);
    }

    #[test]
    fn work_on_the_server_holds_the_update_back() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE services (id TEXT, server_id TEXT);
             CREATE TABLE deployments (service_id TEXT, status TEXT);
             CREATE TABLE service_moves (from_server TEXT, to_server TEXT, phase TEXT);
             CREATE TABLE task_runs (server_id TEXT, status TEXT);
             INSERT INTO services VALUES ('s', 'deploys'), ('t', 'idle');
             INSERT INTO deployments VALUES ('s', 'building'), ('t', 'success');
             INSERT INTO service_moves VALUES ('from', 'to', 'working'), ('idle', 'idle', 'done');
             INSERT INTO task_runs VALUES ('task', 'running'), ('idle', 'failed');",
        )
        .unwrap();
        for id in ["deploys", "from", "to", "task"] {
            assert!(in_use(&db, id).unwrap(), "{id}");
        }
        assert!(!in_use(&db, "idle").unwrap());
    }

    #[test]
    fn every_text_is_in_every_catalog() {
        const KEYS: &str = "title note current outdated updating offline manual unavailable \
                            update update_all confirm confirm_all errors.busy \
                            errors.not_a_service errors.not_written errors.put_back \
                            errors.no_answer errors.manual errors.unavailable errors.other \
                            errors.already_running errors.not_an_agent errors.person_only";
        let backend = crate::_rust_i18n_backend();
        for locale in rust_i18n::available_locales!() {
            let locale = locale.to_string();
            for name in KEYS.split_whitespace() {
                let key = format!("agent_update.{name}");
                let text = backend.translate(&locale, &key);
                let text = text.unwrap_or_else(|| panic!("{locale}: {key} is missing"));
                assert_eq!(text.contains("%{detail}"), name == "errors.other", "{key}");
                // These go inside JS strings.
                if name.starts_with("confirm") {
                    assert!(!text.contains(['\'', '"']), "{locale}: {key}");
                }
            }
        }
    }
}
