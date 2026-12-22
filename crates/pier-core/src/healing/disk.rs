//! Clean Docker's leftovers when the disk is filling up.
//!
//! The daily cleanup runs by the clock; this one runs by need. It never
//! removes stopped containers: a sleeping service is one.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{events::Note, settings};
use crate::docker::cleanup::{self, CleanupOptions};
use crate::state::SharedState;

const STATE: &str = "healing.disk.state";
/// Wait between cleanups: a second one right after frees nothing.
const COOLDOWN: i64 = 6 * 3600;
/// A build in progress holds a cleanup back, but not on a disk this full.
const URGENT: f64 = 95.0;

#[derive(Serialize, Deserialize, Default)]
struct DiskState {
    last_run: i64,
    /// Told the operator that cleaning was not enough; once per episode.
    alerted: bool,
}

pub fn should_clean(used: f64, threshold: u8, last_run: i64, now: i64) -> bool {
    used >= f64::from(threshold) && now - last_run >= COOLDOWN
}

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
fn used_percent(data_dir: &Path) -> Option<f64> {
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

/// Bytes freed according to the summary of `cleanup::run_once`.
fn reclaimed(summary: &str) -> u64 {
    // "(reclaimed N bytes)", or "(removed M, reclaimed N bytes)" for orphan images.
    summary
        .split("reclaimed ")
        .skip(1)
        .filter_map(|s| s.split(' ').next()?.parse::<u64>().ok())
        .sum()
}

/// Whether a target of the summary failed, wholly or in part.
fn has_failures(summary: &str) -> bool {
    summary.contains("=error (") || summary.contains("=partial (")
}

/// Decimal units, as Docker prints them.
fn human_size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for next in ["kB", "MB", "GB", "TB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {unit}")
    }
}

/// One check. `force` cleans whatever the usage. Returns what was cleaned.
pub(crate) async fn tick(state: &SharedState, force: bool) -> anyhow::Result<Option<Note>> {
    let data_dir = state.config.data_dir.clone();
    let measure = || {
        let data_dir = data_dir.clone();
        async move {
            tokio::task::spawn_blocking(move || used_percent(&data_dir))
                .await
                .ok()
                .flatten()
        }
    };
    let used = measure().await;
    let now = chrono::Utc::now().timestamp();
    let (settings, mut run, deploying) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let deploying: bool = db.query_row(
            "SELECT EXISTS (SELECT 1 FROM services WHERE status = 'deploying')",
            [],
            |r| r.get(0),
        )?;
        let run: DiskState = settings::get_json(&db, STATE).unwrap_or_default();
        (settings::load(&db), run, deploying)
    };
    let store = |run: &DiskState| -> anyhow::Result<()> {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        settings::put_json(&db, STATE, run)
    };

    if !force {
        let Some(used) = used.filter(|_| settings.disk_enabled) else {
            return Ok(None);
        };
        if used < f64::from(settings.disk_threshold) && run.alerted {
            run.alerted = false;
            store(&run)?;
        }
        if !should_clean(used, settings.disk_threshold, run.last_run, now)
            || (deploying && used < URGENT)
        {
            return Ok(None);
        }
    }

    // Before the work: a restart of Pier halfway must not start it over.
    run.last_run = now;
    store(&run)?;
    let summary = cleanup::run_once(
        state,
        &CleanupOptions {
            prune_images: true,
            prune_build_cache: true,
            prune_containers: false,
            prune_orphan_images: settings.disk_orphan_images,
            prune_railpack_buildkit: false,
        },
    )
    .await?;

    let after = measure().await;
    let percent = |v: Option<f64>| v.map_or("?".to_string(), |v| format!("{v:.0}%"));
    let (before, now_used) = (percent(used), percent(after));
    let usage = [("before", before.as_str()), ("after", now_used.as_str())];
    let failed = has_failures(&summary);
    let note = if failed {
        Note::new("disk_failed", &[usage[0], usage[1], ("error", &summary)])
    } else {
        let freed = human_size(reclaimed(&summary));
        Note::new("disk_cleaned", &[usage[0], usage[1], ("freed", &freed)])
    };
    let still_full = after.is_some_and(|v| v >= f64::from(settings.disk_threshold));
    super::record(state, "disk", None, !still_full && !failed, note.clone());

    if still_full && !run.alerted && !force {
        run.alerted = true;
        store(&run)?;
        let message = crate::alerts::text::say(
            state,
            "healing_disk_still_full",
            &[("percent", &percent(after))],
        );
        crate::alerts::hooks::fire_event(state, "docker_cleanup_failure", None, message).await;
    }
    Ok(Some(note))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_above_the_threshold_and_not_again_too_soon() {
        assert!(!should_clean(84.9, 85, 0, 1_000_000));
        assert!(should_clean(85.0, 85, 0, 1_000_000));
        assert!(!should_clean(99.0, 85, 1_000_000, 1_000_000 + COOLDOWN - 1));
        assert!(should_clean(99.0, 85, 1_000_000, 1_000_000 + COOLDOWN));
    }

    #[test]
    fn freed_space_is_added_up() {
        let summary =
            "images=ok (reclaimed 3200000000 bytes) | build_cache=ok (reclaimed 500 bytes)";
        assert_eq!(reclaimed(summary), 3_200_000_500);
        assert_eq!(reclaimed("images=error (no space)"), 0);
        let orphans = "orphan_images=ok (removed 3, reclaimed 1500 bytes)";
        assert_eq!(reclaimed(&format!("{summary} | {orphans}")), 3_200_002_000);
        assert!(!has_failures(orphans));
        assert!(has_failures("orphan_images=partial (removed 2, 1 errors)"));
        assert!(has_failures("images=error (no space)"));
        assert_eq!(human_size(3_200_000_500), "3.2 GB");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(0), "0 B");
    }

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
