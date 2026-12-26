//! Compose stacks that come with more than their compose file: environment,
//! registry credentials, the source they are built from. And what the panel
//! shows of a stack's containers.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use tokio::process::Command;

use crate::jobs::{self, Job};
use crate::{orphan_args, require_auth, SharedState};

/// One lock per stack: two `compose up` at once, or one next to a `down`,
/// would leave whatever the last of them did.
pub type Locks = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;

pub async fn lock(state: &SharedState, stack: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = state.stack_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(stack.to_string()).or_default().clone()
    };
    lock.lock_owned().await
}

/// The same without waiting: `None` when the stack is being worked on.
pub fn try_lock(state: &SharedState, stack: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let lock = {
        let mut locks = state.stack_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(stack.to_string()).or_default().clone()
    };
    lock.try_lock_owned().ok()
}

/// A stack name becomes one folder under `stacks/`. The panel's rule: names
/// with dots, spaces or non-Latin letters are in use.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_control())
}

fn dir_of(state: &SharedState, stack: &str) -> PathBuf {
    FsPath::new(&state.data_dir).join("stacks").join(stack)
}

/// Paths of the source the panel sent last, one per line. Not in the stack's
/// folder: a container may have that one mounted.
pub fn source_list(data_dir: &str, stack: &str) -> PathBuf {
    FsPath::new(data_dir).join("sources").join(stack)
}

/// The Compose project of a stack, said out loud. It is the one its folder
/// gives anyway, but `COMPOSE_PROJECT_NAME` in the service's `.env` would win
/// over that and put the stack in another service's project.
///
/// Nothing for a file with its own `name:`, which only the older `deploy`
/// brings up as it is.
pub fn project_args(stack: &str, yaml: &str) -> Vec<String> {
    if yaml.lines().any(|line| line.starts_with("name:")) {
        return Vec::new();
    }
    let project = crate::stack_copy::project_of(stack);
    if project.is_empty() {
        return Vec::new();
    }
    vec!["-p".to_string(), project]
}

#[derive(Deserialize)]
pub struct Deploy {
    pub stack_name: String,
    pub compose_yaml: String,
    /// The `.env` next to it. Absent keeps the one there.
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub registry_auth: HashMap<String, String>,
    /// Build the services with a `build:` again.
    #[serde(default)]
    pub build: bool,
    #[serde(default)]
    pub no_cache: bool,
    /// Pull the images again and replace the containers.
    #[serde(default)]
    pub fresh: bool,
    /// Only write the files and build: the stack is started later.
    #[serde(default)]
    pub build_only: bool,
}

/// Write the stack and bring it up. `work` holds the temporary files.
pub async fn up(
    job: &Job,
    work: &FsPath,
    source: Option<PathBuf>,
    deploy: &Deploy,
    state: &SharedState,
) -> Result<(), String> {
    if !name_ok(&deploy.stack_name) {
        return Err("invalid stack name".into());
    }
    job.for_stack(&deploy.stack_name);
    let _guard = lock(state, &deploy.stack_name).await;
    // Waiting can take long, and its files must not describe what never ran.
    if !job.is_running() {
        return Err("cancelled".into());
    }
    let dir = dir_of(state, &deploy.stack_name);
    let list = source_list(&state.data_dir, &deploy.stack_name);
    // Sources can be private. Closed one level up: a container that mounts its
    // stack's folder still has to read it.
    for parent in [dir.parent(), list.parent()].into_iter().flatten() {
        jobs::create_private_dir(parent).await?;
    }
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("mkdir: {e}"))?;

    if let Some(archive) = source {
        // On the same disk as the stack: its files are renamed into place.
        let fresh = work.join("source");
        jobs::unpack(job, &archive, &fresh).await?;
        let into = dir.clone();
        tokio::task::spawn_blocking(move || merge_source(&fresh, &into, &list))
            .await
            .map_err(|e| format!("source: {e}"))?
            .map_err(|e| format!("source: {e}"))?;
    }

    // Last, so the repository's own do not replace them. Both take the place
    // of what is there instead of writing through a link.
    let yaml = without_project_name(&deploy.compose_yaml);
    let file = dir.join("docker-compose.yml");
    crate::write_private(&file.to_string_lossy(), yaml.as_bytes())
        .await
        .map_err(|e| format!("write compose file: {e}"))?;
    if let Some(env) = &deploy.env_file {
        crate::write_private(&dir.join(".env").to_string_lossy(), env.as_bytes())
            .await
            .map_err(|e| format!("write .env: {e}"))?;
    }

    let compose = |mut cmd: Command| {
        cmd.arg("compose")
            .args(project_args(&deploy.stack_name, &yaml))
            .arg("-f")
            .arg(&file)
            .current_dir(&dir);
        cmd
    };
    let docker = || jobs::docker_with_auth(work, &deploy.registry_auth);
    if deploy.build {
        // Apart from `up`: this can be cancelled.
        let mut cmd = compose(docker().await?);
        cmd.arg("build");
        if deploy.no_cache {
            cmd.args(["--no-cache", "--pull"]);
        }
        job.step(&mut cmd).await?;
    }
    if deploy.build_only {
        return Ok(());
    }
    let mut cmd = compose(docker().await?);
    cmd.args(["up", "-d"]).args(orphan_args(&yaml));
    if deploy.fresh && !deploy.build {
        cmd.args(["--force-recreate", "--pull", "always"]);
    }
    job.no_way_back()?;
    crate::healing::thaw(state, &deploy.stack_name).await;
    job.step(&mut cmd).await?;
    crate::healing::release(state, &deploy.stack_name).await;
    if deploy.build {
        if let Some(project) = project_args(&deploy.stack_name, &yaml).last() {
            jobs::drop_untagged(job, "com.docker.compose.project", project).await;
        }
    }
    Ok(())
}

/// Bring a stack up again as it was last deployed, for one whose containers are
/// gone. The caller holds its lock.
pub async fn bring_back(state: &SharedState, stack: &str) -> Result<(), String> {
    if !name_ok(stack) {
        return Err("invalid stack name".into());
    }
    let dir = dir_of(state, stack);
    let file = dir.join("docker-compose.yml");
    let yaml = tokio::fs::read_to_string(&file)
        .await
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let out = Command::new("docker")
        .arg("compose")
        .args(project_args(stack, &yaml))
        .arg("-f")
        .arg(&file)
        .args(["up", "-d"])
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("docker: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
}

/// A file must not put itself in another stack's project: the commands that
/// stop and list a stack go by its folder.
fn without_project_name(yaml: &str) -> String {
    let mut out = String::with_capacity(yaml.len());
    for line in yaml.lines().filter(|line| !line.starts_with("name:")) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Put the files of `fresh` into `dir` and remove those the last source had
/// and this one has not. What the app wrote there stays.
///
/// Folders that exist are kept, not replaced: a running container may have one
/// mounted. No link is followed on the way, whoever made it.
fn merge_source(fresh: &FsPath, dir: &FsPath, list: &FsPath) -> std::io::Result<()> {
    let mut sent = Vec::new();
    list_files(fresh, FsPath::new(""), &mut sent)?;
    let sent: HashSet<PathBuf> = sent.into_iter().collect();

    let before = std::fs::read_to_string(list).unwrap_or_default();
    for gone in before.lines().map(PathBuf::from) {
        let inside = gone.components().all(|c| matches!(c, Component::Normal(_)));
        if inside && !sent.contains(&gone) && real_parents(dir, &gone) {
            let path = dir.join(&gone);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(&path)?;
            }
        }
    }

    merge_dir(fresh, dir)?;

    let mut names: Vec<String> = sent
        .iter()
        .filter_map(|p| p.to_str())
        .filter(|p| !p.contains('\n'))
        .map(str::to_string)
        .collect();
    names.sort();
    std::fs::write(list, names.join("\n"))
}

fn list_files(root: &FsPath, rel: &FsPath, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        // Of the entry itself, not of what a link points at.
        if entry.file_type()?.is_dir() {
            list_files(root, &rel, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

/// Whether every folder on the way to `rel` is a real one.
fn real_parents(dir: &FsPath, rel: &FsPath) -> bool {
    let mut path = dir.to_path_buf();
    let Some(parent) = rel.parent() else {
        return false;
    };
    parent.components().all(|part| {
        path.push(part);
        std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir())
    })
}

/// Remove a folder that holds nothing but empty folders.
fn remove_empty(dir: &FsPath) -> bool {
    fn holds_nothing(dir: &FsPath) -> bool {
        std::fs::read_dir(dir).is_ok_and(|mut entries| {
            entries.all(|entry| {
                entry.is_ok_and(|e| {
                    e.file_type().is_ok_and(|t| t.is_dir()) && holds_nothing(&e.path())
                })
            })
        })
    }
    fn remove(dir: &FsPath) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            remove(&entry?.path())?;
        }
        // Refuses one that got a file meanwhile.
        std::fs::remove_dir(dir)
    }
    holds_nothing(dir) && remove(dir).is_ok()
}

fn merge_dir(from: &FsPath, to: &FsPath) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let there = std::fs::symlink_metadata(&target).ok();
        let there_dir = there.as_ref().is_some_and(|m| m.is_dir());
        if entry.file_type()?.is_dir() {
            if there_dir {
                merge_dir(&entry.path(), &target)?;
                continue;
            }
            if there.is_some() {
                std::fs::remove_file(&target)?;
            }
        } else if there_dir && !remove_empty(&target) {
            return Err(std::io::Error::other(format!(
                "{} is a folder on the server and a file in the repository",
                target.display()
            )));
        }
        std::fs::rename(entry.path(), &target)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// What is running
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct StackQuery {
    stack_name: String,
    #[serde(default)]
    container: String,
    #[serde(default)]
    tail: Option<u32>,
    /// Only lines after this moment, as docker writes it.
    #[serde(default)]
    since: Option<String>,
}

fn failure(status: StatusCode, error: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": error.to_string() })),
    )
        .into_response()
}

/// Ids of the stack's containers, stopped ones too. None when it is not here.
async fn ids(state: &SharedState, stack: &str) -> Result<Vec<String>, String> {
    let file = dir_of(state, stack).join("docker-compose.yml");
    if !file.exists() {
        return Ok(Vec::new());
    }
    let yaml = tokio::fs::read_to_string(&file).await.unwrap_or_default();
    let out = Command::new("docker")
        .arg("compose")
        .args(project_args(stack, &yaml))
        .arg("-f")
        .arg(&file)
        .args(["ps", "-a", "-q"])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("docker: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

async fn inspect(ids: &[String]) -> Result<Vec<serde_json::Value>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let out = Command::new("docker")
        .args(["container", "inspect"])
        .args(ids)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("docker: {e}"))?;
    // One that went away meanwhile fails the command; the others are there.
    serde_json::from_slice(&out.stdout).map_err(|e| format!("docker inspect: {e}"))
}

/// The parts of `docker inspect` the panel uses. Not the environment: it holds
/// the service's secrets.
fn summary(info: &serde_json::Value) -> serde_json::Value {
    let name = info["Name"].as_str().unwrap_or_default();
    let ports: Vec<&String> = info["Config"]["ExposedPorts"]
        .as_object()
        .map(|ports| ports.keys().collect())
        .unwrap_or_default();
    let mounts: Vec<serde_json::Value> = info["Mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            serde_json::json!({
                "type": m["Type"],
                "name": m["Name"],
                "source": m["Source"],
                "destination": m["Destination"],
                "driver": m["Driver"],
            })
        })
        .collect();
    serde_json::json!({
        "name": name.trim_start_matches('/'),
        "service": info["Config"]["Labels"]["com.docker.compose.service"],
        "image": info["Config"]["Image"],
        "state": info["State"]["Status"],
        "exit_code": info["State"]["ExitCode"],
        "health": info["State"]["Health"]["Status"],
        "started_at": info["State"]["StartedAt"],
        "exposed_ports": ports,
        "mounts": mounts,
    })
}

/// GET /api/v1/agent/containers?stack_name=
///
/// `present` tells a stack that is not on this server from one with no
/// container.
pub async fn containers(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<StackQuery>,
) -> Response {
    require_auth!(headers, state);
    if !name_ok(&query.stack_name) {
        return failure(StatusCode::BAD_REQUEST, "invalid stack name");
    }
    let found = match ids(&state, &query.stack_name).await {
        Ok(ids) => inspect(&ids).await,
        Err(e) => Err(e),
    };
    match found {
        Ok(list) => Json(serde_json::json!({
            "present": dir_of(&state, &query.stack_name).exists(),
            "containers": list.iter().map(summary).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// POST /api/v1/agent/survey
///
/// What the panel has to know before it moves a stack to or from this server.
pub async fn survey(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(ask): Json<crate::stack_copy::Ask>,
) -> Response {
    require_auth!(headers, state);
    match crate::stack_copy::survey(&ask, FsPath::new(&state.data_dir)).await {
        Ok(found) => Json(found).into_response(),
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// GET /api/v1/agent/containers/logs?stack_name=&container=&tail=&since=
pub async fn logs(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Query(query): Query<StackQuery>,
) -> Response {
    require_auth!(headers, state);
    if !name_ok(&query.stack_name) {
        return failure(StatusCode::BAD_REQUEST, "invalid stack name");
    }
    // The container has to be one of the stack's.
    let list = match ids(&state, &query.stack_name).await {
        Ok(ids) => inspect(&ids).await,
        Err(e) => Err(e),
    };
    let list = match list {
        Ok(list) => list,
        Err(e) => return failure(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    let wanted = format!("/{}", query.container);
    let Some(id) = list
        .iter()
        .find(|c| c["Name"].as_str() == Some(wanted.as_str()))
        .and_then(|c| c["Id"].as_str())
    else {
        return failure(StatusCode::NOT_FOUND, "no such container in this stack");
    };

    let mut cmd = Command::new("docker");
    cmd.args(["logs", "--timestamps", "--tail"])
        .arg(query.tail.unwrap_or(100).min(5000).to_string());
    if let Some(since) = query.since.filter(|s| !s.is_empty()) {
        cmd.arg(format!("--since={since}"));
    }
    let out = cmd.arg(id).stdin(Stdio::null()).output().await;
    match out {
        Ok(out) if out.status.success() => {
            let text = [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).into_owned());
            Json(serde_json::json!({ "lines": in_order(&text) })).into_response()
        }
        Ok(out) => failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&out.stderr),
        ),
        Err(e) => failure(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// Both streams as one, by the timestamp each line starts with.
fn in_order(streams: &[String; 2]) -> Vec<&str> {
    let mut lines: Vec<&str> = streams.iter().flat_map(|s| s.lines()).collect();
    lines.sort_by_key(|line| line.split(' ').next().unwrap_or_default());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pier-stack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(dir: &FsPath, path: &str, text: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn stack_names() {
        for ok in ["pier-web", "pier-app.v2", "pier-Ação", "pier-a..b"] {
            assert!(name_ok(ok), "{ok}");
        }
        for bad in ["", "..", "../x", "a/b", ".hidden", "a\0b"] {
            assert!(!name_ok(bad), "{bad}");
        }
    }

    #[test]
    fn the_project_is_the_one_of_the_folder() {
        assert_eq!(
            project_args("pier-App.v2", "services:\n"),
            ["-p", "pier-appv2"]
        );
        assert!(project_args("pier-web", "name: other\nservices:\n").is_empty());
        assert!(project_args("Ç", "services:\n").is_empty());
    }

    #[test]
    fn a_file_cannot_name_its_project() {
        let yaml = "name: pier-other\nservices:\n  app:\n    container_name: x\n";
        assert_eq!(
            without_project_name(yaml),
            "services:\n  app:\n    container_name: x\n"
        );
    }

    #[test]
    fn a_new_source_keeps_what_the_app_wrote() {
        let root = temp("merge");
        let (one, two, dir) = (root.join("one"), root.join("two"), root.join("stack"));
        std::fs::create_dir_all(&dir).unwrap();
        put(&one, "app.js", "1");
        put(&one, "src/old.js", "old");
        merge_source(&one, &dir, &root.join("list")).unwrap();
        put(&dir, "src/upload.bin", "data");
        put(&dir, "data/db", "data");

        put(&two, "app.js", "2");
        put(&two, "src/new.js", "new");
        merge_source(&two, &dir, &root.join("list")).unwrap();

        assert_eq!(std::fs::read_to_string(dir.join("app.js")).unwrap(), "2");
        assert!(dir.join("src/new.js").exists());
        assert!(!dir.join("src/old.js").exists());
        assert!(dir.join("src/upload.bin").exists());
        assert!(dir.join("data/db").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_can_become_a_file() {
        let root = temp("folder");
        let (one, two, dir) = (root.join("one"), root.join("two"), root.join("stack"));
        std::fs::create_dir_all(&dir).unwrap();
        put(&one, "config/a/b.conf", "1");
        merge_source(&one, &dir, &root.join("list")).unwrap();
        put(&two, "config", "2");
        merge_source(&two, &dir, &root.join("list")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("config")).unwrap(), "2");

        // Not one the app wrote to.
        let three = root.join("three");
        put(&dir, "data/db", "data");
        put(&three, "data", "3");
        assert!(merge_source(&three, &dir, &root.join("list")).is_err());
        assert!(dir.join("data/db").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_stack_is_not_followed() {
        let root = temp("link");
        let (one, two) = (root.join("one"), root.join("two"));
        let (dir, outside) = (root.join("stack"), root.join("outside"));
        for d in [&dir, &outside, &two] {
            std::fs::create_dir_all(d).unwrap();
        }
        put(&one, "conf/a.txt", "a");
        merge_source(&one, &dir, &root.join("list")).unwrap();
        // The app swaps the folder for a link to somewhere else.
        put(&outside, "a.txt", "keep");
        std::fs::remove_dir_all(dir.join("conf")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("conf")).unwrap();

        merge_source(&two, &dir, &root.join("list")).unwrap();
        assert!(outside.join("a.txt").exists());

        put(&two, "conf/b.txt", "b");
        merge_source(&two, &dir, &root.join("list")).unwrap();
        assert!(!outside.join("b.txt").exists());
        assert!(dir.join("conf/b.txt").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn log_lines_of_both_streams_are_in_order() {
        let streams = [
            "2026-01-01T00:00:01Z a\n2026-01-01T00:00:03Z c\n".to_string(),
            "2026-01-01T00:00:02Z b\n".to_string(),
        ];
        assert_eq!(
            in_order(&streams),
            [
                "2026-01-01T00:00:01Z a",
                "2026-01-01T00:00:02Z b",
                "2026-01-01T00:00:03Z c"
            ]
        );
    }

    #[test]
    fn the_summary_leaves_the_environment_out() {
        let info = serde_json::json!({
            "Name": "/pier-web",
            "Config": { "Env": ["SECRET=x"], "Image": "nginx", "ExposedPorts": { "80/tcp": {} } },
            "State": { "Status": "running" },
        });
        let got = summary(&info);
        assert_eq!(got["name"], "pier-web");
        assert_eq!(got["exposed_ports"][0], "80/tcp");
        assert!(!got.to_string().contains("SECRET"));
    }
}
