//! Process-global host CPU sampler.
//!
//! `sysinfo` computes CPU usage as the delta between two successive samples of
//! `/proc/stat` taken at least [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] apart.
//! Reading `global_cpu_usage()` from a freshly-created `System` (a single
//! sample) therefore always returns `0.0`. To avoid that, we keep one
//! long-lived `System` in a background task that refreshes on a fixed cadence,
//! and cache the latest value here so any handler can read a real, non-zero
//! figure without owning its own sampler.
//!
//! CPU load is host-global, so a single process-wide cache is the natural fit —
//! it also serves the alert path (`alerts::metrics::fetch_local_host_metric`)
//! which has no access to `AppState`.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use sysinfo::{Disks, System};

/// Latest global CPU usage percentage, stored as the bit pattern of an `f32`.
static CPU_USAGE: AtomicU32 = AtomicU32::new(0);

/// How often the background task re-samples CPU usage.
///
/// Nothing reads the figure more often than every 5s (dashboard poll) and the
/// history averages it over [`HISTORY_INTERVAL_SECS`], so 2s loses nothing
/// and halves the wake-ups of an idle panel.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// Spacing between two points of the dashboard history.
pub const HISTORY_INTERVAL_SECS: u64 = 300;

/// CPU samples averaged into the first history point: one minute of them.
const FIRST_POINT_SAMPLES: u32 = 30;

/// Points kept: 24 hours at [`HISTORY_INTERVAL_SECS`].
const HISTORY_LEN: usize = 288;

/// One history point: CPU, memory and first-disk usage, in percent.
pub type Point = [f32; 3];

/// Fixed-size ring buffer (about 3.5 KB, never grows). Lost on restart.
struct History {
    points: [Point; HISTORY_LEN],
    len: usize,
    next: usize,
    last: Option<Instant>,
}

impl History {
    const fn new() -> Self {
        Self {
            points: [[0.0; 3]; HISTORY_LEN],
            len: 0,
            next: 0,
            last: None,
        }
    }

    fn push(&mut self, point: Point) {
        self.points[self.next] = point;
        self.next = (self.next + 1) % HISTORY_LEN;
        self.len = (self.len + 1).min(HISTORY_LEN);
        self.last = Some(Instant::now());
    }

    /// Oldest first.
    fn ordered(&self) -> Vec<Point> {
        let start = (self.next + HISTORY_LEN - self.len) % HISTORY_LEN;
        (0..self.len)
            .map(|i| self.points[(start + i) % HISTORY_LEN])
            .collect()
    }
}

static HISTORY: Mutex<History> = Mutex::new(History::new());

/// The stored points, oldest first, and the age in seconds of the newest one.
pub fn history() -> (Vec<Point>, u64) {
    let history = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
    let age = history.last.map_or(0, |t| t.elapsed().as_secs());
    (history.ordered(), age)
}

fn percent(used: u64, total: u64) -> f32 {
    (used as f64 / total.max(1) as f64 * 100.0) as f32
}

fn record(sys: &mut System, cpu: f32) {
    sys.refresh_memory();
    let disk = Disks::new_with_refreshed_list()
        .ok()
        .and_then(|disks| {
            disks
                .iter()
                .next()
                .map(|d| percent(d.total_space() - d.available_space(), d.total_space()))
        })
        .unwrap_or(0.0);
    let memory = percent(sys.used_memory(), sys.total_memory());
    HISTORY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push([cpu, memory, disk]);
}

/// Current host CPU usage as a percentage in `0.0..=100.0`.
///
/// Returns `0.0` until the sampler has taken its second sample (roughly
/// [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] after [`spawn_sampler`] runs).
pub fn current() -> f32 {
    f32::from_bits(CPU_USAGE.load(Ordering::Relaxed))
}

/// Spawn the background CPU sampler. Call exactly once at startup.
///
/// Keeps a single `System` alive and refreshes CPU usage on a fixed cadence, so
/// every refresh after the first produces a real delta-based reading.
pub fn spawn_sampler() {
    crate::supervise::spawn("cpu_sampler", move || {
        async move {
            // First sample. An empty `System`, not `new_all()`: that one would
            // keep the whole process table in memory for as long as Pier runs,
            // and only CPU and memory are ever read from it. The first refresh
            // fills the CPU list; the very next one yields a usable delta.
            let mut sys = System::new().expect("sysinfo supports this OS");
            sys.refresh_cpu_usage();
            tokio::time::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;

            // CPU is averaged over each history interval. The first point comes
            // early so the chart has a starting point, but still as an average:
            // one reading taken while Pier starts is a spike, not the host's load.
            let (mut sum, mut samples) = (0.0_f32, 0_u32);
            let mut recorded: Option<Instant> = None;

            loop {
                sys.refresh_cpu_usage();
                let cpu = sys.global_cpu_usage();
                CPU_USAGE.store(cpu.to_bits(), Ordering::Relaxed);
                sum += cpu;
                samples += 1;
                let due = match recorded {
                    None => samples >= FIRST_POINT_SAMPLES,
                    Some(t) => t.elapsed().as_secs() >= HISTORY_INTERVAL_SECS,
                };
                if due {
                    record(&mut sys, sum / samples as f32);
                    (sum, samples) = (0.0, 0);
                    recorded = Some(Instant::now());
                }
                tokio::time::sleep(SAMPLE_INTERVAL).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_the_newest_points_in_order() {
        let mut history = History::new();
        for i in 0..HISTORY_LEN + 2 {
            history.push([i as f32, 0.0, 0.0]);
        }
        let points = history.ordered();
        assert_eq!(points.len(), HISTORY_LEN);
        assert_eq!(points[0][0], 2.0);
        assert_eq!(points[HISTORY_LEN - 1][0], (HISTORY_LEN + 1) as f32);
    }
}
