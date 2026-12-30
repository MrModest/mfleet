//! `connector login`, `logout`, and calls to an OAuth-protected MCP server.
//!
//! The fixture is both the authorization server and the protected resource.
//! It publishes metadata, registers clients, and issues tokens named
//! `atok-<n>` and `rtok-<n>`; every refresh rotates both. Tests log in through
//! the pasted-redirect path, so no browser is involved.

#[allow(dead_code)] // The gateway tests use the rest.
mod support;

use std::{
    collections::{HashMap, HashSet},
    fs,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
};

use axum::{
    Form, Json, Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::write_secrets;
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
};

struct Echo;

impl ServerHandler for Echo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({"type": "object"}).as_object().unwrap().clone();
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "echo",
            "Echo a message.",
            schema,
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let message = request
            .arguments
            .as_ref()
            .and_then(|args| args.get("message"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(message)]).into())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum RefreshMode {
    Rotate,
    Reject,
    /// A 503 whose body quotes the refresh token, which must be redacted.
    Fail,
}

struct AuthState {
    base: String,
    generation: u32,
    /// Access tokens the resource accepts. Like a real server, it keeps
    /// accepting older ones after a refresh.
    access: HashSet<String>,
    /// Refresh tokens not yet used. Each works once.
    refresh: HashSet<String>,
    expires_in: u64,
    refresh_mode: RefreshMode,
    registrations: u32,
    refresh_tokens_seen: Vec<String>,
    refresh_scope: Option<String>,
    /// The `Authorization` header of the last token request.
    token_auth: Option<String>,
    /// The PKCE challenge of the login under way, as the browser would bring it.
    challenge: Option<String>,
    /// Every authorization code presented to the token endpoint.
    codes_seen: Vec<String>,
    advertise_s256: bool,
    /// The `resource` the protected resource metadata names, if not the MCP URL.
    resource: Option<String>,
    reject_tool_scope: bool,
}

type Shared = Arc<Mutex<AuthState>>;

struct Fixture {
    config: TempDir,
    state: TempDir,
    cache: TempDir,
    auth: Shared,
}

impl Fixture {
    fn with<T>(&self, change: impl FnOnce(&mut AuthState) -> T) -> T {
        change(&mut self.auth.lock().unwrap())
    }
}

async fn serve(connector_auth: &str) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let auth = Arc::new(Mutex::new(AuthState {
        base: base.clone(),
        generation: 0,
        access: HashSet::new(),
        refresh: HashSet::new(),
        expires_in: 3600,
        refresh_mode: RefreshMode::Rotate,
        registrations: 0,
        refresh_tokens_seen: Vec::new(),
        refresh_scope: None,
        token_auth: None,
        challenge: None,
        codes_seen: Vec::new(),
        advertise_s256: true,
        resource: None,
        reject_tool_scope: false,
    }));

    let service = StreamableHttpService::new(
        || Ok(Echo),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(auth.clone(), require_token))
        .route("/.well-known/oauth-protected-resource/mcp", get(resource))
        .route("/.well-known/oauth-protected-resource", get(resource))
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server),
        )
        .route("/register", post(register))
        .route("/token", post(token))
        .with_state(auth.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let config = tempfile::tempdir().unwrap();
    let dir = config.path().join("connectors");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("test.yml"),
        format!("type: mcp\nurl: {base}/mcp\n{connector_auth}"),
    )
    .unwrap();
    Fixture {
        config,
        state: tempfile::tempdir().unwrap(),
        cache: tempfile::tempdir().unwrap(),
        auth,
    }
}

async fn require_token(State(auth): State<Shared>, request: Request, next: Next) -> Response {
    let (accepted, base, reject_tool_scope) = {
        let auth = auth.lock().unwrap();
        let token = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().unwrap().strip_prefix("Bearer "));
        (
            token.is_some_and(|token| auth.access.contains(token)),
            auth.base.clone(),
            auth.reject_tool_scope,
        )
    };
    match accepted {
        true if reject_tool_scope => {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            if String::from_utf8_lossy(&body).contains("\"tools/") {
                return (
                    StatusCode::FORBIDDEN,
                    [(
                        "www-authenticate",
                        r#"Bearer error="insufficient_scope", scope="a b""#,
                    )],
                )
                    .into_response();
            }
            next.run(Request::from_parts(parts, body.into())).await
        }
        true => next.run(request).await,
        false => (
            StatusCode::UNAUTHORIZED,
            [(
                "www-authenticate",
                format!(
                    r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource/mcp""#
                ),
            )],
        )
            .into_response(),
    }
}

async fn resource(State(auth): State<Shared>) -> Json<Value> {
    let auth = auth.lock().unwrap();
    let base = auth.base.clone();
    let resource = auth.resource.clone().unwrap_or(format!("{base}/mcp"));
    Json(json!({
        "resource": resource,
        "authorization_servers": [base],
        "scopes_supported": ["mcp"],
    }))
}

async fn authorization_server(State(auth): State<Shared>) -> Json<Value> {
    let (base, s256) = {
        let auth = auth.lock().unwrap();
        (auth.base.clone(), auth.advertise_s256)
    };
    let methods = if s256 {
        vec!["plain", "S256"]
    } else {
        vec!["plain"]
    };
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": methods,
        // Differs from the resource's list; the resource's must win.
        "scopes_supported": ["mcp", "admin", "offline"],
    }))
}

async fn register(State(auth): State<Shared>, Json(body): Json<Value>) -> impl IntoResponse {
    auth.lock().unwrap().registrations += 1;
    (
        StatusCode::CREATED,
        Json(json!({"client_id": "registered", "redirect_uris": body["redirect_uris"]})),
    )
}

async fn token(
    State(auth): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let mut auth = auth.lock().unwrap();
    auth.token_auth = headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_owned());
    let invalid_grant = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response()
    };
    match form["grant_type"].as_str() {
        "authorization_code" => {
            // The code from the test's redirect, with the verifier for the
            // login's S256 challenge.
            let code = form.get("code").cloned().unwrap_or_default();
            auth.codes_seen.push(code.clone());
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            if code != "the-code" || auth.challenge.take() != Some(challenge) {
                return invalid_grant();
            }
        }
        "refresh_token" => {
            auth.refresh_scope = form.get("scope").cloned();
            let presented = form["refresh_token"].clone();
            auth.refresh_tokens_seen.push(presented.clone());
            match auth.refresh_mode {
                RefreshMode::Reject => return invalid_grant(),
                RefreshMode::Fail => {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("overloaded while refreshing {presented}"),
                    )
                        .into_response();
                }
                RefreshMode::Rotate => {
                    if !auth.refresh.remove(&presented) {
                        return invalid_grant();
                    }
                }
            }
        }
        _ => return invalid_grant(),
    }
    auth.generation += 1;
    let access = format!("atok-{}", auth.generation);
    auth.access.insert(access.clone());
    let refresh = format!("rtok-{}", auth.generation);
    auth.refresh.insert(refresh.clone());
    Json(json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": auth.expires_in,
        "refresh_token": refresh,
        "scope": "mcp",
    }))
    .into_response()
}

fn command(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = support::mfleet(
        fixture.config.path(),
        fixture.state.path(),
        fixture.cache.path(),
    );
    command
        // `true` stands in for the browser.
        .env("BROWSER", "true")
        .arg("connector")
        .args(args)
        // sops would find a .sops.yaml here; see tokens_stay_encrypted_*.
        .current_dir(fixture.state.path());
    command
}

/// No token, access or refresh, may appear in anything mfleet prints.
fn assert_no_token(output: &Output) {
    let all = [&output.stdout[..], &output.stderr[..]].concat();
    assert!(
        !String::from_utf8_lossy(&all).contains("tok-"),
        "a token leaked: {output:?}"
    );
}

/// Fails a test whose mfleet hangs, such as a login that waits for a
/// redirect that never comes, long before the 5-minute login timeout.
async fn within<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(std::time::Duration::from_secs(30), future)
        .await
        .expect("mfleet did not finish within 30 s")
}

async fn run(fixture: &Fixture, args: &[&str], code: i32) -> Output {
    let output = within(command(fixture, args).output()).await.unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
    assert_no_token(&output);
    output
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A `login` waiting for its redirect, with the authorization URL's query.
struct PendingLogin {
    child: tokio::process::Child,
    stderr: BufReader<tokio::process::ChildStderr>,
    printed: String,
    query: HashMap<String, String>,
}

/// Starts `login`, reads the authorization URL it prints, and hands the PKCE
/// challenge to the fixture as a browser visit would.
async fn start_login(fixture: &Fixture, name: &str) -> PendingLogin {
    let mut child = command(fixture, &["login", name])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut printed = String::new();
    let url = loop {
        let mut line = String::new();
        assert_ne!(
            within(stderr.read_line(&mut line)).await.unwrap(),
            0,
            "login printed no URL: {printed}"
        );
        printed.push_str(&line);
        if let Some(url) = line.trim().strip_prefix("http") {
            break url::Url::parse(&format!("http{url}")).unwrap();
        }
    };
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(query["code_challenge_method"], "S256");
    fixture.with(|auth| auth.challenge = Some(query["code_challenge"].clone()));
    PendingLogin {
        child,
        stderr,
        printed,
        query,
    }
}

impl PendingLogin {
    fn redirect(&self, params: &str) -> String {
        format!("{}?{params}\n", self.query["redirect_uri"])
    }

    async fn paste(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        stdin.write_all(line.as_bytes()).await.unwrap();
    }

    async fn finish(mut self, code: i32) -> Output {
        within(self.stderr.read_to_string(&mut self.printed))
            .await
            .unwrap();
        let mut output = within(self.child.wait_with_output()).await.unwrap();
        output.stderr = self.printed.into_bytes();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert_no_token(&output);
        output
    }
}

/// Logs in through the pasted-redirect path, after pasting lines that must
/// not count: garbage, and a redirect with another login's state.
async fn login_as(fixture: &Fixture, name: &str, code: i32) -> Output {
    let mut login = start_login(fixture, name).await;
    // The resource's scope list wins over the authorization server's.
    assert_eq!(login.query["scope"], "mcp");
    login.paste("not a url\n").await;
    let forged = login.redirect("code=bad-code&state=forged");
    login.paste(&forged).await;
    let redirect = login.redirect(&format!("code=the-code&state={}", login.query["state"]));
    login.paste(&redirect).await;
    let output = login.finish(code).await;
    assert!(!fixture.with(|auth| auth.codes_seen.contains(&"bad-code".to_owned())));
    output
}

async fn login(fixture: &Fixture, code: i32) -> Output {
    login_as(fixture, "test", code).await
}

const PAYLOAD: &str = r#"{"message":"hi"}"#;

#[tokio::test]
async fn insufficient_scope_on_tool_call_exits_five() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    login(&fixture, 0).await;
    fixture.with(|auth| auth.reject_tool_scope = true);

    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 5).await;
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains(
            "the login does not grant the access this tool needs (HTTP 403, insufficient_scope)"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("The server accepts any of these scopes: a b"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "Check: auth.oauth.scopes in the connector file, then run: mfleet connector login test"
        ),
        "{stderr}"
    );
}

#[tokio::test]
async fn login_then_calls_refresh_and_store_rotated_tokens() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    // Every token is born expired, so every call refreshes.
    fixture.with(|auth| auth.expires_in = 0);

    let output = login(&fixture, 0).await;
    assert_eq!(text(&output.stdout), "Logged in to test.\n");
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("Open this URL to log in to test:"),
        "{stderr}"
    );
    assert!(
        stderr.contains("That is not the redirect for this login (not a URL")
            && stderr.contains("state does not match"),
        "{stderr}"
    );
    assert_eq!(fixture.with(|auth| auth.registrations), 1);

    let tokens = fixture.state.path().join("tokens.sops.yml");
    let stored = fs::read_to_string(&tokens).unwrap();
    assert_structured(&stored, "test");
    assert!(
        stored.contains("ENC[") && !stored.contains("tok-"),
        "{stored}"
    );
    let leftovers: Vec<_> = fs::read_dir(fixture.state.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 2, "{leftovers:?}"); // the file and its lock

    let output = run(&fixture, &["show", "test"], 0).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Auth: oauth\nLogin: access token due for a refresh, which happens on the next use\nReachable: yes\n"),
        "{stdout}"
    );
    assert!(stdout.contains("echo  Echo a message."), "{stdout}");

    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
    assert_eq!(text(&output.stdout), "hi\n");
    // Each refresh presented the token the previous one rotated in.
    assert_eq!(
        fixture.with(|auth| auth.refresh_tokens_seen.clone()),
        ["rtok-1", "rtok-2"]
    );
    assert_eq!(fixture.with(|auth| auth.registrations), 1);

    // A token that has not expired is used without a refresh.
    fixture.with(|auth| auth.expires_in = 3600);
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
    let output = run(&fixture, &["show", "test"], 0).await;
    assert!(text(&output.stdout).contains("Login: logged in\n"));
    assert_eq!(fixture.with(|auth| auth.refresh_tokens_seen.len()), 3);
}

#[tokio::test]
async fn parallel_calls_share_rotated_tokens() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    // Each call refreshes. Without the file lock, two calls would present the
    // same refresh token, and the fixture rejects the one already rotated out.
    let children: Vec<_> = (0..4)
        .map(|_| {
            command(&fixture, &["call", "test", "echo", PAYLOAD])
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children {
        let output = within(child.wait_with_output()).await.unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_no_token(&output);
    }
    let seen = fixture.with(|auth| auth.refresh_tokens_seen.clone());
    assert_eq!(seen, ["rtok-1", "rtok-2", "rtok-3", "rtok-4"]);
}

#[tokio::test]
async fn rejected_refresh_token_requires_a_new_login() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    fixture.with(|auth| auth.refresh_mode = RefreshMode::Reject);

    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 5).await;
    assert_eq!(
        text(&output.stderr),
        "error: connector \"test\" needs authorization\n  run: mfleet connector login test\n"
    );
    let output = run(&fixture, &["show", "test"], 5).await;
    assert!(
        text(&output.stdout).contains("Login: login required (run: mfleet connector login test)\n")
    );

    // Logging in again recovers.
    fixture.with(|auth| {
        auth.refresh_mode = RefreshMode::Rotate;
        auth.expires_in = 3600;
    });
    login(&fixture, 0).await;
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
}

#[tokio::test]
async fn transient_refresh_failure_exits_four_without_the_token() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    fixture.with(|auth| auth.refresh_mode = RefreshMode::Fail);

    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 4).await;
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with("error: could not refresh the OAuth access token"),
        "{stderr}"
    );
    // The stored tokens survive, so a later call can still refresh.
    fixture.with(|auth| auth.refresh_mode = RefreshMode::Rotate);
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
}

#[tokio::test]
async fn revoked_access_token_requires_a_new_login() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    login(&fixture, 0).await;
    fixture.with(|auth| auth.access.clear());
    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 5).await;
    assert!(text(&output.stderr).contains("run: mfleet connector login test"));
}

#[tokio::test]
async fn logout_deletes_the_tokens() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let output = run(&fixture, &["call", "test", "echo", PAYLOAD], 5).await;
    assert!(text(&output.stderr).contains("run: mfleet connector login test"));

    login(&fixture, 0).await;
    let output = run(&fixture, &["logout", "test"], 0).await;
    assert_eq!(text(&output.stdout), "Logged out of test.\n");
    run(&fixture, &["call", "test", "echo", PAYLOAD], 5).await;
    let output = run(&fixture, &["logout", "test"], 0).await;
    assert_eq!(text(&output.stdout), "test had no stored tokens.\n");
}

#[tokio::test]
async fn configured_scopes_replace_discovered_scopes_and_show() {
    let fixture = serve("auth:\n  oauth:\n    client_id: app\n    scopes: [mcp, custom]\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    let mut login = start_login(&fixture, "test").await;
    assert_eq!(login.query["scope"], "mcp custom");
    let redirect = login.redirect(&format!("code=the-code&state={}", login.query["state"]));
    login.paste(&redirect).await;
    login.finish(0).await;
    let output = run(&fixture, &["show", "test"], 0).await;
    assert!(text(&output.stdout).contains("  Client ID: app\n  Scopes: mcp custom\n"));
    assert_eq!(
        fixture.with(|auth| auth.refresh_scope.clone()).as_deref(),
        Some("mcp")
    );
}

#[tokio::test]
async fn invalid_scopes_are_config_errors() {
    for (scopes, expected) in [
        ("[]", "must not be empty"),
        ("['']", "empty strings"),
        ("['${secret:key}']", "cannot contain references"),
    ] {
        let fixture = serve(&format!(
            "auth:\n  oauth:\n    client_id: app\n    scopes: {scopes}\n"
        ))
        .await;
        let output = run(&fixture, &["show", "test"], 3).await;
        assert!(text(&output.stderr).contains(expected), "{:?}", output);
    }
}

#[tokio::test]
async fn preregistered_client_skips_registration() {
    let fixture = serve(
        "auth:\n  oauth:\n    client_id: preregistered\n    client_secret: ${secret:app.secret}\n",
    )
    .await;
    if !write_secrets(fixture.config.path(), "app:\n  secret: shh-tok-secret\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    assert_eq!(fixture.with(|auth| auth.registrations), 0);
    // The client authenticates with HTTP Basic, on login and on refresh.
    let basic = fixture.with(|auth| auth.token_auth.clone()).unwrap();
    assert!(basic.starts_with("Basic "), "{basic}");
    fixture.with(|auth| auth.token_auth = None);
    let output = run(&fixture, &["show", "test"], 0).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Auth: oauth\n  Client ID: preregistered\n  Client secret: configured\n"),
        "{stdout}"
    );
    assert_eq!(fixture.with(|auth| auth.token_auth.clone()), Some(basic));
}

#[tokio::test]
async fn oauth_needs_an_age_recipient_for_the_token_file() {
    let fixture = serve("auth: oauth\n").await;
    for args in [&["login", "test"][..], &["call", "test", "echo", PAYLOAD]] {
        let output = run(&fixture, args, 3).await;
        let stderr = text(&output.stderr);
        assert!(stderr.contains("secrets.sops.yml"), "{stderr}");
        assert!(stderr.contains("does not exist"), "{stderr}");
    }
}

#[tokio::test]
async fn login_and_logout_need_an_oauth_connector() {
    let fixture = serve("").await;
    for args in [["login", "test"], ["logout", "test"]] {
        let output = run(&fixture, &args, 3).await;
        assert!(
            text(&output.stderr).contains("does not use OAuth; add `auth: oauth`"),
            "{output:?}"
        );
    }
}

#[tokio::test]
async fn login_accepts_the_loopback_redirect_while_stdin_stays_open() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let mut login = start_login(&fixture, "test").await;
    let redirect = url::Url::parse(&login.query["redirect_uri"]).unwrap();
    let address = format!(
        "{}:{}",
        redirect.host_str().unwrap(),
        redirect.port().unwrap()
    );
    // Other paths, such as a favicon, and another login's state get a 404.
    let other = http_get(&address, "/favicon.ico").await;
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
    let forged = format!("{}?code=bad-code&state=forged", redirect.path());
    assert!(
        http_get(&address, &forged)
            .await
            .starts_with("HTTP/1.1 404")
    );
    let path = format!(
        "{}?code=the-code&state={}",
        redirect.path(),
        login.query["state"]
    );
    // The request arrives in two pieces, split inside the request line.
    let answer = http_get_split(&address, &path).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with("You can close this tab."), "{answer}");

    // stdin stays open and idle; mfleet must still exit.
    let stdin = login.child.stdin.take().unwrap();
    within(login.stderr.read_to_string(&mut login.printed))
        .await
        .unwrap();
    let output = within(login.child.wait_with_output()).await.unwrap();
    drop(stdin);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(text(&output.stdout), "Logged in to test.\n");
    assert!(!fixture.with(|auth| auth.codes_seen.contains(&"bad-code".to_owned())));
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
}

/// Like http_get, but sends the request in two writes, the first ending in
/// the middle of the path, so mfleet must read until the end of the head.
async fn http_get_split(address: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n");
    let (first, rest) = request.split_at(10);
    stream.write_all(first.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    stream.write_all(rest.as_bytes()).await.unwrap();
    let mut answer = String::new();
    within(stream.read_to_string(&mut answer)).await.unwrap();
    answer
}

async fn http_get(address: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut answer = String::new();
    within(stream.read_to_string(&mut answer)).await.unwrap();
    answer
}

#[tokio::test]
async fn refused_login_reports_the_server_error() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let mut login = start_login(&fixture, "test").await;
    // A refusal for another login does not end this one.
    let forged = login.redirect("error=access_denied&state=forged");
    login.paste(&forged).await;
    let refusal = login.redirect(&format!(
        "error=access_denied&state={}",
        login.query["state"]
    ));
    login.paste(&refusal).await;
    let output = login.finish(5).await;
    let stderr = text(&output.stderr);
    assert!(stderr.contains("state does not match"), "{stderr}");
    assert!(
        stderr.ends_with(
            "\nerror: the authorization server refused the login (access_denied)\n  run: mfleet connector login test\n"
        ),
        "{stderr}"
    );
}

#[tokio::test]
async fn login_requires_s256_and_the_exact_resource_before_registering() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.advertise_s256 = false);
    let output = run(&fixture, &["login", "test"], 4).await;
    assert!(
        text(&output.stderr).contains("PKCE with S256"),
        "{output:?}"
    );

    fixture.with(|auth| {
        auth.advertise_s256 = true;
        auth.resource = Some(format!("{}/", auth.base));
    });
    let output = run(&fixture, &["login", "test"], 4).await;
    let stderr = text(&output.stderr);
    assert!(stderr.contains("names the resource"), "{stderr}");
    assert!(!stderr.contains("/authorize?"), "{stderr}");
    assert_eq!(fixture.with(|auth| auth.registrations), 0);
}

#[tokio::test]
async fn a_login_is_only_used_for_the_url_it_was_granted_for() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    login(&fixture, 0).await;
    let path = fixture.config.path().join("connectors/test.yml");
    let original = fs::read_to_string(&path).unwrap();
    // Same server, another URL: the stored token must not be sent.
    fs::write(&path, original.replace("127.0.0.1", "localhost")).unwrap();
    let output = run(&fixture, &["show", "test"], 5).await;
    assert!(text(&output.stdout).contains("Login: login required"));
    fs::write(&path, original).unwrap();
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
}

#[tokio::test]
async fn tokens_stay_encrypted_whatever_the_name_or_sops_config() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let connectors = fixture.config.path().join("connectors");
    fs::rename(
        connectors.join("test.yml"),
        connectors.join("x_unencrypted.yml"),
    )
    .unwrap();
    // mfleet runs in the state dir, where this config would leave every value
    // in plaintext if sops read it.
    fs::write(
        fixture.state.path().join(".sops.yaml"),
        "creation_rules:\n  - unencrypted_regex: '.*'\n",
    )
    .unwrap();
    login_as(&fixture, "x_unencrypted", 0).await;
    let stored = fs::read_to_string(fixture.state.path().join("tokens.sops.yml")).unwrap();
    assert!(!stored.contains("tok-"), "{stored}");
    assert_structured(&stored, "x_unencrypted");
    run(&fixture, &["call", "x_unencrypted", "echo", PAYLOAD], 0).await;
}

/// The token file is ordinary sops YAML: key names stay readable, and every
/// value that holds data is `ENC[...]`.
fn assert_structured(stored: &str, name: &str) {
    for key in [
        "connectors:".to_owned(),
        format!("    {name}:"),
        "        resource: ENC[AES256_GCM,".to_owned(),
        "        metadata:".to_owned(),
        "            token_endpoint: ENC[AES256_GCM,".to_owned(),
        "        credentials:".to_owned(),
        "            client_id: ENC[AES256_GCM,".to_owned(),
        "                access_token: ENC[AES256_GCM,".to_owned(),
        "                refresh_token: ENC[AES256_GCM,".to_owned(),
        "    encrypted_regex: ^".to_owned(),
    ] {
        assert!(
            stored.lines().any(|line| line.starts_with(&key)),
            "{key:?} missing in:\n{stored}"
        );
    }
    // Outside the sops metadata, a value is encrypted, empty, or null.
    let data = stored.split("\nsops:\n").next().unwrap();
    for line in data.lines() {
        let value = line.trim_start().trim_start_matches("- ");
        let value = value.split_once(": ").map_or(value, |(_, value)| value);
        let plain = !value.ends_with(':')
            && !value.starts_with("ENC[AES256_GCM,")
            && !["null", "[]", "{}"].contains(&value);
        assert!(!plain, "plaintext value in {line:?}:\n{stored}");
    }
}

#[tokio::test]
async fn state_dir_falls_back_to_xdg_state_home_then_home() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let dirs = tempfile::tempdir().unwrap();
    for (variable, file) in [
        ("XDG_STATE_HOME", "xdg/mfleet/tokens.sops.yml"),
        ("HOME", "home/.local/state/mfleet/tokens.sops.yml"),
    ] {
        let base = dirs.path().join(file.split('/').next().unwrap());
        // logout rewrites the token file, so it shows where the file goes.
        let mut command = command(&fixture, &["logout", "test"]);
        command
            .env_remove("MFLEET_STATE_DIR")
            .env_remove("XDG_STATE_HOME")
            .env(variable, &base);
        let output = within(command.output()).await.unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert!(dirs.path().join(file).is_file(), "{variable}: {file}");
    }
    assert!(!fixture.state.path().join("tokens.sops.yml").exists());
}

// Search: a connector that needs a login must show up in the result.

const NEEDS_LOGIN_FIX: &str = "mfleet connector login";

/// Adds another OAuth connector for the same server, without logging in.
fn add_connector(fixture: &Fixture, name: &str) {
    let base = fixture.with(|auth| auth.base.clone());
    let file = fixture.config.path().join(format!("connectors/{name}.yml"));
    fs::write(file, format!("type: mcp\nurl: {base}/mcp\nauth: oauth\n")).unwrap();
}

fn report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

fn tool_cache_file(fixture: &Fixture, name: &str) -> std::path::PathBuf {
    fixture
        .cache
        .path()
        .join(format!("connector-tools-v1/{name}.json"))
}

fn fetched_at(fixture: &Fixture, name: &str) -> u64 {
    let entry: Value =
        serde_json::from_slice(&fs::read(tool_cache_file(fixture, name)).unwrap()).unwrap();
    entry["fetched_at"].as_u64().unwrap()
}

fn make_cache_stale(fixture: &Fixture, name: &str) {
    let file = tool_cache_file(fixture, name);
    let mut entry: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    entry["fetched_at"] = json!(1);
    fs::write(file, serde_json::to_vec(&entry).unwrap()).unwrap();
}

#[tokio::test]
async fn search_reports_a_connector_that_needs_login_next_to_a_healthy_one() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    add_connector(&fixture, "needy");
    login(&fixture, 0).await;
    let registrations = fixture.with(|auth| auth.registrations);

    let output = run(&fixture, &["search", "echo"], 0).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(
            "test  echo  Echo a message.\n\nConnector problems\nThese connectors could not be searched. If your task needs one, ask the user to fix it.\n  needy: "
        ),
        "{stdout}"
    );
    assert!(
        stdout
            .contains("    Tools could not be searched.\n    Run: mfleet connector login needy\n"),
        "{stdout}"
    );
    // Search never starts a login.
    assert_eq!(text(&output.stderr), "");
    assert_eq!(fixture.with(|auth| auth.registrations), registrations);

    let output = run(&fixture, &["search", "echo", "--json"], 0).await;
    let report = report(&output);
    assert_eq!(report["results"].as_array().unwrap().len(), 1);
    assert_eq!(report["results"][0]["connector"], "test");
    let problems = report["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{report}");
    assert_eq!(problems[0]["kind"], "login_required");
    assert_eq!(problems[0]["connector"], "needy");
    assert_eq!(problems[0]["fix"], format!("{NEEDS_LOGIN_FIX} needy"));
    assert_eq!(problems[0]["tools_searched"], false);
    assert!(problems[0]["cached_age_seconds"].is_null());
}

/// The refreshes run in one process and share the token file's lock, so one
/// must not block the thread while another holds the lock for its request.
#[tokio::test]
async fn search_refreshes_several_oauth_connectors() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    add_connector(&fixture, "other");
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    login_as(&fixture, "other", 0).await;

    // run() kills mfleet and fails if it does not finish in time.
    let output = run(&fixture, &["search", "echo", "--refresh", "--json"], 0).await;
    let report = report(&output);
    assert_eq!(report["problems"], json!([]));
    assert_eq!(report["results"].as_array().unwrap().len(), 2, "{report}");
    assert_eq!(fixture.with(|auth| auth.refresh_tokens_seen.len()), 2);

    // Neither connector's rotated tokens overwrote the other's.
    run(&fixture, &["search", "echo", "--refresh", "--json"], 0).await;
    let seen = fixture.with(|auth| auth.refresh_tokens_seen.clone());
    assert_eq!(HashSet::<String>::from_iter(seen).len(), 4);
}

#[tokio::test]
async fn search_exits_five_when_login_is_the_only_obstacle() {
    let fixture = serve("auth: oauth\nmetadata: {prerequisites: Prepare the fixture.}\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let output = run(&fixture, &["search", "echo"], 5).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with("Connector problems\nThese connectors could not be searched. If your task needs one, ask the user to fix it.\n  test: login required"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("    Run: {NEEDS_LOGIN_FIX} test\n")),
        "{stdout}"
    );
    assert_eq!(text(&output.stderr), "");

    let output = run(&fixture, &["search", "echo", "--json"], 5).await;
    let report = report(&output);
    assert_eq!(report["results"], json!([]));
    assert_eq!(report["problems"][0]["kind"], "login_required");
    assert_eq!(report["problems"][0]["fix"], "mfleet connector login test");
    for args in [&["show", "test"][..], &["call", "test", "echo", PAYLOAD]] {
        let output = run(&fixture, args, 5).await;
        assert_eq!(
            text(&output.stderr),
            "error: connector \"test\" needs authorization\n  run: mfleet connector login test\n"
        );
    }
    assert_eq!(fixture.with(|auth| auth.registrations), 0);
}

#[tokio::test]
async fn search_uses_a_cached_list_but_still_says_login_is_required() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    login(&fixture, 0).await;
    run(&fixture, &["show", "test"], 0).await;
    run(&fixture, &["logout", "test"], 0).await;

    // A fresh list does not hide the missing login.
    let output = run(&fixture, &["search", "echo"], 0).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with(
            "test  echo  Echo a message.\n\nConnector problems\nThese connectors could not be searched. If your task needs one, ask the user to fix it.\n  test: login required"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("    Used cached tools (")
            && stdout.contains(" seconds old). Login is required.\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("    Run: {NEEDS_LOGIN_FIX} test\n")),
        "{stdout}"
    );

    make_cache_stale(&fixture, "test");
    let output = run(&fixture, &["search", "echo"], 0).await;
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("    Used stale cached tools (")
            && stdout.contains(" seconds old). Login is required.\n"),
        "{stdout}"
    );
    let output = run(&fixture, &["search", "echo", "--refresh", "--json"], 0).await;
    let report = report(&output);
    assert_eq!(report["results"][0]["tool"], "echo");
    let problem = &report["problems"][0];
    assert_eq!(problem["kind"], "login_required");
    assert_eq!(problem["tools_searched"], true);
    assert!(problem["cached_age_seconds"].as_u64().unwrap() >= 86_400);
}

#[tokio::test]
async fn a_failed_token_refresh_is_an_unreachable_connector_not_a_login() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    fixture.with(|auth| auth.expires_in = 0);
    login(&fixture, 0).await;
    fixture.with(|auth| auth.refresh_mode = RefreshMode::Fail);

    // The server's reply quotes the refresh token; run() checks that no
    // token reaches stdout or stderr.
    let output = run(&fixture, &["search", "echo", "--json"], 4).await;
    let report = report(&output);
    let problem = &report["problems"][0];
    assert_eq!(problem["kind"], "unreachable");
    assert!(
        problem["reason"]
            .as_str()
            .unwrap()
            .contains("could not refresh the OAuth access token"),
        "{report}"
    );
    assert!(
        !problem["fix"].as_str().unwrap().contains("login"),
        "{report}"
    );

    // A rejected refresh token is a login problem.
    fixture.with(|auth| auth.refresh_mode = RefreshMode::Reject);
    let output = run(&fixture, &["search", "echo", "--json"], 5).await;
    assert_eq!(report_kind(&output), "login_required");
}

fn report_kind(output: &Output) -> String {
    report(output)["problems"][0]["kind"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn show_and_call_help_refresh_the_cache_that_search_reads() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    login(&fixture, 0).await;
    run(&fixture, &["show", "test"], 0).await;
    make_cache_stale(&fixture, "test");
    run(&fixture, &["call", "test", "echo", "--help"], 0).await;
    assert!(fetched_at(&fixture, "test") > 1);
    make_cache_stale(&fixture, "test");
    run(&fixture, &["show", "test"], 0).await;
    assert!(fetched_at(&fixture, "test") > 1);

    // The access token changes on every refresh but not the cache key, so
    // search reads the list show wrote without contacting the server.
    fixture.with(|auth| auth.access.clear());
    let output = run(&fixture, &["search", "echo", "--json"], 0).await;
    let report = report(&output);
    assert_eq!(report["results"][0]["tool"], "echo");
    assert_eq!(report["problems"], json!([]));
}

/// Two connectors, two clients, four calls at once, and every token is due
/// for a refresh. Each refresh rotates the refresh token, so a call that
/// used a stale one would fail.
#[tokio::test]
async fn a_gateway_refreshes_two_logins_for_parallel_calls() {
    let mut host = serve("auth: oauth\n").await;
    let other = serve("auth: oauth\n").await;
    if !write_secrets(host.config.path(), "unused: x\n") {
        return;
    }
    fs::copy(
        other.config.path().join("connectors/test.yml"),
        host.config.path().join("connectors/other.yml"),
    )
    .unwrap();
    for auth in [&host.auth, &other.auth] {
        auth.lock().unwrap().expires_in = 0;
    }
    login(&host, 0).await;
    let first = std::mem::replace(&mut host.auth, other.auth.clone());
    login_as(&host, "other", 0).await;

    support::write_clients(
        host.config.path(),
        &[
            support::client_entry("a", "token-a"),
            support::client_entry("b", "token-b"),
        ],
    );
    let mut command = support::mfleet(host.config.path(), host.state.path(), host.cache.path());
    command.current_dir(host.state.path());
    let gateway = support::Gateway::start(command, &[]).await;
    let clients = ["token-a", "token-b"].map(|token| {
        let client = support::ClientHost::new(&gateway.address, token).unwrap();
        client.gateway_connector("test", "test");
        client.gateway_connector("other", "other");
        client
    });
    let call = async |client: usize, name: &str| {
        let output = clients[client]
            .run(&["call", name, "echo", PAYLOAD], 0)
            .await;
        assert_eq!(text(&output.stdout), "hi\n");
        assert_no_token(&output);
    };
    tokio::join!(
        call(0, "test"),
        call(0, "other"),
        call(1, "test"),
        call(1, "other")
    );
    for auth in [&first, &host.auth] {
        let seen = auth.lock().unwrap().refresh_tokens_seen.clone();
        assert!(seen.len() >= 2, "{seen:?}");
    }

    // The client sees the login state, and that a login belongs elsewhere.
    let show = clients[0].run(&["show", "test"], 0).await;
    assert!(text(&show.stdout).contains("Auth: oauth"), "{show:?}");
    first.lock().unwrap().refresh_mode = RefreshMode::Reject;
    let output = clients[0].run(&["call", "test", "echo", PAYLOAD], 5).await;
    assert_no_token(&output);
    assert!(
        text(&output.stderr).ends_with("run on the gateway host: mfleet connector login test\n"),
        "{output:?}"
    );
    let log = gateway.logged("outcome=login_required").await;
    assert!(!log.contains("tok-"), "{log}");
}

/// Starts a gateway on the fixture's host, and a client of it.
async fn gateway_for(fixture: &Fixture) -> (support::Gateway, support::ClientHost) {
    support::write_clients(
        fixture.config.path(),
        &[support::client_entry("a", "token-a")],
    );
    let mut command = support::mfleet(
        fixture.config.path(),
        fixture.state.path(),
        fixture.cache.path(),
    );
    command.current_dir(fixture.state.path());
    let gateway = support::Gateway::start(command, &[]).await;
    let client = support::ClientHost::new(&gateway.address, "token-a").unwrap();
    (gateway, client)
}

#[tokio::test]
async fn gateway_search_tells_a_missing_scope_from_a_missing_login() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let url = fixture.with(|auth| format!("{}/mcp", auth.base));
    fs::write(
        fixture.config.path().join("connectors/narrow.yml"),
        format!("type: mcp\nurl: {url}\nheaders:\n  Authorization: Bearer fixed\n"),
    )
    .unwrap();
    login(&fixture, 0).await;
    fixture.with(|auth| {
        auth.access.insert("fixed".into());
        auth.reject_tool_scope = true;
    });
    let (_gateway, client) = gateway_for(&fixture).await;
    let scope = "on the gateway: could not list MCP tools: the login does not grant the access this tool needs (HTTP 403, insufficient_scope)";

    // Without OAuth there is no login, so the fix is to look at the connector.
    client.gateway_connector("static", "narrow");
    let output = client.run(&["search", "echo", "--json"], 3).await;
    let problem = &report(&output)["problems"][0];
    assert_eq!(problem["kind"], "config");
    assert_eq!(problem["fix"], "mfleet connector show static");
    let reason = problem["reason"].as_str().unwrap();
    assert!(reason.starts_with(scope), "{reason}");
    assert!(reason.ends_with("any of these scopes: a b"), "{reason}");

    // With OAuth, the advice is the same as from `show` and `call`.
    client.gateway_connector("work", "test");
    let output = client.run(&["search", "echo", "--json"], 5).await;
    let report = report(&output);
    let problem = &report["problems"][1];
    assert_eq!(problem["connector"], "work");
    assert_eq!(problem["kind"], "login_required");
    assert_eq!(problem["fix"], "mfleet connector login test");
    let reason = problem["reason"].as_str().unwrap();
    assert!(
        reason.starts_with(scope)
            && reason.contains("any of these scopes: a b")
            && reason.contains("Check auth.oauth.scopes"),
        "{reason}"
    );
    let output = client.run(&["search", "echo"], 5).await;
    let printed = text(&output.stdout);
    assert!(
        printed.contains("    Run on the gateway host: mfleet connector login test\n")
            && printed.contains("    Check: mfleet connector show static\n"),
        "{printed}"
    );
    for args in [&["show", "work"][..], &["call", "work", "echo", PAYLOAD]] {
        let output = client.run(args, 5).await;
        assert!(
            text(&output.stderr).ends_with(
                "Check on the gateway host: auth.oauth.scopes in the connector file, then run: mfleet connector login test\n"
            ),
            "{output:?}"
        );
    }

    // A missing login still reads as one.
    run(&fixture, &["logout", "test"], 0).await;
    let output = client.run(&["search", "echo", "--json"], 5).await;
    assert_eq!(
        self::report(&output)["problems"][1]["reason"],
        "on the gateway: login required: no valid authorization is stored"
    );
}

#[tokio::test]
async fn login_hints_quote_connector_names() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let name = "team's tools";
    let connectors = fixture.config.path().join("connectors");
    fs::rename(
        connectors.join("test.yml"),
        connectors.join(format!("{name}.yml")),
    )
    .unwrap();
    let (_gateway, client) = gateway_for(&fixture).await;
    client.gateway_connector("team", name);
    let hint = r"mfleet connector login -- 'team'\''s tools'";
    let call = |name| ["call", name, "echo", PAYLOAD];

    let output = run(&fixture, &["show", name], 5).await;
    assert!(text(&output.stdout).contains(&format!("Login: login required (run: {hint})\n")));
    let output = client.run(&["show", "team"], 5).await;
    assert!(text(&output.stdout).contains(&format!(
        "Login: login required (run on the gateway host: {hint})\n"
    )));
    let mut outputs = vec![
        run(&fixture, &call(name), 5).await,
        client.run(&call("team"), 5).await,
    ];

    let mut refused = start_login(&fixture, name).await;
    let redirect = refused.redirect(&format!(
        "error=access_denied&state={}",
        refused.query["state"]
    ));
    refused.paste(&redirect).await;
    outputs.push(refused.finish(5).await);

    login_as(&fixture, name, 0).await;
    fixture.with(|auth| auth.reject_tool_scope = true);
    outputs.push(run(&fixture, &call(name), 5).await);
    outputs.push(client.run(&call("team"), 5).await);
    for output in outputs {
        assert!(
            text(&output.stderr).ends_with(&format!("run: {hint}\n"))
                || text(&output.stderr).ends_with(&format!("run on the gateway host: {hint}\n")),
            "{output:?}"
        );
    }
}
