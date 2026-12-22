//! One operation at a time on a service's containers.
//!
//! Stop, start, restart, redeploy, delete, rename and the port changes wait
//! for each other here. The healers only try: when somebody is already working
//! on the service they leave it alone until their next check.
//!
//! Separate from the rollout lock of `deploy::start_first`, which a redeploy
//! takes while it holds this one. Git builds do not take it: they last
//! minutes, and stopping a service has to keep working meanwhile. They are
//! told apart by the `deploying` status.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use tokio::sync::OwnedMutexGuard;

static GUARDS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Stops asked for each service since Pier started.
static STOPS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn note_stop(service_id: &str) {
    let mut map = STOPS.lock().unwrap_or_else(|e| e.into_inner());
    *map.entry(service_id.to_string()).or_default() += 1;
}

/// For work that waits its turn, to tell whether a Stop came meanwhile.
pub(crate) fn stops_asked(service_id: &str) -> u64 {
    let map = STOPS.lock().unwrap_or_else(|e| e.into_inner());
    map.get(service_id).copied().unwrap_or(0)
}

const PATIENCE: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 50 } else { 5_000 });

fn guard_of(service_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(service_id.to_string()).or_default().clone()
}

/// Wait for the service's turn. Never call this while holding the DB lock.
pub(crate) async fn lock(service_id: &str) -> OwnedMutexGuard<()> {
    guard_of(service_id).lock_owned().await
}

/// Like [`lock`], but goes ahead without the turn after a few seconds. For
/// Stop, which has to work while a redeploy is pulling an image.
pub(crate) async fn lock_briefly(service_id: &str) -> Option<OwnedMutexGuard<()>> {
    tokio::time::timeout(PATIENCE, lock(service_id)).await.ok()
}

/// The service's turn, or `None` when somebody else has it.
pub(crate) fn try_lock(service_id: &str) -> Option<OwnedMutexGuard<()>> {
    guard_of(service_id).try_lock_owned().ok()
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_service_is_worked_on_by_one_at_a_time() {
        let held = super::lock("guard-a").await;
        assert!(super::try_lock("guard-a").is_none());
        assert!(super::try_lock("guard-b").is_some());
        assert!(super::lock_briefly("guard-a").await.is_none());
        drop(held);
        assert!(super::try_lock("guard-a").is_some());
    }

    #[test]
    fn stops_are_counted_for_each_service() {
        let before = super::stops_asked("guard-c");
        super::note_stop("guard-c");
        assert_eq!(super::stops_asked("guard-c"), before + 1);
        assert_eq!(super::stops_asked("guard-d"), 0);
    }
}
