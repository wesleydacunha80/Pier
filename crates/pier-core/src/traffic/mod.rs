//! Network traffic of this machine and of every server with an agent, one
//! total per server and day.
//!
//! Linux counts the bytes of every network interface since boot. Every
//! [`SAMPLE_INTERVAL`] that counter is read, here directly and on the other
//! servers through the agent's `/metrics`, and what it grew by is added to the
//! server's row of the current day (see [`counter`] for which interface).
//!
//! The last reading of each server is stored next to its totals: after Pier or
//! an agent was down, the next reading picks up where the last one left off,
//! and a reboot, which sets the counter back to zero, is told apart by the
//! kernel's boot id. Nothing from before the first reading is counted. The
//! agent itself stores nothing.
//!
//! Peers (`kind = 'peer'`) run their own Pier, which counts for itself; the
//! panel asks them through the federation proxy.

mod counter;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Result;
use chrono::{Days, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension};

use crate::state::SharedState;
use counter::Reading;

/// This machine's `server_id` in the tables, whatever the id of its row in
/// `servers`, which is only created once the public address is known.
pub const LOCAL: &str = "local";

/// How often the counters are read: what a sudden reboot can lose at most.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(300);

/// An agent answers within this time or is tried again at the next sample.
const AGENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Days shown, today included.
const WINDOW_DAYS: u64 = 30;

/// Days kept: thirteen months.
const KEEP_DAYS: u64 = 396;

/// Slack when comparing the boot time with the time of the last reading.
const CLOCK_SLACK_SECS: i64 = 60;

/// How the last reading of a server went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Not read yet.
    Pending,
    Ok,
    /// The agent is from before it could report its traffic.
    Outdated,
    /// The interface is out of sight, as in a container on a Docker network.
    Unsupported,
    Unreachable,
}

static STATUS: LazyLock<Mutex<HashMap<String, Status>>> = LazyLock::new(Mutex::default);

fn statuses() -> MutexGuard<'static, HashMap<String, Status>> {
    STATUS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The reading stored by the previous sample.
struct Last {
    iface: String,
    boot_id: String,
    at: i64,
    rx: i64,
    tx: i64,
}

/// Traffic of one day, in bytes.
#[derive(Debug, serde::Serialize)]
pub struct Day {
    pub day: NaiveDate,
    pub rx: i64,
    pub tx: i64,
}

/// The last [`WINDOW_DAYS`] days of one server.
#[derive(Debug, serde::Serialize)]
pub struct Summary {
    pub status: Status,
    /// First day counted, when it falls inside the window.
    pub since: Option<NaiveDate>,
    pub rx_bytes: i64,
    pub tx_bytes: i64,
    /// Every day of the window, oldest first; empty before the first reading.
    pub days: Vec<Day>,
}

/// Bytes received and sent since the previous reading.
fn added(last: Option<&Last>, now: &Reading) -> (i64, i64) {
    let since_zero = (now.rx, now.tx);
    let Some(last) = last else {
        return (0, 0);
    };
    if last.boot_id != now.boot_id {
        // A reboot comes after the last reading. A boot from before it means
        // another machine (the database was restored elsewhere, or the server
        // was replaced), whose counter holds traffic that was never ours.
        let rebooted = now.booted_at.saturating_add(CLOCK_SLACK_SECS) >= last.at;
        return if rebooted { since_zero } else { (0, 0) };
    }
    if last.iface != now.iface {
        return (0, 0);
    }
    if now.rx < last.rx || now.tx < last.tx {
        // The interface was created again and counts from zero.
        return since_zero;
    }
    (now.rx - last.rx, now.tx - last.tx)
}

fn days_before(day: NaiveDate, days: u64) -> NaiveDate {
    day.checked_sub_days(Days::new(days)).unwrap_or(day)
}

/// Add a reading to the server's row of `today` and remember it for the next.
fn store(conn: &Connection, server: &str, now: &Reading, today: NaiveDate) -> Result<()> {
    anyhow::ensure!(now.rx >= 0 && now.tx >= 0, "negative byte counter");
    let db = conn.unchecked_transaction()?;
    let last = db
        .query_row(
            "SELECT iface, boot_id, read_at, rx_bytes, tx_bytes
             FROM network_traffic_counter WHERE server_id = ?1",
            [server],
            |row| {
                Ok(Last {
                    iface: row.get(0)?,
                    boot_id: row.get(1)?,
                    at: row.get(2)?,
                    rx: row.get(3)?,
                    tx: row.get(4)?,
                })
            },
        )
        .optional()?;
    let (rx, tx) = added(last.as_ref(), now);
    db.execute(
        "INSERT INTO network_traffic_daily (server_id, day, rx_bytes, tx_bytes)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(server_id, day) DO UPDATE SET
             rx_bytes = rx_bytes + excluded.rx_bytes,
             tx_bytes = tx_bytes + excluded.tx_bytes",
        rusqlite::params![server, today.to_string(), rx, tx],
    )?;
    db.execute(
        "INSERT OR REPLACE INTO network_traffic_counter
             (server_id, iface, boot_id, read_at, rx_bytes, tx_bytes)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![server, now.iface, now.boot_id, now.at, now.rx, now.tx],
    )?;
    db.execute(
        "DELETE FROM network_traffic_daily WHERE server_id = ?1 AND day < ?2",
        rusqlite::params![server, days_before(today, KEEP_DAYS).to_string()],
    )?;
    db.commit()?;
    Ok(())
}

/// The last [`WINDOW_DAYS`] days of a server up to `today`.
fn window(conn: &Connection, server: &str, status: Status, today: NaiveDate) -> Result<Summary> {
    let start = days_before(today, WINDOW_DAYS - 1);
    let first: Option<String> = conn.query_row(
        "SELECT MIN(day) FROM network_traffic_daily WHERE server_id = ?1",
        [server],
        |row| row.get(0),
    )?;
    let mut summary = Summary {
        status,
        since: first
            .as_deref()
            .and_then(|day| day.parse::<NaiveDate>().ok())
            .filter(|day| *day > start),
        rx_bytes: 0,
        tx_bytes: 0,
        days: Vec::new(),
    };
    if first.is_none() {
        return Ok(summary);
    }
    let mut stmt = conn.prepare(
        "SELECT rx_bytes, tx_bytes FROM network_traffic_daily WHERE server_id = ?1 AND day = ?2",
    )?;
    for back in (0..WINDOW_DAYS).rev() {
        let day = days_before(today, back);
        let (rx, tx): (i64, i64) = stmt
            .query_row(rusqlite::params![server, day.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?
            .unwrap_or((0, 0));
        summary.rx_bytes = summary.rx_bytes.saturating_add(rx);
        summary.tx_bytes = summary.tx_bytes.saturating_add(tx);
        summary.days.push(Day { day, rx, tx });
    }
    Ok(summary)
}

/// Drop what is stored about servers that were removed from the panel.
fn forget_removed(conn: &Connection) -> Result<()> {
    for table in ["network_traffic_daily", "network_traffic_counter"] {
        conn.execute(
            &format!(
                "DELETE FROM {table}
                 WHERE server_id != ?1 AND server_id NOT IN (SELECT id FROM servers)"
            ),
            [LOCAL],
        )?;
    }
    Ok(())
}

/// Today in the timezone configured in Pier.
fn today(state: &SharedState) -> NaiveDate {
    let tz = crate::timezone::current_tz(state);
    Utc::now().with_timezone(&tz).date_naive()
}

/// The totals of a server ([`LOCAL`] or the id of one with an agent).
pub fn summary(state: &SharedState, server: &str) -> Result<Summary> {
    let status = statuses().get(server).copied().unwrap_or(Status::Pending);
    let today = today(state);
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    window(&db, server, status, today)
}

/// Read this machine's counter and store what it grew by. Also called on
/// shutdown, so a reboot does not lose the minutes since the last sample.
pub fn record_local(state: &SharedState) {
    let today = today(state);
    let status = {
        let Ok(db) = state.db.lock() else {
            return;
        };
        // Read under the lock: of two callers, the one that writes last must
        // also have read last, or the counter would seem to go backwards.
        match counter::read() {
            Some(reading) => {
                if let Err(e) = store(&db, LOCAL, &reading, today) {
                    tracing::warn!("Could not store the network traffic: {e}");
                }
                Status::Ok
            }
            // No default route at the moment is not the same as no sight of
            // the interface.
            None if counter::supported() => return,
            None => Status::Unsupported,
        }
    };
    statuses().insert(LOCAL.to_string(), status);
}

/// What the agent's `/metrics` says about its network. An agent from before
/// this has no `network` at all; `null` is one that cannot see the interface.
fn reported(metrics: &serde_json::Value) -> Result<Reading, Status> {
    match metrics.get("network") {
        None => Err(Status::Outdated),
        Some(serde_json::Value::Null) => Err(Status::Unsupported),
        Some(network) => serde_json::from_value(network.clone()).map_err(|_| Status::Unreachable),
    }
}

async fn ask_agent(state: &SharedState, server: &str) -> Result<serde_json::Value> {
    let conn = crate::api::servers::get_server_info(state, server)
        .map_err(|e| anyhow::anyhow!("server: {e}"))?;
    let client = crate::network::agent_client::build_agent_client(
        conn.tls_fingerprint.as_deref(),
        AGENT_TIMEOUT,
    )?;
    let url = format!(
        "https://{}/metrics",
        crate::network::address::authority(&conn.host, conn.port)
    );
    let answer = client
        .get(&url)
        .header("Authorization", format!("Bearer {}", conn.token))
        .send()
        .await?
        .error_for_status()?;
    Ok(answer.json().await?)
}

async fn record_agent(state: &SharedState, server: &str) {
    let status = match ask_agent(state, server).await {
        Err(e) => {
            tracing::debug!("No traffic reading from server {server}: {e}");
            Status::Unreachable
        }
        Ok(metrics) => match reported(&metrics) {
            Err(status) => status,
            Ok(reading) => {
                let today = today(state);
                let Ok(db) = state.db.lock() else {
                    return;
                };
                if let Err(e) = store(&db, server, &reading, today) {
                    tracing::warn!("Could not store the traffic of server {server}: {e}");
                }
                Status::Ok
            }
        },
    };
    statuses().insert(server.to_string(), status);
}

/// Servers with an enrolled agent, after dropping what is left of removed ones.
fn agents(state: &SharedState) -> Vec<String> {
    let Ok(db) = state.db.lock() else {
        return Vec::new();
    };
    if let Err(e) = forget_removed(&db) {
        tracing::warn!("Could not clean up the network traffic: {e}");
    }
    db.prepare(
        "SELECT id FROM servers
         WHERE kind = 'agent' AND is_local = 0 AND agent_token <> '' AND detached_at IS NULL",
    )
    .and_then(|mut stmt| {
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap_or_default()
}

/// Start the background task. Call exactly once at startup.
pub fn spawn(state: SharedState) {
    crate::supervise::spawn("network_traffic", move || {
        let state = state.clone();
        async move {
            loop {
                record_local(&state);
                let agents = agents(&state);
                // All at once: one that does not answer holds up no other.
                futures_util::future::join_all(agents.iter().map(|id| record_agent(&state, id)))
                    .await;
                tokio::time::sleep(SAMPLE_INTERVAL).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&conn).unwrap();
        conn
    }

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    /// A reading at `at` on a machine that booted at 0 as boot "a".
    fn reading(at: i64, rx: i64, tx: i64) -> Reading {
        Reading {
            iface: "eth0".into(),
            boot_id: "a".into(),
            at,
            booted_at: 0,
            rx,
            tx,
        }
    }

    fn add(conn: &Connection, reading: &Reading, today: &str) {
        store(conn, LOCAL, reading, day(today)).unwrap();
    }

    fn view(conn: &Connection, server: &str, today: &str) -> Summary {
        window(conn, server, Status::Ok, day(today)).unwrap()
    }

    fn total(conn: &Connection, server: &str) -> (i64, i64) {
        let s = view(conn, server, TODAY);
        (s.rx_bytes, s.tx_bytes)
    }

    const TODAY: &str = "2026-12-26";

    #[test]
    fn counts_the_growth_and_not_what_came_before() {
        let conn = db();
        add(&conn, &reading(1000, 5000, 700), TODAY);
        assert_eq!(total(&conn, LOCAL), (0, 0));

        add(&conn, &reading(1300, 5100, 720), TODAY);
        // Pier was stopped for a while; the counter went on.
        add(&conn, &reading(9000, 6000, 800), TODAY);
        assert_eq!(total(&conn, LOCAL), (1000, 100));
    }

    #[test]
    fn a_reboot_counts_from_zero() {
        let conn = db();
        add(&conn, &reading(1000, 5000, 700), TODAY);
        // Higher than the last reading: only the boot id gives it away.
        let rebooted = Reading {
            boot_id: "b".into(),
            booted_at: 2000,
            ..reading(2500, 6000, 900)
        };
        add(&conn, &rebooted, TODAY);
        assert_eq!(total(&conn, LOCAL), (6000, 900));
    }

    #[test]
    fn another_machine_does_not_bring_its_old_counter() {
        let conn = db();
        add(&conn, &reading(1_000_000, 5000, 700), TODAY);
        let elsewhere = Reading {
            boot_id: "b".into(),
            booted_at: 500_000,
            ..reading(1_000_100, 9_000_000, 9_000_000)
        };
        add(&conn, &elsewhere, TODAY);
        assert_eq!(total(&conn, LOCAL), (0, 0));
    }

    #[test]
    fn a_new_interface_starts_over() {
        let conn = db();
        add(&conn, &reading(1000, 5000, 700), TODAY);
        // Same name, counter back near zero: created again.
        add(&conn, &reading(1300, 40, 10), TODAY);
        assert_eq!(total(&conn, LOCAL), (40, 10));
        // Another one: what it had counted is unknown.
        let other = Reading {
            iface: "eth1".into(),
            ..reading(1600, 8000, 8000)
        };
        add(&conn, &other, TODAY);
        assert_eq!(total(&conn, LOCAL), (40, 10));
    }

    #[test]
    fn each_server_has_its_own_count_until_it_is_removed() {
        let conn = db();
        conn.execute(
            "INSERT INTO servers (id, name, host, agent_token) VALUES ('far', 'far', 'h', 't')",
            [],
        )
        .unwrap();
        for (server, rx) in [(LOCAL, 100), ("far", 7)] {
            store(&conn, server, &reading(1000, 0, 0), day(TODAY)).unwrap();
            store(&conn, server, &reading(1300, rx, 1), day(TODAY)).unwrap();
        }
        assert_eq!(total(&conn, LOCAL), (100, 1));
        assert_eq!(total(&conn, "far"), (7, 1));

        forget_removed(&conn).unwrap();
        assert_eq!(total(&conn, "far"), (7, 1));
        conn.execute("DELETE FROM servers WHERE id = 'far'", [])
            .unwrap();
        forget_removed(&conn).unwrap();
        assert!(view(&conn, "far", TODAY).days.is_empty());
        assert_eq!(total(&conn, LOCAL), (100, 1));
    }

    #[test]
    fn the_window_is_thirty_days_with_the_gaps_filled() {
        let conn = db();
        assert!(view(&conn, LOCAL, TODAY).days.is_empty());

        add(&conn, &reading(1000, 0, 0), "2026-11-26");
        add(&conn, &reading(1300, 10, 1), "2026-11-26");
        add(&conn, &reading(1600, 30, 3), "2026-11-27");
        add(&conn, &reading(1900, 70, 7), TODAY);

        let s = view(&conn, LOCAL, TODAY);
        assert_eq!(s.days.len(), 30);
        assert_eq!(s.days[0].day, day("2026-11-27"));
        assert_eq!((s.days[0].rx, s.days[1].rx, s.days[29].rx), (20, 0, 40));
        assert_eq!((s.rx_bytes, s.tx_bytes), (60, 6));
        assert_eq!(s.since, None, "the window is full");

        let early = view(&conn, LOCAL, "2026-11-30");
        assert_eq!(early.since, Some(day("2026-11-26")));
    }

    #[test]
    fn days_past_the_retention_are_dropped() {
        let conn = db();
        add(&conn, &reading(1000, 0, 0), "2025-01-01");
        add(&conn, &reading(1300, 10, 1), TODAY);
        let sql = "SELECT COUNT(*) FROM network_traffic_daily";
        let rows: i64 = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn tells_an_old_agent_from_one_that_cannot_see_the_interface() {
        let status = |metrics: serde_json::Value| reported(&metrics).err();
        assert_eq!(
            status(serde_json::json!({"cpu_usage": "1.0"})),
            Some(Status::Outdated)
        );
        assert_eq!(
            status(serde_json::json!({"network": null})),
            Some(Status::Unsupported)
        );
        // What an agent sends is what is read here.
        let sent = serde_json::json!({ "network": reading(1000, 5, 6) });
        let read = reported(&sent).ok().unwrap();
        assert_eq!((read.at, read.rx, read.tx), (1000, 5, 6));
    }
}
