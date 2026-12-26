//! What the Traefik container is made of, and whether an existing one can stay.
//!
//! Recreating Traefik takes every site offline for a second or more, so a
//! start of Pier must not do it unless something actually changed. Each
//! container carries a hash of what it was created from in [`HASH_LABEL`].

use std::collections::{BTreeMap, HashMap};

use bollard::models::{
    ContainerCreateBody, ContainerInspectResponse, HostConfig, HostConfigLogConfig, PortBinding,
    RestartPolicy, RestartPolicyNameEnum,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::options::{ProxyOptions, DASHBOARD_PORT};
use super::{PIER_NETWORK, TRAEFIK_CONTAINER};

pub const HASH_LABEL: &str = "pier.config-hash";

#[derive(Debug, PartialEq)]
pub enum Action {
    /// Running with the wanted configuration.
    Keep,
    /// Stopped, with the wanted configuration.
    Start,
    /// Missing, different, or in a state only a new container fixes.
    Recreate,
}

/// The container as we want it, without [`HASH_LABEL`].
///
/// Bridge mode + pier-net: Traefik accesses services via Docker DNS (container
/// names). Port bindings: HTTP and HTTPS (+ 8080 for dashboard). Raw TCP exposure
/// for user services is done via direct Docker `-p` on the service container
/// itself, so Traefik never needs to restart when an operator toggles "Make
/// publicly available" - this is the whole point of the Coolify-style
/// architecture: HTTP routes hot-reload via file provider, TCP doesn't touch
/// Traefik at all.
pub fn body(image: &str, data_volume: &str, options: &ProxyOptions) -> ContainerCreateBody {
    let mut ports = vec![(80, options.http_port), (443, options.https_port)];
    if options.dashboard {
        ports.push((DASHBOARD_PORT, DASHBOARD_PORT));
    }
    let port_bindings = ports
        .into_iter()
        .map(|(port, host_port)| {
            let binding = PortBinding {
                host_ip: Some("0.0.0.0".to_string()),
                host_port: Some(host_port.to_string()),
            };
            (format!("{port}/tcp"), Some(vec![binding]))
        })
        .collect();

    ContainerCreateBody {
        image: Some(image.to_string()),
        cmd: Some(vec!["--configFile=/data/traefik/traefik.yml".to_string()]),
        hostname: Some(TRAEFIK_CONTAINER.to_string()),
        env: options.container_env(),
        host_config: Some(HostConfig {
            port_bindings: Some(port_bindings),
            binds: Some(vec![format!("{data_volume}:/data")]),
            network_mode: Some(PIER_NETWORK.to_string()),
            restart_policy: Some(RestartPolicy {
                name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                ..Default::default()
            }),
            extra_hosts: Some(vec!["host.docker.internal:host-gateway".to_string()]),
            ..Default::default()
        }),
        labels: Some(HashMap::from([
            ("pier.managed".to_string(), "true".to_string()),
            ("pier.role".to_string(), "proxy".to_string()),
        ])),
        ..Default::default()
    }
}

/// Keep Docker's json-file log of the proxy to three files of 10 MB. Without a
/// limit it grows for as long as the container lives, and Traefik is the one
/// container that sees every request.
///
/// This names the json-file driver, so the caller applies it only where that
/// is the daemon's own default: an operator who sends container logs to
/// journald or a collector keeps that.
pub fn limit_log(body: &mut ContainerCreateBody) {
    if let Some(host) = body.host_config.as_mut() {
        host.log_config = log_limit();
    }
}

fn log_limit() -> Option<HostConfigLogConfig> {
    serde_json::from_value(serde_json::json!({
        "Type": "json-file",
        "Config": {"max-size": "10m", "max-file": "3"},
    }))
    .ok()
}

/// Hash of everything that defines the container, including the static config:
/// Traefik reads that file only when it starts.
///
/// The log limit is left out: it changes nothing about how the proxy serves,
/// and counting it would take every site offline once, on the update that
/// introduced it, only to cap a log. A proxy created before keeps its log as
/// it was until something else recreates it.
pub fn config_hash(body: &ContainerCreateBody, static_config: &str) -> String {
    let mut value = serde_json::to_value(body).unwrap_or_default();
    if let Some(host) = value.get_mut("HostConfig").and_then(Value::as_object_mut) {
        host.remove("LogConfig");
    }
    let mut text = String::new();
    canonical(&value, &mut text);
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.update([0]);
    hasher.update(static_config.as_bytes());
    hex::encode(hasher.finalize())
}

/// JSON with sorted keys and without nulls. The maps above are `HashMap`s, so
/// their own order differs between two runs.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().filter(|(_, v)| !v.is_null()).collect();
            out.push('{');
            for (key, value) in sorted {
                out.push_str(&format!("{key:?}:"));
                canonical(value, out);
                out.push(',');
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for item in items {
                canonical(item, out);
                out.push(',');
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// What to do with the `existing` container to end up with `wanted`.
///
/// `same_static`: the static config on disk is the wanted one. It is only
/// written together with a new container, so for one without a label it tells
/// what that container was started with.
pub fn decide(
    existing: Option<&ContainerInspectResponse>,
    wanted: &ContainerCreateBody,
    hash: &str,
    same_static: bool,
) -> Action {
    let Some(info) = existing else {
        return Action::Recreate;
    };
    let label = info
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(HASH_LABEL));
    let same = match label {
        Some(label) => label == hash,
        // Created by a version of Pier that did not label it yet.
        None => same_static && looks_like(info, wanted),
    };
    let Some(state) = info.state.as_ref().filter(|_| same) else {
        return Action::Recreate;
    };
    // Docker reports a container in a crash loop as running.
    if [state.restarting, state.paused, state.dead].contains(&Some(true)) {
        return Action::Recreate;
    }
    if state.running != Some(true) {
        return Action::Start;
    }
    let on_network = info
        .network_settings
        .as_ref()
        .and_then(|n| n.networks.as_ref())
        .is_some_and(|n| n.contains_key(PIER_NETWORK));
    if on_network {
        Action::Keep
    } else {
        Action::Recreate
    }
}

/// True when the container was created from the same settings as `wanted`,
/// judging by what `docker inspect` says about it.
fn looks_like(info: &ContainerInspectResponse, wanted: &ContainerCreateBody) -> bool {
    let (Some(config), Some(host), Some(wanted_host)) = (
        info.config.as_ref(),
        info.host_config.as_ref(),
        wanted.host_config.as_ref(),
    ) else {
        return false;
    };
    config.image == wanted.image
        && config.cmd == wanted.cmd
        && host.binds == wanted_host.binds
        && host.extra_hosts == wanted_host.extra_hosts
        && ports(host) == ports(wanted_host)
}

/// Published ports as (container port, host IP, host port), sorted.
fn ports(host: &HostConfig) -> Vec<(String, String, String)> {
    let mut all = Vec::new();
    for (port, bindings) in host.port_bindings.iter().flatten() {
        for b in bindings.iter().flatten() {
            // Docker takes an empty address for "all of them".
            let ip = b.host_ip.clone().filter(|ip| !ip.is_empty());
            all.push((
                port.clone(),
                ip.unwrap_or_else(|| "0.0.0.0".to_string()),
                b.host_port.clone().unwrap_or_default(),
            ));
        }
    }
    all.sort();
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIC: &str = "entryPoints: {}\n";

    fn options(dashboard: bool) -> ProxyOptions {
        ProxyOptions::new("a@example.com", dashboard)
    }

    fn wanted() -> ContainerCreateBody {
        body("traefik:v3.8.3", "/opt/pier/data", &options(false))
    }

    /// `docker inspect` of a running container created from `body`.
    fn inspect(body: &ContainerCreateBody, label: Option<&str>) -> ContainerInspectResponse {
        let mut labels = body.labels.clone().unwrap_or_default();
        if let Some(label) = label {
            labels.insert(HASH_LABEL.to_string(), label.to_string());
        }
        serde_json::from_value(serde_json::json!({
            "State": {"Status": "running", "Running": true, "Paused": false,
                      "Restarting": false, "Dead": false},
            // The environment comes from the image; Pier sets none.
            "Config": {"Image": body.image, "Cmd": body.cmd, "Labels": labels,
                       "Env": ["PATH=/usr/local/sbin:/usr/local/bin"]},
            "HostConfig": body.host_config,
            "NetworkSettings": {"Networks": {"pier-net": {}}},
        }))
        .unwrap()
    }

    #[test]
    fn hash_is_stable() {
        let hash = config_hash(&wanted(), STATIC);
        assert_eq!(hash.len(), 64);
        // Every body has its own HashMaps, so their order differs.
        for _ in 0..50 {
            assert_eq!(config_hash(&wanted(), STATIC), hash);
        }
    }

    #[test]
    fn log_limit_is_set_and_stays_out_of_the_hash() {
        let mut with = wanted();
        limit_log(&mut with);
        let host = with.host_config.as_ref().unwrap();
        let limit = serde_json::to_value(&host.log_config).unwrap();
        assert_eq!(limit["Config"]["max-size"], "10m");
        assert_eq!(limit["Config"]["max-file"], "3");

        // A proxy created before the limit existed is not recreated for it.
        assert_eq!(config_hash(&with, STATIC), config_hash(&wanted(), STATIC));
    }

    #[test]
    fn hash_covers_what_defines_the_container() {
        let hash = config_hash(&wanted(), STATIC);
        let image = body("traefik:v3.9.0", "/opt/pier/data", &options(false));
        assert_ne!(config_hash(&image, STATIC), hash);
        let volume = body("traefik:v3.8.3", "pier-data", &options(false));
        assert_ne!(config_hash(&volume, STATIC), hash);
        let dashboard = body("traefik:v3.8.3", "/opt/pier/data", &options(true));
        assert_ne!(config_hash(&dashboard, STATIC), hash);
        assert_ne!(config_hash(&wanted(), "entryPoints: {a: b}\n"), hash);
        let mut env = wanted();
        env.env = Some(vec!["A=b".to_string()]);
        assert_ne!(config_hash(&env, STATIC), hash);
    }

    #[test]
    fn chosen_ports_and_credentials_reach_the_container() {
        let mut custom = options(false);
        (custom.http_port, custom.https_port) = (8081, 8444);
        custom.dns = Some(crate::proxy::options::DnsChallenge {
            provider: "cloudflare".into(),
            env: BTreeMap::from([("CF_DNS_API_TOKEN".into(), "x".into())]),
            ..Default::default()
        });
        let body = body("traefik:v3.8.3", "/opt/pier/data", &custom);
        let all = |c: &str, h: &str| (c.to_string(), "0.0.0.0".to_string(), h.to_string());
        assert_eq!(
            ports(body.host_config.as_ref().unwrap()),
            [all("443/tcp", "8444"), all("80/tcp", "8081")]
        );
        assert_eq!(body.env, Some(vec!["CF_DNS_API_TOKEN=x".to_string()]));
        assert_ne!(config_hash(&body, STATIC), config_hash(&wanted(), STATIC));
        assert_eq!(wanted().env, None);
    }

    #[test]
    fn labelled_container_is_kept_until_the_hash_changes() {
        let (body, hash) = (wanted(), config_hash(&wanted(), STATIC));
        let info = inspect(&body, Some(&hash));
        assert_eq!(decide(Some(&info), &body, &hash, true), Action::Keep);
        // The label knows better than the file.
        assert_eq!(decide(Some(&info), &body, &hash, false), Action::Keep);
        assert_eq!(decide(Some(&info), &body, "new", true), Action::Recreate);
        assert_eq!(decide(None, &body, &hash, true), Action::Recreate);
    }

    /// The first update to a version with the label must not cause downtime.
    #[test]
    fn container_without_label_is_kept_when_equivalent() {
        let (body, hash) = (wanted(), config_hash(&wanted(), STATIC));
        let info = inspect(&body, None);
        assert_eq!(decide(Some(&info), &body, &hash, true), Action::Keep);
        assert_eq!(decide(Some(&info), &body, &hash, false), Action::Recreate);

        for other in [
            super::body("traefik:v3.8.2", "/opt/pier/data", &options(false)),
            super::body("traefik:v3.8.3", "/srv/pier", &options(false)),
            super::body("traefik:v3.8.3", "/opt/pier/data", &options(true)),
        ] {
            let info = inspect(&other, None);
            assert_eq!(decide(Some(&info), &body, &hash, true), Action::Recreate);
        }
        let mut cmd = body.clone();
        cmd.cmd = Some(vec!["--configFile=/etc/traefik.yml".to_string()]);
        let info = inspect(&cmd, None);
        assert_eq!(decide(Some(&info), &body, &hash, true), Action::Recreate);
    }

    #[test]
    fn stopped_container_is_only_started() {
        let (body, hash) = (wanted(), config_hash(&wanted(), STATIC));
        for label in [Some(hash.as_str()), None] {
            let mut info = inspect(&body, label);
            info.state.as_mut().unwrap().running = Some(false);
            assert_eq!(decide(Some(&info), &body, &hash, true), Action::Start);
        }
        let mut info = inspect(&body, Some("old"));
        info.state.as_mut().unwrap().running = Some(false);
        assert_eq!(decide(Some(&info), &body, &hash, true), Action::Recreate);
    }

    #[test]
    fn broken_container_is_recreated() {
        let (body, hash) = (wanted(), config_hash(&wanted(), STATIC));
        let mut looping = inspect(&body, Some(&hash));
        looping.state.as_mut().unwrap().restarting = Some(true);
        assert_eq!(decide(Some(&looping), &body, &hash, true), Action::Recreate);
        let mut detached = inspect(&body, Some(&hash));
        detached.network_settings.as_mut().unwrap().networks = None;
        assert_eq!(
            decide(Some(&detached), &body, &hash, true),
            Action::Recreate
        );
    }
}
