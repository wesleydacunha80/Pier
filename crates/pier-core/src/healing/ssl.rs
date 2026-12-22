//! Have Traefik retry certificates that are about to expire.
//!
//! Traefik renews by itself 30 days ahead. A certificate still not renewed
//! close to its end means that kept failing, and Traefik looks again when it
//! starts, so it is restarted: at night, because that takes every site down for
//! a few seconds, and a limited number of times.
//!
//! `acme.json` is never edited. Dropping the certificate to force a new one
//! would lose one that is still valid if the new one cannot be issued.

use std::collections::HashMap;

use chrono::{DateTime, Timelike, Utc};
use serde::{Deserialize, Serialize};

use super::{events::Note, settings};
use crate::state::SharedState;

const STATE: &str = "healing.ssl.state";
const MAX_ATTEMPTS: u32 = 3;
const RETRY_AFTER: i64 = 24 * 3600;
/// Server hours in which sites may go down for a few seconds.
const QUIET_HOURS: std::ops::Range<u32> = 3..5;
/// With fewer days than this left, any hour will do.
const URGENT_DAYS: i64 = 3;

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct SslState {
    pub attempts: u32,
    pub last_try: i64,
    pub gave_up: bool,
    /// Hosts that were late when last looked.
    #[serde(default)]
    pub hosts: Vec<String>,
}

impl SslState {
    /// Take in the hosts late now. One that was not late before starts the count
    /// over: giving up on a host must not keep the others from a try. Returns
    /// whether anything changed.
    fn follow(&mut self, late: &[(String, i64)]) -> bool {
        let hosts: Vec<String> = late.iter().map(|(host, _)| host.clone()).collect();
        if hosts == self.hosts {
            return false;
        }
        if hosts.iter().any(|host| !self.hosts.contains(host)) {
            self.attempts = 0;
            self.gave_up = false;
        }
        self.hosts = hosts;
        true
    }
}

/// Our hosts whose certificate ends within `days`, with the days left. Hosts
/// without a certificate are not listed: that is a DNS matter, not a renewal.
pub fn expiring(
    certs: &HashMap<String, String>,
    hosts: &[String],
    days: u8,
    now: DateTime<Utc>,
) -> Vec<(String, i64)> {
    hosts
        .iter()
        .filter_map(|host| {
            let end = DateTime::parse_from_rfc3339(certs.get(host)?).ok()?;
            let left = (end.with_timezone(&Utc) - now).num_days();
            (left < i64::from(days)).then(|| (host.clone(), left))
        })
        .collect()
}

pub fn should_renew(min_days_left: i64, st: &SslState, now: i64, local_hour: u32) -> bool {
    !st.gave_up
        && st.attempts < MAX_ATTEMPTS
        && now - st.last_try >= RETRY_AFTER
        && (QUIET_HOURS.contains(&local_hour) || min_days_left < URGENT_DAYS)
}

/// Hosts served by this server's Traefik whose DNS is right, plus the panel's.
fn hosts(db: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT DISTINCT d.domain FROM domains d
         JOIN services s ON s.id = d.service_id
         LEFT JOIN servers sv ON sv.id = s.server_id
         WHERE d.is_active = 1 AND COALESCE(sv.is_local, 1) = 1
           AND COALESCE(d.dns_status, 'unknown') IN ('ok', 'proxied', 'unknown')",
    )?;
    let mut hosts: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .filter_map(Result::ok)
        .filter_map(|d| d.split('/').next().map(str::to_string))
        .collect();
    hosts.extend(
        settings::get(db, "proxy.platform_domain")
            .map(|d| crate::proxy::config::normalize_domain(&d))
            .filter(|d| !d.is_empty()),
    );
    hosts.sort();
    hosts.dedup();
    Ok(hosts)
}

/// One check. `force` ignores the hour and the wait between tries, but still
/// does nothing when no certificate is near its end.
pub(crate) async fn tick(state: &SharedState, force: bool) -> anyhow::Result<Option<Note>> {
    if crate::proxy::deploy_in_progress() || !crate::proxy::watchdog::proxy_enabled(state) {
        return Ok(None);
    }
    let certs = crate::proxy::ssl_monitor::load_certificates(&state.config.data_dir).await?;
    let now = Utc::now();
    let (late, mut st, version) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let settings = settings::load(&db);
        if !settings.ssl_enabled && !force {
            return Ok(None);
        }
        let late = expiring(&certs, &hosts(&db)?, settings.ssl_days, now);
        if late.is_empty() {
            settings::remove(&db, STATE)?;
            return Ok(None);
        }
        let st: SslState = settings::get_json(&db, STATE).unwrap_or_default();
        let version = settings::get(&db, "proxy.traefik_version")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| crate::proxy::DEFAULT_TRAEFIK_VERSION.to_string());
        (late, st, version)
    };
    let store = |st: &SslState| -> anyhow::Result<()> {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        settings::put_json(&db, STATE, st)
    };
    if st.follow(&late) {
        store(&st)?;
    }
    let names = late
        .iter()
        .map(|(host, days)| format!("{host} ({days}d)"))
        .collect::<Vec<_>>()
        .join(", ");

    // The last try had its day and the certificates are still the old ones.
    if st.attempts >= MAX_ATTEMPTS && !st.gave_up && now.timestamp() - st.last_try >= RETRY_AFTER {
        st.gave_up = true;
        store(&st)?;
        let note = Note::new("ssl_gave_up", &[("domains", &names)]);
        super::record(state, "ssl", None, false, note);
        let message =
            crate::alerts::text::say(state, "healing_ssl_gave_up", &[("domains", &names)]);
        crate::alerts::hooks::fire_event(state, "ssl_expiry", None, message).await;
    }

    let soonest = late.iter().map(|(_, days)| *days).min().unwrap_or(0);
    let hour = chrono::Local::now().hour();
    if !force && !should_renew(soonest, &st, now.timestamp(), hour) {
        return Ok(None);
    }

    st.attempts += 1;
    st.last_try = now.timestamp();
    store(&st)?;
    let result = crate::proxy::redeploy_from_settings(state, &version).await;
    state.ssl_notify.notify_one();
    let note = match &result {
        Ok(()) => Note::new("ssl_retried", &[("domains", &names)]),
        Err(e) => Note::new(
            "ssl_failed",
            &[("domains", &names), ("error", &e.to_string())],
        ),
    };
    super::record(state, "ssl", None, result.is_ok(), note.clone());
    result.map(|()| Some(note))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(days: i64, now: DateTime<Utc>) -> String {
        (now + chrono::Duration::days(days) + chrono::Duration::hours(1)).to_rfc3339()
    }

    #[test]
    fn only_our_late_certificates_are_listed() {
        let now = Utc::now();
        let certs: HashMap<String, String> = [
            ("late.example", at(5, now)),
            ("fine.example", at(60, now)),
            ("foreign.example", at(1, now)),
            ("gone.example", at(-3, now)),
            ("unreadable.example", String::new()),
        ]
        .into_iter()
        .map(|(h, e)| (h.to_string(), e))
        .collect();
        let hosts: Vec<String> = [
            "late.example",
            "fine.example",
            "gone.example",
            "none.example",
            "unreadable.example",
        ]
        .map(String::from)
        .to_vec();
        let got = expiring(&certs, &hosts, 14, now);
        let names: Vec<_> = got.iter().map(|(h, _)| h.as_str()).collect();
        assert_eq!(names, ["late.example", "gone.example"]);
        assert_eq!(got[0].1, 5);
        assert!(got[1].1 < 0);
    }

    #[test]
    fn retries_at_night_unless_it_is_urgent() {
        let st = SslState::default();
        let now = 10 * RETRY_AFTER;
        assert!(should_renew(10, &st, now, 3));
        assert!(!should_renew(10, &st, now, 14));
        assert!(should_renew(2, &st, now, 14));
    }

    #[test]
    fn waits_a_day_between_tries_and_stops_after_three() {
        let now = 10 * RETRY_AFTER;
        let st = |attempts, last_try, gave_up| SslState {
            attempts,
            last_try,
            gave_up,
            ..Default::default()
        };
        assert!(!should_renew(
            1,
            &st(1, now - RETRY_AFTER + 1, false),
            now,
            3
        ));
        assert!(should_renew(1, &st(2, now - RETRY_AFTER, false), now, 3));
        assert!(!should_renew(1, &st(3, 0, false), now, 3));
        assert!(!should_renew(1, &st(0, 0, true), now, 3));
    }

    #[test]
    fn a_newly_late_host_is_tried_after_giving_up_on_another() {
        let late = |names: &[&str]| -> Vec<(String, i64)> {
            names.iter().map(|n| (n.to_string(), 5)).collect()
        };
        let mut st = SslState::default();
        assert!(st.follow(&late(&["a.example"])));
        st.attempts = MAX_ATTEMPTS;
        st.gave_up = true;
        assert!(!st.follow(&late(&["a.example"])));
        assert!(st.gave_up);
        assert!(st.follow(&late(&["a.example", "b.example"])));
        assert_eq!((st.attempts, st.gave_up), (0, false));
        // One that got renewed changes nothing for the rest, and counts as new
        // the next time it is late.
        st.gave_up = true;
        assert!(st.follow(&late(&["a.example"])));
        assert!(st.gave_up);
        assert!(st.follow(&late(&["a.example", "b.example"])));
        assert!(!st.gave_up);
    }

    #[test]
    fn hosts_come_from_active_local_domains_and_the_panel() {
        let db = crate::healing::tests::db();
        crate::healing::tests::add_service(&db, "web", "running");
        for (id, domain, active, dns) in [
            ("1", "a.example/api", 1, Some("ok")),
            ("2", "a.example", 1, None),
            ("3", "draft.example", 0, Some("ok")),
            ("4", "wrong.example", 1, Some("mismatch")),
        ] {
            db.execute(
                "INSERT INTO domains (id, domain, service_id, is_active) VALUES (?1, ?2, 'web', ?3)",
                rusqlite::params![id, domain, active],
            )
            .unwrap();
            if let Some(dns) = dns {
                db.execute(
                    "UPDATE domains SET dns_status = ?2 WHERE id = ?1",
                    [id, dns],
                )
                .unwrap();
            }
        }
        settings::put(&db, "proxy.platform_domain", "panel.example").unwrap();
        assert_eq!(hosts(&db).unwrap(), ["a.example", "panel.example"]);
    }
}
