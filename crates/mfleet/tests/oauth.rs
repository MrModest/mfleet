//! `connector login`, `logout`, and calls to an OAuth-protected MCP server.
//!
//! The fixture is both the authorization server and the protected resource.
//! It publishes metadata, registers clients, and issues tokens named
//! `atok-<n>` and `rtok-<n>`; every refresh rotates both. Tests log in through
//! the pasted-redirect path, so no browser is involved.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::Path,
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
    expires_in: u64,
    refresh_mode: RefreshMode,
    registrations: u32,
    refresh_tokens_seen: Vec<String>,
    /// The `Authorization` header of the last token request.
    token_auth: Option<String>,
}

type Shared = Arc<Mutex<AuthState>>;

struct Fixture {
    config: TempDir,
    state: TempDir,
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
        expires_in: 3600,
        refresh_mode: RefreshMode::Rotate,
        registrations: 0,
        refresh_tokens_seen: Vec::new(),
        token_auth: None,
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
        auth,
    }
}

async fn require_token(State(auth): State<Shared>, request: Request, next: Next) -> Response {
    let (accepted, base) = {
        let auth = auth.lock().unwrap();
        let token = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().unwrap().strip_prefix("Bearer "));
        (
            token.is_some_and(|token| auth.access.contains(token)),
            auth.base.clone(),
        )
    };
    match accepted {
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
    let base = auth.lock().unwrap().base.clone();
    Json(json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "scopes_supported": ["mcp"],
    }))
}

async fn authorization_server(State(auth): State<Shared>) -> Json<Value> {
    let base = auth.lock().unwrap().base.clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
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
            // The code from the test's redirect, with a PKCE verifier.
            if form.get("code").map(String::as_str) != Some("the-code")
                || form.get("code_verifier").is_none_or(String::is_empty)
            {
                return invalid_grant();
            }
        }
        "refresh_token" => {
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
                RefreshMode::Rotate if presented != format!("rtok-{}", auth.generation) => {
                    return invalid_grant();
                }
                RefreshMode::Rotate => {}
            }
        }
        _ => return invalid_grant(),
    }
    auth.generation += 1;
    let access = format!("atok-{}", auth.generation);
    auth.access.insert(access.clone());
    Json(json!({
        "access_token": access,
        "token_type": "Bearer",
        "expires_in": auth.expires_in,
        "refresh_token": format!("rtok-{}", auth.generation),
        "scope": "mcp",
    }))
    .into_response()
}

/// Encrypts `yaml` into the config's secrets file with a throwaway age key.
/// Returns false, so the caller can skip, when sops or age-keygen is missing.
fn write_secrets(config: &Path, yaml: &str) -> bool {
    let key = config.join("age.key");
    let keygen = match std::process::Command::new("age-keygen")
        .arg("-o")
        .arg(&key)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping: age-keygen is not on PATH");
            return false;
        }
        Err(error) => panic!("{error}"),
    };
    assert!(keygen.status.success(), "{keygen:?}");
    let stderr = String::from_utf8(keygen.stderr).unwrap();
    let public = stderr.split("Public key: ").nth(1).unwrap().trim();

    let path = config.join("secrets.sops.yml");
    fs::write(&path, yaml).unwrap();
    let sops = match std::process::Command::new("sops")
        .args(["--encrypt", "--in-place", "--age", public])
        .arg(&path)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping: sops is not on PATH");
            return false;
        }
        Err(error) => panic!("{error}"),
    };
    assert!(sops.status.success(), "{sops:?}");
    true
}

fn command(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    command
        .env("MFLEET_CONFIG_DIR", fixture.config.path())
        .env("MFLEET_STATE_DIR", fixture.state.path())
        .env("NO_PROXY", "127.0.0.1")
        .env("SOPS_AGE_KEY_FILE", fixture.config.path().join("age.key"))
        .env_remove("SOPS_AGE_KEY")
        // `true` stands in for the browser.
        .env("BROWSER", "true")
        .arg("connector")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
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

async fn run(fixture: &Fixture, args: &[&str], code: i32) -> Output {
    let output = command(fixture, args).output().await.unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
    assert_no_token(&output);
    output
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Runs `login`, reads the authorization URL it prints, and pastes the
/// redirect a browser would end up on.
async fn login(fixture: &Fixture, code: i32) -> Output {
    let mut child = command(fixture, &["login", "test"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut printed = String::new();
    let url = loop {
        let mut line = String::new();
        assert_ne!(
            stderr.read_line(&mut line).await.unwrap(),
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
    assert!(!query["code_challenge"].is_empty());
    assert_eq!(query["scope"], "mcp");
    let redirect = format!(
        "{}?code=the-code&state={}\n",
        query["redirect_uri"], query["state"]
    );
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"not a url\n").await.unwrap();
    stdin.write_all(redirect.as_bytes()).await.unwrap();

    stderr.read_to_string(&mut printed).await.unwrap();
    let mut output = child.wait_with_output().await.unwrap();
    output.stderr = printed.into_bytes();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_no_token(&output);
    output
}

const PAYLOAD: &str = r#"{"message":"hi"}"#;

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
        stderr.contains("That is not the redirect address"),
        "{stderr}"
    );
    assert_eq!(fixture.with(|auth| auth.registrations), 1);

    let tokens = fixture.state.path().join("tokens.sops.yml");
    let stored = fs::read_to_string(&tokens).unwrap();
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
        stdout.contains("Auth: oauth\nLogin: access token expired, will refresh\nReachable: yes\n"),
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
        let output = child.wait_with_output().await.unwrap();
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
        stdout.contains(
            "Auth: oauth\n  Client ID: preregistered\n  Client secret: ${secret:app.secret}\n"
        ),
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
async fn login_accepts_the_loopback_redirect() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let mut child = command(&fixture, &["login", "test"]).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let url = loop {
        let mut line = String::new();
        assert_ne!(stderr.read_line(&mut line).await.unwrap(), 0);
        if let Some(url) = line.trim().strip_prefix("http") {
            break url::Url::parse(&format!("http{url}")).unwrap();
        }
    };
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    let redirect = url::Url::parse(&query["redirect_uri"]).unwrap();
    let address = format!(
        "{}:{}",
        redirect.host_str().unwrap(),
        redirect.port().unwrap()
    );
    // Requests for other paths, such as a favicon, get a 404.
    let other = http_get(&address, "/favicon.ico").await;
    assert!(other.starts_with("HTTP/1.1 404"), "{other}");
    let path = format!("{}?code=the-code&state={}", redirect.path(), query["state"]);
    let answer = http_get(&address, &path).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with("You can close this tab."), "{answer}");

    let output = child.wait_with_output().await.unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(text(&output.stdout), "Logged in to test.\n");
    run(&fixture, &["call", "test", "echo", PAYLOAD], 0).await;
}

async fn http_get(address: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    answer
}

#[tokio::test]
async fn refused_login_reports_the_server_error() {
    let fixture = serve("auth: oauth\n").await;
    if !write_secrets(fixture.config.path(), "unused: x\n") {
        return;
    }
    let mut child = command(&fixture, &["login", "test"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut printed = String::new();
    while !printed.contains("/authorize?") {
        assert_ne!(stderr.read_line(&mut printed).await.unwrap(), 0);
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"http://127.0.0.1:1/callback?error=access_denied\n")
        .await
        .unwrap();
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).await.unwrap();
    let status = child.wait().await.unwrap();
    assert_eq!(status.code(), Some(5), "{rest}");
    assert!(
        rest.ends_with("\nerror: the authorization server refused the login (access_denied)\n"),
        "{rest}"
    );
}
