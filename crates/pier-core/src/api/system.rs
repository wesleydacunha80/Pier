use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use sysinfo::System;

use crate::auth::middleware::AuthUser;
use crate::auth::rbac::GlobalRole;
use crate::docker::cleanup::{self, parse_docker_size, parse_reclaimed};
use crate::error::{AppError, AppResult};
use crate::healing::far::{self, Server};
use crate::state::SharedState;
use crate::updates::{self, actions, actions::Action};

/// GET /api/v1/system/metrics
pub async fn metrics() -> AppResult<impl IntoResponse> {
    // `new_all` has already read everything once; a `refresh_all` on top of
    // it walked every process a second time for each poll of the dashboard.
    let sys = System::new_all().expect("sysinfo supports this OS");

    let total_memory = sys.total_memory();
    let used_memory = sys.used_memory();
    // CPU comes from the persistent background sampler; a single sample from
    // this fresh `System` would always read 0.0% (sysinfo needs two samples).
    let cpu_usage: f32 = crate::sysmetrics::current();

    let disks: Vec<serde_json::Value> = sysinfo::Disks::new_with_refreshed_list()
        .expect("sysinfo supports this OS")
        .iter()
        .map(|d| {
            serde_json::json!({
                "name": d.name().to_str().unwrap_or(""),
                "mount": d.mount_point().to_str().unwrap_or(""),
                "total": d.total_space(),
                "available": d.available_space(),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({
        "cpu_usage": format!("{cpu_usage:.1}"),
        "cpu_count": sys.cpus().len(),
        "cpu_brand": sys.cpus().first().map(|c| c.brand().trim()).unwrap_or(""),
        "load_average": System::load_average().map(|l| l.one).unwrap_or_default(),
        "kernel": System::kernel_version().unwrap_or_default(),
        // On Linux the list also holds threads; count processes only.
        "processes": sys.processes().values().filter(|p| p.thread_kind().is_none()).count(),
        "memory_total": total_memory,
        "memory_used": used_memory,
        "memory_percent": format!("{:.1}", (used_memory as f64 / total_memory.max(1) as f64) * 100.0),
        "uptime": System::uptime().unwrap_or_default(),
        "hostname": System::host_name().unwrap_or_default(),
        "os": System::long_os_version().unwrap_or_default(),
        "disks": disks,
    })))
}

/// GET /api/v1/system/metrics/history
pub async fn metrics_history() -> AppResult<impl IntoResponse> {
    let (points, last_age_secs) = crate::sysmetrics::history();
    Ok(Json(serde_json::json!({
        "interval_secs": crate::sysmetrics::HISTORY_INTERVAL_SECS,
        "last_age_secs": last_age_secs,
        "points": points,
    })))
}

/// GET /api/v1/system/traffic: bytes in and out of this machine, last 30 days.
pub async fn traffic(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let summary = crate::traffic::summary(&state, crate::traffic::LOCAL)?;
    Ok(Json(summary))
}

/// GET /api/v1/system/docker
pub async fn docker_info(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let version = state.docker.version().await?;
    let info = state.docker.info().await?;

    Ok(Json(serde_json::json!({
        "version": version.version,
        "api_version": version.api_version,
        "os": version.os,
        "arch": version.arch,
        "kernel_version": version.kernel_version,
        "containers": info.containers,
        "containers_running": info.containers_running,
        "containers_stopped": info.containers_stopped,
        "images": info.images,
        "storage_driver": info.driver,
    })))
}

/// GET /api/v1/system/disk-usage — Docker disk usage breakdown via CLI
pub async fn disk_usage(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let output = crate::docker::docker_cmd(&state)
        .args(["system", "df", "-v", "--format", "{{json .}}"])
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("docker system df: {e}"))?;

    let raw = String::from_utf8_lossy(&output.stdout);
    // Output is one big JSON object with Images[], Containers[], Volumes[], BuildCache[]
    let df: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| anyhow::anyhow!("Parse docker df: {e}"))?;

    let mut total: u64 = 0;

    let images: Vec<serde_json::Value> = df["Images"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|img| {
            let size = parse_docker_size(img["Size"].as_str().unwrap_or("0"));
            total += size;
            let repo = img["Repository"].as_str().unwrap_or("<none>");
            let tag = img["Tag"].as_str().unwrap_or("latest");
            serde_json::json!({ "name": format!("{repo}:{tag}"), "size": size })
        })
        .collect();

    let containers: Vec<serde_json::Value> = df["Containers"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|c| {
            let size = parse_docker_size(c["Size"].as_str().unwrap_or("0"));
            total += size;
            let name = c["Names"].as_str().unwrap_or("?");
            serde_json::json!({ "name": name, "size": size })
        })
        .collect();

    let volumes: Vec<serde_json::Value> = df["Volumes"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|v| {
            let size = parse_docker_size(v["Size"].as_str().unwrap_or("0"));
            total += size;
            let name = v["Name"].as_str().unwrap_or("?");
            let short = if name.len() > 40 {
                format!("{}...", &name[..37])
            } else {
                name.to_string()
            };
            serde_json::json!({ "name": short, "size": size })
        })
        .collect();

    let build_cache_size: u64 = df["BuildCache"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .map(|b| parse_docker_size(b["Size"].as_str().unwrap_or("0")))
        .sum();
    total += build_cache_size;

    // Sort by size descending
    let mut images = images;
    let mut containers = containers;
    let mut volumes = volumes;
    images.sort_by(|a, b| b["size"].as_u64().cmp(&a["size"].as_u64()));
    containers.sort_by(|a, b| b["size"].as_u64().cmp(&a["size"].as_u64()));
    volumes.sort_by(|a, b| b["size"].as_u64().cmp(&a["size"].as_u64()));

    Ok(Json(serde_json::json!({
        "images": images,
        "containers": containers,
        "volumes": volumes,
        "build_cache_size": build_cache_size,
        "total": total,
    })))
}

/// GET /api/v1/system/cleanup-info — sizes of cleanable Docker data
/// GET /api/v1/system/info — version, build date, uptime
pub async fn info(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let version = env!("CARGO_PKG_VERSION");

    // Build date from binary mtime
    let build_date = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.format("%Y-%m-%d %H:%M:%S UTC").to_string()
        })
        .unwrap_or_else(|| "Unknown".to_string());

    // Uptime from started_at in AppState
    let uptime_seconds = state.started_at.elapsed().as_secs();

    // Network stack info — the UI peer-registration form uses this to
    // warn the operator when they're about to add a peer they can't
    // reach (e.g. v6-only peer from a v4-only primary).
    let (public_ipv4, public_ipv6) = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        let v4: Option<String> = db
            .query_row(
                "SELECT value FROM settings WHERE key = 'server.public_ipv4'",
                [],
                |row| row.get(0),
            )
            .ok()
            .or_else(|| {
                db.query_row(
                    "SELECT value FROM settings WHERE key = 'server.public_ip'",
                    [],
                    |row| row.get(0),
                )
                .ok()
            });
        let v6: Option<String> = db
            .query_row(
                "SELECT value FROM settings WHERE key = 'server.public_ipv6'",
                [],
                |row| row.get(0),
            )
            .ok();
        (v4, v6)
    };

    Ok(Json(serde_json::json!({
        "version": version,
        "build_date": build_date,
        "uptime_seconds": uptime_seconds,
        "public_ipv4": public_ipv4,
        "public_ipv6": public_ipv6,
    })))
}

/// GET /api/v1/system/cleanup-info — sizes for the Settings → Cleanup panel.
///
/// Every number here is the size of exactly what that row's Clean button
/// removes, which is the entire point of this handler. It used to report
/// `Images.Reclaimable` — every unused image, tagged ones included — beside
/// a button running `docker image prune -f`, which removes untagged images
/// only. Since nothing Pier builds is ever untagged, that row sat at a
/// constant several gigabytes no matter how often Clean was pressed.
///
/// Image and container figures come from the Engine API as exact byte counts,
/// so they need no size-string parsing and cannot drift from what the
/// corresponding button deletes.
///
/// With `server_id` it is about that connected server.
pub async fn cleanup_info(
    State(state): State<SharedState>,
    axum::Extension(user): axum::Extension<AuthUser>,
    Query(query): Query<CleanupPlace>,
) -> AppResult<impl IntoResponse> {
    let elsewhere = query.server_id.as_ref().is_some_and(|id| !id.is_empty());
    if elsewhere && !user.global_role.at_least(GlobalRole::Admin) {
        return Err(AppError::Forbidden(crate::i18n::te_args(
            "errors.rbac.requires_global_role",
            &[("v", GlobalRole::Admin.as_str())],
        )));
    }
    let there = cleanup_server(&state, query.server_id.as_deref())?;
    let there = there.as_ref();
    let scan = crate::docker::image_gc::scan(&state, there)
        .await
        .map_err(|e| match there {
            Some(_) => AppError::OperationFailed(e.to_string()),
            None => e.into(),
        })?;
    let (build_cache, containers_size, buildkit_cache) = tokio::join!(
        build_cache_reclaimable(&state, there),
        stopped_containers_bytes(&state, there),
        read_buildkit_cache_size(&state, there),
    );
    let containers_size = containers_size?;

    Ok(Json(serde_json::json!({
        "build_cache": build_cache,
        "dangling_images": scan.dangling_bytes(),
        "orphan_images": scan.orphan_bytes(),
        // Listed in the panel so the operator can see what a deletion no
        // `docker image prune` would perform is about to take.
        "orphan_image_list": scan.orphans,
        "containers_size": containers_size,
        "buildkit_cache": buildkit_cache,
    })))
}

#[derive(Deserialize)]
pub struct CleanupPlace {
    /// Absent or empty for this server.
    #[serde(default)]
    server_id: Option<String>,
}

fn cleanup_server(state: &SharedState, id: Option<&str>) -> AppResult<Option<Server>> {
    id.filter(|id| !id.is_empty())
        .map(|id| Server::get(state, id))
        .transpose()
}

/// Total size of the Railpack/BuildKit layer cache, in bytes.
///
/// Runs `docker exec buildkit buildctl du` and looks for the trailing
/// `Total:` line. Returns 0 when:
/// - the buildkit container is not running (operator opted out via
///   `PIER_SKIP_RAILPACK=1`);
/// - the command exceeds the 5-second timeout;
/// - the output is unparseable.
///
/// All failures are silent because Auto-build is optional — surfacing
/// an error here would scare operators away from the otherwise-working
/// Cleanup tab.
async fn read_buildkit_cache_size(state: &SharedState, there: Option<&Server>) -> u64 {
    let args: &[&str] = match there {
        None => &["exec", "buildkit", "buildctl", "du"],
        Some(_) => &["buildx", "du", "--builder", "pier"],
    };
    let limit = std::time::Duration::from_secs(if there.is_some() { 20 } else { 5 });
    let raw = match tokio::time::timeout(limit, cleanup::docker(state, there, args)).await {
        Ok(Ok(ran)) if ran.success => ran.stdout,
        _ => return 0,
    };
    // Last line typically looks like: "Total:\t\t8.45GB"
    for line in raw.lines().rev() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Total:") {
            return parse_docker_size(rest.trim());
        }
    }
    0
}

/// Writable-layer bytes `docker container prune -f` would actually reclaim.
///
/// Counts only containers the daemon would agree to prune; running, paused
/// and restarting ones are excluded, matching the daemon's own prune
/// predicate. The panel previously showed `Containers.Size` from
/// `docker system df`, which is the writable layer of *every* container, so
/// on a host where nothing is stopped it displayed gigabytes next to a button
/// that could free nothing.
async fn stopped_containers_bytes(state: &SharedState, there: Option<&Server>) -> AppResult<u64> {
    if there.is_some() {
        let args = &[
            "ps",
            "-a",
            "-s",
            "--filter",
            "status=created",
            "--filter",
            "status=exited",
            "--filter",
            "status=dead",
            "--format",
            "{{.Size}}",
        ];
        let ran = cleanup::docker(state, there, args)
            .await
            .map_err(|e| AppError::OperationFailed(e.to_string()))?;
        return Ok(sizes(&ran.stdout));
    }
    use bollard::models::ContainerSummaryStateEnum as ContainerState;
    use bollard::query_parameters::ListContainersOptions;

    let containers = state
        .docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            // Makes the daemon stat each writable layer: the same work
            // `docker system df` does, and the only way to get SizeRw.
            size: true,
            ..Default::default()
        }))
        .await?;

    Ok(containers
        .iter()
        .filter(|c| {
            matches!(
                c.state,
                Some(ContainerState::CREATED)
                    | Some(ContainerState::EXITED)
                    | Some(ContainerState::DEAD)
            )
        })
        .filter_map(|c| c.size_rw)
        .map(|b| b.max(0) as u64)
        .sum())
}

/// The writable layers in the `{{.Size}}` lines of `docker ps -s`, such as
/// `1.1kB (virtual 188MB)`.
fn sizes(lines: &str) -> u64 {
    lines
        .lines()
        .filter_map(|line| line.split('(').next())
        .map(|size| parse_docker_size(size.trim()))
        .sum()
}

/// Reclaimable build-cache bytes, from `docker system df`.
///
/// Stays on the CLI: `/system/df` changed response shape across Engine
/// versions and bollard models only the newest, so a typed call would
/// silently read zero against an older daemon. Returns 0 if docker is
/// unreachable, so one broken row cannot fail the whole panel.
async fn build_cache_reclaimable(state: &SharedState, there: Option<&Server>) -> u64 {
    let args = &["system", "df", "--format", "{{json .}}"];
    let output = match cleanup::docker(state, there, args).await {
        Ok(ran) if ran.success => ran.stdout,
        Ok(ran) => {
            tracing::warn!("docker system df failed: {}", ran.error);
            return 0;
        }
        Err(e) => {
            tracing::warn!("docker system df: {e}");
            return 0;
        }
    };

    // One JSON object per section; only the Build Cache row is wanted here.
    for line in output.lines() {
        let Ok(obj) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if obj["Type"].as_str() == Some("Build Cache") {
            // "35.76MB (100%)" — the percentage is noise.
            let reclaimable = obj["Reclaimable"].as_str().unwrap_or("0B");
            return parse_docker_size(reclaimable.split('(').next().unwrap_or("0B").trim());
        }
    }
    0
}

/// POST /api/v1/system/cleanup — run cleanup for the requested targets.
///
/// Reports per-target `ok`, bytes reclaimed, and stderr on failure. An
/// earlier version matched only on whether the process *spawned*, so a prune
/// that exited non-zero — daemon unreachable, socket permissions, missing
/// buildkit container — was recorded as a success with empty output and the
/// panel said "Cleanup complete" either way.
///
/// With `server_id` it runs on that connected server.
pub async fn cleanup(
    State(state): State<SharedState>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    let targets = body["targets"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
        .unwrap_or_default();
    let there = cleanup_server(&state, body["server_id"].as_str())?;
    let there = there.as_ref();
    // An agent about to restart would lose the work halfway.
    let _acting = match there.map(|server| far::act_on(&server.id)) {
        Some(None) => {
            return Err(AppError::Conflict(crate::i18n::te(
                "errors.healing.agent_updating",
            )))
        }
        acting => acting,
    };
    if let Some(server) = there {
        // Too old, or not answering: say it once and not for each target.
        far::look(&state, &server.id)
            .await
            .map_err(|e| AppError::OperationFailed(e.to_string()))?;
    }

    let mut results = serde_json::Map::new();

    for target in &targets {
        // Orphaned images go through the Engine API one at a time rather than
        // a prune: `docker image prune -a` would clear the reclaimable figure
        // just as well, and take rollback targets and the images of stopped
        // services with it.
        if *target == "orphan_images" {
            let entry = match crate::docker::image_gc::remove_orphan_images(&state, there).await {
                Ok(summary) => serde_json::json!({
                    "ok": summary.errors.is_empty(),
                    "removed": summary.removed,
                    "reclaimed": summary.reclaimed,
                    "error": summary.errors.first().cloned(),
                }),
                Err(e) => {
                    tracing::warn!("Cleanup orphan_images failed: {e}");
                    serde_json::json!({ "ok": false, "error": e.to_string() })
                }
            };
            results.insert((*target).to_string(), entry);
            continue;
        }

        let args: &[&str] = match *target {
            // `--all`: the row shows `Reclaimable`, which is all unused
            // cache. Plain `-f` removes dangling records only and left the
            // row unchanged after Clean.
            "build_cache" => &["builder", "prune", "--all", "-f"],
            "images" => &["image", "prune", "-f"],
            "containers" => &["container", "prune", "-f"],
            // An agent has a builder of its own for this.
            "railpack_buildkit_cache" if there.is_some() => {
                &["buildx", "prune", "--builder", "pier", "--all", "-f"]
            }
            // Operator pressed Clean on the Railpack row -> wipe the BuildKit
            // cache inside the buildkit container completely (--keep-storage 0
            // + --keep-duration 0). The daily safety-net loop in main.rs uses
            // softer 10GB / 7-day parameters; the explicit click is "I want
            // disk back now".
            "railpack_buildkit_cache" => &[
                "exec",
                "buildkit",
                "buildctl",
                "prune",
                "--keep-storage",
                "0",
                "--keep-duration",
                "0",
            ],
            _ => continue,
        };

        let entry = match cleanup::docker(&state, there, args).await {
            Ok(ran) if ran.success => {
                tracing::info!("Cleanup {target}: {}", ran.stdout);
                serde_json::json!({
                    "ok": true,
                    "reclaimed": parse_reclaimed(&ran.stdout),
                    "output": ran.stdout,
                })
            }
            Ok(ran) => {
                tracing::warn!("Cleanup {target} failed: {}", ran.error);
                serde_json::json!({ "ok": false, "error": ran.error })
            }
            Err(e) => {
                tracing::warn!("Cleanup {target} failed: {e}");
                serde_json::json!({ "ok": false, "error": e.to_string() })
            }
        };
        results.insert((*target).to_string(), entry);
    }

    Ok(Json(serde_json::json!({ "results": results })))
}

/// PUT /api/v1/system/cleanup-settings — save cleanup preferences
pub async fn cleanup_settings_update(
    State(state): State<SharedState>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let keys = [
        "cleanup.enabled",
        "cleanup.interval_hours",
        "cleanup.prune_build_cache",
        "cleanup.prune_images",
        "cleanup.prune_containers",
        "cleanup.prune_orphan_images",
        "cleanup.prune_railpack_buildkit",
    ];

    for key in &keys {
        let short = key.strip_prefix("cleanup.").unwrap_or(key);
        if let Some(val) = body.get(short).and_then(|v| {
            v.as_str()
                .map(|s| s.to_string())
                .or_else(|| Some(v.to_string()))
        }) {
            db.execute(
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                rusqlite::params![key, val],
            )?;
        }
    }

    // Mirror the merged settings into the system Docker-cleanup schedule
    // so the unified scheduler picks up the new cadence + flags without
    // another deploy. The row was seeded by migration 49; here we just
    // refresh its cron expression, action_config, enabled flag, and
    // recompute next_run_at.
    let read = |key: &str, default: &str| -> String {
        db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
            row.get::<_, String>(0)
        })
        .unwrap_or_else(|_| default.to_string())
    };
    let interval_h = read("cleanup.interval_hours", "24");
    let cron = match interval_h.as_str() {
        "1" => "0 * * * *",
        "6" => "0 */6 * * *",
        "12" => "0 */12 * * *",
        "48" => "0 0 */2 * *",
        "168" => "0 0 * * 0",
        _ => "0 0 * * *",
    };
    let enabled = read("cleanup.enabled", "true") != "false";
    let config = serde_json::json!({
        "prune_images":             read("cleanup.prune_images",             "true")  != "false",
        "prune_build_cache":        read("cleanup.prune_build_cache",        "true")  != "false",
        "prune_containers":         read("cleanup.prune_containers",         "false") == "true",
        "prune_orphan_images":      read("cleanup.prune_orphan_images",      "false") == "true",
        "prune_railpack_buildkit":  read("cleanup.prune_railpack_buildkit",  "false") == "true",
    });
    let next = crate::scheduler::cron_utils::next_fire_utc(cron, "UTC", chrono::Utc::now())
        .ok()
        .flatten()
        .map(|t| t.to_rfc3339());
    db.execute(
        "UPDATE schedules
            SET cron_expression = ?1,
                action_config   = ?2,
                enabled         = ?3,
                next_run_at     = ?4,
                updated_at      = datetime('now')
          WHERE id = 'sched-cleanup-default'",
        rusqlite::params![cron, config.to_string(), enabled as i64, next],
    )?;

    Ok(Json(serde_json::json!({ "ok": true })))
}

/// GET /api/v1/system/cleanup-settings — read cleanup preferences
pub async fn cleanup_settings_get(
    State(state): State<SharedState>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    let get = |key: &str| -> String {
        db.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .unwrap_or_default()
    };

    Ok(Json(serde_json::json!({
        // Unset means enabled, as in migration 49 and the update handler.
        // `== "true"` showed the toggle off while the schedule ran, and the
        // next save of any checkbox then disabled it for real.
        "enabled": get("cleanup.enabled") != "false",
        "interval_hours": get("cleanup.interval_hours").parse::<u32>().unwrap_or(24),
        "prune_build_cache": get("cleanup.prune_build_cache") != "false",
        "prune_images": get("cleanup.prune_images") != "false",
        "prune_containers": get("cleanup.prune_containers") == "true",
        "prune_orphan_images": get("cleanup.prune_orphan_images") == "true",
        "prune_railpack_buildkit": get("cleanup.prune_railpack_buildkit") == "true",
    })))
}

// Docker size strings are parsed in `crate::docker::cleanup`, next to the
// prune passes whose output they describe.

const GITHUB_RELEASE_URL: &str =
    "https://api.github.com/repos/wesleydacunha80/Pier/releases/tags/latest";
/// The release asset built for the architecture this binary runs on.
#[cfg(target_arch = "aarch64")]
const BINARY_ASSET_NAME: &str = "pier-linux-arm64";
#[cfg(not(target_arch = "aarch64"))]
const BINARY_ASSET_NAME: &str = "pier-linux-amd64";

/// GET /api/v1/system/update-settings
pub async fn update_settings(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    Ok(Json(serde_json::json!({
        "auto_check": updates::auto_check(&state),
    })))
}

/// PUT /api/v1/system/update-settings
pub async fn save_update_settings(
    State(state): State<SharedState>,
    Json(body): Json<serde_json::Value>,
) -> AppResult<impl IntoResponse> {
    let db = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;

    if let Some(auto_check) = body.get("auto_check").and_then(|v| v.as_bool()) {
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('update.auto_check', ?1)",
            [if auto_check { "true" } else { "false" }],
        )?;
    }

    Ok(Json(serde_json::json!({"ok": true})))
}

// ── Self-updater ────────────────────────────────────────────────────────────
//
// Nodes installed by a current installer carry pier-updater.path, a root
// systemd path unit that runs the official installer when the panel drops a
// request file. That refreshes everything the installer owns — pier,
// pier-net-helper, pier-agent and their units — whereas the helper route below
// can only swap the core binary. The request's contents are never read: the
// panel can ask for "the latest release", nothing else.

/// Watched by pier-updater.path. Must match scripts/pier-updater.path.
const UPDATE_REQUEST: &str = "/opt/pier/data/update-request";
const UPDATER_BIN: &str = "/usr/local/sbin/pier-update";
const UPDATER_STATUS: &str = "/var/lib/pier-updater/status.json";
const UPDATER_LOG: &str = "/var/lib/pier-updater/last.log";

/// Present when the administrator turned in-panel updates off (source builds,
/// forks). Root-owned, outside `/opt/pier`, so the pier user can neither create
/// nor remove it. Also checked by pier-net-helper and pier-update.sh; must
/// match both and scripts/install.sh.
const SELF_UPDATE_DISABLED_MARKER: &str = "/etc/pier/self-update.disabled";

/// True when in-panel updates are turned off on this node.
pub fn self_update_disabled() -> bool {
    std::path::Path::new(SELF_UPDATE_DISABLED_MARKER).exists()
}

fn refuse_if_disabled() -> AppResult<()> {
    if self_update_disabled() {
        tracing::warn!("update refused: {SELF_UPDATE_DISABLED_MARKER} exists");
        return Err(AppError::Forbidden(crate::i18n::te(
            "errors.system.self_update_disabled",
        )));
    }
    Ok(())
}

pub(crate) async fn refuse_if_busy() -> AppResult<()> {
    if update_asked() || actions::busy().await {
        return Err(AppError::Conflict(crate::i18n::te(
            "errors.system.update_in_progress",
        )));
    }
    Ok(())
}

// ── Updates page: Pier, Traefik, Docker and the OS ──────────────────────────

/// Services being deployed right now. Older rows are left out: a deploy ends
/// within an hour, so those are stuck and must not block updates forever.
/// Must match `DEPLOYS_SQL` in scripts/lib-upgrade.sh.
const DEPLOYS_SQL: &str = "SELECT COUNT(*) FROM services WHERE status = 'deploying' AND updated_at > datetime('now', '-2 hours')";

/// Updating restarts pier, which kills a deploy halfway.
fn refuse_if_deploying(state: &SharedState) -> AppResult<()> {
    let running: i64 = state
        .db
        .lock()
        .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?
        .query_row(DEPLOYS_SQL, [], |row| row.get(0))?;
    if running > 0 {
        return Err(AppError::Conflict(crate::i18n::te(
            "errors.system.deploy_in_progress",
        )));
    }
    Ok(())
}

async fn updates_json(state: &SharedState) -> Json<serde_json::Value> {
    let snapshot = updates::snapshot(state).await;
    // Without the background check the snapshot may be weeks old, so the
    // header must not repeat what it says.
    let badge = if updates::auto_check(state) {
        updates::badge(&snapshot)
    } else {
        updates::Badge::default()
    };
    Json(serde_json::json!({
        "snapshot": snapshot,
        "badge": badge,
        "disabled": self_update_disabled(),
        "actions_available": actions::available().await,
    }))
}

/// GET /api/v1/system/updates — the last known versions.
pub async fn updates_get(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    Ok(updates_json(&state).await)
}

/// POST /api/v1/system/updates/check — refresh package lists, check now.
pub async fn updates_check(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    updates::refresh_lists().await;
    updates::refresh(&state).await;
    Ok(updates_json(&state).await)
}

/// POST /api/v1/system/updates/{action} — ask the root script to update
/// Docker or OS packages.
pub async fn updates_run(
    State(state): State<SharedState>,
    Path(action): Path<String>,
) -> AppResult<impl IntoResponse> {
    let action = parse_action(&action)?;
    refuse_if_disabled()?;
    if !actions::available().await {
        return Err(AppError::BadRequest(crate::i18n::te(
            "errors.system.maintenance_not_installed",
        )));
    }
    refuse_if_busy().await?;
    let before = actions::request_and_refresh(state, action)
        .await
        .map_err(|e| anyhow::anyhow!("Request {}: {e}", action.name()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "started_at_before": before,
    })))
}

/// GET /api/v1/system/updates/{action}/status — progress of the last run.
pub async fn updates_status(Path(action): Path<String>) -> AppResult<impl IntoResponse> {
    let action = parse_action(&action)?;
    let mut status = actions::status(action).await;
    status["log_tail"] = tail_lines(&actions::log(action).await, 40).into();
    Ok(Json(status))
}

fn parse_action(name: &str) -> AppResult<Action> {
    Action::parse(name)
        .ok_or_else(|| AppError::NotFound(crate::i18n::te("api_messages.update_action")))
}

/// True when the root self-updater is installed and armed.
async fn updater_active() -> bool {
    if !std::path::Path::new(UPDATER_BIN).exists() {
        return false;
    }
    tokio::process::Command::new("systemctl")
        .args(["is-active", "--quiet", "pier-updater.path"])
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Last `n` lines of `text`.
fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// A request systemd is about to pick up. It takes a moment; one that stays
/// has nobody watching for it.
fn update_asked() -> bool {
    std::fs::metadata(UPDATE_REQUEST)
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().map_or(true, |age| age.as_secs() < 60))
}

/// What the installer says on its way, and how much is done by then.
const UPDATE_STEPS: [(&str, u8); 8] = [
    ("Downloading Pier binary", 15),
    ("Verifying binary checksum", 40),
    ("Downloading agent binaries", 45),
    ("Downloading install.sh", 60),
    ("Running install.sh", 65),
    ("Checking prerequisites", 70),
    ("Installing binary to", 85),
    ("Pier upgraded and restarted", 95),
];

fn update_percent(log: &str) -> u8 {
    UPDATE_STEPS
        .iter()
        .rev()
        .find(|(text, _)| log.contains(text))
        .map_or(10, |(_, percent)| *percent)
}

async fn updater_status() -> serde_json::Value {
    tokio::fs::read_to_string(UPDATER_STATUS)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// The root self-updater: `running`, `percent`, `pending` (asked for, not yet
/// started), and the `status` it last wrote.
pub(crate) async fn updater_run() -> serde_json::Value {
    let mut status = updater_status().await;
    let mut state = actions::pier_state(&status).await;
    if state == "failed" {
        // It may have ended between the look at its file and at its unit.
        status = updater_status().await;
        state = actions::pier_state(&status).await;
    }
    if status.is_object() {
        status["message"] = if state == "failed" && status["state"] == "running" {
            crate::i18n::te("errors.system.update_interrupted").into()
        } else {
            actions::localize(status["message"].as_str().unwrap_or_default()).into()
        };
        status["state"] = state.into();
    }
    let pending = update_asked();
    let percent = match state {
        _ if pending => 5,
        "running" => {
            let log = tokio::fs::read(UPDATER_LOG).await.unwrap_or_default();
            update_percent(&String::from_utf8_lossy(&log))
        }
        "success" => 100,
        _ => 0,
    };
    serde_json::json!({
        "running": pending || state == "running",
        "percent": percent,
        "pending": pending,
        "status": status,
    })
}

/// GET /api/v1/system/update-status — progress of the root self-updater.
pub async fn update_status() -> AppResult<impl IntoResponse> {
    let mut run = updater_run().await;
    run["active"] = updater_active().await.into();
    run["log_tail"] = tokio::fs::read_to_string(UPDATER_LOG)
        .await
        .map(|s| tail_lines(&s, 40))
        .unwrap_or_default()
        .into();
    Ok(Json(run))
}

/// GET /api/v1/system/update-check
/// Reachability of the local privileged helper, reported alongside the
/// update check.
///
/// Self-update is applied *by* pier-net-helper, so a node whose socket is
/// unreachable cannot update at all. Surfacing that here means the operator
/// finds out by pressing "Check now" rather than by watching an update fail
/// — the six-day blind spot in issue #9 was exactly this information having
/// nowhere to appear.
async fn helper_status() -> serde_json::Value {
    use crate::network::mesh_call::{
        call_local_socket, helper_not_running_hint, helper_unreachable_reason,
        permission_denied_hint, HelperUnreachable,
    };

    match call_local_socket("status", &serde_json::json!({})).await {
        Ok(_) => serde_json::json!({ "reachable": true, "reason": "ok" }),
        Err(e) => match helper_unreachable_reason(&e) {
            HelperUnreachable::PermissionDenied => serde_json::json!({
                "reachable": false,
                "reason": "permission_denied",
                "hint": permission_denied_hint(),
            }),
            // Only an unsandboxed install can update without the helper, and
            // every installer-made node is sandboxed — so a missing socket
            // almost always means "helper stopped", and the operator should
            // hear about it before pressing Update, not after.
            HelperUnreachable::NotInstalled => serde_json::json!({
                "reachable": false,
                "reason": "not_installed",
                "hint": helper_not_running_hint(),
            }),
            HelperUnreachable::Other => serde_json::json!({
                "reachable": false,
                "reason": "other",
                "hint": format!("{e:#}"),
            }),
        },
    }
}

pub async fn update_check() -> AppResult<impl IntoResponse> {
    let current_version = env!("CARGO_PKG_VERSION");
    let helper = helper_status().await;
    let updater = serde_json::json!({ "active": updater_active().await });

    // Get current binary modification time
    let bin_path = std::env::current_exe().unwrap_or_default();
    let bin_mtime = std::fs::metadata(&bin_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Fetch latest release from GitHub
    let client = reqwest::Client::builder()
        .user_agent("pier-updater")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| anyhow::anyhow!("HTTP client: {e}"))?;

    let resp = client
        .get(GITHUB_RELEASE_URL)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("GitHub API: {e}"))?;

    if !resp.status().is_success() {
        return Ok(Json(serde_json::json!({
            "available": false,
            "current_version": current_version,
            "error": crate::i18n::te_args("api_messages.github_status", &[("status", &resp.status().to_string())]),
            "helper": helper,
            "updater": updater,
        })));
    }

    let release: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Parse release: {e}"))?;

    // Find the binary asset
    let assets = release["assets"].as_array();
    let asset = assets.and_then(|a| {
        a.iter()
            .find(|x| x["name"].as_str().unwrap_or("") == BINARY_ASSET_NAME)
    });

    let (download_url, asset_updated, asset_size) = match asset {
        Some(a) => (
            a["browser_download_url"].as_str().unwrap_or("").to_string(),
            a["updated_at"].as_str().unwrap_or("").to_string(),
            a["size"].as_u64().unwrap_or(0),
        ),
        None => {
            return Ok(Json(serde_json::json!({
                "available": false,
                "current_version": current_version,
                "error": crate::i18n::te("api_messages.no_release_binary"),
                "helper": helper,
            })));
        }
    };

    // Compare: asset updated_at vs binary mtime
    let asset_ts = chrono::DateTime::parse_from_rfc3339(&asset_updated)
        .map(|dt| dt.timestamp() as u64)
        .unwrap_or(0);

    let available = asset_ts > bin_mtime;

    Ok(Json(serde_json::json!({
        "available": available,
        "current_version": current_version,
        "latest_build": asset_updated,
        "binary_date": bin_mtime,
        "download_url": download_url,
        "size": asset_size,
        "helper": helper,
        "updater": updater,
    })))
}

/// POST /api/v1/system/update
///
/// With the root self-updater installed this only drops the request file and
/// returns `mode: "updater"`; the panel then follows `update-status`. Without
/// it, falls back to swapping the core binary through pier-net-helper.
/// Refused with 403 while in-panel updates are turned off, and with 409 while
/// a service is being deployed.
pub async fn update_now(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    refuse_if_disabled()?;
    refuse_if_deploying(&state)?;
    if updater_active().await {
        refuse_if_busy().await?;
        tokio::fs::write(UPDATE_REQUEST, chrono::Utc::now().to_rfc3339())
            .await
            .map_err(|e| anyhow::anyhow!("Request update: {e}"))?;
        tracing::info!("Self-update requested via pier-updater");
        return Ok(Json(serde_json::json!({
            "ok": true,
            "mode": "updater",
            "message": crate::i18n::te("api_messages.update_started"),
        })));
    }
    // Fetch release info first
    let client = reqwest::Client::builder()
        .user_agent("pier-updater")
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| anyhow::anyhow!("HTTP client: {e}"))?;

    let resp = client
        .get(GITHUB_RELEASE_URL)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("GitHub API: {e}"))?;

    let release: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("Parse release: {e}"))?;

    let download_url = release["assets"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|x| x["name"].as_str().unwrap_or("") == BINARY_ASSET_NAME)
        })
        .and_then(|a| a["browser_download_url"].as_str())
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("Binary asset not found")))?
        .to_string();

    // Download binary
    tracing::info!("Downloading update from {download_url}");
    let bin_resp = client
        .get(&download_url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("Download: {e}"))?;

    if !bin_resp.status().is_success() {
        return Err(AppError::Internal(anyhow::anyhow!(
            "Download failed: {}",
            bin_resp.status()
        )));
    }

    let bytes = bin_resp
        .bytes()
        .await
        .map_err(|e| anyhow::anyhow!("Read binary: {e}"))?;

    // The download takes a while; a deploy may have started meanwhile.
    refuse_if_deploying(&state)?;

    // Stage the binary in the data dir — the only writable spot under the
    // hardened unit (ProtectSystem=strict; /opt/pier/bin is read-only). The
    // root pier-net-helper swaps it into /opt/pier/bin and restarts pier (the
    // pier service can neither write its bin dir nor restart its own unit).
    const STAGED: &str = "/opt/pier/data/pier.new";
    tokio::fs::write(STAGED, &bytes)
        .await
        .map_err(|e| anyhow::anyhow!("Stage update binary: {e}"))?;

    match crate::network::mesh_call::call_local_socket("self_update", &serde_json::json!({})).await
    {
        Ok(r) if r.ok => {
            // Helper copied (not moved) the staged binary; clean it from our
            // own writable data dir before the helper's delayed restart fires.
            let _ = tokio::fs::remove_file(STAGED).await;
            tracing::info!(
                "Self-update applied via helper ({} bytes), restarting...",
                bytes.len()
            );
            Ok(Json(serde_json::json!({
                "ok": true,
                "message": crate::i18n::te("api_messages.update_restarting"),
                "size": bytes.len(),
            })))
        }
        Ok(r) => {
            let _ = tokio::fs::remove_file(STAGED).await;
            Err(AppError::Internal(anyhow::anyhow!(
                "helper rejected self-update: {}",
                r.error.unwrap_or_else(|| "unknown error".into())
            )))
        }
        Err(e) => {
            use crate::network::mesh_call::{helper_unreachable_reason, HelperUnreachable};

            match helper_unreachable_reason(&e) {
                // The helper is up, we just can't talk to it — a misconfigured
                // socket group (issue #9). Falling back here is what made that
                // bug invisible: the direct path cannot work under the hardened
                // pier.service either, so it swaps nothing and warns quietly.
                // Fail loudly instead, naming the fix.
                HelperUnreachable::PermissionDenied => {
                    let _ = tokio::fs::remove_file(STAGED).await;
                    let hint = crate::network::mesh_call::permission_denied_hint();
                    tracing::error!("self-update aborted: {hint} (underlying error: {e})");
                    // Conflict, not Internal: `AppError::Internal` deliberately
                    // replaces its message with a generic "Internal error" for
                    // the client, which would put the operator right back where
                    // issue #9 left them — a failure with no visible cause. This
                    // is a server-state problem the operator can fix, and the
                    // remedy has to reach the panel, not just the journal.
                    Err(AppError::Conflict(crate::i18n::te_args(
                        "api_messages.update_aborted_helper",
                        &[("hint", &hint)],
                    )))
                }
                // Genuinely no helper on this node. Fall back to a direct swap —
                // succeeds only on a non-hardened / root-run install; a hardened
                // one hits EROFS and surfaces a manual-update hint.
                HelperUnreachable::NotInstalled | HelperUnreachable::Other => {
                    tracing::warn!("helper self-update unavailable ({e}); attempting direct swap");
                    apply_update_direct(STAGED, &bytes).await
                }
            }
        }
    }
}

/// Fallback for installs without the privileged helper: write + swap the binary
/// in /opt/pier/bin and restart via systemctl, directly. Works only when the
/// pier unit isn't sandboxed (e.g. running as root / no ProtectSystem=strict).
async fn apply_update_direct(staged: &str, bytes: &[u8]) -> AppResult<Json<serde_json::Value>> {
    let _ = tokio::fs::remove_file(staged).await;
    let bin_dir = std::path::PathBuf::from("/opt/pier/bin");
    let new_path = bin_dir.join("pier.new");
    let current_path = bin_dir.join("pier");
    let old_path = bin_dir.join("pier.old");

    tokio::fs::write(&new_path, bytes).await.map_err(|e| {
        // EROFS: the pier unit is sandboxed (ProtectSystem=strict), so only the
        // helper could have applied this — it just isn't running. Say that,
        // as a Conflict so the text reaches the panel (Internal is masked).
        if e.raw_os_error() == Some(30) {
            let hint = crate::network::mesh_call::helper_not_running_hint();
            tracing::error!("self-update aborted: {hint}");
            return AppError::Conflict(crate::i18n::te_args(
                "api_messages.update_aborted",
                &[("hint", &hint)],
            ));
        }
        AppError::Internal(anyhow::anyhow!(
            "Write {}: {e}. Update manually: curl -fsSL https://raw.githubusercontent.com/wesleydacunha80/Pier/main/scripts/bootstrap.sh | sudo bash",
            new_path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&new_path, std::fs::Permissions::from_mode(0o755));
    }
    let _ = std::fs::remove_file(&old_path);
    if current_path.exists() {
        std::fs::rename(&current_path, &old_path)
            .map_err(|e| anyhow::anyhow!("Backup current binary: {e}"))?;
    }
    std::fs::rename(&new_path, &current_path)
        .map_err(|e| anyhow::anyhow!("Replace binary: {e}"))?;

    // The binary is already swapped at this point, so a failed restart leaves
    // the node in the worst possible state: new binary on disk, old one still
    // in memory, and "Check for update" keeps offering the update forever.
    // Discarding the result (as this used to) makes that state invisible —
    // report it, since `pier` running under NoNewPrivileges cannot in general
    // restart its own unit.
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        match tokio::process::Command::new("systemctl")
            .args(["restart", "pier"])
            .output()
            .await
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => tracing::error!(
                "binary swapped but `systemctl restart pier` failed ({}): {}. The old binary is \
                 still running — restart it manually: sudo systemctl restart pier",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ),
            Err(e) => tracing::error!(
                "binary swapped but `systemctl restart pier` could not be spawned: {e}. The old \
                 binary is still running — restart it manually: sudo systemctl restart pier"
            ),
        }
    });
    Ok(Json(serde_json::json!({
        "ok": true,
        "message": crate::i18n::te("api_messages.update_restarting_direct"),
        "size": bytes.len(),
    })))
}

// ───────────────────────────────────────────────────────────────────────────
// System timezone — one IANA name stored in settings, used when formatting
// outbound message timestamps (Telegram, Email, …).
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod updater_tests {
    use super::tail_lines;

    #[test]
    fn tails_last_lines() {
        assert_eq!(tail_lines("a\nb\nc\n", 2), "b\nc");
        assert_eq!(tail_lines("a", 5), "a");
        assert_eq!(tail_lines("", 5), "");
    }
}

#[derive(serde::Deserialize)]
pub struct TimezoneRequest {
    pub timezone: String,
}

/// GET /api/v1/system/timezone — current system timezone + the resolved local time.
pub async fn get_timezone(State(state): State<SharedState>) -> AppResult<impl IntoResponse> {
    let tz_name = {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.query_row(
            "SELECT value FROM settings WHERE key = 'system.timezone'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .filter(|v: &String| !v.is_empty())
        .unwrap_or_else(|| "UTC".to_string())
    };
    let now_local = crate::timezone::format_now(&state);
    Ok(Json(serde_json::json!({
        "timezone": tz_name,
        "now": now_local,
    })))
}

/// PUT /api/v1/system/timezone — validate and persist.
pub async fn set_timezone(
    State(state): State<SharedState>,
    Json(body): Json<TimezoneRequest>,
) -> AppResult<impl IntoResponse> {
    // Validate the IANA name by parsing through chrono_tz.
    let _tz: chrono_tz::Tz = body.timezone.parse().map_err(|_| {
        AppError::BadRequest(crate::i18n::te_args(
            "errors.system.invalid_timezone",
            &[("v", &body.timezone)],
        ))
    })?;
    {
        let db = state
            .db
            .lock()
            .map_err(|e| anyhow::anyhow!("DB lock: {e}"))?;
        db.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('system.timezone', ?1)",
            [&body.timezone],
        )?;
    }
    let now_local = crate::timezone::format_now(&state);
    Ok(Json(serde_json::json!({
        "ok": true,
        "timezone": body.timezone,
        "now": now_local,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layers_of_stopped_containers_are_added_up() {
        assert_eq!(sizes("1.1kB (virtual 188MB)\n0B (virtual 5MB)\n2B"), 1102);
        assert_eq!(sizes(""), 0);
    }

    #[test]
    fn an_update_is_as_far_as_its_last_step() {
        assert_eq!(update_percent("[pier-update] updating"), 10);
        let mut log = String::new();
        let mut before = 0;
        for (text, percent) in UPDATE_STEPS {
            log += &format!("\u{1b}[0;36m[STEP]\u{1b}[0m  {text}...\n");
            assert_eq!(update_percent(&log), percent);
            assert!(percent > before && percent < 100, "{text}");
            before = percent;
        }
    }

    /// The steps are read from what these scripts print.
    #[test]
    fn the_installer_prints_every_step() {
        let scripts = [
            include_str!("../../../../scripts/bootstrap.sh"),
            include_str!("../../../../scripts/install.sh"),
        ];
        for (text, _) in UPDATE_STEPS {
            assert!(scripts.iter().any(|s| s.contains(text)), "{text}");
        }
    }

    #[test]
    fn only_current_deploys_block_an_update() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::schema::run_migrations(&db).unwrap();
        let count = || -> i64 { db.query_row(DEPLOYS_SQL, [], |r| r.get(0)).unwrap() };
        for (id, status, age) in [
            ("s1", "running", "-1 minutes"),
            ("s2", "deploying", "-3 hours"),
        ] {
            db.execute(
                "INSERT INTO services (id, name, service_type, status, updated_at)
                 VALUES (?1, ?1, 'compose', ?2, datetime('now', ?3))",
                [id, status, age],
            )
            .unwrap();
        }
        assert_eq!(count(), 0);
        db.execute("UPDATE services SET updated_at = datetime('now')", [])
            .unwrap();
        assert_eq!(count(), 1);
    }

    #[test]
    fn installer_uses_the_same_deploy_check() {
        let lib = include_str!("../../../../scripts/lib-upgrade.sh");
        assert!(lib.contains(&format!("DEPLOYS_SQL=\"{DEPLOYS_SQL}\"\n")));
    }

    /// The shell tests of the installer, which need the tools of a Linux host.
    #[cfg(target_os = "linux")]
    #[test]
    fn installer_upgrade_steps() {
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/tests/upgrade_test.sh"
        );
        let out = std::process::Command::new("bash")
            .arg(script)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}\n{err}");
    }
}
