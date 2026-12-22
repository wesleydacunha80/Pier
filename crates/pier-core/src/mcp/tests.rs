//! The whole path over HTTP: registration, consent, tokens, and what each role
//! can then do through `/mcp`.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, HeaderMap, Request};
use axum::Router;
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::state::{AppState, SharedState};

const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

struct Pier {
    app: Router,
    state: SharedState,
    _dir: tempfile::TempDir,
}

struct Answer {
    status: u16,
    headers: HeaderMap,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("not JSON: {}", self.text))
    }

    fn location(&self) -> url::Url {
        let to = self.headers[header::LOCATION].to_str().unwrap();
        let base = url::Url::parse("https://pier.example.com").unwrap();
        base.join(to).unwrap()
    }
}

fn param(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// A panel with an admin, an editor of `alpha` who only views `beta`, a viewer
/// of `alpha`, and someone in no project.
fn pier() -> Pier {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::config::PierConfig::from_env();
    config.data_dir = dir.path().to_path_buf();
    // Nothing listens there: no Docker is reached from a test.
    let docker = bollard::Docker::connect_with_http(
        "http://127.0.0.1:1",
        1,
        crate::docker::version_check::PINNED_API_VERSION,
    )
    .unwrap();
    let db = crate::healing::tests::db();
    db.execute_batch(
        "INSERT INTO users (id, username, email, password, role, global_role) VALUES
            ('ana', 'ana', 'ana@x', '', 'admin', 'admin'),
            ('edu', 'edu', 'edu@x', '', 'user', 'user'),
            ('vera', 'vera', 'vera@x', '', 'user', 'user'),
            ('nico', 'nico', 'nico@x', '', 'user', 'user');
         INSERT INTO sessions (id, user_id, expires_at) VALUES
            ('s-ana', 'ana', datetime('now', '+1 day')),
            ('s-edu', 'edu', datetime('now', '+1 day')),
            ('s-vera', 'vera', datetime('now', '+1 day')),
            ('s-nico', 'nico', datetime('now', '+1 day'));
         INSERT INTO projects (id, name) VALUES ('p-alpha', 'alpha'), ('p-beta', 'beta');
         INSERT INTO project_members (id, project_id, user_id, project_role) VALUES
            ('m1', 'p-alpha', 'edu', 'editor'),
            ('m2', 'p-beta', 'edu', 'viewer'),
            ('m3', 'p-alpha', 'vera', 'viewer');
         INSERT INTO services (id, name, status, project_id) VALUES
            ('svc-a', 'app-a', 'running', 'p-alpha'),
            ('svc-b', 'app-b', 'running', 'p-beta');
         INSERT OR REPLACE INTO settings (key, value) VALUES
            ('proxy.platform_domain', 'pier.example.com'),
            ('mcp.enabled', 'true');",
    )
    .unwrap();
    let state: SharedState = Arc::new(AppState {
        db: Mutex::new(db),
        event_bus: crate::docker::events::DockerEventBus::spawn(docker.clone()),
        docker,
        templates: crate::ui::templates::init_templates(),
        config,
        catalog: Vec::new(),
        started_at: Instant::now(),
        ssl_notify: Arc::new(tokio::sync::Notify::new()),
        setup_token: Arc::new(crate::auth::setup_token::SetupTokenStore::load(
            dir.path().join("none"),
            false,
        )),
        partial_tokens: Arc::new(crate::auth::partial_token::PartialTokenStore::new()),
        railpack_build_semaphore: Arc::new(tokio::sync::Semaphore::new(1)),
        railpack_parallel_at_boot: 1,
    });
    let app = crate::ui::ui_router(state.clone())
        .merge(crate::api::api_router(state.clone()))
        .merge(super::router(state.clone()))
        .with_state(state.clone());
    Pier {
        app,
        state,
        _dir: dir,
    }
}

impl Pier {
    async fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: String,
    ) -> Answer {
        let mut req = Request::builder().method(method).uri(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::from(body)).unwrap();
        let addr: SocketAddr = "203.0.113.7:4000".parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
        let res = self.app.clone().oneshot(req).await.unwrap();
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let bytes = axum::body::to_bytes(res.into_body(), 10_000_000)
            .await
            .unwrap();
        Answer {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    /// As a browser signed in to the panel; an empty user is signed out.
    async fn browser(&self, user: &str, method: &str, path: &str, body: Value) -> Answer {
        let cookie = format!("{}=s-{user}", self.state.config.session_cookie);
        let mut headers = vec![("content-type", "application/json")];
        if !user.is_empty() {
            headers.push(("cookie", &cookie));
        }
        self.send(method, path, &headers, body.to_string()).await
    }

    async fn register(&self) -> String {
        let body = json!({ "client_name": "Claude", "redirect_uris": [CALLBACK] });
        let r = self.browser("", "POST", "/oauth/register", body).await;
        assert_eq!(r.status, 201, "{}", r.text);
        r.json()["client_id"].as_str().unwrap().to_string()
    }

    async fn authorize(&self, client: &str, redirect: &str, extra: &str) -> Answer {
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(VERIFIER.as_bytes()));
        let path = format!(
            "/oauth/authorize?response_type=code&client_id={client}&redirect_uri={}\
             &state=a%26b&code_challenge={challenge}&code_challenge_method=S256{extra}",
            urlencoding::encode(redirect)
        );
        self.send("GET", &path, &[], String::new()).await
    }

    /// Up to the approved code.
    async fn code(&self, client: &str, user: &str, read_only: bool) -> String {
        let r = self.authorize(client, CALLBACK, "").await;
        assert_eq!(r.status, 303, "{}", r.text);
        let page = r.location().path().to_string();
        let id = page.strip_prefix("/oauth/consent/").unwrap();
        let r = self
            .browser(
                user,
                "POST",
                &format!("/api/v1/account/mcp/requests/{id}"),
                json!({ "approve": true, "read_only": read_only }),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.text);
        let to = url::Url::parse(r.json()["redirect"].as_str().unwrap()).unwrap();
        assert!(to.as_str().starts_with(CALLBACK));
        assert_eq!(param(&to, "state").as_deref(), Some("a&b"));
        assert_eq!(
            param(&to, "iss").as_deref(),
            Some("https://pier.example.com")
        );
        param(&to, "code").unwrap()
    }

    async fn token(&self, fields: &[(&str, &str)]) -> Answer {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        let form = [("content-type", "application/x-www-form-urlencoded")];
        self.send("POST", "/oauth/token", &form, body).await
    }

    async fn exchange(&self, client: &str, code: &str, verifier: &str) -> Answer {
        self.token(&[
            ("grant_type", "authorization_code"),
            ("client_id", client),
            ("code", code),
            ("redirect_uri", CALLBACK),
            ("code_verifier", verifier),
            ("resource", "https://pier.example.com/mcp"),
        ])
        .await
    }

    async fn refresh(&self, client: &str, token: &str) -> Answer {
        self.token(&[
            ("grant_type", "refresh_token"),
            ("client_id", client),
            ("refresh_token", token),
        ])
        .await
    }

    /// Connect as `user` and return the access token.
    async fn connect(&self, user: &str, read_only: bool) -> String {
        let client = self.register().await;
        let code = self.code(&client, user, read_only).await;
        let r = self.exchange(&client, &code, VERIFIER).await;
        assert_eq!(r.status, 200, "{}", r.text);
        r.json()["access_token"].as_str().unwrap().to_string()
    }

    async fn mcp(&self, token: &str, body: Value) -> Answer {
        let auth = format!("Bearer {token}");
        let headers = [
            ("authorization", auth.as_str()),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
        ];
        self.send("POST", "/mcp", &headers, body.to_string()).await
    }

    async fn tools(&self, token: &str) -> Vec<String> {
        let r = self
            .mcp(
                token,
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            )
            .await;
        r.json()["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// Call a tool: whether it worked, and its text.
    async fn call(&self, token: &str, name: &str, args: Value) -> (bool, String) {
        let r = self
            .mcp(
                token,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": name, "arguments": args },
                }),
            )
            .await;
        let result = &r.json()["result"];
        (
            result["isError"] == false,
            result["content"][0]["text"].as_str().unwrap().to_string(),
        )
    }

    fn sql(&self, sql: &str) {
        self.state.db.lock().unwrap().execute_batch(sql).unwrap();
    }

    fn count(&self, sql: &str) -> i64 {
        let db = self.state.db.lock().unwrap();
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

#[tokio::test]
async fn a_client_finds_the_sign_in_and_speaks_mcp() {
    let p = pier();
    let r = p.mcp("", json!({})).await;
    assert_eq!(r.status, 401);
    let challenge = r.headers[header::WWW_AUTHENTICATE].to_str().unwrap();
    assert!(challenge.contains(
        "resource_metadata=\"https://pier.example.com/.well-known/oauth-protected-resource/mcp\""
    ));
    // The Host header must not choose the issuer.
    let host = [("host", "evil.example")];
    let r = p
        .send(
            "GET",
            "/.well-known/oauth-protected-resource/mcp",
            &host,
            String::new(),
        )
        .await;
    assert_eq!(r.json()["resource"], "https://pier.example.com/mcp");
    let r = p
        .send(
            "GET",
            "/.well-known/oauth-authorization-server",
            &host,
            String::new(),
        )
        .await;
    assert_eq!(r.json()["issuer"], "https://pier.example.com");

    let token = p.connect("ana", false).await;
    let hello = |version: &str| {
        json!({
            "jsonrpc": "2.0", "id": "x", "method": "initialize",
            "params": { "protocolVersion": version },
        })
    };
    let r = p.mcp(&token, hello("2025-06-18")).await.json();
    assert_eq!(r["id"], "x");
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    let r = p.mcp(&token, hello("1999-01-01")).await.json();
    assert_eq!(r["result"]["protocolVersion"], "2025-11-25");

    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let r = p.mcp(&token, note).await;
    assert_eq!((r.status, r.text.as_str()), (202, ""));
    let odd = json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" });
    assert_eq!(p.mcp(&token, odd).await.json()["error"]["code"], -32601);
    assert_eq!(p.mcp(&token, json!([])).await.status, 400);

    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let r = p.send("GET", "/mcp", &headers, String::new()).await;
    assert_eq!(r.status, 405);
}

#[tokio::test]
async fn each_role_is_offered_its_own_tools() {
    let p = pier();
    let has = |tools: &[String], name: &str| tools.iter().any(|t| t == name);

    let admin = p.tools(&p.connect("ana", false).await).await;
    assert!(has(&admin, "pier_create_project") && has(&admin, "pier_container_logs"));

    let editor = p.tools(&p.connect("edu", false).await).await;
    assert!(has(&editor, "pier_deploy") && has(&editor, "pier_db_run_sql"));
    assert!(!has(&editor, "pier_create_project") && !has(&editor, "pier_container_logs"));

    for user in ["vera", "nico"] {
        let viewer = p.tools(&p.connect(user, false).await).await;
        assert!(has(&viewer, "pier_list_services"));
        assert!(!has(&viewer, "pier_deploy") && !has(&viewer, "pier_get_env"));
    }

    // An admin who granted reading only sees everything and changes nothing.
    let reader = p.connect("ana", true).await;
    let tools = p.tools(&reader).await;
    assert!(has(&tools, "pier_container_logs"));
    assert!(!has(&tools, "pier_deploy") && !has(&tools, "pier_create_project"));
    let (ok, text) = p
        .call(&reader, "pier_create_project", json!({ "name": "x" }))
        .await;
    assert!(!ok && text.contains("só para consulta"), "{text}");
}

#[tokio::test]
async fn projects_and_services_follow_membership() {
    let p = pier();
    for (user, alpha, beta) in [
        ("ana", true, true),
        ("edu", true, true),
        ("vera", true, false),
        ("nico", false, false),
    ] {
        let token = p.connect(user, false).await;
        for tool in ["pier_list_projects", "pier_whoami"] {
            let (ok, text) = p.call(&token, tool, json!({})).await;
            assert!(ok, "{user} {tool}: {text}");
            assert_eq!(text.contains("\"alpha\""), alpha, "{user} {tool}");
            assert_eq!(text.contains("\"beta\""), beta, "{user} {tool}");
        }
        for (service, sees) in [("svc-a", alpha), ("svc-b", beta)] {
            let args = json!({ "service_id": service });
            let (ok, text) = p.call(&token, "pier_list_deployments", args).await;
            assert_eq!(ok, sees, "{user} {service}: {text}");
        }
    }
    let token = p.connect("edu", false).await;
    let (_, me) = p.call(&token, "pier_whoami", json!({})).await;
    assert!(!me.contains("edu@x"), "the e-mail stays out: {me}");
}

#[tokio::test]
async fn an_editor_changes_only_their_own_project() {
    let p = pier();
    let edu = p.connect("edu", false).await;
    let set = |service: &str| json!({ "service_id": service, "set": { "KEY": "secret-1" } });

    let (ok, text) = p.call(&edu, "pier_update_env", set("svc-a")).await;
    assert!(ok, "{text}");
    let (ok, text) = p.call(&edu, "pier_update_env", set("svc-b")).await;
    assert!(!ok && text.contains("perfil"), "{text}");

    let (_, text) = p
        .call(&edu, "pier_get_env", json!({ "service_id": "svc-a" }))
        .await;
    assert!(text.contains("KEY") && !text.contains("secret-1"), "{text}");

    // The viewer is refused even when naming a tool that was not offered.
    let vera = p.connect("vera", false).await;
    let (ok, _) = p.call(&vera, "pier_update_env", set("svc-a")).await;
    assert!(!ok);

    let (ok, text) = p
        .call(&edu, "pier_create_project", json!({ "name": "x" }))
        .await;
    assert!(!ok, "{text}");
    let ana = p.connect("ana", false).await;
    let (ok, text) = p
        .call(&ana, "pier_create_project", json!({ "name": "gamma" }))
        .await;
    assert!(ok, "{text}");

    // Changes are audited, without the values.
    assert!(p.count("SELECT COUNT(*) FROM auth_events WHERE event_type = 'mcp.action'") >= 3);
    assert_eq!(
        p.count("SELECT COUNT(*) FROM auth_events WHERE details LIKE '%secret-1%'"),
        0
    );
}

#[tokio::test]
async fn service_secrets_stay_hidden_unless_an_editor_asks() {
    let p = pier();
    p.sql(
        "UPDATE services SET compose_content = 'PASSWORD: hunter2',
             cluster_config_json = '{\"password\":\"hunter2\"}',
             git_repo_url = 'https://x:hunter2@git.example/a.git'",
    );
    let edu = p.connect("edu", false).await;
    let vera = p.connect("vera", false).await;
    let reader = p.connect("edu", true).await;
    let args = |service: &str, reveal: bool| json!({ "service_id": service, "reveal": reveal });

    for token in [&edu, &vera, &reader] {
        let (ok, text) = p
            .call(token, "pier_get_service", args("svc-a", false))
            .await;
        assert!(ok && !text.contains("hunter2"), "{text}");
    }
    let (ok, text) = p.call(&edu, "pier_get_service", args("svc-a", true)).await;
    assert!(ok && text.contains("hunter2"), "{text}");
    // A viewer, an editor elsewhere, and a read-only connection.
    for (token, service) in [(&vera, "svc-a"), (&edu, "svc-b"), (&reader, "svc-a")] {
        let (ok, text) = p.call(token, "pier_get_service", args(service, true)).await;
        assert!(!ok && !text.contains("hunter2"), "{text}");
    }
}

#[tokio::test]
async fn changes_to_the_same_variables_do_not_undo_each_other() {
    let p = pier();
    let edu = p.connect("edu", false).await;
    let set = |n: usize| {
        let mut vars = serde_json::Map::new();
        vars.insert(format!("KEY_{n}"), "v".into());
        p.call(
            &edu,
            "pier_update_env",
            json!({ "service_id": "svc-a", "set": vars }),
        )
    };
    for (ok, text) in futures_util::future::join_all((0..12).map(set)).await {
        assert!(ok, "{text}");
    }
    let (_, env) = p
        .call(&edu, "pier_get_env", json!({ "service_id": "svc-a" }))
        .await;
    for n in 0..12 {
        assert!(env.contains(&format!("\"KEY_{n}\"")), "KEY_{n}: {env}");
    }
}

#[tokio::test]
async fn role_changes_and_revocation_apply_at_once() {
    let p = pier();
    let edu = p.connect("edu", false).await;
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });

    p.sql("UPDATE project_members SET project_role = 'viewer' WHERE user_id = 'edu'");
    assert!(!p.tools(&edu).await.contains(&"pier_deploy".to_string()));

    // Someone else cannot see or remove the connection.
    let mine = p
        .browser("edu", "GET", "/api/v1/account/mcp", json!({}))
        .await
        .json();
    assert_eq!(mine["can_manage"], false);
    let id = mine["connections"][0]["id"].as_str().unwrap();
    let path = format!("/api/v1/account/mcp/{id}");
    assert_eq!(
        p.browser("vera", "DELETE", &path, json!({})).await.status,
        404
    );
    assert_eq!(p.mcp(&edu, ping.clone()).await.status, 200);
    assert_eq!(
        p.browser("edu", "DELETE", &path, json!({})).await.status,
        200
    );
    assert_eq!(p.mcp(&edu, ping.clone()).await.status, 401);

    let vera = p.connect("vera", false).await;
    p.sql("UPDATE users SET is_active = 0 WHERE id = 'vera'");
    assert_eq!(p.mcp(&vera, ping.clone()).await.status, 401);

    let ana = p.connect("ana", false).await;
    p.sql("UPDATE mcp_connections SET access_expires_at = 0");
    assert_eq!(p.mcp(&ana, ping).await.status, 401);
}

#[tokio::test]
async fn an_mcp_token_opens_nothing_but_mcp() {
    let p = pier();
    let token = p.connect("ana", false).await;
    let auth = format!("Bearer {token}");
    let headers = [("authorization", auth.as_str())];
    let r = p
        .send("GET", "/api/v1/projects", &headers, String::new())
        .await;
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn consent_needs_a_login_and_shows_the_profile() {
    let p = pier();
    let client = p.register().await;
    let r = p.authorize(&client, CALLBACK, "").await;
    let page = r.location().path().to_string();

    let r = p.browser("", "GET", &page, json!({})).await;
    assert_eq!(r.status, 303);
    assert_eq!(r.location().path(), "/login");
    assert_eq!(param(&r.location(), "return_to"), Some(page.clone()));

    let r = p.browser("edu", "GET", &page, json!({})).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.headers[header::X_FRAME_OPTIONS], "DENY");
    for expected in ["Allow Claude to access Pier?", "claude.ai", "alpha", "beta"] {
        assert!(r.text.contains(expected), "{expected}");
    }

    // A refusal goes back to the client and ends the request.
    let id = page.strip_prefix("/oauth/consent/").unwrap();
    let path = format!("/api/v1/account/mcp/requests/{id}");
    let no = json!({ "approve": false });
    let r = p.browser("edu", "POST", &path, no.clone()).await;
    let to = url::Url::parse(r.json()["redirect"].as_str().unwrap()).unwrap();
    assert_eq!(param(&to, "error").as_deref(), Some("access_denied"));
    assert_eq!(p.browser("edu", "POST", &path, no).await.status, 404);
}

#[tokio::test]
async fn bad_authorization_requests_are_refused() {
    let p = pier();
    let client = p.register().await;
    // An address the client did not register is never redirected to.
    for (id, uri) in [
        (client.as_str(), "https://evil.example/cb"),
        ("unknown", CALLBACK),
    ] {
        let r = p.authorize(id, uri, "").await;
        assert_eq!(r.status, 400);
        assert!(!r.headers.contains_key(header::LOCATION));
    }
    let other = "&resource=https%3A%2F%2Fother.example%2Fmcp";
    let r = p.authorize(&client, CALLBACK, other).await;
    assert_eq!(
        param(&r.location(), "error").as_deref(),
        Some("invalid_target")
    );
    // No PKCE.
    let path = format!(
        "/oauth/authorize?response_type=code&client_id={client}&redirect_uri={}",
        urlencoding::encode(CALLBACK)
    );
    let r = p.send("GET", &path, &[], String::new()).await;
    assert_eq!(
        param(&r.location(), "error").as_deref(),
        Some("invalid_request")
    );
    let body = json!({ "redirect_uris": ["http://evil.example/cb"] });
    let r = p.browser("", "POST", "/oauth/register", body).await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn codes_work_once_and_only_with_their_verifier() {
    let p = pier();
    let client = p.register().await;
    let code = p.code(&client, "edu", false).await;
    assert_eq!(p.exchange(&client, &code, "wrong").await.status, 400);
    // The failed attempt spent it.
    assert_eq!(p.exchange(&client, &code, VERIFIER).await.status, 400);

    let code = p.code(&client, "edu", false).await;
    assert_eq!(p.exchange(&client, &code, VERIFIER).await.status, 200);
    assert_eq!(p.exchange(&client, &code, VERIFIER).await.status, 400);

    let other = p.register().await;
    let code = p.code(&client, "edu", false).await;
    assert_eq!(p.exchange(&other, &code, VERIFIER).await.status, 400);

    let code = p.code(&client, "edu", false).await;
    p.sql("UPDATE mcp_requests SET expires_at = 0");
    assert_eq!(p.exchange(&client, &code, VERIFIER).await.status, 400);
}

#[tokio::test]
async fn refresh_tokens_rotate_and_reuse_drops_the_connection() {
    let p = pier();
    let client = p.register().await;
    let code = p.code(&client, "edu", true).await;
    let first = p.exchange(&client, &code, VERIFIER).await.json();
    let first = first["refresh_token"].as_str().unwrap().to_string();

    let r = p.refresh(&client, &first).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let access = r.json()["access_token"].as_str().unwrap().to_string();
    let tools = p.tools(&access).await;
    assert!(
        !tools.contains(&"pier_deploy".to_string()),
        "still read-only"
    );

    // A client that lost the answer may repeat it shortly after.
    let r = p.refresh(&client, &first).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let access = r.json()["access_token"].as_str().unwrap().to_string();

    // Later, the old token means it leaked.
    p.sql("UPDATE mcp_connections SET refreshed_at = refreshed_at - 3600");
    assert_eq!(p.refresh(&client, &first).await.status, 400);
    assert_eq!(p.count("SELECT COUNT(*) FROM mcp_connections"), 0);
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
    assert_eq!(p.mcp(&access, ping).await.status, 401);
}

#[tokio::test]
async fn only_an_admin_turns_it_on_and_it_needs_a_domain() {
    let p = pier();
    let token = p.connect("ana", false).await;
    let path = "/api/v1/admin/settings/mcp";
    let (on, off) = (json!({ "enabled": true }), json!({ "enabled": false }));
    let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });

    assert_eq!(p.browser("edu", "PUT", path, off.clone()).await.status, 403);
    assert_eq!(p.browser("ana", "PUT", path, off).await.status, 200);
    assert_eq!(p.mcp(&token, ping.clone()).await.status, 404);
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-authorization-server",
    ] {
        assert_eq!(p.send("GET", path, &[], String::new()).await.status, 404);
    }

    p.sql("DELETE FROM settings WHERE key = 'proxy.platform_domain'");
    assert_eq!(p.browser("ana", "PUT", path, on.clone()).await.status, 400);
    p.sql("INSERT INTO settings (key, value) VALUES ('proxy.platform_domain', 'pier.example.com')");
    assert_eq!(p.browser("ana", "PUT", path, on).await.status, 200);
    assert_eq!(p.mcp(&token, ping).await.status, 200);
}

#[test]
fn it_is_off_on_a_new_panel() {
    let db = crate::healing::tests::db();
    db.execute(
        "INSERT OR REPLACE INTO settings (key, value) VALUES ('proxy.platform_domain', 'p.example')",
        [],
    )
    .unwrap();
    assert!(super::public_url(&db).is_some());
    assert!(super::active_url(&db).is_none());
}
