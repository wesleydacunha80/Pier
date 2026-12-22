//! Bring back crashed services that Docker does not recover by itself.
//!
//! Pier's stacks run with `restart: unless-stopped`, so Docker restarts a
//! container that simply crashes. What is left for Pier: a container stuck in
//! a restart loop, one that was created and never started, one whose compose
//! file asks for no restart, one that is gone, and (opt-in) one whose health
//! check fails.
//!
//! Tries are spaced out and limited. When they run out one alert is sent and
//! the service is left alone until it recovers or somebody acts on it.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{events::Note, guard, settings, ServiceRow};
use crate::docker::containers::{self, ContainerInfo};
use crate::state::SharedState;

const CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Checks a problem has to last before it is acted on.
const STREAK_TO_ACT: u32 = 3;
const STREAK_CAP: u32 = 10;
/// Wait after the first, second, … try.
const WAITS: [i64; 5] = [60, 300, 900, 1800, 600];
/// Trouble-free time that closes an episode.
const RECOVERED_AFTER: i64 = 600;
/// A service somebody just worked on is left alone this long.
const GRACE: i64 = 120;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Problem {
    Restarting,
    Exited,
    Missing,
    Unhealthy,
}

impl Problem {
    /// Its name in the `healing_events.problem_*` texts.
    fn key(self) -> &'static str {
        match self {
            Problem::Restarting => "restarting",
            Problem::Exited => "exited",
            Problem::Missing => "missing",
            Problem::Unhealthy => "unhealthy",
        }
    }
}

/// What is known about one container.
pub struct Facts<'a> {
    pub state: &'a str,
    /// Docker restart policy, empty when there is none.
    pub policy: &'a str,
    pub exit_code: i64,
    pub oom_killed: bool,
    /// Docker's own error, such as a port it could not bind.
    pub error: &'a str,
    /// Containers in the service's stack.
    pub containers: usize,
    pub unhealthy: bool,
}

/// What is wrong with a container; `None` when it is fine, finished its job or
/// was stopped on purpose.
pub fn diagnose(f: &Facts) -> Option<Problem> {
    match f.state {
        "restarting" => Some(Problem::Restarting),
        "created" | "dead" => Some(Problem::Exited),
        "exited" if f.error.is_empty() => {
            let finished = f.exit_code == 0;
            // Docker restarts a crash under these policies, so a container
            // that stays down was stopped by hand (Containers page, `docker
            // stop`, a database repair). Under the others a stop shows in its
            // signal: SIGKILL or SIGTERM, and not for lack of memory.
            let by_hand = matches!(f.policy, "always" | "unless-stopped")
                || (matches!(f.exit_code, 137 | 143) && !f.oom_killed);
            // A failed one-shot job of a stack, such as a migration: whether
            // it may run again is not ours to decide.
            let one_shot = matches!(f.policy, "" | "no") && f.containers > 1;
            (!finished && !by_hand && !one_shot).then_some(Problem::Exited)
        }
        "exited" => Some(Problem::Exited),
        "running" if f.unhealthy => Some(Problem::Unhealthy),
        _ => None,
    }
}

/// Tries made for one bout of trouble. Stored, so restarting Pier does not
/// start the count over.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Episode {
    pub attempts: u32,
    pub next_at: i64,
    pub gave_up: bool,
    /// Since when the service has been fine again.
    pub ok_since: Option<i64>,
    /// `services.updated_at` when it began: a later one means somebody acted.
    pub updated_at: String,
}

#[derive(PartialEq, Eq, Debug)]
pub enum Step {
    Wait,
    /// The number of the try to make now.
    Attempt(u32),
    GiveUp,
}

pub fn next_step(ep: &Episode, now: i64) -> Step {
    if ep.gave_up || now < ep.next_at {
        Step::Wait
    } else if ep.attempts as usize >= WAITS.len() {
        Step::GiveUp
    } else {
        Step::Attempt(ep.attempts + 1)
    }
}

/// How long trouble has lasted, in checks. It fades instead of dropping to
/// zero: a crash loop is briefly `running` between two crashes.
pub fn streak(prev: u32, bad: bool) -> u32 {
    if bad {
        (prev + 1).min(STREAK_CAP)
    } else {
        prev.saturating_sub(1)
    }
}

/// Whether Pier may touch the service at all.
pub fn eligible(
    status: &str,
    remote: bool,
    migrating: bool,
    rollout: bool,
    asleep: bool,
    age: i64,
) -> bool {
    status == "running" && !remote && !migrating && !rollout && !asleep && age >= GRACE
}

pub(crate) fn state_key(service_id: &str) -> String {
    format!("healing.crash.state.{service_id}")
}

/// The open episode of a service, if it is or just was in trouble.
pub(crate) fn episode(db: &rusqlite::Connection, service_id: &str) -> Option<Episode> {
    settings::get_json(db, &state_key(service_id))
}

pub(super) fn start(state: SharedState) {
    crate::supervise::spawn("healing_crash", move || {
        let state = state.clone();
        async move {
            let mut streaks: HashMap<String, u32> = HashMap::new();
            // Containers are still coming up when the server just booted.
            tokio::time::sleep(Duration::from_secs(90)).await;
            loop {
                if let Err(e) = tick(&state, &mut streaks).await {
                    tracing::warn!("Auto-healing, services: {e}");
                }
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        }
    });
}

fn is_eligible(s: &ServiceRow, asleep: bool) -> bool {
    let rollout = crate::deploy::start_first::temporary_upstream(&s.id).is_some();
    eligible(&s.status, s.remote, s.migrating, rollout, asleep, s.age)
}

async fn tick(state: &SharedState, streaks: &mut HashMap<String, u32>) -> anyhow::Result<()> {
    let (config, services, asleep) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        (
            settings::load(&db),
            super::services(&db, None)?,
            super::sleep::asleep_ids(&db),
        )
    };
    if !config.crash_enabled || crate::updates::actions::busy().await {
        streaks.clear();
        return Ok(());
    }
    // Docker unreachable: nothing can be told about any service.
    let list = containers::list_containers(&state.docker, true).await?;
    let missing = crate::api::resources::live_container_problems(state).await;
    streaks.retain(|id, _| services.iter().any(|s| s.id == *id));

    for s in services.iter().filter(|s| s.status == "running") {
        let sleeping = asleep.contains(&s.id);
        let own = super::containers_of(&list, s);
        let mut bad = Vec::new();
        for c in &own {
            if let Some(problem) = examine(state, c, own.len()).await {
                let ignored =
                    problem == Problem::Unhealthy && (!config.crash_unhealthy || s.database);
                if !ignored {
                    bad.push((c.id.clone(), problem));
                }
            }
        }
        let gone = own.is_empty() && missing.get(&s.id) == Some(&"missing");
        let problem = if gone {
            Some(Problem::Missing)
        } else {
            bad.first().map(|(_, p)| *p)
        };

        let count = streaks.entry(s.id.clone()).or_default();
        *count = streak(*count, problem.is_some());
        let lasting = *count >= STREAK_TO_ACT;
        let Some(problem) = problem else {
            settle(state, s)?;
            continue;
        };
        if !lasting || !is_eligible(s, sleeping) {
            continue;
        }
        let ids: Vec<String> = bad.into_iter().map(|(id, _)| id).collect();
        heal(state, s, problem, &ids).await?;
    }
    Ok(())
}

/// Look closer at a container that is not plainly running.
async fn examine(state: &SharedState, c: &ContainerInfo, containers: usize) -> Option<Problem> {
    let unhealthy = c.status.contains("(unhealthy)");
    if c.state == "running" && !unhealthy {
        return None;
    }
    let info = containers::inspect_container(&state.docker, &c.id)
        .await
        .ok()?;
    let policy = info
        .host_config
        .and_then(|h| h.restart_policy)
        .and_then(|p| p.name)
        .map(|n| n.to_string())
        .unwrap_or_default();
    let run = info.state.unwrap_or_default();
    diagnose(&Facts {
        state: &c.state,
        policy: &policy,
        exit_code: run.exit_code.unwrap_or(0),
        oom_killed: run.oom_killed.unwrap_or(false),
        error: run.error.as_deref().unwrap_or_default(),
        containers,
        unhealthy,
    })
}

/// The service is fine: close its episode once that has lasted.
fn settle(state: &SharedState, s: &ServiceRow) -> anyhow::Result<()> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
    let key = state_key(&s.id);
    let Some(mut ep) = settings::get_json::<Episode>(&db, &key) else {
        return Ok(());
    };
    let now = chrono::Utc::now().timestamp();
    match ep.ok_since {
        Some(since) if now - since >= RECOVERED_AFTER => settings::remove(&db, &key)?,
        Some(_) => {}
        None => {
            ep.ok_since = Some(now);
            settings::put_json(&db, &key, &ep)?;
        }
    }
    Ok(())
}

async fn heal(
    state: &SharedState,
    s: &ServiceRow,
    problem: Problem,
    bad: &[String],
) -> anyhow::Result<()> {
    let Some(_guard) = guard::try_lock(&s.id) else {
        return Ok(());
    };
    let now = chrono::Utc::now().timestamp();
    let (mut ep, step) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        // Read again now that nobody else can be working on it.
        let Some(fresh) = super::services(&db, Some(&s.id))?.pop() else {
            return Ok(());
        };
        let asleep = super::sleep::asleep(&db, &s.id).is_some();
        if fresh.updated_at != s.updated_at || !is_eligible(&fresh, asleep) {
            return Ok(());
        }
        let mut ep = settings::get_json::<Episode>(&db, &state_key(&s.id))
            .filter(|ep| ep.updated_at == s.updated_at)
            .unwrap_or_else(|| Episode {
                updated_at: s.updated_at.clone(),
                ..Default::default()
            });
        ep.ok_since = None;
        let step = next_step(&ep, now);
        match step {
            Step::Wait => {}
            Step::GiveUp => ep.gave_up = true,
            // Before the work: a restart of Pier halfway still counts.
            Step::Attempt(n) => {
                ep.attempts = n;
                ep.next_at = now + WAITS[(n as usize - 1).min(WAITS.len() - 1)];
            }
        }
        settings::put_json(&db, &state_key(&s.id), &ep)?;
        (ep, step)
    };

    let who = Some((s.id.as_str(), s.name.as_str()));
    match step {
        Step::Wait => {}
        Step::GiveUp => {
            tracing::error!("{} is still {}, giving up", s.name, problem.key());
            let note = Note::new(
                "crash_gave_up",
                &[
                    ("problem", problem.key()),
                    ("attempts", &ep.attempts.to_string()),
                ],
            );
            super::record(state, "crash", who, false, note);
            alert(state, "container_status", "healing_gave_up", s, ep.attempts).await;
        }
        Step::Attempt(n) => {
            tracing::warn!("{} is {}, attempt {n} to heal it", s.name, problem.key());
            let result = if problem == Problem::Missing {
                super::bring_up(state, &s.id).await.map(|_| ())
            } else {
                restart(state, bad).await
            };
            if super::is_stopped(state, &s.id) {
                return Ok(());
            }
            // From now, not from the start: pulling an image takes a while.
            ep.next_at = chrono::Utc::now().timestamp() + ep.next_at - now;
            if let Ok(db) = state.db.lock() {
                // Bringing the stack up may have touched the row; that was us,
                // not somebody acting on the service.
                if let Ok(Some(now)) = super::services(&db, Some(&s.id)).map(|mut v| v.pop()) {
                    ep.updated_at = now.updated_at;
                }
                let _ = settings::put_json(&db, &state_key(&s.id), &ep);
            }
            let attempt = n.to_string();
            let trouble = [("problem", problem.key()), ("attempt", attempt.as_str())];
            let note = match &result {
                Ok(()) => Note::new("crash_restarted", &trouble),
                Err(e) => Note::new(
                    "crash_failed",
                    &[trouble[0], trouble[1], ("error", &e.to_string())],
                ),
            };
            super::record(state, "crash", who, result.is_ok(), note);
            if n == 1 {
                alert(state, "container_restarts", "healing_restarted", s, n).await;
            }
        }
    }
    Ok(())
}

async fn restart(state: &SharedState, ids: &[String]) -> anyhow::Result<()> {
    for id in ids {
        containers::restart_container(&state.docker, id).await?;
    }
    Ok(())
}

async fn alert(state: &SharedState, metric: &str, text: &str, s: &ServiceRow, attempts: u32) {
    let message = crate::alerts::text::say(
        state,
        text,
        &[("service", &s.name), ("attempts", &attempts.to_string())],
    );
    crate::alerts::hooks::fire_event(state, metric, Some(&s.id), message).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(state: &'a str, policy: &'a str, exit_code: i64) -> Facts<'a> {
        Facts {
            state,
            policy,
            exit_code,
            oom_killed: false,
            error: "",
            containers: 1,
            unhealthy: false,
        }
    }

    #[test]
    fn a_container_docker_cannot_bring_back_is_a_problem() {
        let p = |s, policy, code| diagnose(&facts(s, policy, code));
        assert_eq!(
            p("restarting", "unless-stopped", 1),
            Some(Problem::Restarting)
        );
        assert_eq!(p("created", "unless-stopped", 0), Some(Problem::Exited));
        assert_eq!(p("dead", "", 1), Some(Problem::Exited));
        assert_eq!(p("exited", "", 1), Some(Problem::Exited));
        assert_eq!(p("exited", "on-failure", 1), Some(Problem::Exited));
        assert_eq!(p("running", "unless-stopped", 0), None);
    }

    #[test]
    fn a_container_stopped_by_hand_stays_stopped() {
        for policy in ["always", "unless-stopped"] {
            assert_eq!(diagnose(&facts("exited", policy, 137)), None);
        }
        for policy in ["", "no", "on-failure"] {
            for code in [137, 143] {
                assert_eq!(diagnose(&facts("exited", policy, code)), None);
            }
        }
        let f = Facts {
            oom_killed: true,
            ..facts("exited", "", 137)
        };
        assert_eq!(diagnose(&f), Some(Problem::Exited));
    }

    #[test]
    fn a_start_docker_refused_is_a_problem_under_any_policy() {
        let f = Facts {
            error: "port is already allocated",
            ..facts("exited", "unless-stopped", 128)
        };
        assert_eq!(diagnose(&f), Some(Problem::Exited));
    }

    #[test]
    fn finished_and_failed_one_shot_jobs_are_left_alone() {
        assert_eq!(diagnose(&facts("exited", "", 0)), None);
        let f = Facts {
            containers: 2,
            ..facts("exited", "no", 1)
        };
        assert_eq!(diagnose(&f), None);
    }

    #[test]
    fn a_failing_health_check_is_its_own_problem() {
        let f = Facts {
            unhealthy: true,
            ..facts("running", "always", 0)
        };
        assert_eq!(diagnose(&f), Some(Problem::Unhealthy));
    }

    #[test]
    fn tries_are_spaced_and_end() {
        let mut ep = Episode::default();
        for n in 1..=5 {
            assert_eq!(next_step(&ep, 1000), Step::Attempt(n));
            ep.attempts = n;
            ep.next_at = 1060;
            assert_eq!(next_step(&ep, 1059), Step::Wait);
            ep.next_at = 0;
        }
        assert_eq!(next_step(&ep, 1000), Step::GiveUp);
        ep.gave_up = true;
        assert_eq!(next_step(&ep, 1_000_000), Step::Wait);
    }

    #[test]
    fn a_crash_loop_seen_running_now_and_then_still_counts() {
        let mut n = 0;
        for bad in [true, true, false, true, true] {
            n = streak(n, bad);
        }
        assert_eq!(n, STREAK_TO_ACT);
        assert_eq!(streak(0, false), 0);
        assert_eq!(streak(STREAK_CAP, true), STREAK_CAP);
    }

    #[test]
    fn services_somebody_else_is_in_charge_of_are_left_alone() {
        let ok = |status, age| eligible(status, false, false, false, false, age);
        assert!(ok("running", GRACE));
        assert!(!ok("running", GRACE - 1));
        for status in ["stopped", "failed", "deploying", "created"] {
            assert!(!ok(status, 10_000), "{status}");
        }
        assert!(!eligible("running", true, false, false, false, 10_000));
        assert!(!eligible("running", false, true, false, false, 10_000));
        assert!(!eligible("running", false, false, true, false, 10_000));
        assert!(!eligible("running", false, false, false, true, 10_000));
    }
}
