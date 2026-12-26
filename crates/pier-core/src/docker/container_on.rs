//! A service's container on whichever server it runs, for the commands that
//! manage and back up databases inside it.

use std::fmt;
use std::process::Stdio;

use anyhow::Result;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::api::servers::AgentConn;
use crate::deploy::remote;
use crate::error::AppResult;
use crate::state::SharedState;

/// The agent of the server the service runs on, or `None` for this one.
pub(crate) fn agent_of(state: &SharedState, service_id: &str) -> AppResult<Option<AgentConn>> {
    crate::deploy::placement::single_remote(state, service_id)
        .map(|server_id| crate::api::servers::get_server_info(state, &server_id))
        .transpose()
}

/// Where to run a command: this server's Docker or another one's agent.
#[derive(Clone, Copy)]
pub(crate) enum On<'a> {
    Here(&'a bollard::Docker),
    There(&'a AgentConn),
}

impl<'a> On<'a> {
    pub(crate) fn new(docker: &'a bollard::Docker, agent: Option<&'a AgentConn>) -> Self {
        agent.map_or(On::Here(docker), On::There)
    }
}

impl<'a> From<&'a bollard::Docker> for On<'a> {
    fn from(docker: &'a bollard::Docker) -> Self {
        On::Here(docker)
    }
}

/// Run a command in a container of another server and return what it printed.
/// One that fails is an error with what it said.
pub(crate) async fn exec_there(
    agent: &AgentConn,
    container: &str,
    argv: &[String],
    input: Option<remote::Job>,
    state_dir: &std::path::Path,
) -> Result<Vec<u8>> {
    let job = input.unwrap_or_else(|| remote::Job::new(agent));
    let mut log = remote::Kept::default();
    let spec = json!({ "kind": "exec", "container": container, "argv": argv });
    let made = job
        .run(&spec, &mut log)
        .await
        .map_err(|e| remote::with_tail(e, &log.text))?;
    if made.size == 0 {
        return Ok(Vec::new());
    }
    let file = Temp(remote::temp_in(state_dir, ".out")?);
    job.fetch(&made, &file.0).await?;
    Ok(tokio::fs::read(&file.0).await?)
}

/// A dump on its way: gone with this value, also when the request is dropped.
struct Temp(std::path::PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a command reads.
pub(crate) enum Input {
    Bytes(Vec<u8>),
    /// Already on the other server, checked.
    Sent(remote::Job),
}

impl From<Vec<u8>> for Input {
    fn from(bytes: Vec<u8>) -> Self {
        Input::Bytes(bytes)
    }
}

pub(crate) struct Container {
    name: String,
    /// With where to put what comes from it on the way.
    agent: Option<(AgentConn, std::path::PathBuf)>,
}

impl fmt::Display for Container {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl Container {
    /// A container of this server.
    pub(crate) fn here(name: String) -> Self {
        Self { name, agent: None }
    }

    /// The database container of a service called `service_name`.
    pub(crate) fn of(
        state: &SharedState,
        service_id: &str,
        service_name: &str,
    ) -> AppResult<Self> {
        let agent = agent_of(state, service_id)?;
        let name = match agent {
            Some(_) => format!("pier-{}", service_name.to_lowercase().replace(' ', "-")),
            None => format!("pier-{service_name}"),
        };
        Ok(Self {
            name,
            agent: agent.map(|conn| (conn, state.config.data_dir.clone())),
        })
    }

    /// Run a command and return its output.
    pub(crate) async fn output(&self, argv: &[String]) -> Result<Vec<u8>> {
        if let Some((agent, dir)) = &self.agent {
            return exec_there(agent, &self.name, argv, None, dir).await;
        }
        let output = Command::new("docker")
            .args(["exec", &self.name])
            .args(argv)
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("docker exec failed: {stderr}");
        }
        Ok(output.stdout)
    }

    /// Bring a command's input to where the container is. Done before anything
    /// is dropped: a transfer that fails must leave the database as it was.
    pub(crate) async fn bring(&self, bytes: Vec<u8>) -> Result<Input> {
        let Some((agent, _)) = &self.agent else {
            return Ok(Input::Bytes(bytes));
        };
        let job = remote::Job::new(agent);
        job.send_bytes(bytes).await?;
        Ok(Input::Sent(job))
    }

    /// Run a command that reads `input`.
    pub(crate) async fn feed(&self, argv: &[String], input: impl Into<Input>) -> Result<()> {
        let mut input = input.into();
        if let (Input::Bytes(bytes), Some(_)) = (&mut input, &self.agent) {
            input = self.bring(std::mem::take(bytes)).await?;
        }
        let bytes = match (input, &self.agent) {
            (Input::Sent(job), Some((agent, dir))) => {
                return exec_there(agent, &self.name, argv, Some(job), dir)
                    .await
                    .map(drop)
                    .map_err(|e| anyhow::anyhow!("restore command failed: {e}"));
            }
            (Input::Bytes(bytes), _) => bytes,
            (Input::Sent(_), None) => anyhow::bail!("the dump is on another server"),
        };

        let mut child = Command::new("docker")
            .args(["exec", "-i", &self.name])
            .args(argv)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(&bytes).await?;
            stdin.shutdown().await?;
        }
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            anyhow::bail!("restore command failed: {stderr}");
        }
        Ok(())
    }
}
