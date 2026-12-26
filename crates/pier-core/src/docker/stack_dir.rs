//! Removing the directory of a stack, with what its containers wrote there.
//!
//! The core runs as `pier`. A service that keeps its data in a folder beside
//! its compose file (`./data:/data`) mostly writes there as root, and those
//! folders cannot be emptied by `pier`. The Docker daemon can: a container
//! with only that directory mounted does it.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::process::Command;

/// Where the directory is mounted in the container that empties it.
const INSIDE: &str = "/pier-stack";
/// Used when the image of Pier's Traefik, which is there already, does not do.
const FALLBACK_IMAGE: &str = "alpine:3.20";
const LIMIT: Duration = Duration::from_secs(300);

/// Remove `dir` and everything in it. `root_files` also takes what belongs to
/// root: only for a deletion that was asked to take the data along.
pub async fn remove(dir: &Path, root_files: bool) -> Result<()> {
    let is_dir = match tokio::fs::symlink_metadata(dir).await {
        Ok(meta) => meta.is_dir(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let Err(error) = tokio::fs::remove_dir_all(dir).await else {
        return Ok(());
    };
    // `is_dir` is false for a link: Docker would follow it.
    if !is_dir || !root_files || error.kind() != ErrorKind::PermissionDenied {
        return Err(error.into());
    }
    empty_as_root(dir)
        .await
        .with_context(|| format!("{error}, and not removed as root either"))?;
    // Not `remove_dir_all`: listing it may still be root's alone.
    tokio::fs::remove_dir(dir).await?;
    Ok(())
}

async fn empty_as_root(dir: &Path) -> Result<()> {
    // The daemon would look for the path on the host, where it is another one.
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        bail!("Pier runs in a container");
    }
    let mount = mount_of(&whole_path(dir).await?)?;
    let mut last = String::new();
    for (image, pull) in [
        (traefik_image().await, "never"),
        (Some(FALLBACK_IMAGE.to_string()), "missing"),
    ] {
        let Some(image) = image else { continue };
        match run(&mount, &image, pull).await {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
    }
    bail!("{last}")
}

/// The full path, with no links before the last part.
async fn whole_path(dir: &Path) -> Result<PathBuf> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        bail!("not a stack directory: {}", dir.display());
    };
    Ok(tokio::fs::canonicalize(parent).await?.join(name))
}

/// The value of `--mount`, where a comma or a quote would start something else.
fn mount_of(dir: &Path) -> Result<String> {
    match dir.to_str() {
        Some(path) if !path.contains([',', '"', '\n']) => {
            Ok(format!("type=bind,source={path},target={INSIDE}"))
        }
        _ => bail!("cannot mount {}", dir.display()),
    }
}

async fn traefik_image() -> Option<String> {
    let out = Command::new("docker")
        .args(["inspect", "-f", "{{.Image}}", "pier-traefik"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    let image = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !image.is_empty()).then_some(image)
}

/// `find -delete` removes links, never what they point to, and `-xdev` stays
/// out of other file systems mounted in there.
async fn run(mount: &str, image: &str, pull: &str) -> Result<(), String> {
    let name = format!("pier-stack-cleanup-{}", uuid::Uuid::new_v4());
    let output = Command::new("docker")
        .args(["run", "--rm", "--name", &name, "--pull", pull])
        .args(["--network", "none", "--user", "0:0", "--userns", "host"])
        .args(["--cap-drop", "ALL"])
        .args(["--cap-add", "DAC_OVERRIDE", "--cap-add", "FOWNER"])
        .args(["--security-opt", "label=disable"])
        .args(["--mount", mount, "--entrypoint", "find", image])
        .args([INSIDE, "-xdev", "-mindepth", "1", "-delete"])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let result = match tokio::time::timeout(LIMIT, output).await {
        Ok(Ok(out)) if out.status.success() => return Ok(()),
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stderr).trim().to_string(),
        Ok(Err(e)) => format!("docker: {e}"),
        Err(_) => "it took too long".to_string(),
    };
    // Ending the command does not end the container.
    let _ = Command::new("docker")
        .args(["rm", "-f", &name])
        .stdin(Stdio::null())
        .output()
        .await;
    Err(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_directory_goes_and_one_that_is_not_there_is_fine() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("pier-app");
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/file"), "x").unwrap();
        remove(&dir, false).await.unwrap();
        assert!(!dir.exists());
        remove(&dir, true).await.unwrap();
    }

    #[test]
    fn a_path_cannot_add_mount_options() {
        assert_eq!(
            mount_of(Path::new("/opt/pier/data/stacks/pier-app")).unwrap(),
            "type=bind,source=/opt/pier/data/stacks/pier-app,target=/pier-stack"
        );
        assert!(mount_of(Path::new("/data/a,source=/")).is_err());
    }

    /// Against a real Docker, which CI has. Off elsewhere.
    #[tokio::test]
    async fn files_of_root_go_only_when_asked() {
        if std::env::var("PIER_DOCKER_TESTS").is_err() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        let dir = base.path().join("pier-app");
        std::fs::create_dir_all(&dir).unwrap();
        let mount = format!("{}:/d", dir.display());
        let write = format!(
            "mkdir -p /d/data/sub && echo x > /d/data/sub/.hidden \
             && ln -s {} /d/data/link && chmod 0700 /d/data && chown 0:0 /d && chmod 0700 /d",
            outside.display()
        );
        let made = Command::new("docker")
            .args(["run", "--rm", "-v", &mount, FALLBACK_IMAGE])
            .args(["sh", "-c", &write])
            .status()
            .await
            .unwrap();
        assert!(made.success());

        assert!(remove(&dir, false).await.is_err());
        assert!(dir.exists());
        remove(&dir, true).await.unwrap();
        assert!(!dir.exists());
        assert!(outside.join("keep").exists());
    }
}
