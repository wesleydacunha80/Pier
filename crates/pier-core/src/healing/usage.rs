//! How full the disk with Docker's data is. Compiled into both binaries: each
//! agent measures its own server.

use std::path::{Path, PathBuf};

/// The mount point that holds `path`: the longest one that is a prefix of it.
fn mount_of<'a>(path: &Path, mounts: &'a [(PathBuf, f64)]) -> Option<&'a (PathBuf, f64)> {
    mounts
        .iter()
        .filter(|(mount, _)| path.starts_with(mount))
        .max_by_key(|(mount, _)| mount.components().count())
}

/// Usage in percent of the fuller of the disks holding Docker's and Pier's
/// data. Not the worst disk of the host: a full boot partition or a read-only
/// image mounted at 100 % is nothing a cleanup can help.
pub fn used_percent(data_dir: &Path) -> Option<f64> {
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    let mounts: Vec<(PathBuf, f64)> = disks
        .iter()
        .filter(|d| d.total_space() > 0)
        .map(|d| {
            let used = d.total_space().saturating_sub(d.available_space());
            let percent = used as f64 / d.total_space() as f64 * 100.0;
            (d.mount_point().to_path_buf(), percent)
        })
        .collect();
    let data_dir = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    [Path::new("/var/lib/docker"), &data_dir]
        .iter()
        .filter_map(|p| mount_of(p, &mounts))
        .map(|(_, percent)| *percent)
        .reduce(f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disk_of_a_path_is_its_deepest_mount() {
        let mounts = vec![
            (PathBuf::from("/"), 40.0),
            (PathBuf::from("/var/lib/docker"), 90.0),
            (PathBuf::from("/snap/core/1"), 100.0),
            (PathBuf::from("/var/lib/dock"), 1.0),
        ];
        let percent = |p: &str| mount_of(Path::new(p), &mounts).map(|m| m.1);
        assert_eq!(percent("/var/lib/docker/overlay2"), Some(90.0));
        assert_eq!(percent("/opt/pier/data"), Some(40.0));
        assert_eq!(percent("relative"), None);
    }
}
