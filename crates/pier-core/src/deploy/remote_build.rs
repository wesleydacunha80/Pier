//! The deploy pipeline of a service from a repository on another server.
//!
//! The clone happens here, so Git keys and tokens never leave this server. What
//! goes over is the build context without `.git`; the other server builds it,
//! for its own processor.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::remote::{self, Job, Up, Watch};
use super::{build, ServiceInfo};
use crate::api::servers::AgentConn;
use crate::state::SharedState;

/// How long working out a Railpack plan may take.
const PREPARE: Duration = Duration::from_secs(10 * 60);
/// Name of the plan among the files sent. Not one a repository would use: its
/// own file of that name stays out.
const PLAN: &str = ".pier-railpack-plan.json";

/// One run of the pipeline.
pub(super) struct Run<'a> {
    pub state: &'a SharedState,
    pub conn: &'a AgentConn,
    pub service_id: &'a str,
    pub svc: &'a ServiceInfo,
    pub stack_name: &'a str,
    pub image_tag: &'a str,
    pub repo_dir: &'a Path,
    pub no_cache: bool,
}

/// The build log of a deployment, written to its row as it grows.
pub(super) struct Log {
    state: SharedState,
    deploy_id: String,
    text: String,
    saved: Instant,
}

impl Log {
    pub(super) fn new(state: &SharedState, deploy_id: &str, text: String) -> Self {
        Self {
            state: state.clone(),
            deploy_id: deploy_id.to_string(),
            text,
            saved: Instant::now(),
        }
    }

    fn save(&mut self) {
        if let Ok(db) = self.state.db.lock() {
            let _ = db.execute(
                "UPDATE deployments SET build_log = ?1 WHERE id = ?2",
                rusqlite::params![self.text, self.deploy_id],
            );
        }
        self.saved = Instant::now();
    }

    pub(super) fn into_text(self) -> String {
        self.text
    }
}

impl Watch for Log {
    fn log(&mut self, text: &str) {
        self.text.push_str(text);
        if self.saved.elapsed() >= super::LOG_FLUSH_INTERVAL {
            self.save();
        }
    }

    fn step(&mut self, line: &str) {
        self.text.push_str(line);
        self.text.push('\n');
        self.save();
    }

    /// Cancelled by the user, a newer deployment took over, or the service was
    /// deleted and the deployment with it.
    fn cancelled(&self) -> bool {
        self.state.db.lock().is_ok_and(|db| {
            let status = db.query_row(
                "SELECT status FROM deployments WHERE id = ?1",
                [&self.deploy_id],
                |row| row.get::<_, String>(0),
            );
            match status {
                Ok(status) => status != "building" && status != "pending",
                Err(e) => matches!(e, rusqlite::Error::QueryReturnedNoRows),
            }
        })
    }
}

/// Files of this run that go away with it.
pub(super) struct Temp(pub(super) PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Run<'_> {
    /// Build and bring the service up on its server, and record what runs.
    pub(super) async fn deploy(&self, log: &mut Log) -> Result<()> {
        remote::require_jobs(self.conn).await?;
        // Holds the clone's token, and is no part of any build.
        tokio::fs::remove_dir_all(self.repo_dir.join(".git")).await?;
        let context = super::service_context_dir(self.repo_dir, self.svc.root_path.as_deref())?;
        log.step(&format!("Building on {}...", self.conn.host));

        let yaml = match self.svc.build_strategy.as_deref().unwrap_or("dockerfile") {
            "dockerfile" => {
                self.dockerfile(&context, log).await?;
                self.up(&self.image_yaml(), Up::default(), log).await?
            }
            "railpack" => {
                self.railpack(&context, log).await?;
                self.up(&self.image_yaml(), Up::default(), log).await?
            }
            "docker-compose" => {
                let yaml = self.repo_compose(&context).await?;
                let source = Temp(remote::temp_file(self.state, ".tgz")?);
                pack(&context, Vec::new(), &source.0).await?;
                let up = Up {
                    source: Some(source.0.clone()),
                    no_cache: self.no_cache,
                    ..Default::default()
                };
                self.up(&yaml, up, log).await?
            }
            other => bail!("Unknown build strategy: {other}"),
        };
        if log.cancelled() {
            bail!("cancelled");
        }

        if let Ok(db) = self.state.db.lock() {
            let _ = db.execute(
                "UPDATE services
                 SET previous_image_tag = CASE WHEN image = ?1 THEN previous_image_tag
                                               ELSE image END,
                     image = ?1, compose_content = ?2, updated_at = datetime('now') WHERE id = ?3",
                rusqlite::params![self.image_tag, yaml, self.service_id],
            );
        }
        self.drop_old_images().await;
        if let Err(e) =
            crate::api::domains::regenerate_for_service_routed(self.state, self.service_id).await
        {
            log.step(&format!("Updating the domains failed: {e}"));
        }
        Ok(())
    }

    /// Only build the image there, from a Dockerfile or with Railpack.
    pub(super) async fn image(&self, log: &mut dyn Watch) -> Result<()> {
        remote::require_jobs(self.conn).await?;
        tokio::fs::remove_dir_all(self.repo_dir.join(".git")).await?;
        let context = super::service_context_dir(self.repo_dir, self.svc.root_path.as_deref())?;
        match self.svc.build_strategy.as_deref() {
            Some("railpack") => self.railpack(&context, log).await,
            _ => self.dockerfile(&context, log).await,
        }
    }

    fn image_yaml(&self) -> String {
        build::generate_compose_for_image(
            &self.svc.name,
            self.stack_name,
            self.image_tag,
            self.state,
            self.service_id,
        )
    }

    async fn up(&self, yaml: &str, up: Up, log: &mut Log) -> Result<String> {
        log.step("Deploying...");
        remote::app_up(
            self.state,
            self.conn,
            self.service_id,
            self.stack_name,
            yaml,
            &up,
            log,
        )
        .await
    }

    async fn dockerfile(&self, context: &Path, log: &mut dyn Watch) -> Result<()> {
        let source = Temp(remote::temp_file(self.state, ".tgz")?);
        pack(context, Vec::new(), &source.0).await?;
        let archive = source.0.clone();
        let named =
            tokio::task::spawn_blocking(move || remote::dockerfiles_in(&archive, &[])).await??;
        let spec = json!({
            "kind": "build",
            "image": self.image_tag,
            "dockerfile": "Dockerfile",
            "no_cache": self.no_cache,
            "registry_auth": remote::logins_for(self.state, self.service_id, &named),
        });
        self.build(&source.0, &spec, log).await
    }

    async fn build(
        &self,
        source: &Path,
        spec: &serde_json::Value,
        log: &mut dyn Watch,
    ) -> Result<()> {
        let size = tokio::fs::metadata(source).await?.len();
        log.step(&format!("Sending {} KB of source...", size / 1024 + 1));
        let job = Job::new(self.conn);
        job.send_file(source).await?;
        if log.cancelled() {
            bail!("cancelled");
        }
        job.run(spec, log).await?;
        Ok(())
    }

    /// Railpack reads the source and writes a plan here; its BuildKit frontend
    /// carries the plan out there.
    async fn railpack(&self, context: &Path, log: &mut dyn Watch) -> Result<()> {
        let version = railpack_version().await?;
        let vars = build::parse_kv_lines(self.svc.build_env_vars.as_deref());
        // Outside of the clone: a link in it could point this anywhere.
        let plan = Temp(remote::temp_file(self.state, ".json")?);

        let mut cmd = tokio::process::Command::new("railpack");
        cmd.arg("prepare")
            .arg(context)
            .arg("--plan-out")
            .arg(&plan.0)
            .env_clear()
            .kill_on_drop(true);
        // It works on somebody's repository: this server's secrets are in the
        // environment too.
        for name in [
            "PATH",
            "HOME",
            "LANG",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        for (key, value) in &vars {
            cmd.arg("--env").arg(format!("{key}={value}"));
        }
        if let Some(start) = self.svc.start_cmd.as_deref().map(str::trim) {
            if !start.is_empty() {
                cmd.args(["--start-cmd", start]);
            }
        }
        let out = tokio::time::timeout(PREPARE, cmd.output())
            .await
            .map_err(|_| anyhow::anyhow!("railpack took too long to plan the build"))??;
        log.log(&String::from_utf8_lossy(&out.stdout));
        log.log(&String::from_utf8_lossy(&out.stderr));
        if !out.status.success() {
            bail!("railpack could not plan the build");
        }

        let source = Temp(remote::temp_file(self.state, ".tgz")?);
        pack(context, vec![(plan.0.clone(), PLAN.to_string())], &source.0).await?;
        let spec = json!({
            "kind": "build",
            "image": self.image_tag,
            "dockerfile": PLAN,
            "no_cache": self.no_cache,
            "own_builder": true,
            "build_args": {
                "BUILDKIT_SYNTAX": format!("ghcr.io/railwayapp/railpack-frontend:v{version}"),
                "secrets-hash": secrets_hash(&vars),
            },
            "secrets": vars.into_iter().collect::<std::collections::HashMap<_, _>>(),
        });
        self.build(&source.0, &spec, log).await
    }

    /// The repository's compose file, rewritten the way the pipeline on this
    /// server does before networks and ports.
    async fn repo_compose(&self, context: &Path) -> Result<String> {
        let rel = self
            .svc
            .compose_path
            .as_deref()
            .map(|p| p.trim_start_matches('/'))
            .filter(|p| !p.is_empty())
            .unwrap_or("docker-compose.yml");
        let file = crate::safe_path::join_inside(self.repo_dir, context, rel)?;
        if !file.exists() {
            let found = super::find_compose_candidates(context);
            bail!(
                "{rel} not found in the repository. Compose files there: {}",
                if found.is_empty() {
                    "none".to_string()
                } else {
                    found.join(", ")
                }
            );
        }
        let yaml = tokio::fs::read_to_string(&file).await?;
        Ok(super::inject_env_file_into_services(
            &super::strip_compose_version(&yaml),
        ))
    }

    /// Images pile up on a server with nobody there to look: keep the one that
    /// runs and the one a rollback goes back to.
    async fn drop_old_images(&self) {
        let previous: Option<String> = self.state.db.lock().ok().and_then(|db| {
            db.query_row(
                "SELECT previous_image_tag FROM services WHERE id = ?1",
                [self.service_id],
                |row| row.get(0),
            )
            .ok()
            .flatten()
        });
        let Some((repository, _)) = self.image_tag.rsplit_once(':') else {
            return;
        };
        let mut keep = vec![self.image_tag.to_string()];
        keep.extend(previous);
        let spec = json!({ "kind": "prune_images", "repository": repository, "keep": keep });
        if let Err(e) = remote::run_quietly(self.conn, spec).await {
            tracing::warn!("Old images of {} on {}: {e}", repository, self.conn.host);
        }
    }
}

async fn pack(dir: &Path, extra: Vec<(PathBuf, String)>, into: &Path) -> Result<()> {
    let (dir, into) = (dir.to_path_buf(), into.to_path_buf());
    tokio::task::spawn_blocking(move || remote::pack(&dir, &extra, &into)).await?
}

/// Of the CLI here: the frontend that reads its plan has to be the same.
async fn railpack_version() -> Result<String> {
    let out = tokio::process::Command::new("railpack")
        .arg("--version")
        .output()
        .await;
    out.ok()
        .filter(|o| o.status.success())
        .and_then(|o| version_in(&String::from_utf8_lossy(&o.stdout)))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "railpack not found on the main server, which plans the build: \
                 run install.sh there to install it"
            )
        })
}

/// `0.46.2` in `railpack version v0.46.2`.
fn version_in(text: &str) -> Option<String> {
    text.split_whitespace()
        .map(|word| word.trim_start_matches('v'))
        .find(|word| word.split('.').count() == 3 && word.starts_with(|c: char| c.is_ascii_digit()))
        .map(str::to_string)
}

/// Changes with the values, so a build does not reuse layers made with others.
fn secrets_hash(vars: &[(String, String)]) -> String {
    let mut lines: Vec<String> = vars.iter().map(|(k, v)| format!("{k}={v}")).collect();
    lines.sort();
    hex::encode(Sha256::digest(lines.join("\n").as_bytes()))
}

/// Bring back the image that ran before. It is still on the service's server.
pub(super) async fn roll_back(
    state: &SharedState,
    conn: &AgentConn,
    service_id: &str,
    stack_name: &str,
    image: &str,
    log: &mut Log,
) -> Result<String> {
    let yaml = build::generate_compose_for_image("", stack_name, image, state, service_id);
    let up = Up::default();
    remote::app_up(state, conn, service_id, stack_name, &yaml, &up, log).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_railpack_version() {
        assert_eq!(
            version_in("railpack version v0.46.2").as_deref(),
            Some("0.46.2")
        );
        assert_eq!(version_in("0.46.2\n").as_deref(), Some("0.46.2"));
        assert_eq!(version_in("railpack"), None);
    }

    #[test]
    fn secrets_hash_follows_the_values_not_the_order() {
        let var = |k: &str, v: &str| (k.to_string(), v.to_string());
        let one = secrets_hash(&[var("A", "1"), var("B", "2")]);
        assert_eq!(one, secrets_hash(&[var("B", "2"), var("A", "1")]));
        assert_ne!(one, secrets_hash(&[var("A", "1"), var("B", "3")]));
    }
}
