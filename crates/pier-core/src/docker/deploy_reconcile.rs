//! Boot-time reconciliation of services left mid-deploy.
//!
//! A deploy marks its `services` row `deploying` up front and the background
//! task settles it when the work ends. If the process dies in between — a
//! crash, an upgrade, an OOM kill during a large image pull — that task dies
//! with it and nothing is left to move the row. The service is then pinned at
//! `deploying` forever: `redeploy` and `restart` are the only actions offered
//! and both refuse, so the operator's only way out is to delete and recreate.
//!
//! On every boot we therefore settle those rows against reality. A running
//! container carrying the service's `pier.service.id` label means the deploy
//! actually landed before the interruption; anything else is reported as
//! failed, which is honest — we cannot know how far it got — and actionable,
//! because Redeploy works from there.

use anyhow::Result;
use bollard::query_parameters::ListContainersOptions;

/// Settle every service still marked `deploying` by a previous process.
///
/// Best-effort and fire-and-forget: a Docker or DB failure is logged and
/// swallowed rather than blocking startup. A stale row is bad; refusing to
/// boot over one is worse.
pub fn run_on_boot(state: crate::state::SharedState) {
    // Before anything can start a new deploy: those are not left over.
    let left = left_over(&state);
    tokio::spawn(async move {
        crate::deploy::start_first::recover(&state).await;
        let settled = match left {
            Ok(left) => reconcile(&state, left).await,
            Err(e) => Err(e),
        };
        match settled {
            Ok(0) => {}
            Ok(n) => tracing::info!("Settled {n} service(s) left mid-deploy by a previous process"),
            Err(e) => tracing::warn!("Deploy reconcile failed: {e}"),
        }
    });
}

/// Whether the service's stack is up on another server. One that does not
/// answer leaves it unknown, which counts as no.
async fn runs_on(state: &crate::state::SharedState, server_id: &str, name: &str) -> bool {
    let stack_name = format!("pier-{}", name.to_lowercase().replace(' ', "-"));
    let Ok(conn) = crate::api::servers::get_server_info(state, server_id) else {
        return false;
    };
    crate::deploy::remote::containers(&conn, &stack_name)
        .await
        .is_ok_and(|found| {
            found["containers"]
                .as_array()
                .is_some_and(|list| list.iter().any(|c| c["state"] == "running"))
        })
}

/// Id and name of the services left mid-deploy, and the last deployment then.
type LeftOver = (Vec<(String, String)>, i64);

fn left_over(state: &crate::state::SharedState) -> Result<LeftOver> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let mut stmt = db.prepare(
        // One that was being moved is settled by `deploy::relocate`.
        "SELECT id, name FROM services
         WHERE status = 'deploying'
           AND id NOT IN (SELECT service_id FROM service_moves
                          WHERE phase IN ('working', 'moved'))",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .filter_map(|r| r.ok())
        .collect();
    let last = db.query_row("SELECT COALESCE(MAX(rowid), 0) FROM deployments", [], |r| {
        r.get(0)
    })?;
    Ok((rows, last))
}

async fn reconcile(state: &crate::state::SharedState, (stuck, last): LeftOver) -> Result<usize> {
    if stuck.is_empty() {
        return Ok(0);
    }

    let containers = state
        .docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await?;

    let mut settled = 0usize;
    for (service_id, name) in stuck {
        let is_running = match crate::deploy::placement::app_server(state, &service_id) {
            Some(server_id) => runs_on(state, &server_id, &name).await,
            None => containers.iter().any(|c| {
                let labelled = c
                    .labels
                    .as_ref()
                    .and_then(|l| l.get("pier.service.id"))
                    .is_some_and(|s| *s == service_id);
                let running = c
                    .state
                    .as_ref()
                    .map(|s| format!("{s:?}").to_lowercase())
                    .is_some_and(|s| s == "running");
                labelled && running
            }),
        };

        let (service_status, log_status, note) = if is_running {
            (
                "running",
                "success",
                "Deploy had finished before the restart; status recovered on boot.",
            )
        } else {
            (
                "failed",
                "failed",
                "Deploy was interrupted by a restart and never completed. Redeploy to retry.",
            )
        };

        if let Ok(db) = state.db.lock() {
            let newer = db
                .query_row(
                    "SELECT COUNT(*) FROM deployments WHERE service_id = ?1 AND rowid > ?2",
                    rusqlite::params![service_id, last],
                    |r| r.get::<_, i64>(0),
                )
                .is_ok_and(|n| n > 0);
            if newer {
                continue;
            }
            // Guarded on the old value: a deploy started since the list was
            // read must not be clobbered.
            let _ = db.execute(
                "UPDATE services SET status = ?1, updated_at = datetime('now')
                 WHERE id = ?2 AND status = 'deploying'",
                rusqlite::params![service_status, service_id],
            );
            // Failed whatever runs: that can be the version from before.
            let _ = db.execute(
                "UPDATE deployments SET status = 'failed', finished_at = datetime('now'),
                        build_log = COALESCE(build_log, '') || ?1
                  WHERE service_id = ?2 AND rowid <= ?3
                    AND status IN ('building', 'pending')",
                rusqlite::params![
                    "\nInterrupted by a restart of Pier. Redeploy to retry.\n",
                    service_id,
                    last
                ],
            );
            // Close the log row the dead task opened, so the panel does not
            // show a deploy that is still 'running' hours later.
            let _ = db.execute(
                "UPDATE deployment_logs
                    SET status = ?1, finished_at = datetime('now'),
                        output = output || ?2
                  WHERE service_id = ?3 AND finished_at IS NULL",
                rusqlite::params![log_status, format!("\n{note}\n"), service_id],
            );
        }

        tracing::info!("Service '{name}' was stuck at 'deploying' — settled as {service_status}");
        settled += 1;
    }

    Ok(settled)
}
