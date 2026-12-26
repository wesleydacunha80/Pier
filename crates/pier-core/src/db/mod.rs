pub mod models;
pub mod ports;
pub mod schema;

use anyhow::Result;
use rusqlite::Connection;
use std::path::Path;

/// Write a consistent snapshot of the database at `src` to `dest`.
///
/// `VACUUM INTO` is the supported way to copy a live SQLite database: it reads
/// through a transaction, so the snapshot includes everything committed to the
/// write-ahead log and can never catch a half-written page.
///
/// Copying the file with `fs::copy` does neither. Under WAL only checkpointed
/// pages live in the main file, and with `wal_autocheckpoint` at 256 pages a
/// quiet control plane can leave the last few minutes — or on a very quiet one,
/// hours — of state exclusively in `pier.db-wal`, which the copy does not
/// touch. Such a "backup" silently restores to an older database, and taking it
/// while writers are active can tear a page on top of that.
///
/// Uses its own short-lived connection rather than the shared one: a VACUUM
/// holds a read transaction for its duration, and blocking every request
/// handler behind the state mutex for the length of a backup is not worth it.
pub fn snapshot_to(src: &Path, dest: &Path) -> Result<()> {
    // VACUUM INTO refuses to overwrite, so clear a previous snapshot first.
    if dest.exists() {
        std::fs::remove_file(dest)?;
    }
    let conn = Connection::open(src)?;
    conn.execute("VACUUM INTO ?1", [dest.to_string_lossy().as_ref()])?;
    Ok(())
}

/// Open SQLite database, configure pragmas, run migrations.
pub fn init_db(path: &Path) -> Result<Connection> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let conn = Connection::open(path)?;

    // `PRAGMA journal_mode` reports the mode it actually ended up in as a
    // result row, and silently keeps the old one if the switch fails —
    // execute_batch would throw that row away and we would never know.
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        tracing::warn!("SQLite refused WAL mode, running in '{mode}' instead");
    }

    conn.execute_batch(
        // synchronous = FULL, not NORMAL.
        //
        // In WAL mode NORMAL does not fsync on commit: the WAL is only synced
        // before a checkpoint, and with the default autocheckpoint of 1000
        // pages (~4 MB) a control-plane database this small can go hours
        // between checkpoints. Everything committed in that window sits in the
        // page cache with no durability guarantee, and an unclean host event
        // can leave a WAL whose header does not validate — which SQLite then
        // discards in full, silently, rolling the database back to the last
        // checkpoint. FULL costs one fsync per commit; for a database that
        // handles deploys rather than traffic that is not a meaningful price.
        //
        // journal_size_limit: a checkpoint resets the WAL but leaves the file
        // at the largest size it ever reached (one long build log is enough).
        // With a limit it is cut back to 4 MB once it has been folded in.
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = FULL;
         PRAGMA wal_autocheckpoint = 256;
         PRAGMA journal_size_limit = 4194304;",
    )?;

    schema::run_migrations(&conn)?;

    // Ensure default network exists (fallback for partial migration)
    let _ = conn.execute(
        "INSERT OR IGNORE INTO networks (id, name, description, driver, is_default)
         VALUES ('default-pier-net', 'pier-net', 'Default network for all services', 'bridge', 1)",
        [],
    );

    // Assign existing services without network to default
    let _ = conn.execute(
        "UPDATE services SET network_id = 'default-pier-net' WHERE network_id IS NULL",
        [],
    );

    tracing::info!("Database initialized at {}", path.display());
    Ok(conn)
}

/// Count total users in the database.
pub fn user_count(conn: &Connection) -> Result<u32> {
    let count: u32 = conn.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
    Ok(count)
}

/// What the daily sweep does to history older than the retention, oldest
/// first in the comment, each taking the age as `?1` (`-90 days`).
///
/// Output is emptied and the row kept, so the lists of deployments and runs
/// stay whole and a rollback still finds its image; only alert events, which
/// are pure log, are deleted. Nothing still running is touched, and neither is
/// `db_query_log`: that one is the audit of what was run on users' databases.
///
/// The date comes first in each condition: the text columns are large, and
/// they are then read only for the old rows, not for every row every day.
const HISTORY_SWEEPS: [&str; 5] = [
    "UPDATE deployments SET build_log = ''
     WHERE started_at < datetime('now', ?1) AND finished_at IS NOT NULL AND build_log != ''",
    "UPDATE deployment_logs SET output = ''
     WHERE started_at < datetime('now', ?1) AND finished_at IS NOT NULL AND output != ''",
    "UPDATE task_runs SET stdout = '', stderr = ''
     WHERE started_at < datetime('now', ?1) AND finished_at IS NOT NULL
       AND (stdout != '' OR stderr != '')",
    "UPDATE schedule_runs SET output = ''
     WHERE started_at < datetime('now', ?1) AND finished_at IS NOT NULL AND output != ''",
    "DELETE FROM alert_events WHERE created_at < datetime('now', ?1)",
];

/// Days of build logs, task output and alert history kept when the setting
/// `history.retention_days` is not there.
const HISTORY_RETENTION_DAYS: u32 = 90;

/// Free the space taken by old logs. These tables only ever grew: every
/// deploy keeps its whole build log, every task run its output.
///
/// `history.retention_days` in settings sets the age (default
/// [`HISTORY_RETENTION_DAYS`]); `0` keeps everything. Returns the rows changed.
/// SQLite reuses the freed pages, so the file stops growing; it is not shrunk.
pub fn prune_history(conn: &Connection) -> usize {
    let days = conn
        .query_row(
            "SELECT value FROM settings WHERE key = 'history.retention_days'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(HISTORY_RETENTION_DAYS);
    if days == 0 {
        return 0;
    }
    let age = format!("-{days} days");
    let mut changed = 0;
    for sql in HISTORY_SWEEPS {
        match conn.execute(sql, [&age]) {
            Ok(n) => changed += n,
            Err(e) => tracing::warn!("history retention failed: {e}"),
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_log(conn: &Connection, id: &str) -> String {
        let sql = "SELECT build_log FROM deployments WHERE id = ?1";
        conn.query_row(sql, [id], |row| row.get(0)).unwrap()
    }

    #[test]
    fn old_finished_logs_are_emptied_and_the_rows_kept() {
        let conn = Connection::open_in_memory().unwrap();
        schema::run_migrations(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO services (id, name, service_type) VALUES ('s', 'web', 'application');
             INSERT INTO deployments (id, service_id, build_log, image_tag, started_at, finished_at) VALUES
               ('old', 's', 'log', 'web:1', datetime('now', '-100 days'), datetime('now', '-100 days')),
               ('running', 's', 'log', NULL, datetime('now', '-100 days'), NULL),
               ('new', 's', 'log', 'web:2', datetime('now', '-1 days'), datetime('now', '-1 days'));",
        )
        .unwrap();

        assert_eq!(prune_history(&conn), 1);
        assert_eq!(build_log(&conn, "old"), "");
        assert_eq!(build_log(&conn, "running"), "log");
        assert_eq!(build_log(&conn, "new"), "log");
        // The row a rollback reads is still there.
        let sql = "SELECT image_tag FROM deployments WHERE id = 'old'";
        let image: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(image, "web:1");
        assert_eq!(prune_history(&conn), 0, "nothing left to do");
    }

    #[test]
    fn retention_of_zero_keeps_everything() {
        let conn = Connection::open_in_memory().unwrap();
        schema::run_migrations(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO settings (key, value) VALUES ('history.retention_days', '0');
             INSERT INTO services (id, name, service_type) VALUES ('s', 'web', 'application');
             INSERT INTO deployments (id, service_id, build_log, started_at, finished_at) VALUES
               ('old', 's', 'log', datetime('now', '-900 days'), datetime('now', '-900 days'));",
        )
        .unwrap();

        assert_eq!(prune_history(&conn), 0);
        assert_eq!(build_log(&conn, "old"), "log");
    }
}
