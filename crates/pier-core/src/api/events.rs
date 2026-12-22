//! WebSocket endpoints that push changes to the UI, so pages need not poll.
//!
//! Docker container events: a single process-wide
//! [`DockerEventBus`](crate::docker::events::DockerEventBus) supplies the
//! stream; each WebSocket subscription gets its own lagging buffer and is
//! closed on client disconnect.
//!
//! Deploys: every page shows a badge while a service is being deployed. It
//! used to ask for the whole list of services every few seconds from every
//! open tab. [`deploys_ws`] tells the page when the set of deploying services
//! has changed, and the page asks once, then.

use std::convert::Infallible;
use std::sync::LazyLock;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Query, State, WebSocketUpgrade};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;

use crate::docker::events::DockerEventMsg;
use crate::state::SharedState;

#[derive(Deserialize)]
pub struct EventsParams {
    /// Filter to a single container by id prefix or full name.
    pub container: Option<String>,
}

/// GET /api/v1/events/ws
pub async fn events_ws(
    State(state): State<SharedState>,
    Query(params): Query<EventsParams>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let rx = state.event_bus.subscribe();
    ws.on_upgrade(move |socket| handle(socket, rx, params.container))
}

async fn handle(
    mut socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<DockerEventMsg>,
    filter: Option<String>,
) {
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(event) => {
                        if !matches_filter(&event, filter.as_deref()) {
                            continue;
                        }
                        let payload = match serde_json::to_string(&event) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::warn!("events ws: serialize failed: {e}");
                                continue;
                            }
                        };
                        if socket.send(Message::Text(payload.into())).await.is_err() {
                            return; // client disconnected
                        }
                    }
                    Err(RecvError::Lagged(n)) => {
                        // Subscriber fell behind; emit a marker frame so the UI
                        // can trigger a full refresh if it cares about gaps.
                        let marker = serde_json::json!({
                            "lagged": n,
                        });
                        if socket.send(Message::Text(marker.to_string().into())).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Closed) => return,
                }
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(vec![].into())).await.is_err() {
                    return;
                }
            }
            frame = socket.recv() => {
                match frame {
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(_)) => return,
                    _ => continue, // ignore pings/pongs/text from client
                }
            }
        }
    }
}

/// The ids of the services being deployed, as last seen by the watcher. Only
/// its changes matter: subscribers are told that it changed, never what it
/// holds, because which services a user may see is decided by the API.
static DEPLOYING: LazyLock<watch::Sender<String>> =
    LazyLock::new(|| watch::channel(String::new()).0);

/// Set once Pier has been asked to stop; see [`close_streams`].
static CLOSING: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

/// End every open event stream. Called when the process is asked to stop: a
/// graceful shutdown waits for responses in flight, and an event stream is a
/// response that would otherwise never finish.
pub fn close_streams() {
    CLOSING.send_modify(|closing| *closing = true);
}

/// How often the watcher looks while somebody is listening.
const DEPLOY_WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// Start the task behind [`deploys_ws`]. Call exactly once at startup.
///
/// One small query every [`DEPLOY_WATCH_INTERVAL`] for all open tabs together,
/// and none at all while no tab is open.
pub fn spawn_deploy_watch(state: SharedState) {
    crate::supervise::spawn("deploy_watch", move || {
        let state = state.clone();
        async move {
            loop {
                if DEPLOYING.receiver_count() > 0 {
                    let now = deploying_ids(&state);
                    DEPLOYING.send_if_modified(|seen| {
                        let changed = *seen != now;
                        if changed {
                            seen.clone_from(&now);
                        }
                        changed
                    });
                }
                tokio::time::sleep(DEPLOY_WATCH_INTERVAL).await;
            }
        }
    });
}

fn deploying_ids(state: &SharedState) -> String {
    let Ok(db) = state.db.lock() else {
        return String::new();
    };
    db.query_row(
        "SELECT COALESCE(group_concat(id), '')
         FROM (SELECT id FROM services WHERE status = 'deploying' ORDER BY id)",
        [],
        |row| row.get::<_, String>(0),
    )
    .unwrap_or_default()
}

/// GET /api/v1/events/deploys
///
/// Sends a frame each time a deploy starts or ends. The frame carries nothing:
/// the page then reads `/api/v1/resources`, which answers for its own user.
pub async fn deploys_ws(ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(handle_deploys)
}

/// GET /api/v1/events/deploys/sse
///
/// The same signal as [`deploys_ws`] over server-sent events, for a page
/// behind a proxy that does not let WebSocket through. Second choice only:
/// over HTTP/1.1 a browser keeps at most six connections to a host and each
/// event stream holds one, so a few open tabs would starve the panel.
pub async fn deploys_sse() -> impl IntoResponse {
    let state = (DEPLOYING.subscribe(), CLOSING.subscribe());
    let changes = futures_util::stream::unfold(state, |(mut rx, mut closing)| async move {
        tokio::select! {
            changed = rx.changed() => changed.ok()?,
            _ = closing.changed() => return None,
        }
        let event = Event::default().data("changed");
        Some((Ok::<_, Infallible>(event), (rx, closing)))
    });
    Sse::new(changes).keep_alive(KeepAlive::default())
}

async fn handle_deploys(mut socket: WebSocket) {
    let mut rx = DEPLOYING.subscribe();
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
                if socket.send(Message::Text(String::from("changed").into())).await.is_err() {
                    return; // client disconnected
                }
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(vec![].into())).await.is_err() {
                    return;
                }
            }
            frame = socket.recv() => {
                match frame {
                    Some(Ok(Message::Close(_))) | None => return,
                    Some(Err(_)) => return,
                    _ => continue,
                }
            }
        }
    }
}

fn matches_filter(event: &DockerEventMsg, filter: Option<&str>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if event.container_id.starts_with(filter) {
        return true;
    }
    if let Some(name) = &event.container_name {
        if name == filter {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, name: &str) -> DockerEventMsg {
        DockerEventMsg {
            container_id: id.to_string(),
            container_name: Some(name.to_string()),
            image: None,
            action: "start".to_string(),
            exit_code: None,
            time: None,
        }
    }

    #[test]
    fn no_filter_matches_everything() {
        assert!(matches_filter(&sample("abc123", "web"), None));
    }

    #[test]
    fn id_prefix_matches() {
        assert!(matches_filter(&sample("abc123def", "web"), Some("abc123")));
        assert!(!matches_filter(&sample("abc123def", "web"), Some("xyz")));
    }

    #[test]
    fn exact_name_matches() {
        assert!(matches_filter(&sample("abc", "pier-api"), Some("pier-api")));
        assert!(!matches_filter(
            &sample("abc", "pier-api"),
            Some("pier-worker")
        ));
    }
}
