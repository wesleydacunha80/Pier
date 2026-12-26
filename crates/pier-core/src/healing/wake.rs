//! Wake a sleeping service on the request that needs it.
//!
//! While a service sleeps its route leads to Pier, and Traefik adds
//! [`HEADER`] with the service's id and a secret made for that sleep. A request
//! carrying the header is answered here and never reaches the panel. The secret
//! stays between Traefik's config and the database, so calling Pier directly
//! starts nothing.
//!
//! A service with the fast wake on was frozen, not stopped, and runs again in
//! milliseconds. The request that wakes it is then held until the container
//! answers and passed on to it, so its visitor sees no waiting page, only a
//! slower answer. The requests that still come by the old route, until Traefik
//! takes the restored one, are passed on the same way.

//!
//! What is common to this and to the agents, which do the same for the services
//! of their servers, is in [`super::gate`].

use std::time::Instant;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;

use super::gate::{self, Phase, StartError, Texts};
use super::sleep::{self, Asleep};
use super::{events::Note, far, guard, settings, ServiceRow};
use crate::i18n::tr;
use crate::state::SharedState;

/// A sleep called off at the last moment: the container never stopped, so the
/// requests held meanwhile are passed on to it.
pub(super) async fn keep_route(state: &SharedState, id: &str, entry: &Asleep) {
    if !entry.forward {
        return;
    }
    if let Some(to) = gate::listening(&state.docker, &entry.container, entry.port).await {
        gate::remember_route(id, to, &entry.token);
    }
}

/// The waiting page in one language.
pub(super) fn texts(locale: &str) -> Texts {
    let text = |name: &str| tr(locale, &format!("wake_page.{name}"), &[]);
    Texts {
        title: text("title"),
        starting: text("starting"),
        failed: text("failed"),
    }
}

/// Answer requests for sleeping services; let every other one through.
pub async fn layer(State(state): State<SharedState>, req: Request, next: Next) -> Response {
    let Some(value) = req.headers().get(gate::HEADER) else {
        return next.run(req).await;
    };
    let parsed = value.to_str().ok().and_then(gate::parse);
    // Owned: the request is given away when it is passed on.
    let Some((id, token)) = parsed.map(|(id, token)| (id.to_string(), token.to_string())) else {
        return gate::refused();
    };
    let asleep = state.db.lock().ok().and_then(|db| sleep::asleep(&db, &id));
    let asleep = asleep.map(|entry| gate::Sleep {
        token: entry.token,
        forward: entry.forward,
    });
    let texts = texts(&crate::i18n::current_locale());
    gate::answer(&id, &token, asleep, &texts, req, || begin(&state, &id)).await
}

/// Start waking a service, unless that is already under way.
pub(crate) fn begin(state: &SharedState, id: &str) {
    let (state, service) = (state.clone(), id.to_string());
    gate::begin(id, async move { wake(&state, &service).await });
}

async fn wake(state: &SharedState, id: &str) -> Phase {
    let woken = || Phase::Woken(Instant::now());
    let _guard = guard::lock(id).await;
    let entry = state.db.lock().ok().and_then(|db| sleep::asleep(&db, id));
    let (Some(entry), Some(service)) = (entry, super::service(state, id)) else {
        return woken();
    };
    match service.status.as_str() {
        // After a failed deploy the container of before still serves.
        "running" | "failed" => {}
        // The deploy brings it up and settles the record.
        "deploying" => return woken(),
        _ => {
            sleep::mark_awake(state, id);
            return woken();
        }
    }

    if service.remote {
        return far::wake(state, &service, entry).await;
    }

    let started = Instant::now();
    let mut container = entry.container.clone();
    let result = match gate::start(&state.docker, &container, entry.paused).await {
        Ok(()) => Ok(()),
        Err(StartError::Failed(e)) => Err(e),
        Err(StartError::Gone) => {
            let up = super::bring_up(state, id).await;
            if let Some(name) = super::service(state, id).and_then(|s| s.container_id) {
                container = name;
            }
            up.map(|_| ()).map_err(|e| e.to_string())
        }
    };
    let who = Some((id, service.name.as_str()));
    if super::is_stopped(state, id) {
        return woken();
    }
    if let Err(e) = result {
        tracing::error!("{} could not be woken: {e}", service.name);
        tell_failure(state, &service, entry, &e).await;
        return Phase::Failed(Instant::now());
    }

    let mut at = None;
    while at.is_none() && started.elapsed() < gate::START_DEADLINE && !super::is_stopped(state, id)
    {
        at = gate::listening(&state.docker, &container, entry.port).await;
        if at.is_none() {
            tokio::time::sleep(gate::step(started.elapsed())).await;
        }
    }
    if super::is_stopped(state, id) {
        return woken();
    }
    let answers = at.is_some();
    // Before the requests held for it are let go.
    match at.filter(|_| entry.forward) {
        Some(to) => gate::remember_route(id, to, &entry.token),
        None => gate::forget_route(id),
    }
    // Also when it does not answer: from here on it is an ordinary service with
    // a problem, and visitors get its own error.
    sleep::mark_awake(state, id);
    let note = if answers {
        Note::new(
            "wake_done",
            &[("seconds", &gate::seconds(started.elapsed()))],
        )
    } else {
        Note::new("wake_silent", &[("port", &entry.port.to_string())])
    };
    super::record(state, "wake", who, answers, note);
    woken()
}

/// Tell that a service could not be woken: once for each sleep, however often
/// visitors retry. The tries after it would bury the history.
pub(super) async fn tell_failure(
    state: &SharedState,
    service: &ServiceRow,
    mut entry: Asleep,
    error: &str,
) {
    if entry.alerted {
        return;
    }
    let (id, name) = (service.id.as_str(), service.name.as_str());
    let note = Note::new("wake_failed", &[("error", error)]);
    super::record(state, "wake", Some((id, name)), false, note);
    entry.alerted = true;
    if let Ok(db) = state.db.lock() {
        let _ = settings::put_json(&db, &sleep::asleep_key(id), &entry);
    }
    let message = crate::alerts::text::say(state, "healing_wake_failed", &[("service", name)]);
    crate::alerts::hooks::fire_event(state, "container_status", Some(id), message).await;
}

/// The layer in front of a router, with a real state behind it.
#[cfg(test)]
pub(crate) mod layer_tests {
    use super::gate::HEADER;
    use super::*;
    use crate::state::AppState;
    use axum::{body::Body, routing::get, Router};
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    pub(crate) fn state(dir: &std::path::Path) -> SharedState {
        let mut config = crate::config::PierConfig::from_env();
        config.data_dir = dir.to_path_buf();
        // Nothing listens there: no Docker is reached from a test.
        let docker = bollard::Docker::connect_with_http(
            "http://127.0.0.1:1",
            1,
            crate::docker::version_check::PINNED_API_VERSION,
        )
        .unwrap();
        Arc::new(AppState {
            db: Mutex::new(crate::healing::tests::db()),
            event_bus: crate::docker::events::DockerEventBus::spawn(docker.clone()),
            docker,
            templates: crate::ui::templates::init_templates(),
            config,
            catalog: Vec::new(),
            started_at: Instant::now(),
            ssl_notify: Arc::new(tokio::sync::Notify::new()),
            setup_token: Arc::new(crate::auth::setup_token::SetupTokenStore::load(
                dir.join("none"),
                false,
            )),
            partial_tokens: Arc::new(crate::auth::partial_token::PartialTokenStore::new()),
            railpack_build_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
            railpack_parallel_at_boot: 1,
        })
    }

    async fn send(app: &Router, method: &str, path: &str, wake: Option<&[u8]>) -> (u16, String) {
        let mut req = axum::http::Request::builder().method(method).uri(path);
        if let Some(value) = wake {
            req = req.header(HEADER, value);
        }
        let r = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = r.status().as_u16();
        let body = axum::body::to_bytes(r.into_body(), 10_000).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn a_start_that_keeps_failing_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let id = "failing-test";
        {
            let db = state.db.lock().unwrap();
            crate::healing::tests::add_service(&db, id, "running");
            let row = Asleep {
                since: String::new(),
                container: "pier-failing-test".into(),
                port: 1,
                token: TOKEN.into(),
                alerted: false,
                tries: 0,
                next_try: 0,
                paused: false,
                forward: false,
            };
            settings::put_json(&db, &sleep::asleep_key(id), &row).unwrap();
        }
        for _ in 0..3 {
            assert!(matches!(wake(&state, id).await, Phase::Failed(_)));
        }
        let db = state.db.lock().unwrap();
        assert_eq!(crate::healing::events::list(&db).len(), 1);
    }

    #[tokio::test]
    async fn no_request_with_the_header_reaches_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let id = "layer-test";
        {
            let db = state.db.lock().unwrap();
            crate::healing::tests::add_service(&db, id, "running");
            let row = Asleep {
                since: String::new(),
                container: "pier-layer-test".into(),
                port: 1,
                token: TOKEN.into(),
                alerted: false,
                tries: 0,
                next_try: 0,
                paused: false,
                forward: false,
            };
            settings::put_json(&db, &sleep::asleep_key(id), &row).unwrap();
        }
        let app = Router::new()
            .route("/", get(|| async { "panel" }))
            .fallback(|| async { "panel" })
            .layer(axum::middleware::from_fn_with_state(state.clone(), layer))
            .with_state(state);

        for path in ["/", "/no/such/page"] {
            assert_eq!(
                send(&app, "GET", path, None).await,
                (200, "panel".to_string())
            );
        }
        let wrong = format!("{id}.{}", "f".repeat(64));
        for value in [&b""[..], b"x", b"\xff\xfe", wrong.as_bytes()] {
            for (method, path) in [("GET", "/"), ("POST", "/"), ("GET", "/no/such/page")] {
                let got = send(&app, method, path, Some(value)).await;
                assert_eq!(got, (503, "unavailable".to_string()), "{method} {path}");
            }
        }
        assert!(!gate::pending(id), "a wrong secret starts nothing");

        let right = format!("{id}.{TOKEN}");
        let (status, body) = send(&app, "GET", "/", Some(right.as_bytes())).await;
        assert_eq!((status, body.as_str()), (503, r#"{"error":"starting"}"#));
    }
}
