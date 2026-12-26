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

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// A point and when it was taken, in seconds since the Unix epoch.
type Stamped = (u64, Point);

/// The history's file in the data directory: a restart of Pier, which every
/// update of it is, must not empty the charts.
const HISTORY_FILE: &str = "metrics-history.json";

/// Fixed-size ring buffer (about 6 KB, never grows).
struct History {
    points: [Stamped; HISTORY_LEN],
    len: usize,
    next: usize,
}

impl History {
    const fn new() -> Self {
        Self {
            points: [(0, [0.0; 3]); HISTORY_LEN],
            len: 0,
            next: 0,
        }
    }

    fn push(&mut self, point: Stamped) {
        self.points[self.next] = point;
        self.next = (self.next + 1) % HISTORY_LEN;
        self.len = (self.len + 1).min(HISTORY_LEN);
    }

    /// Oldest first.
    fn ordered(&self) -> Vec<Stamped> {
        let start = (self.next + HISTORY_LEN - self.len) % HISTORY_LEN;
        (0..self.len)
            .map(|i| self.points[(start + i) % HISTORY_LEN])
            .collect()
    }
}

static HISTORY: Mutex<History> = Mutex::new(History::new());

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The stored points, oldest first, and the age in seconds of each of them.
pub fn history() -> (Vec<Point>, Vec<u64>) {
    let stamped = HISTORY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ordered();
    let now = unix_now();
    stamped
        .into_iter()
        .map(|(at, point)| (point, now.saturating_sub(at)))
        .unzip()
}

/// The points of a history file that still belong to the last 24 hours.
/// A file that cannot be read is an empty history.
fn still_valid(json: &str, now: u64) -> Vec<Stamped> {
    let oldest = now.saturating_sub(HISTORY_LEN as u64 * HISTORY_INTERVAL_SECS);
    let mut points: Vec<Stamped> = serde_json::from_str(json).unwrap_or_default();
    // A clock set back leaves points "from the future" behind.
    points.retain(|(at, _)| (oldest..=now).contains(at));
    points.sort_by_key(|(at, _)| *at);
    points
}

fn load(file: &Path) {
    let Ok(json) = std::fs::read_to_string(file) else {
        return;
    };
    let mut history = HISTORY.lock().unwrap_or_else(PoisonError::into_inner);
    *history = History::new();
    for point in still_valid(&json, unix_now()) {
        history.push(point);
    }
}

/// Written next to the file and renamed, so a crash leaves the old one.
fn save(file: &Path) {
    let points = HISTORY
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ordered();
    let tmp = file.with_extension("json.tmp");
    let written = serde_json::to_vec(&points)
        .map_err(std::io::Error::other)
        .and_then(|json| std::fs::write(&tmp, json))
        .and_then(|()| std::fs::rename(&tmp, file));
    if let Err(e) = written {
        tracing::warn!("metrics history not saved to {}: {e}", file.display());
    }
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
        .push((unix_now(), [cpu, memory, disk]));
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
/// every refresh after the first produces a real delta-based reading. The
/// history is read from `data_dir` first and written back with every point.
pub fn spawn_sampler(data_dir: &Path) {
    let file: PathBuf = data_dir.join(HISTORY_FILE);
    load(&file);
    crate::supervise::spawn("cpu_sampler", move || {
        let file = file.clone();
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
                    save(&file);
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
            history.push((i as u64, [i as f32, 0.0, 0.0]));
        }
        let points = history.ordered();
        assert_eq!(points.len(), HISTORY_LEN);
        assert_eq!(points[0], (2, [2.0, 0.0, 0.0]));
        assert_eq!(points[HISTORY_LEN - 1].0, (HISTORY_LEN + 1) as u64);
    }

    #[test]
    fn a_saved_history_comes_back_without_its_old_points() {
        let now = 1_000_000;
        let day = HISTORY_LEN as u64 * HISTORY_INTERVAL_SECS;
        let saved: Vec<Stamped> = vec![
            (now - 600, [2.0, 20.0, 30.0]),
            (now - day - 1, [9.0, 9.0, 9.0]),
            (now + 3600, [8.0, 8.0, 8.0]),
            (now - 900, [1.0, 20.0, 30.0]),
        ];
        let json = serde_json::to_string(&saved).unwrap();
        assert_eq!(
            still_valid(&json, now),
            vec![
                (now - 900, [1.0, 20.0, 30.0]),
                (now - 600, [2.0, 20.0, 30.0])
            ]
        );
    }

    #[test]
    fn a_damaged_history_file_is_an_empty_history() {
        assert!(still_valid("[[1, [2.0", 1_000_000).is_empty());
        assert!(still_valid("", 1_000_000).is_empty());
    }
}
