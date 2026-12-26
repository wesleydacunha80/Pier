//! What a server does to give a stack away or take one in: look at it, stop
//! and start its containers, copy its volumes and images.
//!
//! One source for the core and the agent: both ends of a move have to read a
//! volume the same way, or their checksums say nothing.
//!
//! Volumes are read and written by the Docker daemon, through `docker cp` and
//! a container that is never started. The core does not run as root and could
//! not open them itself, and the stack's own image serves, whatever is in it.
//! Owners, modes, links and file capabilities go along; ACLs and other
//! extended attributes do not, Docker leaves them out.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;

/// On a volume made by a move, with the id of that move. Only those are
/// removed when it fails.
const MOVE_LABEL: &str = "pier.move";
/// On the containers that only hold a volume while it is copied.
const HOLDER_LABEL: &str = "pier.temporary.for=volume-copy";
/// Where a volume is mounted in the container that reads or writes it.
const INSIDE: &str = "/pier-volume";
/// Seconds the containers get to end by themselves. A database cut off in the
/// middle of writing has more to repair.
const STOP_TIMEOUT: &str = "120";

/// Runs commands: a job of the agent, or the core itself.
pub trait Runner: Sync {
    /// Run `cmd` with `input` as its stdin and its stdout written to `output`.
    fn run(
        &self,
        cmd: &mut Command,
        input: Option<&Path>,
        output: Option<&Path>,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

// ---------------------------------------------------------------------------
// Looking
// ---------------------------------------------------------------------------

/// What to look at.
#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Ask {
    /// Compose project whose containers are listed.
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Names of containers that must be free.
    #[serde(default)]
    pub names: Vec<String>,
    /// TCP ports that must be free.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Names of images to look up.
    #[serde(default)]
    pub images: Vec<String>,
    /// Measure the volumes too, which reads all of them.
    #[serde(default)]
    pub sizes: bool,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Survey {
    /// Of the Docker daemon: `amd64`, `arm64`.
    pub arch: String,
    pub containers: Vec<Container>,
    /// The volumes asked for, those the containers use and those of the project,
    /// where they exist.
    pub volumes: BTreeMap<String, Volume>,
    pub taken_names: Vec<String>,
    pub taken_ports: Vec<u16>,
    /// Images asked for that are here.
    pub images: BTreeMap<String, Image>,
    /// Bytes free where Docker keeps volumes, and where this program keeps
    /// its files.
    pub free_docker: Option<u64>,
    pub free_data: Option<u64>,
    /// Both are on the same disk.
    pub one_disk: bool,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Image {
    pub id: String,
    pub digests: Vec<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Container {
    pub id: String,
    pub name: String,
    /// Its name in the compose file.
    pub service: String,
    pub image: String,
    /// The image it was made from, whatever its name means by now.
    pub image_id: String,
    /// `repository@sha256:…` names of the image, from a registry.
    pub digests: Vec<String>,
    /// `image` still means the image it was made from.
    pub current: bool,
    pub image_size: u64,
    pub running: bool,
    pub restarting: bool,
    pub exit_code: i64,
    pub restarts: i64,
    pub started_at: String,
    /// Empty without a health check.
    pub health: String,
    pub mounts: Vec<Mount>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Mount {
    /// `volume`, `bind`, `tmpfs`.
    pub kind: String,
    /// Of a volume.
    pub name: String,
    pub source: String,
    pub destination: String,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Volume {
    pub driver: String,
    pub options: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    /// To about four digits, as Docker says it.
    pub size: Option<u64>,
    /// Ids of the containers that have it, stopped ones too. Not those that
    /// only hold it for a copy.
    pub used_by: Vec<String>,
}

/// The Compose project of a stack: as Compose makes it out of the name of the
/// stack's folder.
pub fn project_of(stack: &str) -> String {
    let project: String = stack
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'))
        .collect();
    project.trim_start_matches(['_', '-']).to_string()
}

async fn docker<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> Result<String, String> {
    let out = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| format!("docker: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

async fn inspect(kind: &str, names: &[String]) -> Result<Vec<serde_json::Value>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![kind.to_string(), "inspect".to_string()];
    args.extend(names.iter().cloned());
    serde_json::from_str(&docker(&args).await?).map_err(|e| format!("docker inspect: {e}"))
}

pub async fn survey(ask: &Ask, data_dir: &Path) -> Result<Survey, String> {
    let arch = docker(&["version", "--format", "{{.Server.Arch}}"]).await?;
    let ids = if ask.project.is_empty() {
        Vec::new()
    } else {
        let filter = format!("label=com.docker.compose.project={}", ask.project);
        lines(&docker(&["ps", "-a", "-q", "--no-trunc", "--filter", &filter]).await?)
    };
    let mut containers = Vec::new();
    for info in inspect("container", &ids).await? {
        let mut container = read_container(&info);
        // Gone for a container that outlived its image: not from a registry
        // then, as far as anybody can tell.
        let images = inspect("image", std::slice::from_ref(&container.image_id)).await;
        if let Some(image) = images.unwrap_or_default().first() {
            container.digests = strings(&image["RepoDigests"]);
            container.image_size = image["Size"].as_u64().unwrap_or(0);
        }
        let named = inspect("image", std::slice::from_ref(&container.image)).await;
        container.current = named
            .unwrap_or_default()
            .first()
            .is_some_and(|i| i["Id"].as_str() == Some(container.image_id.as_str()));
        containers.push(container);
    }

    let mut wanted = ask.volumes.clone();
    for mount in containers.iter().flat_map(|c| &c.mounts) {
        if mount.kind == "volume" {
            wanted.push(mount.name.clone());
        }
    }
    // Also what no container has now: one of a profile that is not active, or
    // of a task that runs now and then.
    if !ask.project.is_empty() {
        let filter = format!("label=com.docker.compose.project={}", ask.project);
        wanted.extend(lines(
            &docker(&["volume", "ls", "-q", "--filter", &filter]).await?,
        ));
    }
    wanted.sort();
    wanted.dedup();
    let there = lines(&docker(&["volume", "ls", "-q"]).await?);
    wanted.retain(|name| there.contains(name));
    let sizes = if ask.sizes && !wanted.is_empty() {
        volume_sizes().await
    } else {
        BTreeMap::new()
    };
    let holders = holders(None).await?;
    let mut volumes = BTreeMap::new();
    for info in inspect("volume", &wanted).await? {
        let name = info["Name"].as_str().unwrap_or_default().to_string();
        let filter = format!("volume={name}");
        let mut used_by =
            lines(&docker(&["ps", "-a", "-q", "--no-trunc", "--filter", &filter]).await?);
        used_by.retain(|id| !holders.contains(id));
        volumes.insert(
            name.clone(),
            Volume {
                driver: info["Driver"].as_str().unwrap_or_default().to_string(),
                options: map(&info["Options"]),
                labels: map(&info["Labels"]),
                size: sizes.get(&name).copied(),
                used_by,
            },
        );
    }

    let mut images = BTreeMap::new();
    for name in &ask.images {
        let there = inspect("image", std::slice::from_ref(name)).await;
        if let Some(image) = there.unwrap_or_default().first() {
            images.insert(
                name.clone(),
                Image {
                    id: image["Id"].as_str().unwrap_or_default().to_string(),
                    digests: strings(&image["RepoDigests"]),
                },
            );
        }
    }

    let names = lines(&docker(&["ps", "-a", "--format", "{{.Names}}"]).await?);
    let root = docker(&["info", "--format", "{{.DockerRootDir}}"]).await?;
    let (docker_disk, data_disk) = disks_of(Path::new(&root), data_dir);
    Ok(Survey {
        arch,
        containers,
        volumes,
        taken_names: ask
            .names
            .iter()
            .filter(|n| names.contains(n))
            .cloned()
            .collect(),
        taken_ports: ask.ports.iter().copied().filter(|p| in_use(*p)).collect(),
        images,
        one_disk: docker_disk.is_some()
            && docker_disk.as_ref().map(|d| &d.0) == data_disk.as_ref().map(|d| &d.0),
        free_docker: docker_disk.map(|d| d.1),
        free_data: data_disk.map(|d| d.1),
    })
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn map(value: &serde_json::Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
        .collect()
}

fn read_container(info: &serde_json::Value) -> Container {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let state = &info["State"];
    Container {
        id: text(&info["Id"]),
        name: text(&info["Name"]).trim_start_matches('/').to_string(),
        service: text(&info["Config"]["Labels"]["com.docker.compose.service"]),
        image: text(&info["Config"]["Image"]),
        image_id: text(&info["Image"]),
        digests: Vec::new(),
        current: false,
        image_size: 0,
        running: state["Running"].as_bool().unwrap_or(false),
        restarting: state["Restarting"].as_bool().unwrap_or(false),
        exit_code: state["ExitCode"].as_i64().unwrap_or(0),
        restarts: info["RestartCount"].as_i64().unwrap_or(0),
        started_at: text(&state["StartedAt"]),
        health: text(&state["Health"]["Status"]),
        mounts: info["Mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| Mount {
                kind: text(&m["Type"]),
                name: text(&m["Name"]),
                source: text(&m["Source"]),
                destination: text(&m["Destination"]),
            })
            .collect(),
    }
}

/// Of every volume here. Empty when Docker does not say: it is only needed to
/// refuse early what would not fit.
async fn volume_sizes() -> BTreeMap<String, u64> {
    let text = docker(&["system", "df", "-v", "--format", "{{json .Volumes}}"])
        .await
        .unwrap_or_default();
    let list: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap_or_default();
    list.iter()
        .filter_map(|v| {
            let size = parse_size(v["Size"].as_str()?)?;
            Some((v["Name"].as_str()?.to_string(), size))
        })
        .collect()
}

/// `1.093GB` in bytes. Docker counts in thousands here.
fn parse_size(text: &str) -> Option<u64> {
    let at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let number: f64 = text[..at].trim().parse().ok()?;
    let unit = match &text[at..] {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        _ => return None,
    };
    Some((number * unit) as u64)
}

/// Whether something listens there. A port this user may not open counts as
/// free: starting the stack will tell.
fn in_use(port: u16) -> bool {
    std::net::TcpListener::bind(("0.0.0.0", port))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
}

/// Where a disk is mounted, and the bytes free on it.
type Disk = Option<(PathBuf, u64)>;

/// The disk of each folder, from one look at both.
fn disks_of(a: &Path, b: &Path) -> (Disk, Disk) {
    let Ok(disks) = sysinfo::Disks::new_with_refreshed_list() else {
        return (None, None);
    };
    let of = |dir: &Path| {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        disks
            .iter()
            .filter(|d| dir.starts_with(d.mount_point()))
            .max_by_key(|d| d.mount_point().as_os_str().len())
            .map(|d| (d.mount_point().to_path_buf(), d.available_space()))
    };
    (of(a), of(b))
}

// ---------------------------------------------------------------------------
// Doing
// ---------------------------------------------------------------------------

/// One thing to do on a server. The core sends these to an agent, and carries
/// them out itself for its own Docker.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Step {
    /// Stop the containers without removing them.
    Halt {
        containers: Vec<String>,
    },
    /// Start them again, as they were.
    Resume {
        containers: Vec<String>,
    },
    /// Write a volume to the output.
    VolumeOut {
        volume: String,
        image: String,
    },
    /// Make a new volume out of the input. Never into one that exists.
    VolumeIn {
        volume: String,
        image: String,
        labels: BTreeMap<String, String>,
        move_id: String,
    },
    /// Read a volume and say what is in it.
    VolumeContent {
        volume: String,
        image: String,
    },
    /// Remove volumes nothing uses. With a `move_id`, only those it made.
    VolumesDrop {
        volumes: Vec<String>,
        move_id: Option<String>,
    },
    /// Get an image by its digest and give it the name the stack uses.
    ImageFetch {
        digest: String,
        reference: String,
        arch: String,
    },
    ImagesOut {
        images: Vec<String>,
    },
    ImagesIn,
}

/// The files of a step, and the `docker` that knows the registry logins.
pub struct Desk<'a> {
    pub input: Option<&'a Path>,
    pub output: &'a Path,
    pub scratch: &'a Path,
    pub docker: Command,
}

/// What a volume holds. Two with the same `sha256` hold the same.
#[derive(Debug, Clone, PartialEq)]
pub struct Content {
    pub entries: u64,
    /// Of all files together.
    pub bytes: u64,
    pub sha256: String,
}

pub async fn carry_out(
    runner: &impl Runner,
    step: &Step,
    mut desk: Desk<'_>,
) -> Result<Option<Content>, String> {
    let nothing_sent = || "nothing was sent for this step".to_string();
    match step {
        Step::Halt { containers } => {
            let mut cmd = Command::new("docker");
            cmd.args(["stop", "-t", STOP_TIMEOUT]).args(containers);
            runner.run(&mut cmd, None, None).await?;
            for info in inspect("container", containers).await? {
                let container = read_container(&info);
                if container.running || container.restarting {
                    return Err(format!("{} did not stop", container.name));
                }
            }
        }
        Step::Resume { containers } => {
            // Of a volume that was being read.
            clear_holders().await;
            // A stop that was asked for goes on without whoever asked: started
            // before it ends, they would end right after.
            let mut stop = Command::new("docker");
            stop.args(["stop", "-t", STOP_TIMEOUT]).args(containers);
            runner.run(&mut stop, None, None).await?;
            let mut cmd = Command::new("docker");
            cmd.arg("start").args(containers);
            runner.run(&mut cmd, None, None).await?;
            for info in inspect("container", containers).await? {
                let container = read_container(&info);
                if !container.running && !container.restarting {
                    return Err(format!("{} did not start", container.name));
                }
            }
        }
        Step::VolumeOut { volume, image } => {
            volume_out(runner, volume, image, desk.output).await?;
        }
        Step::VolumeIn {
            volume,
            image,
            labels,
            move_id,
        } => {
            let input = desk.input.ok_or_else(nothing_sent)?;
            volume_in(runner, volume, image, labels, move_id, input).await?;
        }
        Step::VolumeContent { volume, image } => {
            let written = volume_out(runner, volume, image, desk.scratch).await;
            let content = match written {
                Ok(()) => content_of(desk.scratch).await,
                Err(e) => Err(e),
            };
            let _ = tokio::fs::remove_file(desk.scratch).await;
            return content.map(Some);
        }
        Step::VolumesDrop { volumes, move_id } => {
            volumes_drop(volumes, move_id.as_deref()).await?;
        }
        Step::ImageFetch {
            digest,
            reference,
            arch,
        } => {
            name_ok(digest)?;
            name_ok(reference)?;
            runner
                .run(desk.docker.arg("pull").arg(digest), None, None)
                .await?;
            let args = ["image", "inspect", "-f", "{{.Architecture}}", digest];
            let got = docker(&args).await?;
            if got != *arch {
                return Err(format!("{reference} is for {got}, not for {arch}"));
            }
            // One with a digest of its own is found by that.
            if !reference.contains('@') {
                docker(&["tag", digest, reference]).await?;
            }
        }
        Step::ImagesOut { images } => {
            for image in images {
                name_ok(image)?;
            }
            let mut cmd = Command::new("docker");
            cmd.arg("save").args(images);
            runner.run(&mut cmd, None, Some(desk.output)).await?;
        }
        Step::ImagesIn => {
            let input = desk.input.ok_or_else(nothing_sent)?;
            let mut cmd = Command::new("docker");
            runner.run(cmd.arg("load"), Some(input), None).await?;
        }
    }
    Ok(None)
}

/// Neither an option nor more than one field of a `--mount`.
fn name_ok(name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('-') || name.contains([',', '\n', ' ']) {
        return Err(format!("invalid name: {name:?}"));
    }
    Ok(())
}

async fn volume_exists(name: &str) -> Result<bool, String> {
    let there = docker(&["volume", "ls", "-q"]).await?;
    Ok(there.lines().any(|l| l.trim() == name))
}

/// A container that has the volume and never runs. Returns its id.
async fn holder(volume: &str, image: &str, write: bool) -> Result<String, String> {
    name_ok(volume)?;
    name_ok(image)?;
    // Mounted, one that is not there would be made.
    if !volume_exists(volume).await? {
        return Err(format!("there is no volume {volume}"));
    }
    let access = if write { "" } else { ",readonly" };
    let mount = format!("type=volume,source={volume},target={INSIDE},volume-nocopy{access}");
    docker(&[
        "create",
        "--pull",
        "never",
        "--network",
        "none",
        "--label",
        HOLDER_LABEL,
        "--mount",
        &mount,
        "--entrypoint",
        "/pier",
        image,
        "-",
    ])
    .await
}

/// `-v` takes the unnamed volumes the image itself asks for, which are new and
/// empty. A volume with a name always stays.
async fn drop_holder(id: &str) {
    let _ = docker(&["rm", "-f", "-v", id]).await;
}

/// The containers that hold a volume, or any.
async fn holders(volume: Option<&str>) -> Result<Vec<String>, String> {
    let label = format!("label={HOLDER_LABEL}");
    let mut args = vec!["ps", "-a", "-q", "--no-trunc", "--filter", &label];
    let of_volume = volume.map(|name| format!("volume={name}"));
    if let Some(filter) = &of_volume {
        args.extend(["--filter", filter.as_str()]);
    }
    Ok(lines(&docker(&args).await?))
}

/// Remove what a copy that was cut off left. They keep its volume in use.
pub async fn clear_holders() {
    for id in holders(None).await.unwrap_or_default() {
        drop_holder(&id).await;
    }
}

async fn volume_out(
    runner: &impl Runner,
    volume: &str,
    image: &str,
    into: &Path,
) -> Result<(), String> {
    let id = holder(volume, image, false).await?;
    let mut cmd = Command::new("docker");
    cmd.arg("cp").arg(format!("{id}:{INSIDE}")).arg("-");
    let result = runner.run(&mut cmd, None, Some(into)).await;
    drop_holder(&id).await;
    result.map_err(|e| format!("read volume {volume}: {e}"))
}

async fn volume_in(
    runner: &impl Runner,
    volume: &str,
    image: &str,
    labels: &BTreeMap<String, String>,
    move_id: &str,
    from: &Path,
) -> Result<(), String> {
    name_ok(volume)?;
    // `create` would say yes to one that exists, and its data would be mixed
    // with what comes.
    if volume_exists(volume).await? {
        return Err(format!("the volume {volume} already exists on this server"));
    }
    let mut args = vec!["volume".to_string(), "create".to_string()];
    for (key, value) in labels {
        // Compose compares the hash with its own and offers to start over.
        if key != MOVE_LABEL && key != "com.docker.compose.config-hash" {
            args.extend(["--label".to_string(), format!("{key}={value}")]);
        }
    }
    args.extend(["--label".to_string(), format!("{MOVE_LABEL}={move_id}")]);
    args.push(volume.to_string());
    docker(&args).await?;
    // Made by somebody else in between, it has not got the label.
    let made = inspect("volume", &[volume.to_string()]).await?;
    if made.first().and_then(|v| v["Labels"][MOVE_LABEL].as_str()) != Some(move_id) {
        return Err(format!("the volume {volume} already exists on this server"));
    }

    let id = holder(volume, image, true).await?;
    let mut cmd = Command::new("docker");
    // The archive starts with the mount point itself, so the owner and mode of
    // the volume's root go along.
    cmd.arg("cp").arg("-").arg(format!("{id}:/"));
    let result = runner.run(&mut cmd, Some(from), None).await;
    drop_holder(&id).await;
    result.map_err(|e| format!("write volume {volume}: {e}"))
}

async fn volumes_drop(volumes: &[String], move_id: Option<&str>) -> Result<(), String> {
    let mut left = Vec::new();
    for name in volumes {
        name_ok(name)?;
        if !volume_exists(name).await? {
            continue;
        }
        let found = inspect("volume", std::slice::from_ref(name)).await?;
        let made_by = found.first().and_then(|v| v["Labels"][MOVE_LABEL].as_str());
        if move_id.is_some() && made_by != move_id {
            left.push(format!("{name}: not made by this move"));
            continue;
        }
        // Of a copy that was cut off.
        for id in holders(Some(name)).await? {
            drop_holder(&id).await;
        }
        // Without force: refused while a container has it.
        if let Err(e) = docker(&["volume", "rm", name]).await {
            left.push(format!("{name}: {e}"));
        }
    }
    if left.is_empty() {
        Ok(())
    } else {
        Err(left.join("\n"))
    }
}

pub async fn content_of(archive: &Path) -> Result<Content, String> {
    let archive = archive.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&archive).map_err(|e| format!("open copy: {e}"))?;
        content(std::io::BufReader::with_capacity(256 * 1024, file))
    })
    .await
    .map_err(|e| format!("read copy: {e}"))?
}

/// Every entry of a tar by name, kind, mode, owner, link, attributes and
/// content, whatever their order. Not by time: a folder's changes with what is
/// written into it.
fn content(archive: impl Read) -> Result<Content, String> {
    let bad = |e: std::io::Error| format!("read copy: {e}");
    let mut tar = tar::Archive::new(archive);
    let mut found: Vec<[u8; 32]> = Vec::new();
    let mut bytes = 0u64;
    for entry in tar.entries().map_err(bad)? {
        let mut entry = entry.map_err(bad)?;
        let mut hash = Sha256::new();
        // Each with its length in front, so no two entries read the same.
        let mut add = |part: &[u8]| {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        };
        add(&entry.path_bytes());
        let header = entry.header();
        add(&[header.entry_type().as_byte()]);
        add(&(header.mode().map_err(bad)? & 0o7777).to_le_bytes());
        add(&header.uid().map_err(bad)?.to_le_bytes());
        add(&header.gid().map_err(bad)?.to_le_bytes());
        let link = entry.link_name_bytes().unwrap_or_default().into_owned();
        add(&link);
        let mut attributes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        if let Some(extensions) = entry.pax_extensions().map_err(bad)? {
            for extension in extensions {
                let extension = extension.map_err(bad)?;
                let key = extension.key_bytes();
                let told: [&[u8]; 6] =
                    [b"path", b"linkpath", b"size", b"mtime", b"atime", b"ctime"];
                if !told.contains(&key) {
                    attributes.push((key.to_vec(), extension.value_bytes().to_vec()));
                }
            }
        }
        attributes.sort();
        for (key, value) in &attributes {
            add(key);
            add(value);
        }

        let mut inside = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = entry.read(&mut buf).map_err(bad)?;
            if n == 0 {
                break;
            }
            inside.update(&buf[..n]);
            bytes += n as u64;
        }
        add(&inside.finalize());
        found.push(hash.finalize().into());
    }
    if found.is_empty() {
        return Err("the copy is empty".into());
    }
    found.sort_unstable();
    let mut all = Sha256::new();
    for entry in &found {
        all.update(entry);
    }
    Ok(Content {
        entries: found.len() as u64,
        bytes,
        sha256: hex::encode(all.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(files: &[(&str, &str, u32, u64)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, text, mode, uid) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(*mode);
            header.set_uid(*uid);
            header.set_gid(0);
            header.set_mtime(text.len() as u64);
            tar.append_data(&mut header, path, text.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap()
    }

    #[test]
    fn the_order_of_files_does_not_matter() {
        let one = archive(&[("v/a", "1", 0o600, 999), ("v/b", "2", 0o644, 0)]);
        let two = archive(&[("v/b", "2", 0o644, 0), ("v/a", "1", 0o600, 999)]);
        let got = content(&one[..]).unwrap();
        assert_eq!(got, content(&two[..]).unwrap());
        assert_eq!((got.entries, got.bytes), (2, 2));
    }

    #[test]
    fn every_difference_shows() {
        let base = content(&archive(&[("v/a", "1", 0o600, 999)])[..]).unwrap();
        for other in [
            archive(&[("v/a", "2", 0o600, 999)]),
            archive(&[("v/b", "1", 0o600, 999)]),
            archive(&[("v/a", "1", 0o644, 999)]),
            archive(&[("v/a", "1", 0o600, 0)]),
            archive(&[("v/a", "1", 0o600, 999), ("v/b", "", 0o600, 999)]),
        ] {
            assert_ne!(base.sha256, content(&other[..]).unwrap().sha256);
        }
        assert!(content(&archive(&[])[..]).is_err());
    }

    #[test]
    fn a_copy_cut_off_in_a_file_is_an_error() {
        let whole = archive(&[("v/a", &"x".repeat(4096), 0o600, 0)]);
        assert!(content(&whole[..2000]).is_err());
    }

    #[test]
    fn sizes_as_docker_writes_them() {
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("48.5MB"), Some(48_500_000));
        assert_eq!(parse_size("1.093GB"), Some(1_093_000_000));
        assert_eq!(parse_size("N/A"), None);
    }

    #[test]
    fn names_that_are_options_are_refused() {
        for bad in ["", "-v", "a,readonly", "a b"] {
            assert!(name_ok(bad).is_err(), "{bad}");
        }
        assert!(name_ok("ghcr.io/a/b:1@sha256:00").is_ok());
    }

    #[test]
    fn a_step_reads_back_what_was_sent() {
        let step = Step::VolumesDrop {
            volumes: vec!["a".into()],
            move_id: None,
        };
        let text = serde_json::to_string(&step).unwrap();
        assert!(text.contains(r#""do":"volumes_drop""#), "{text}");
        assert!(matches!(
            serde_json::from_str(&text).unwrap(),
            Step::VolumesDrop { move_id: None, .. }
        ));
    }

    /// Runs what it is given.
    struct Plain;

    impl Runner for Plain {
        async fn run(
            &self,
            cmd: &mut Command,
            input: Option<&Path>,
            output: Option<&Path>,
        ) -> Result<(), String> {
            if let Some(path) = input {
                cmd.stdin(std::fs::File::open(path).unwrap());
            }
            if let Some(path) = output {
                cmd.stdout(std::fs::File::create(path).unwrap());
            }
            let status = cmd.status().await.map_err(|e| e.to_string())?;
            status.success().then_some(()).ok_or("failed".to_string())
        }
    }

    /// Against a real Docker, which CI has. Off elsewhere: it makes volumes.
    #[tokio::test]
    async fn a_volume_arrives_whole() {
        if std::env::var("PIER_DOCKER_TESTS").is_err() {
            return;
        }
        let tag = format!(
            "pier-test-{}-{}",
            env!("CARGO_PKG_NAME"),
            std::process::id()
        );
        let (from, to) = (format!("{tag}-from"), format!("{tag}-to"));
        let image = "alpine:3.20".to_string();
        let write = "cd /d && mkdir -p sub/empty && echo hello > sub/a && ln sub/a sub/hard \
                     && ln -s /etc/passwd link && ln -s gone broken && head -c 3000000 /dev/urandom > big \
                     && printf 'x' > 'name with space' && touch \"$(printf 'long%0200d' 1)\" \
                     && truncate -s 5M sparse && chown -hR 999:998 . && chmod 0700 . && chmod 4755 big \
                     && chown 4000000:5 'name with space'";
        docker(&["volume", "create", &from]).await.unwrap();
        let mount = format!("{from}:/d");
        docker(&["run", "--rm", "-v", &mount, &image, "sh", "-c", write])
            .await
            .unwrap();

        let dir = std::env::temp_dir().join(&tag);
        std::fs::create_dir_all(&dir).unwrap();
        let (copy, scratch) = (dir.join("copy"), dir.join("scratch"));
        let desk = |input| Desk {
            input,
            output: copy.as_path(),
            scratch: scratch.as_path(),
            docker: Command::new("docker"),
        };
        let out = Step::VolumeOut {
            volume: from.clone(),
            image: image.clone(),
        };
        carry_out(&Plain, &out, desk(None)).await.unwrap();
        let sent = content_of(&copy).await.unwrap();
        assert!(sent.entries >= 11, "{sent:?}");

        let take = Step::VolumeIn {
            volume: to.clone(),
            image: image.clone(),
            labels: BTreeMap::from([("com.docker.compose.volume".into(), "d".into())]),
            move_id: "m1".into(),
        };
        carry_out(&Plain, &take, desk(Some(&copy))).await.unwrap();
        // Not a second time over what is there.
        assert!(carry_out(&Plain, &take, desk(Some(&copy))).await.is_err());

        let read = Step::VolumeContent {
            volume: to.clone(),
            image: image.clone(),
        };
        let got = carry_out(&Plain, &read, desk(None)).await.unwrap().unwrap();
        assert_eq!(got, sent);

        let mount = format!("{to}:/d");
        let look = "stat -c '%u:%g %a' /d /d/big '/d/name with space'; readlink /d/link; cat /d/sub/hard; stat -c %h /d/sub/a";
        let seen = docker(&["run", "--rm", "-v", &mount, &image, "sh", "-c", look])
            .await
            .unwrap();
        assert_eq!(
            lines(&seen),
            [
                "999:998 700",
                "999:998 4755",
                "4000000:5 644",
                "/etc/passwd",
                "hello",
                "2"
            ]
        );

        // One byte changed after the copy is noticed.
        docker(&[
            "run",
            "--rm",
            "-v",
            &mount,
            &image,
            "sh",
            "-c",
            "echo hellO > /d/sub/a",
        ])
        .await
        .unwrap();
        let got = carry_out(&Plain, &read, desk(None)).await.unwrap().unwrap();
        assert_ne!(got.sha256, sent.sha256);

        let ask = Ask {
            volumes: vec![from.clone(), to.clone(), "pier-test-none".into()],
            sizes: true,
            ..Default::default()
        };
        let seen = survey(&ask, &dir).await.unwrap();
        assert_eq!(seen.volumes.len(), 2);
        assert!(seen.volumes[&from].size.unwrap() >= 8_000_000, "{seen:?}");
        assert_eq!(seen.volumes[&to].labels[MOVE_LABEL], "m1");
        assert!(seen.free_docker.is_some());

        // A failed move removes only what it made.
        let drop = |move_id: Option<&str>| Step::VolumesDrop {
            volumes: vec![from.clone(), to.clone()],
            move_id: move_id.map(str::to_string),
        };
        assert!(carry_out(&Plain, &drop(Some("m1")), desk(None))
            .await
            .is_err());
        assert!(volume_exists(&from).await.unwrap());
        assert!(!volume_exists(&to).await.unwrap());
        carry_out(&Plain, &drop(None), desk(None)).await.unwrap();
        assert!(!volume_exists(&from).await.unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
