//! What answers for a sleeping service: the waiting page, the requests held
//! until the service is up, and the way there.
//!
//! Compiled into both binaries. Pier answers for the services of its own
//! server; each agent answers for those of its server, so waking one does not
//! depend on Pier.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bollard::Docker;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

/// Added by Traefik on the route of a sleeping service: its id and a secret.
pub const HEADER: &str = "x-pier-wake";
/// Stands for the agent, as its own Traefik reaches it, in the route Pier sends
/// for a service that sleeps there.
pub const AGENT: &str = "https://pier-agent.invalid";

/// Bytes sent between two readings that do not count as use.
pub const NOISE: u64 = 100;
/// Time for Traefik to take the new route before the container stops.
pub const ROUTE_SETTLES: Duration = Duration::from_secs(4);
/// Time a service gets to answer on its port.
pub const START_DEADLINE: Duration = Duration::from_secs(90);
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

/// Where the waking of a service stands.
#[derive(Clone, Copy, Debug)]
pub enum Phase {
    Waking,
    Failed(Instant),
    Woken(Instant),
}

static PHASES: LazyLock<Mutex<HashMap<String, Phase>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn phases() -> MutexGuard<'static, HashMap<String, Phase>> {
    PHASES.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn pending(id: &str) -> bool {
    matches!(phases().get(id), Some(Phase::Waking))
}

pub fn note_woken(id: &str) {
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

pub fn remember_route(id: &str, to: SocketAddr, token: &str) {
    let route = Route {
        to,
        token: token.to_string(),
        since: Instant::now(),
    };
    routes().insert(id.to_string(), route);
}

pub fn forget_route(id: &str) {
    routes().remove(id);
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
async fn forward(to: SocketAddr, req: Request, texts: &Texts) -> Response {
    let (parts, body) = req.into_parts();
    // A WebSocket cannot be handed over: its client connects again.
    if parts.headers.contains_key(header::UPGRADE) {
        return page(&parts.headers, false, texts);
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
            return page(&parts.headers, false, texts);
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

/// The address at which `container` accepts a connection on `port`, reached
/// from the host.
pub async fn listening(docker: &Docker, container: &str, port: u16) -> Option<SocketAddr> {
    let info = docker.inspect_container(container, None).await.ok()?;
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

/// Whether the container can be reached other than through Traefik: by a port
/// open to other machines, or by sharing a network that is not its own. Such a
/// connection could not wake the service, and in the second case its traffic
/// is not measured either. `known` are host ports to look past.
pub fn reachable_directly(
    info: bollard::models::ContainerInspectResponse,
    known: &[String],
) -> bool {
    let host = info.host_config.unwrap_or_default();
    let shared = host
        .network_mode
        .is_some_and(|m| m == "host" || m.starts_with("container:"));
    let bindings = host.port_bindings.unwrap_or_default();
    shared
        || bindings.into_values().flatten().flatten().any(|b| {
            let here = matches!(b.host_ip.as_deref(), Some("127.0.0.1" | "::1"));
            !here && !b.host_port.is_some_and(|port| known.contains(&port))
        })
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
enum Verdict {
    Wake,
    /// It is up; Traefik has yet to take the restored route.
    JustWoken,
    Refuse,
}

/// `asleep` is the secret of the sleep the service is in.
fn judge(asleep: Option<&str>, token: &str, just_woken: bool) -> Verdict {
    match asleep {
        Some(a) if bool::from(a.as_bytes().ct_eq(token.as_bytes())) => Verdict::Wake,
        None if just_woken => Verdict::JustWoken,
        _ => Verdict::Refuse,
    }
}

/// The sleep of a service, as far as its visitors are concerned.
pub struct Sleep {
    pub token: String,
    /// The request that wakes it can be passed on to the container.
    pub forward: bool,
}

/// Answer a request that carries [`HEADER`]. `begin` starts waking the service
/// unless that is under way.
pub async fn answer(
    id: &str,
    token: &str,
    asleep: Option<Sleep>,
    texts: &Texts,
    req: Request,
    begin: impl FnOnce(),
) -> Response {
    let just_woken =
        matches!(phases().get(id), Some(Phase::Woken(at)) if at.elapsed() < JUST_WOKEN);
    match judge(asleep.as_ref().map(|a| a.token.as_str()), token, just_woken) {
        Verdict::Refuse => refused(),
        Verdict::JustWoken => match route(id, token) {
            Some(to) => forward(to, req, texts).await,
            None => page(req.headers(), false, texts),
        },
        Verdict::Wake => {
            let failed =
                matches!(phases().get(id), Some(Phase::Failed(at)) if at.elapsed() < RETRY_AFTER);
            if !failed {
                begin();
            }
            if !failed && asleep.is_some_and(|a| a.forward) {
                if let Some(to) = hold(id, token).await {
                    return forward(to, req, texts).await;
                }
            }
            page(req.headers(), failed, texts)
        }
    }
}

pub fn refused() -> Response {
    let headers = [(header::CACHE_CONTROL, "no-store")];
    (StatusCode::SERVICE_UNAVAILABLE, headers, "unavailable").into_response()
}

/// What the page shown meanwhile says, in one language.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Texts {
    pub title: String,
    pub starting: String,
    pub failed: String,
}

/// The page shown meanwhile. It names neither the service nor the panel, and
/// loads nothing from elsewhere.
fn page(request: &HeaderMap, failed: bool, texts: &Texts) -> Response {
    let wants_html = request
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    let retry = if failed { "60" } else { "3" };
    let mut response = if wants_html {
        let text = if failed {
            &texts.failed
        } else {
            &texts.starting
        };
        let html = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <meta http-equiv=\"refresh\" content=\"{retry}\"><title>{title}</title>\
             <style>body{{margin:0;min-height:100vh;display:flex;align-items:center;\
             justify-content:center;font:16px system-ui,sans-serif;background:#f9fafb;\
             color:#374151;text-align:center;padding:0 24px;box-sizing:border-box}}\
             @media(prefers-color-scheme:dark){{body{{background:#030712;color:#d1d5db}}}}\
             </style></head><body><p>{text}</p></body></html>",
            title = texts.title,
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

/// Wake the service `id` with `work`, unless that is already under way.
///
/// Detached: the visitor may leave before the service is up. The inner task
/// keeps a panic from leaving the service `Waking` for good.
pub fn begin(id: &str, work: impl Future<Output = Phase> + Send + 'static) {
    if matches!(
        phases().insert(id.to_string(), Phase::Waking),
        Some(Phase::Waking)
    ) {
        return;
    }
    let id = id.to_string();
    tokio::spawn(async move {
        let end = match tokio::spawn(work).await {
            Ok(end) => end,
            Err(e) => {
                tracing::error!("Waking {id}: {e}");
                Phase::Failed(Instant::now())
            }
        };
        phases().insert(id, end);
    });
}

/// Wait between two tries to reach a container that is starting.
pub fn step(waited: Duration) -> Duration {
    if waited < EAGER {
        EAGER_STEP
    } else {
        PATIENT_STEP
    }
}

/// A start time as the history shows it: tenths below ten seconds.
pub fn seconds(took: Duration) -> String {
    if took < Duration::from_secs(10) {
        format!("{:.1}", took.as_secs_f32())
    } else {
        took.as_secs().to_string()
    }
}

/// Start a sleeping container again, frozen or stopped. The error says whether
/// it is gone.
pub async fn start(docker: &Docker, container: &str, paused: bool) -> Result<(), StartError> {
    if paused {
        match docker.unpause_container(container).await {
            Ok(()) => return Ok(()),
            Err(e) if is_not_found(&e) => return Err(StartError::Gone),
            // No longer frozen: the server was restarted, or it was stopped by
            // hand.
            Err(_) => {}
        }
    }
    match docker.start_container(container, None).await {
        Ok(()) => Ok(()),
        Err(e) if is_not_found(&e) => Err(StartError::Gone),
        Err(e) => Err(StartError::Failed(e.to_string())),
    }
}

#[derive(Debug)]
pub enum StartError {
    /// The container was removed while it slept, by a prune for example.
    Gone,
    Failed(String),
}

pub fn is_not_found(e: &bollard::errors::Error) -> bool {
    matches!(
        e,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn texts() -> Texts {
        Texts {
            title: "Starting".into(),
            starting: "It starts".into(),
            failed: "It failed".into(),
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
        let a = Some(TOKEN);
        assert_eq!(judge(a, TOKEN, false), Verdict::Wake);
        let wrong = TOKEN.replace('0', "1");
        assert_eq!(judge(a, &wrong, false), Verdict::Refuse);
        assert_eq!(judge(a, &wrong, true), Verdict::Refuse);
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
            let r = forward(to, request(method, sent), &texts()).await;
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
            let r = forward(to, request(upgrade), &texts()).await;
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
            let r = page(headers, failed, &texts());
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[header::RETRY_AFTER], retry);
            assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
            let content = r.headers()[header::CONTENT_TYPE].to_str().unwrap();
            assert!(content.starts_with(kind), "{content}");
            let body = axum::body::to_bytes(r.into_body(), 10_000).await.unwrap();
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(!body.to_lowercase().contains("pier"), "{body}");
        }
    }
}
