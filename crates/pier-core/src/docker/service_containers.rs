//! Every container of a service, including the ones its current compose file
//! no longer mentions: replicas, the temporary one of a redeploy without
//! downtime, and leftovers of a deploy that failed half way.

use std::collections::HashMap;
use std::time::Duration;

use bollard::query_parameters::ListContainersOptions;
use bollard::Docker;

use super::containers;
use crate::deploy::start_first::TEMPORARY_LABEL;

/// Docker may still list a container for a moment after removing it.
const ATTEMPTS: u32 = 3;

fn belongs_to(labels: Option<&HashMap<String, String>>, service_id: &str) -> bool {
    labels.is_some_and(|labels| {
        ["pier.service.id", TEMPORARY_LABEL]
            .iter()
            .any(|key| labels.get(*key).is_some_and(|id| id == service_id))
    })
}

/// `(id, name)` of the containers of `service_id`, running or not.
async fn list(docker: &Docker, service_id: &str) -> anyhow::Result<Vec<(String, String)>> {
    let all = docker
        .list_containers(Some(ListContainersOptions {
            all: true,
            ..Default::default()
        }))
        .await?;
    Ok(all
        .into_iter()
        .filter(|c| belongs_to(c.labels.as_ref(), service_id))
        .filter_map(|c| {
            let id = c.id?;
            let name = c
                .names
                .and_then(|names| names.into_iter().next())
                .map(|name| name.trim_start_matches('/').to_string())
                .unwrap_or_else(|| id.clone());
            Some((id, name))
        })
        .collect())
}

/// Stop and remove every container of `service_id` on this server. Volumes
/// stay. An error means some are still there, and names them.
pub(crate) async fn remove_all(docker: &Docker, service_id: &str) -> anyhow::Result<()> {
    let mut left = list(docker, service_id).await?;
    for attempt in 0..ATTEMPTS {
        if left.is_empty() {
            return Ok(());
        }
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        for (id, name) in &left {
            // Let it finish its work first; one that will not stop is killed
            // by the forced removal.
            let _ = containers::stop_container(docker, id).await;
            match containers::remove_container(docker, id, true, false).await {
                Ok(()) => tracing::info!("Container {name} of service {service_id} removed"),
                Err(e) => tracing::warn!("Removing container {name} of {service_id}: {e}"),
            }
        }
        left = list(docker, service_id).await?;
    }
    if left.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = left.iter().map(|(_, name)| name.as_str()).collect();
    anyhow::bail!("{}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn replicas_and_the_temporary_container_belong_to_the_service() {
        let replica = labels(&[("pier.service.id", "svc"), ("pier.replica.idx", "2")]);
        let temporary = labels(&[(TEMPORARY_LABEL, "svc")]);
        assert!(belongs_to(Some(&replica), "svc"));
        assert!(belongs_to(Some(&temporary), "svc"));
    }

    #[test]
    fn containers_of_others_do_not_belong_to_the_service() {
        let other = labels(&[("pier.service.id", "svc-2")]);
        let same_value_elsewhere = labels(&[("com.example.id", "svc")]);
        assert!(!belongs_to(Some(&other), "svc"));
        assert!(!belongs_to(Some(&same_value_elsewhere), "svc"));
        assert!(!belongs_to(None, "svc"));
    }
}
