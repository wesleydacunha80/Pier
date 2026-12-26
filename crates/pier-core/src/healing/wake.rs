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

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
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
/// A request for a service with the fast wake waits this long for it; after
/// that its visitor gets the waiting page.
const HOLD: Duration = Duration::from_secs(25);
const HOLD_STEP: Duration = Duration::from_millis(10);
/// A container that was started is asked often at first: most answer at once.
const EAGER: Duration = Duration::from_secs(5);
const EAGER_STEP: Duration = Duration::from_millis(50);
const PATIENT_STEP: Duration = Duration::from_millis(500);
/// Headers that belong to one connection and are not passed on.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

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

/// Where the requests of a service woken a moment ago are passed on to.
struct Route {
    to: SocketAddr,
    /// The secret of the sleep it was woken from.
    token: String,
    since: Instant,
}

static ROUTES: LazyLock<Mutex<HashMap<String, Route>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn routes() -> MutexGuard<'static, HashMap<String, Route>> {
    ROUTES.lock().unwrap_or_else(|e| e.into_inner())
}

fn remember_route(id: &str, to: SocketAddr, token: &str) {
    let route = Route {
        to,
        token: token.to_string(),
        since: Instant::now(),
    };
    routes().insert(id.to_string(), route);
}

/// The container of a service woken a moment ago, for a request that carries
/// the secret of that sleep.
fn route(id: &str, token: &str) -> Option<SocketAddr> {
    let routes = routes();
    let route = routes.get(id)?;
    let known = bool::from(route.token.as_bytes().ct_eq(token.as_bytes()));
    (known && route.since.elapsed() < JUST_WOKEN).then_some(route.to)
}

/// Wait for a service that is waking. `None` when it takes too long, did not
/// start or cannot be reached from here.
async fn hold(id: &str, token: &str) -> Option<SocketAddr> {
    let deadline = Instant::now() + HOLD;
    loop {
        let phase = phases().get(id).copied();
        if !matches!(phase, Some(Phase::Waking)) {
            return route(id, token);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(HOLD_STEP).await;
    }
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // The visitor follows redirects, not Pier.
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap_or_default()
});

/// Pass a request on to the container at `to` and answer with what it says.
async fn forward(to: SocketAddr, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // A WebSocket cannot be handed over: its client connects again.
    if parts.headers.contains_key(header::UPGRADE) {
        return page(&parts.headers, false);
    }
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let mut headers = parts.headers.clone();
    headers.remove(HEADER);
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
    // Over HTTP/2 the cookies come one to a header; HTTP/1 wants them in one.
    if let Some(cookies) = joined_cookies(&parts.headers) {
        headers.insert(header::COOKIE, cookies);
    }
    // Over HTTP/2 the name asked for is in the address, not in a header.
    if !headers.contains_key(header::HOST) {
        let host = parts.uri.authority().map(|a| a.as_str());
        if let Some(host) = host.and_then(|h| HeaderValue::from_str(h).ok()) {
            headers.insert(header::HOST, host);
        }
    }
    let mut out = CLIENT
        .request(parts.method.clone(), format!("http://{to}{path}"))
        .headers(headers);
    if !body.is_end_stream() {
        out = out.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    let answer = match out.send().await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::warn!("Passing a request on to {to}: {e}");
            return page(&parts.headers, false);
        }
    };
    let status = answer.status();
    let mut headers = answer.headers().clone();
    for name in HOP_BY_HOP {
        headers.remove(name);
    }
    let mut response = Response::new(Body::from_stream(answer.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    response
}

/// Several `Cookie` headers as the single one they stand for; `None` when
/// there is at most one.
fn joined_cookies(headers: &HeaderMap) -> Option<HeaderValue> {
    let all: Vec<&[u8]> = headers
        .get_all(header::COOKIE)
        .iter()
        .map(|v| v.as_bytes())
        .collect();
    if all.len() < 2 {
        return None;
    }
    HeaderValue::from_bytes(&all.join(&b"; "[..])).ok()
}

/// A sleep called off at the last moment: the container never stopped, so the
/// requests held meanwhile are passed on to it.
pub(super) async fn keep_route(state: &SharedState, id: &str, entry: &Asleep) {
    if !entry.forward {
        return;
    }
    if let Some(to) = listening(state, &entry.container, entry.port).await {
        remember_route(id, to, &entry.token);
    }
}

/// The address at which `container` accepts a connection on `port`, reached
/// from the host.
async fn listening(state: &SharedState, container: &str, port: u16) -> Option<SocketAddr> {
    let info = containers::inspect_container(&state.docker, container)
        .await
        .ok()?;
    let networks = info.network_settings?.networks?;
    for ip in networks.into_values().filter_map(|n| n.ip_address) {
        let Ok(ip) = ip.parse::<IpAddr>() else {
            continue;
        };
        let to = SocketAddr::new(ip, port);
        let connect = tokio::net::TcpStream::connect(to);
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(1), connect).await {
            return Some(to);
        }
    }
    None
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
    let parsed = value.to_str().ok().and_then(parse);
    // Owned: the request is given away when it is passed on.
    let Some((id, token)) = parsed.map(|(id, token)| (id.to_string(), token.to_string())) else {
        return refused();
    };
    let (id, token) = (id.as_str(), token.as_str());
    let asleep = state.db.lock().ok().and_then(|db| sleep::asleep(&db, id));
    let just_woken =
        matches!(phases().get(id), Some(Phase::Woken(at)) if at.elapsed() < JUST_WOKEN);
    match judge(asleep.as_ref(), token, just_woken) {
        Verdict::Refuse => refused(),
        Verdict::JustWoken => match route(id, token) {
            Some(to) => forward(to, req).await,
            None => page(req.headers(), false),
        },
        Verdict::Wake => {
            let failed =
                matches!(phases().get(id), Some(Phase::Failed(at)) if at.elapsed() < RETRY_AFTER);
            if !failed {
                begin(&state, id);
            }
            if !failed && asleep.is_some_and(|a| a.forward) {
                if let Some(to) = hold(id, token).await {
                    return forward(to, req).await;
                }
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
    let mut result = if entry.paused {
        containers::unpause_container(&state.docker, &container).await
    } else {
        containers::start_container(&state.docker, &container).await
    };
    if entry.paused && result.as_ref().is_err_and(|e| !is_not_found(e)) {
        // No longer frozen: the server was restarted, or it was stopped by hand.
        result = containers::start_container(&state.docker, &container).await;
    }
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

    let mut at = None;
    while at.is_none() && started.elapsed() < START_DEADLINE && !super::is_stopped(state, id) {
        at = listening(state, &container, entry.port).await;
        if at.is_none() {
            tokio::time::sleep(step(started.elapsed())).await;
        }
    }
    if super::is_stopped(state, id) {
        return woken();
    }
    let answers = at.is_some();
    // Before the requests held for it are let go.
    match at.filter(|_| entry.forward) {
        Some(to) => remember_route(id, to, &entry.token),
        None => {
            routes().remove(id);
        }
    }
    // Also when it does not answer: from here on it is an ordinary service with
    // a problem, and visitors get its own error.
    sleep::mark_awake(state, id);
    let note = if answers {
        Note::new("wake_done", &[("seconds", &seconds(started.elapsed()))])
    } else {
        Note::new("wake_silent", &[("port", &entry.port.to_string())])
    };
    super::record(state, "wake", who, answers, note);
    woken()
}

/// Wait between two tries to reach a container that is starting.
fn step(waited: Duration) -> Duration {
    if waited < EAGER {
        EAGER_STEP
    } else {
        PATIENT_STEP
    }
}

/// A start time as the history shows it: tenths below ten seconds.
fn seconds(took: Duration) -> String {
    if took < Duration::from_secs(10) {
        format!("{:.1}", took.as_secs_f32())
    } else {
        took.as_secs().to_string()
    }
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
pub(crate) mod tests {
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
            paused: false,
            forward: false,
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

    #[test]
    fn a_woken_service_is_reached_only_with_the_secret_of_its_sleep() {
        let to: SocketAddr = "172.18.0.5:3000".parse().unwrap();
        remember_route("route-test", to, TOKEN);
        assert_eq!(route("route-test", TOKEN), Some(to));
        assert_eq!(route("route-test", &TOKEN.replace('0', "1")), None);
        assert_eq!(route("another", TOKEN), None);
        routes().remove("route-test");
        assert_eq!(route("route-test", TOKEN), None);
    }

    #[tokio::test]
    async fn a_request_is_held_only_while_the_service_wakes() {
        let to: SocketAddr = "172.18.0.5:3000".parse().unwrap();
        // Nothing is waking: there is nothing to wait for.
        assert_eq!(hold("hold-test", TOKEN).await, None);
        phases().insert("hold-test".into(), Phase::Waking);
        tokio::spawn(async move {
            tokio::time::sleep(HOLD_STEP * 5).await;
            remember_route("hold-test", to, TOKEN);
            note_woken("hold-test");
        });
        assert_eq!(hold("hold-test", TOKEN).await, Some(to));
    }

    #[test]
    fn a_starting_container_is_asked_often_at_first() {
        assert_eq!(step(Duration::ZERO), EAGER_STEP);
        assert_eq!(step(EAGER), PATIENT_STEP);
        assert_eq!(seconds(Duration::from_millis(140)), "0.1");
        assert_eq!(seconds(Duration::from_secs(42)), "42");
    }

    #[tokio::test]
    async fn a_request_is_passed_on_as_it_came() {
        let app = axum::Router::new().fallback(|req: Request| async move {
            let (parts, body) = req.into_parts();
            let body = axum::body::to_bytes(body, 10_000).await.unwrap();
            let text = format!(
                "{} {} {} {} {}",
                parts.method,
                parts.uri,
                parts.headers[header::HOST].to_str().unwrap(),
                parts.headers.contains_key(HEADER),
                String::from_utf8_lossy(&body),
            );
            (StatusCode::CREATED, [("x-app", "1")], text)
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let to = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let request = |method: &str, body: &'static str| {
            axum::http::Request::builder()
                .method(method)
                .uri("/a/b?c=1")
                .header(header::HOST, "shop.example")
                .header(HEADER, "secret")
                .body(Body::from(body))
                .unwrap()
        };
        for (method, sent) in [("POST", "hello"), ("GET", "")] {
            let r = forward(to, request(method, sent)).await;
            assert_eq!(r.status(), StatusCode::CREATED);
            assert_eq!(r.headers()["x-app"], "1");
            let body = axum::body::to_bytes(r.into_body(), 10_000).await.unwrap();
            let expected = format!("{method} /a/b?c=1 shop.example false {sent}");
            assert_eq!(String::from_utf8_lossy(&body), expected);
        }
    }

    #[test]
    fn cookies_split_by_http2_are_joined_again() {
        let mut headers = HeaderMap::new();
        assert_eq!(joined_cookies(&headers), None);
        headers.append(header::COOKIE, HeaderValue::from_static("session=1"));
        assert_eq!(joined_cookies(&headers), None, "nothing to join");
        headers.append(header::COOKIE, HeaderValue::from_static("csrf=2"));
        assert_eq!(joined_cookies(&headers).unwrap(), "session=1; csrf=2");
    }

    #[tokio::test]
    async fn what_cannot_be_passed_on_gets_the_waiting_page() {
        // Nothing listens there.
        let to: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let request = |upgrade: bool| {
            let mut req = axum::http::Request::builder().uri("/");
            if upgrade {
                req = req.header(header::UPGRADE, "websocket");
            }
            req.body(Body::empty()).unwrap()
        };
        for upgrade in [true, false] {
            let r = forward(to, request(upgrade)).await;
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[header::RETRY_AFTER], "3");
        }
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
        assert!(!pending(id), "a wrong secret starts nothing");

        let right = format!("{id}.{TOKEN}");
        let (status, body) = send(&app, "GET", "/", Some(right.as_bytes())).await;
        assert_eq!((status, body.as_str()), (503, r#"{"error":"starting"}"#));
    }
}
