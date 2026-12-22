//! Wake a sleeping service on the request that needs it.
//!
//! While a service sleeps its route leads to Pier, and Traefik adds
//! [`HEADER`] with the service's id and a secret made for that sleep. A request
//! carrying the header is answered here and never reaches the panel. The secret
//! stays between Traefik's config and the database, so calling Pier directly
//! starts nothing.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

use super::sleep::{self, Asleep};
use super::{events::Note, guard, settings};
use crate::docker::containers;
use crate::i18n::te;
use crate::state::SharedState;

pub const HEADER: &str = "x-pier-wake";

/// Time a service gets to answer on its port.
const START_DEADLINE: Duration = Duration::from_secs(90);
/// After a failed start, visitors see the failure this long before the next try.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Requests still coming by the old route once the service is up.
const JUST_WOKEN: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug)]
enum Phase {
    Waking,
    Failed(Instant),
    Woken(Instant),
}

static PHASES: LazyLock<Mutex<HashMap<String, Phase>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn phases() -> MutexGuard<'static, HashMap<String, Phase>> {
    PHASES.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn pending(id: &str) -> bool {
    matches!(phases().get(id), Some(Phase::Waking))
}

pub(super) fn note_woken(id: &str) {
    phases().insert(id.to_string(), Phase::Woken(Instant::now()));
}

/// The service id and the secret of a header value.
pub fn parse(value: &str) -> Option<(&str, &str)> {
    let (id, token) = value.split_once('.')?;
    let id_ok = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let token_ok = token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit());
    (id_ok && token_ok).then_some((id, token))
}

#[derive(PartialEq, Eq, Debug)]
pub enum Verdict {
    Wake,
    /// It is up; Traefik has yet to take the restored route.
    JustWoken,
    Refuse,
}

pub(crate) fn judge(asleep: Option<&Asleep>, token: &str, just_woken: bool) -> Verdict {
    match asleep {
        Some(a) if bool::from(a.token.as_bytes().ct_eq(token.as_bytes())) => Verdict::Wake,
        None if just_woken => Verdict::JustWoken,
        _ => Verdict::Refuse,
    }
}

/// Answer requests for sleeping services; let every other one through.
pub async fn layer(State(state): State<SharedState>, req: Request, next: Next) -> Response {
    let Some(value) = req.headers().get(HEADER) else {
        return next.run(req).await;
    };
    let Some((id, token)) = value.to_str().ok().and_then(parse) else {
        return refused();
    };
    let asleep = state.db.lock().ok().and_then(|db| sleep::asleep(&db, id));
    let just_woken =
        matches!(phases().get(id), Some(Phase::Woken(at)) if at.elapsed() < JUST_WOKEN);
    match judge(asleep.as_ref(), token, just_woken) {
        Verdict::Refuse => refused(),
        Verdict::JustWoken => page(req.headers(), false),
        Verdict::Wake => {
            let failed =
                matches!(phases().get(id), Some(Phase::Failed(at)) if at.elapsed() < RETRY_AFTER);
            if !failed {
                begin(&state, id);
            }
            page(req.headers(), failed)
        }
    }
}

fn refused() -> Response {
    let headers = [(header::CACHE_CONTROL, "no-store")];
    (StatusCode::SERVICE_UNAVAILABLE, headers, "unavailable").into_response()
}

/// The page shown meanwhile. It names neither the service nor the panel, and
/// loads nothing from elsewhere.
fn page(request: &HeaderMap, failed: bool) -> Response {
    let wants_html = request
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    let retry = if failed { "60" } else { "3" };
    let mut response = if wants_html {
        let text = te(if failed {
            "wake_page.failed"
        } else {
            "wake_page.starting"
        });
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <meta http-equiv=\"refresh\" content=\"{retry}\"><title>{title}</title>\
             <style>body{{margin:0;min-height:100vh;display:flex;align-items:center;\
             justify-content:center;font:16px system-ui,sans-serif;background:#f9fafb;\
             color:#374151;text-align:center;padding:0 24px;box-sizing:border-box}}\
             @media(prefers-color-scheme:dark){{body{{background:#030712;color:#d1d5db}}}}\
             </style></head><body><p>{text}</p></body></html>",
            title = te("wake_page.title"),
        );
        axum::response::Html(html).into_response()
    } else {
        let error = if failed { "start_failed" } else { "starting" };
        axum::Json(serde_json::json!({ "error": error })).into_response()
    };
    // Not a 200: neither a cache nor a client may take this for the answer.
    *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    let headers = response.headers_mut();
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static(retry));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    response
}

/// Start waking a service, unless that is already under way.
pub(crate) fn begin(state: &SharedState, id: &str) {
    if matches!(
        phases().insert(id.to_string(), Phase::Waking),
        Some(Phase::Waking)
    ) {
        return;
    }
    let state = state.clone();
    let id = id.to_string();
    // Detached: the visitor may leave before the service is up. The inner task
    // keeps a panic from leaving the service `Waking` for good.
    tokio::spawn(async move {
        let work = tokio::spawn({
            let (state, id) = (state.clone(), id.clone());
            async move { wake(&state, &id).await }
        });
        let end = match work.await {
            Ok(end) => end,
            Err(e) => {
                tracing::error!("Waking {id}: {e}");
                Phase::Failed(Instant::now())
            }
        };
        phases().insert(id, end);
    });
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

    let started = Instant::now();
    let mut container = entry.container.clone();
    let mut result = containers::start_container(&state.docker, &container).await;
    if result.as_ref().is_err_and(is_not_found) {
        // Removed while it slept, by a prune for example.
        result = super::bring_up(state, id).await.map(|_| ());
        if let Some(name) = super::service(state, id).and_then(|s| s.container_id) {
            container = name;
        }
    }
    let who = Some((id, service.name.as_str()));
    if super::is_stopped(state, id) {
        return woken();
    }
    if let Err(e) = result {
        tracing::error!("{} could not be woken: {e}", service.name);
        // Said once for each sleep: the tries after it would bury the history.
        if !entry.alerted {
            let note = Note::new("wake_failed", &[("error", &e.to_string())]);
            super::record(state, "wake", who, false, note);
            report_failure(state, id, &service.name, entry).await;
        }
        return Phase::Failed(Instant::now());
    }

    let mut answers = false;
    while !answers && started.elapsed() < START_DEADLINE && !super::is_stopped(state, id) {
        answers = crate::deploy::compose_scale::container_listens(&container, entry.port).await;
        if !answers {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    if super::is_stopped(state, id) {
        return woken();
    }
    // Also when it does not answer: from here on it is an ordinary service with
    // a problem, and visitors get its own error.
    sleep::mark_awake(state, id);
    let secs = started.elapsed().as_secs();
    let note = if answers {
        Note::new("wake_done", &[("seconds", &secs.to_string())])
    } else {
        Note::new("wake_silent", &[("port", &entry.port.to_string())])
    };
    super::record(state, "wake", who, answers, note);
    woken()
}

fn is_not_found(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<bollard::errors::Error>(),
        Some(bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        })
    )
}

/// One alert for each sleep, however often visitors retry.
async fn report_failure(state: &SharedState, id: &str, name: &str, mut entry: Asleep) {
    entry.alerted = true;
    if let Ok(db) = state.db.lock() {
        let _ = settings::put_json(&db, &sleep::asleep_key(id), &entry);
    }
    let message = crate::alerts::text::say(state, "healing_wake_failed", &[("service", name)]);
    crate::alerts::hooks::fire_event(state, "container_status", Some(id), message).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn asleep() -> Asleep {
        Asleep {
            since: String::new(),
            container: "pier-web".into(),
            port: 3000,
            token: TOKEN.into(),
            alerted: false,
            tries: 0,
            next_try: 0,
        }
    }

    #[test]
    fn only_well_formed_headers_are_read() {
        let good = format!("a1-b2.{TOKEN}");
        assert_eq!(parse(&good), Some(("a1-b2", TOKEN)));
        for bad in [
            "",
            "a1",
            "a1.",
            "a1.short",
            &format!(".{TOKEN}"),
            &format!("../x.{TOKEN}"),
            &format!("a b.{TOKEN}"),
            &format!("a1.{TOKEN}0"),
            &format!("{}.{TOKEN}", "a".repeat(65)),
        ] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_right_secret_of_a_sleeping_service_wakes_it() {
        let a = asleep();
        assert_eq!(judge(Some(&a), TOKEN, false), Verdict::Wake);
        let wrong = TOKEN.replace('0', "1");
        assert_eq!(judge(Some(&a), &wrong, false), Verdict::Refuse);
        assert_eq!(judge(Some(&a), &wrong, true), Verdict::Refuse);
        assert_eq!(judge(None, TOKEN, false), Verdict::Refuse);
        assert_eq!(judge(None, TOKEN, true), Verdict::JustWoken);
    }

    #[tokio::test]
    async fn browsers_get_a_page_and_programs_get_json() {
        let mut browser = HeaderMap::new();
        browser.insert(header::ACCEPT, HeaderValue::from_static("text/html,*/*"));
        for (headers, failed, retry, kind) in [
            (&browser, false, "3", "text/html"),
            (&browser, true, "60", "text/html"),
            (&HeaderMap::new(), false, "3", "application/json"),
        ] {
            let r = page(headers, failed);
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[header::RETRY_AFTER], retry);
            assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
            let content = r.headers()[header::CONTENT_TYPE].to_str().unwrap();
            assert!(content.starts_with(kind), "{content}");
            let body = axum::body::to_bytes(r.into_body(), 10_000).await.unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(!body.to_lowercase().contains("pier"), "{body}");
            assert!(!body.contains("wake_page."), "untranslated: {body}");
        }
    }
}

/// The layer in front of a router, with a real state behind it.
#[cfg(test)]
pub(crate) mod layer_tests {
    use super::*;
    use crate::state::AppState;
    use axum::{body::Body, routing::get, Router};
    use std::sync::Arc;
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
        assert!(!pending(id), "a wrong secret starts nothing");

        let right = format!("{id}.{TOKEN}");
        let (status, body) = send(&app, "GET", "/", Some(right.as_bytes())).await;
        assert_eq!((status, body.as_str()), (503, r#"{"error":"starting"}"#));
    }
}
