//! Clean Docker's leftovers when the disk is filling up.
//!
//! The daily cleanup runs by the clock; this one runs by need. It never
//! removes stopped containers: a sleeping service is one.
//!
//! Each connected server is measured by its agent and cleaned on its own.

use serde::{Deserialize, Serialize};

use super::far::{self, Server};
use super::usage::used_percent;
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

fn state_key(server_id: Option<&str>) -> String {
    match server_id {
        Some(id) => format!("{STATE}.{id}"),
        None => STATE.to_string(),
    }
}

/// Drop what is stored about a server that was removed.
pub(crate) fn forget_server(db: &rusqlite::Connection, server_id: &str) {
    let _ = settings::remove(db, &state_key(Some(server_id)));
}

/// One check of this server and of each connected one. They are apart: one that
/// is slow or does not answer holds up no other.
pub(super) async fn tick_all(state: &SharedState) -> anyhow::Result<()> {
    let servers = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        far::servers(&db)?
    };
    let there = servers.into_iter().map(|(id, name)| async move {
        if let Err(e) = tick(state, Some(&id), false).await {
            tracing::debug!("Auto-healing, disk of {name}: {e}");
        }
    });
    let (here, _) = tokio::join!(
        tick(state, None, false),
        futures_util::future::join_all(there)
    );
    here.map(|_| ())
}

/// Disk usage in percent, of this server or of the one given.
async fn measure(state: &SharedState, there: Option<&Server>) -> anyhow::Result<Option<f64>> {
    if let Some(server) = there {
        return Ok(far::look(state, &server.id).await?.disk);
    }
    let data_dir = state.config.data_dir.clone();
    let used = tokio::task::spawn_blocking(move || used_percent(&data_dir)).await;
    Ok(used.ok().flatten())
}

pub fn should_clean(used: f64, threshold: u8, last_run: i64, now: i64) -> bool {
    used >= f64::from(threshold) && now - last_run >= COOLDOWN
}

/// Bytes freed according to the summary of `cleanup::run_on`.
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

/// One check of this server, or of the one with that id. `force` cleans whatever
/// the usage. Returns what was cleaned.
pub(crate) async fn tick(
    state: &SharedState,
    server_id: Option<&str>,
    force: bool,
) -> anyhow::Result<Option<Note>> {
    let there = match server_id {
        Some(id) => Some(Server::get(state, id).map_err(|e| anyhow::anyhow!("{e}"))?),
        None => None,
    };
    let there = there.as_ref();
    let _acting = match there.map(|server| far::act_on(&server.id)) {
        Some(None) if force => anyhow::bail!(crate::i18n::te("errors.healing.agent_updating")),
        Some(None) => return Ok(None),
        acting => acting,
    };
    let key = state_key(server_id);
    // An agent that does not answer, or is too old, ends it here.
    let used = measure(state, there).await?;
    let now = chrono::Utc::now().timestamp();
    let (settings, mut run, deploying) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let deploying: bool = match server_id {
            Some(id) => crate::api::agent_update::in_use(&db, id)?,
            None => db.query_row(
                "SELECT EXISTS (SELECT 1 FROM services WHERE status = 'deploying')",
                [],
                |r| r.get(0),
            )?,
        };
        let run: DiskState = settings::get_json(&db, &key).unwrap_or_default();
        (settings::load(&db), run, deploying)
    };
    let store = |run: &DiskState| -> anyhow::Result<()> {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        settings::put_json(&db, &key, run)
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
    let summary = cleanup::run_on(
        state,
        there,
        &CleanupOptions {
            prune_images: true,
            prune_build_cache: true,
            prune_containers: false,
            prune_orphan_images: settings.disk_orphan_images,
            prune_railpack_buildkit: false,
        },
    )
    .await?;

    let after = measure(state, there).await.ok().flatten();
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
    // The event list shows the name of the server where a service has its own.
    let who = there.map(|server| ("", server.name.as_str()));
    super::record(state, "disk", who, !still_full && !failed, note.clone());

    if still_full && !run.alerted && !force {
        run.alerted = true;
        store(&run)?;
        let message = crate::alerts::text::say(
            state,
            "healing_disk_still_full",
            &[("percent", &percent(after))],
        );
        let message = cleanup::said(there, message);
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
    fn every_server_has_its_own_state() {
        let db = crate::healing::tests::db();
        let state = DiskState {
            last_run: 5,
            alerted: true,
        };
        settings::put_json(&db, &state_key(Some("far")), &state).unwrap();
        let read = |server| {
            settings::get_json::<DiskState>(&db, &state_key(server)).map(|state| state.last_run)
        };
        assert_eq!(read(Some("far")), Some(5));
        assert_eq!(read(None), None);
        forget_server(&db, "far");
        assert_eq!(read(Some("far")), None);
    }
}
