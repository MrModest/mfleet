//! The gateway end to end: the real binary as the server and as the client,
//! each with its own directories, in front of an MCP server in this process.

mod support;

use std::{
    fs,
    path::Path,
    process::{Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Redirect},
    routing::any,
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
use support::{
    ClientHost, Gateway, all_text, client_entry, mfleet, stderr, stdout, token_hash, write_clients,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};

const TOKEN: &str = "mfg_test-client-token";
const PAYLOAD: &str = r#"{"message":"hi"}"#;

/// Counts requests, and holds calls of the `slow` tool until released.
#[derive(Clone)]
struct Upstream {
    requests: Arc<AtomicUsize>,
    slow_started: Arc<Semaphore>,
    release_slow: Arc<Semaphore>,
    url: String,
}

impl ServerHandler for Upstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({"type": "object", "properties": {"message": {"type": "string"}}});
        let schema = schema.as_object().unwrap();
        Ok(ListToolsResult::with_all_items(vec![
            Tool::new(
                "echo",
                "Echo a message.\nWith a second line.",
                schema.clone(),
            ),
            Tool::new("slow", "Wait.", schema.clone()),
        ]))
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
        let result = match request.name.as_ref() {
            "echo" => {
                let mut result = CallToolResult::structured(json!({"message": message}));
                result.content = vec![
                    ContentBlock::text(message),
                    ContentBlock::image("YWJj", "image/png"),
                ];
                result
            }
            "slow" => {
                self.slow_started.add_permits(1);
                self.release_slow.acquire().await.unwrap().forget();
                CallToolResult::success(vec![ContentBlock::text("slow done")])
            }
            "fail" => CallToolResult::error(vec![ContentBlock::text("tool failed")]),
            _ => return Err(ErrorData::invalid_params("unknown tool", None)),
        };
        Ok(result.into())
    }
}

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

async fn upstream() -> Upstream {
    let mut upstream = Upstream {
        requests: Arc::default(),
        slow_started: Arc::new(Semaphore::new(0)),
        release_slow: Arc::new(Semaphore::new(0)),
        url: String::new(),
    };
    let handler = upstream.clone();
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let requests = Arc::clone(&upstream.requests);
    let app = Router::new()
        .nest_service("/mcp", service.clone())
        .nest_service("/s/cred-path/mcp", service)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            requests.fetch_add(1, Ordering::SeqCst);
            next.run(request)
        }));
    upstream.url = format!("{}/mcp", serve(app).await);
    upstream
}

/// Forwards to `upstream`, but answers `tools/list` with an error that quotes
/// the path, and drops the connection on `tools/call`.
async fn reject_tool_requests(upstream: Upstream) -> String {
    let service = StreamableHttpService::new(
        move || Ok(upstream.clone()),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let app = Router::new()
        .nest_service("/s/cred-path/mcp", service)
        .layer(middleware::from_fn(async |request: Request, next: Next| {
            let (parts, body) = request.into_parts();
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let message: Value = serde_json::from_slice(&body).unwrap_or_default();
            if message["method"] == "tools/list" {
                let quoted = format!("Cannot POST {}", parts.uri.path());
                let error = json!({"code": -32000, "message": quoted});
                let reply = json!({"jsonrpc": "2.0", "id": message["id"], "error": error});
                return axum::Json(reply).into_response();
            }
            assert_ne!(message["method"], "tools/call", "this drops the connection");
            next.run(Request::from_parts(parts, body.into())).await
        }));
    serve(app).await
}

impl Upstream {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn yaml(&self) -> String {
        format!("type: mcp\nurl: {}\n", self.url)
    }
}

/// The gateway host's config directory, with one client that has `TOKEN`.
fn gateway_host(connectors: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("connectors")).unwrap();
    for (name, yaml) in connectors {
        write_connector(dir.path(), name, yaml);
    }
    write_clients(dir.path(), &[client_entry("alpha", TOKEN)]);
    dir
}

fn write_connector(config: &Path, name: &str, yaml: &str) {
    fs::write(config.join(format!("connectors/{name}.yml")), yaml).unwrap();
}

async fn start(host: &TempDir, args: &[&str]) -> Gateway {
    let dir = host.path();
    let mut command = mfleet(dir, &dir.join("state"), &dir.join("cache"));
    command.current_dir(dir);
    Gateway::start(command, args).await
}

#[tokio::test]
async fn gateway_connectors_behave_like_local_ones() {
    let upstream = upstream().await;
    let yaml = format!(
        "{}metadata:\n  source: https://example.com/mail\n",
        upstream.yaml()
    );
    let host = gateway_host(&[("mail", &yaml)]);
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    // The same server, once through the gateway and once directly.
    client.gateway_connector("inbox", "mail");
    client.connector("direct", &upstream.yaml());

    let list = client.run(&["list"], 0).await;
    assert_eq!(stdout(&list), "direct\ninbox\n");
    assert_eq!(upstream.requests(), 0);

    for (args, code) in [
        (&["echo", PAYLOAD][..], 0),
        (&["echo", PAYLOAD, "--json"], 0),
        (&["fail", "{}"], 1),
        (&["fail", "{}", "--json"], 1),
        (&["echo", "--help"], 0),
        (&["missing", "--help"], 2),
        (&["echo", "[]"], 2),
    ] {
        let direct = client
            .run(&[&["call", "direct"], args].concat(), code)
            .await;
        let remote = client.run(&[&["call", "inbox"], args].concat(), code).await;
        assert_eq!(all_text(&remote), all_text(&direct), "{args:?}");
    }
    let unknown = client.run(&["call", "inbox", "missing", "{}"], 4).await;
    assert!(
        stderr(&unknown).starts_with("error: on the gateway: MCP tool request failed: "),
        "{unknown:?}"
    );

    let show = stdout(&client.run(&["show", "inbox", "--refresh"], 0).await);
    assert_eq!(
        show,
        format!(
            "File: {}\nType: gateway\nGateway: {}\nConnector on the gateway: mail\nGateway reachable: yes\nType on the gateway: mcp (http)\nMetadata: source (mfleet connector show inbox --metadata=full)\nURL, without path and query: {}\nTools:\n  echo  Echo a message.\n  slow  Wait.\n",
            client.dir.path().join("connectors/inbox.yml").display(),
            gateway.address,
            upstream.url.trim_end_matches("/mcp")
        )
    );
    let source = client.run(&["show", "inbox", "--metadata=source"], 0).await;
    assert_eq!(stdout(&source), "https://example.com/mail\n");
    let missing = client
        .run(&["show", "inbox", "--metadata=prerequisites"], 0)
        .await;
    assert_eq!(
        stderr(&missing),
        "Connector \"inbox\" has no prerequisites metadata.\n"
    );

    let search = client
        .run(&["search", "echo", "--json", "--refresh"], 0)
        .await;
    let report: Value = serde_json::from_slice(&search.stdout).unwrap();
    let found: Vec<_> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| (result["connector"].as_str().unwrap(), &result["tool"]))
        .collect();
    assert_eq!(
        found,
        [("direct", &json!("echo")), ("inbox", &json!("echo"))]
    );
    assert_eq!(report["problems"], json!([]));

    let log = gateway.logged("operation=metadata").await;
    assert!(
        log.contains("client=\"alpha\" operation=call connector=\"mail\" outcome=ok duration_ms="),
        "{log}"
    );
    assert!(!log.contains("hi") && !log.contains("echo"), "{log}");
}

/// Changes a client's cached tool list for a connector.
fn edit_cache(client: &ClientHost, name: &str, change: impl FnOnce(&mut Value)) {
    let file = format!("cache/connector-tools-v1/{name}.json");
    let file = client.dir.path().join(file);
    let mut entry = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    change(&mut entry);
    fs::write(file, entry.to_string()).unwrap();
}

#[tokio::test]
async fn cached_tools_need_no_gateway_and_refresh_does() {
    let upstream = upstream().await;
    let host = gateway_host(&[("mail", &upstream.yaml())]);
    let mut gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    client.gateway_connector("inbox", "mail");

    // Search fills the cache with whole tools, so help needs no request.
    client.run(&["search", "echo"], 0).await;
    let before = upstream.requests();
    let show = stdout(&client.run(&["show", "inbox"], 0).await);
    assert!(show.contains("Tools (cached "), "{show}");
    assert!(show.contains(" ago; --refresh fetches them again):\n  echo  Echo a message.\n"));
    client.run(&["call", "inbox", "echo", "--help"], 0).await;
    client.run(&["search", "echo"], 0).await;
    assert_eq!(upstream.requests(), before);
    client.run(&["search", "echo", "--refresh"], 0).await;
    assert!(upstream.requests() > before);
    // Help for a tool that is newer than the cached list fetches the list.
    edit_cache(&client, "inbox", |entry| {
        let tools = entry["tools"].as_array_mut().unwrap();
        tools.retain(|tool| tool["name"] != "echo");
        assert_eq!(tools.len(), 1);
    });
    let before = upstream.requests();
    client.run(&["call", "inbox", "echo", "--help"], 0).await;
    assert!(upstream.requests() > before);
    let before = upstream.requests();
    let show = stdout(&client.run(&["show", "inbox", "--refresh"], 0).await);
    assert!(show.contains("\nTools:\n"), "{show}");
    assert!(upstream.requests() > before);
    let before = upstream.requests();
    client
        .run(&["call", "inbox", "echo", "--help", "--refresh"], 0)
        .await;
    assert!(upstream.requests() > before);
    // The gateway keeps no copy of its own.
    assert!(!host.path().join("cache").exists());

    gateway.signal("-TERM").await;
    assert_eq!(gateway.wait().await.code(), Some(0));
    let help = client.run(&["call", "inbox", "echo", "--help"], 0).await;
    assert!(stdout(&help).contains("With a second line.\n\nInput schema:\n"));
    client.run(&["search", "echo"], 0).await;

    let unreachable = format!("could not reach the gateway {}: ", gateway.address);
    for args in [
        &["call", "inbox", "echo", "--help", "--refresh"][..],
        &["call", "inbox", "echo", PAYLOAD],
        &["show", "inbox"],
        &["show", "inbox", "--metadata=full"],
    ] {
        let output = client.run(args, 4).await;
        assert!(stderr(&output).contains(&unreachable), "{output:?}");
        assert!(!stderr(&output).contains("may have run"), "{output:?}");
    }
    let show = client.run(&["show", "inbox"], 4).await;
    assert!(stdout(&show).ends_with("Gateway reachable: no\n"));
    // A failed refresh is reported next to the cached matches.
    let search = client
        .run(&["search", "echo", "--refresh", "--json"], 0)
        .await;
    let report: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(report["results"][0]["connector"], "inbox");
    let problem = &report["problems"][0];
    assert_eq!(problem["kind"], "unreachable");
    assert_eq!(problem["fix"], "mfleet connector show inbox");
    assert!(problem["reason"].as_str().unwrap().contains(&unreachable));
    assert!(problem["cached_age_seconds"].is_u64());
    let search = client.run(&["search", "echo", "--refresh"], 0).await;
    assert!(
        stdout(&search).contains("    Used cached tools ("),
        "{search:?}"
    );
    edit_cache(&client, "inbox", |entry| entry["fetched_at"] = json!(1));
    let search = client.run(&["search", "echo"], 0).await;
    assert!(
        stdout(&search).contains("    Used stale cached tools ("),
        "{search:?}"
    );
    fs::remove_dir_all(client.dir.path().join("cache")).unwrap();
    let search = client.run(&["search", "echo"], 4).await;
    assert!(stdout(&search).contains("  inbox: could not reach the gateway"));
}

#[tokio::test]
async fn a_slow_call_does_not_delay_others() {
    let (one, two) = (upstream().await, upstream().await);
    let host = gateway_host(&[("one", &one.yaml()), ("two", &two.yaml())]);
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    client.gateway_connector("one", "one");
    client.gateway_connector("two", "two");

    let mut slow = client
        .command(&["call", "one", "slow", "{}"])
        .spawn()
        .unwrap();
    let started = timeout(Duration::from_secs(30), one.slow_started.acquire()).await;
    started.unwrap().unwrap().forget();
    // The slow call is now inside its tool and stays there until released,
    // so these can only finish if they do not wait for it.
    let args = |name| ["call", name, "echo", PAYLOAD];
    let (a, b, c) = (args("one"), args("two"), args("two"));
    let quick = tokio::join!(client.run(&a, 0), client.run(&b, 0), client.run(&c, 0));
    for output in [quick.0, quick.1, quick.2] {
        assert_eq!(stdout(&output), "hi\n");
    }
    assert!(slow.try_wait().unwrap().is_none());
    one.release_slow.add_permits(1);
    let output = timeout(Duration::from_secs(30), slow.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stdout(&output), "slow done\n");
}

/// Sends a request to the gateway and returns the status and body.
async fn get(
    gateway: &Gateway,
    route: &str,
    token: Option<&str>,
    forwarded: Option<&str>,
) -> (StatusCode, String) {
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut request = client.get(format!("{}{route}", gateway.address));
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if let Some(forwarded) = forwarded {
        request = request.header("x-forwarded-for", forwarded);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    // Nothing but the date may tell one rejection from another.
    if status == StatusCode::UNAUTHORIZED {
        let mut names: Vec<_> = response
            .headers()
            .keys()
            .map(|name| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["content-length", "date"]);
    }
    (status, response.text().await.unwrap())
}

/// Calls a tool without the checks and redaction of the real client.
async fn post_call(
    gateway: &Gateway,
    connector: &str,
    body: String,
) -> reqwest::Result<reqwest::Response> {
    reqwest::Client::builder()
        .no_proxy()
        .build()?
        .post(format!(
            "{}/v1/connectors/{connector}/call",
            gateway.address
        ))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
}

const EX: &str = "/v1/connectors/ex/metadata";
const EXAMPLE: &str = "type: builtin\nbuiltin: example\n";

#[tokio::test]
async fn every_rejection_looks_the_same_and_is_logged_with_its_reason() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let entry = |name: &str, extra: &str, address: &str| {
        format!(
            "  - name: {name}\n    token_hash: {}\n    allowed_ips: [{address}]\n{extra}",
            token_hash(name)
        )
    };
    write_clients(
        host.path(),
        &[
            entry(
                "good",
                "    expires_at: 2999-01-01T00:00:00Z\n",
                "127.0.0.0/8",
            ),
            entry(
                "expired",
                "    expires_at: 2020-01-01T00:00:00Z\n",
                "127.0.0.1",
            ),
            entry("elsewhere", "", "192.0.2.10, 198.51.100.0/24"),
        ],
    );
    let gateway = start(&host, &[]).await;
    assert_eq!(
        get(&gateway, EX, Some("good"), None).await.0,
        StatusCode::OK
    );
    let rejected = (StatusCode::UNAUTHORIZED, String::new());
    for (token, forwarded, reason) in [
        (
            None,
            None,
            "client=- peer=127.0.0.1 outcome=rejected reason=\"no bearer token\"",
        ),
        (
            Some("wrong"),
            None,
            "client=- peer=127.0.0.1 outcome=rejected reason=\"unknown token\"",
        ),
        (
            Some("expired"),
            None,
            "client=\"expired\" peer=127.0.0.1 outcome=rejected reason=\"token expired at 2020-01-01T00:00:00+00:00\"",
        ),
        (
            Some("elsewhere"),
            None,
            "client=\"elsewhere\" peer=127.0.0.1 outcome=rejected reason=\"address 127.0.0.1 is not in allowed_ips\"",
        ),
        // No proxy is trusted, so anyone could have written this header.
        (
            Some("elsewhere"),
            Some("192.0.2.10"),
            "address 127.0.0.1 is not in allowed_ips",
        ),
    ] {
        assert_eq!(get(&gateway, EX, token, forwarded).await, rejected);
        gateway.logged(reason).await;
    }
    // A stranger learns nothing about routes either.
    assert_eq!(get(&gateway, "/nope", None, None).await, rejected);
    assert_eq!(
        get(&gateway, "/nope", Some("good"), None).await.0,
        StatusCode::NOT_FOUND
    );
    // Known routes with the wrong method are logged too.
    for (route, method, allowed) in [
        (EX, reqwest::Method::POST, "GET,HEAD"),
        ("/v1/connectors/ex/call", reqwest::Method::GET, "POST"),
    ] {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = client.request(method, format!("{}{route}", gateway.address));
        let response = request.bearer_auth("good").send().await.unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()["allow"], allowed);
    }
    let line = "client=\"good\" operation=- connector=\"-\" outcome=method_not_allowed";
    let log = gateway.logged(line).await;
    assert_eq!(log.matches(line).count(), 2, "{log}");
    // A forged header does not lock out or replace the real address.
    let (status, _) = get(&gateway, EX, Some("good"), Some("192.0.2.10")).await;
    assert_eq!(status, StatusCode::OK);
    let log = gateway.logged("unknown_route").await;
    assert!(!log.contains("wrong") && !log.contains(&token_hash("wrong")));

    let proxied = start(
        &host,
        &[
            "--trusted-proxy",
            "127.0.0.1",
            "--trusted-proxy",
            "203.0.113.0/24",
        ],
    )
    .await;
    for (token, forwarded, status) in [
        ("elsewhere", Some("192.0.2.10"), StatusCode::OK),
        ("elsewhere", Some("192.0.2.10, 203.0.113.7"), StatusCode::OK),
        ("elsewhere", Some("::ffff:198.51.100.9"), StatusCode::OK),
        // The client wrote the left part; the proxy added the right one.
        (
            "elsewhere",
            Some("192.0.2.10, 192.0.2.99"),
            StatusCode::UNAUTHORIZED,
        ),
        ("elsewhere", Some("junk"), StatusCode::UNAUTHORIZED),
        ("elsewhere", Some("203.0.113.7"), StatusCode::UNAUTHORIZED),
        ("elsewhere", None, StatusCode::UNAUTHORIZED),
        ("good", None, StatusCode::OK),
        ("good", Some("192.0.2.10"), StatusCode::UNAUTHORIZED),
    ] {
        let (actual, _) = get(&proxied, EX, Some(token), forwarded).await;
        assert_eq!(actual, status, "{token} {forwarded:?}");
    }
    proxied.logged("malformed X-Forwarded-For header").await;
    proxied
        .logged("X-Forwarded-For names only trusted proxies")
        .await;
}

#[tokio::test]
async fn a_generated_token_works_until_its_entry_is_removed() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let dir = host.path();
    let output = mfleet(dir, &dir.join("state"), &dir.join("cache"))
        .args(["service", "gateway", "token", "generate", "ai: \"sandbox\""])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let printed = stdout(&output);
    let token = printed
        .lines()
        .find(|line| line.starts_with("mfg_"))
        .unwrap()
        .to_owned();
    let entry = &printed[printed.find("  - name:").unwrap()..];
    assert!(!entry.contains(&token));
    let entry = entry.replace("[192.0.2.1]", "[127.0.0.1]");
    write_clients(dir, std::slice::from_ref(&entry));

    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, &token) else {
        return;
    };
    client.gateway_connector("ex", "ex");
    let call = &["call", "ex", "echo", r#"{"text":"hi"}"#];
    client.run(call, 0).await;
    gateway.logged("client=\"ai: \\\"sandbox\\\"\"").await;

    // The running gateway applies every edit to the next request.
    write_clients(dir, &[client_entry("other", "other")]);
    let output = client.run(call, 3).await;
    assert!(
        stderr(&output).starts_with(&format!(
            "error: the gateway {} rejected this client (HTTP 401)\n  Check: gateway.token",
            gateway.address
        )),
        "{output:?}"
    );
    let search = client.run(&["search", "echo"], 3).await;
    assert!(
        stdout(&search).contains("rejected this client"),
        "{search:?}"
    );
    write_clients(dir, std::slice::from_ref(&entry));
    client.run(call, 0).await;

    // One bad entry rejects everyone, and only the log says why.
    write_clients(dir, &[entry.clone(), entry.clone()]);
    client.run(call, 3).await;
    gateway.logged("is listed twice").await;
    fs::remove_file(dir.join("clients.yml")).unwrap();
    client.run(call, 3).await;
    gateway.logged("could not read").await;
    write_clients(dir, &[entry]);
    client.run(call, 0).await;

    let output = mfleet(dir, dir, dir)
        .args(["service", "gateway", "token", "generate", ""])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
}

/// Writes a grant for `echo`, as `connector access` would on the gateway host.
fn grant(host: &TempDir, connector: &str, token: &str) {
    let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
    fs::create_dir_all(host.path().join("state")).unwrap();
    fs::write(
        host.path().join("state/access-tokens.yml"),
        format!(
            "{digest}:\n  connector: {connector}\n  tools: [echo]\n  created_at: 2020-01-01T00:00:00Z\n  expires_at: 2999-01-01T00:00:00Z\n"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn the_gateway_enforces_access_tokens_before_contacting_the_server() {
    let upstream = upstream().await;
    let host = gateway_host(&[(
        "mail",
        &format!("{}require_access_token: true\n", upstream.yaml()),
    )]);
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    client.gateway_connector("inbox", "mail");
    let access_token = "mfa_test-access-token";
    grant(&host, "mail", access_token);

    let wait = "Never run `mfleet connector access` yourself. Raise the issue with the user and wait for the token. The user creates one with `mfleet connector access mail` on the gateway host.";
    for (args, reason) in [
        (
            &["echo", PAYLOAD][..],
            "inbox needs an access token from the user.",
        ),
        (
            &["echo", PAYLOAD, "--access-token", "mfa_wrong"],
            "inbox needs an access token from the user.",
        ),
        (
            &["slow", "{}", "--access-token", access_token],
            "The access token for inbox does not allow this tool.",
        ),
    ] {
        let output = client.run(&[&["call", "inbox"], args].concat(), 5).await;
        assert_eq!(stderr(&output), format!("error: {reason} {wait}\n"));
    }
    // The local file cannot switch the check off.
    client.connector(
        "weaker",
        "type: gateway\nconnector: mail\nrequire_access_token: false\n",
    );
    client.run(&["call", "weaker", "echo", PAYLOAD], 3).await;
    assert_eq!(upstream.requests(), 0);

    // The server quotes the token back, and the gateway redacts it.
    let quoted = format!(r#"{{"message":"got {access_token}"}}"#);
    let output = client
        .run(
            &[
                "call",
                "inbox",
                "echo",
                &quoted,
                "--access-token",
                access_token,
            ],
            0,
        )
        .await;
    assert_eq!(stdout(&output), "got [redacted]\n");
    // The client redacts it too, so look at the response itself.
    let request = json!({
        "tool": "echo",
        "arguments": {"message": access_token},
        "access_token": access_token,
    });
    let response = post_call(&gateway, "mail", request.to_string()).await;
    let body = response.unwrap().text().await.unwrap();
    assert!(
        body.contains("[redacted]") && !body.contains(access_token),
        "{body}"
    );
    let show = client.run(&["show", "inbox"], 0).await;
    assert!(stdout(&show).contains("\nTool calls require an access token.\n"));
    let log = gateway.logged("outcome=tool_not_allowed").await;
    assert!(log.contains("outcome=access_token_required"), "{log}");
    assert!(!log.contains("mfa_"), "{log}");
}

fn python3_available() -> bool {
    let found = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok();
    if !found {
        eprintln!("skipping: python3 is not on PATH");
    }
    found
}

const STDIO_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/stdio_server.py"
);

/// Every regular file below `dir`, except the encrypted secrets and their key.
fn written_files(dir: &Path) -> String {
    let mut text = String::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            text.push_str(&written_files(&path));
        } else {
            text.push_str(&String::from_utf8_lossy(&fs::read(&path).unwrap()));
        }
    }
    text
}

#[tokio::test]
async fn clients_never_receive_a_credential() {
    if !python3_available() {
        return;
    }
    let upstream = upstream().await;
    let http = format!(
        "type: mcp\nurl: {}/s/cred-path/mcp?session=cred-query\nheaders:\n  Authorization: Bearer cred-bearer\n  X-Custom: cred-header\n  X-Secret: ${{secret:mail.token}}\n",
        upstream.url.trim_end_matches("/mcp")
    );
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let quoting = reject_tool_requests(upstream.clone()).await;
    let in_path = |origin: &str| format!("type: mcp\nurl: {origin}/s/cred-path/mcp\n");
    let stdio = format!(
        "type: mcp\ncommand: python3\nargs: ['{STDIO_FIXTURE}', normal, cred-arg]\nenv:\n  API_KEY: cred-env\n  TEST_TOKEN: ${{secret:mail.token}}\n"
    );
    let host = gateway_host(&[
        ("http", &http),
        ("stdio", &stdio),
        ("dead", &in_path(&dead)),
        ("quoting", &in_path(&quoting)),
        // Parse errors can quote the line they are about.
        (
            "invalid",
            "type: mcp\nurl: https://example.com\nheaders: cred-invalid\n",
        ),
        (
            "scheme",
            "type: mcp\nurl: https://user:cred-userinfo@${secret:mail.token}/x\n",
        ),
    ]);
    if !support::write_secrets(host.path(), "mail:\n  token: cred-secret\n") {
        return;
    }
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    let mut received = String::new();
    for (name, code) in [
        ("http", 0),
        ("stdio", 0),
        ("dead", 4),
        ("quoting", 4),
        ("invalid", 3),
        ("scheme", 3),
    ] {
        client.gateway_connector(name, name);
        for route in ["", "/metadata", "/tools"] {
            let route = format!("/v1/connectors/{name}{route}");
            received += &get(&gateway, &route, Some(TOKEN), None).await.1;
        }
        for args in [&["show", name][..], &["show", name, "--refresh"]] {
            received += &all_text(&client.run(args, code).await);
        }
    }
    let output = client.run(&["call", "dead", "echo", "{}"], 4).await;
    assert_eq!(
        stderr(&output),
        format!(
            "error: on the gateway: could not connect to {dead}: error sending request (connection refused)\n"
        )
    );
    let output = client.run(&["call", "quoting", "echo", "{}"], 4).await;
    assert!(
        stderr(&output).contains(&format!("for url ({quoting})")),
        "{output:?}"
    );
    received += &all_text(&output);
    let quoted = r#"{"message":"cred-secret cred-bearer"}"#;
    let output = client.run(&["call", "http", "echo", quoted], 0).await;
    assert_eq!(stdout(&output), "[redacted] [redacted]\n");
    // This tool quotes its secret and reports an error.
    let output = client.run(&["call", "stdio", "stdio_echo", "{}"], 1).await;
    assert_eq!(stdout(&output), "env correct: False; [redacted]\n");
    for args in [
        &["call", "stdio", "stdio_echo", "--help"][..],
        &["search", "echo"],
        &["search", "echo", "--json", "--refresh"],
    ] {
        received += &all_text(&client.run(args, 0).await);
    }
    // The names are there, so the checks above looked at real output.
    for expected in [
        "Header names: Authorization, X-Custom, X-Secret\n",
        "Cannot POST [path]",
        "Environment names: API_KEY, TEST_TOKEN\n",
        "Type on the gateway: mcp (stdio)\n",
        "Echo over stdio. [redacted]",
        "the file of connector \"invalid\" is invalid or unreadable",
        "run on the gateway host: mfleet connector show invalid",
    ] {
        assert!(received.contains(expected), "{expected:?} in {received}");
    }
    assert!(!received.contains("cred-"), "{received}");
    assert!(!written_files(&client.dir.path().join("cache")).contains("cred-"));
    assert!(!client.dir.path().join("state").exists());
    let log = gateway.logged("operation=call").await;
    assert!(!log.contains("cred-") && !log.contains(TOKEN), "{log}");
}

#[tokio::test]
async fn faults_use_the_local_name_and_say_where_the_fix_belongs() {
    let host = gateway_host(&[
        (
            "mail",
            "type: mcp\nurl: https://example.com/${secret:mail.path}\n",
        ),
        (
            "tool",
            "type: mcp\ncommand: mfleet-no-such-command\nmetadata:\n  prerequisites: Install it.\n",
        ),
        ("chain", "type: gateway\nconnector: mail\n"),
    ]);
    let dir = host.path();
    fs::write(dir.join("outside.yml"), EXAMPLE).unwrap();
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    for (name, connector) in [("m", "mail"), ("t", "tool"), ("c", "chain"), ("n", "nope")] {
        client.gateway_connector(name, connector);
    }
    let error = async |name: &str| stderr(&client.run(&["call", name, "x", "{}"], 3).await);

    let sops = format!("sops {}", dir.join("secrets.sops.yml").display());
    let message = error("m").await;
    assert!(message.starts_with("error: on the gateway: secret \"mail.path\" is referenced"));
    assert!(
        message.ends_with(&format!("\n  run on the gateway host: {sops}\n")),
        "{message}"
    );
    let message = error("t").await;
    assert!(message.contains("command not found"), "{message}");
    assert!(
        message.ends_with("\n  Prerequisites on the gateway host:\n  Install it.\n"),
        "{message}"
    );
    assert!(error("c").await.contains("gateways cannot be chained"));
    let missing = format!("the gateway {} has no connector \"nope\"", gateway.address);
    let check = format!(
        "  Check: `connector` in {}\n",
        client.dir.path().join("connectors/n.yml").display()
    );
    assert_eq!(error("n").await, format!("error: {missing}\n{check}"));
    // The gateway answered, so it is reachable.
    let show = client.run(&["show", "n"], 3).await;
    assert!(
        stdout(&show).ends_with("Gateway reachable: yes\n"),
        "{show:?}"
    );
    assert_eq!(stderr(&show), format!("error: {missing}\n{check}"));

    let search = client.run(&["search", "x"], 3).await;
    let text = stdout(&search);
    assert!(text.contains(&format!("  n: {missing} {check}")), "{text}");
    assert!(text.contains("  m: on the gateway: secret"), "{text}");
    assert!(
        text.contains(&format!("    Run on the gateway host: {sops}\n")),
        "{text}"
    );
    assert!(
        text.contains("    Check: mfleet connector show t --metadata=prerequisites\n"),
        "{text}"
    );

    // Logins and grants live on the gateway host.
    for command in ["login", "logout"] {
        let output = client.run(&[command, "m"], 3).await;
        assert!(
            stderr(&output).ends_with(&format!(
                "\n  run on the gateway host: mfleet connector {command} mail\n"
            )),
            "{output:?}"
        );
    }
    if python3_available() {
        let output = support::mfleet(client.dir.path(), client.dir.path(), client.dir.path());
        let binary = output.as_std().get_program().to_owned();
        let output = tokio::process::Command::new("python3")
            .arg(STDIO_FIXTURE.replace("stdio_server", "with_terminal"))
            .arg("io")
            .arg(binary)
            .args(["connector", "access", "m"])
            .env("MFLEET_CONFIG_DIR", client.dir.path())
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(stderr(&output).contains("mfleet connector access mail"));
    }

    // A name in the URL cannot leave the connectors directory.
    for name in ["..%2Foutside", "%2Fetc%2Fpasswd", "a%00b", "%FF"] {
        let route = format!("/v1/connectors/{name}/metadata");
        let (status, body) = get(&gateway, &route, Some(TOKEN), None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
    }
}

#[tokio::test]
async fn invalid_client_configuration_is_a_config_error() {
    let Some(client) = ClientHost::new("https://mfleet.example.com", TOKEN) else {
        return;
    };
    client.gateway_connector("ex", "ex");
    let good = "${secret:gateway.token}";
    for (yaml, expected) in [
        (String::new(), "has no `gateway` section"),
        (
            "gateway:\n  host: https://mfleet.example.com\n  token: mfg_literal\n".into(),
            "must be exactly one ${secret:...} reference",
        ),
        (
            "gateway:\n  host: https://mfleet.example.com\n  token: 'mfg_literal${secret:a}'\n"
                .into(),
            "must be exactly one ${secret:...} reference",
        ),
        (
            "gateway:\n  host: https://mfleet.example.com\n  token: '${mfg_literal}'\n".into(),
            "must be exactly one ${secret:...} reference",
        ),
        (
            "gateway:\n  host: https://mfleet.example.com\n  token: [mfg_literal]\n".into(),
            "invalid ",
        ),
        (
            format!("gateway:\n  host: http://mfleet.example.com\n  token: {good}\n"),
            "it must use HTTPS",
        ),
        (
            "gateway:\n  host: https://mfleet.example.com\n  token: ${secret:nope}\n".into(),
            "secret \"nope\" not found",
        ),
    ] {
        client.config(&yaml);
        let output = client.run(&["call", "ex", "echo", "{}"], 3).await;
        assert!(stderr(&output).contains(expected), "{yaml}: {output:?}");
        assert!(!all_text(&output).contains("mfg_literal"), "{output:?}");
        // Search names the connector instead of dropping it.
        let search = client.run(&["search", "x"], 3).await;
        assert!(stdout(&search).contains("  ex: "), "{search:?}");
        assert!(!all_text(&search).contains("mfg_literal"), "{search:?}");
    }
}

#[tokio::test]
async fn the_token_never_follows_a_redirect_and_odd_answers_exit_four() {
    let visits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&visits);
    let elsewhere = serve(Router::new().fallback(any(move || async move {
        counter.fetch_add(1, Ordering::SeqCst);
        "[]"
    })))
    .await;
    let fake = serve(
        Router::new()
            .route(
                "/v1/connectors/moved/{*rest}",
                any(move || async move { Redirect::temporary(&elsewhere) }),
            )
            .route(
                "/v1/connectors/html/{*rest}",
                any(|| async { "<p>Sign in</p>" }),
            )
            .route(
                "/v1/connectors/down/{*rest}",
                any(|| async { (StatusCode::BAD_GATEWAY, "bad gateway") }),
            )
            .route(
                "/v1/connectors/json/{*rest}",
                any(|| async {
                    let error = json!({"kind": "error", "message": "proxy timed out"});
                    (StatusCode::BAD_GATEWAY, axum::Json(error))
                }),
            )
            .route(
                "/v1/connectors/quotes/{*rest}",
                any(|headers: axum::http::HeaderMap| async move {
                    let quoted = headers["authorization"].to_str().unwrap().to_owned();
                    let fault = json!({"kind": "connection", "message": quoted});
                    (StatusCode::UNPROCESSABLE_ENTITY, fault.to_string())
                }),
            ),
    )
    .await;
    let Some(client) = ClientHost::new(&fake, TOKEN) else {
        return;
    };
    for (name, expected) in [
        ("moved", "answered HTTP 307"),
        ("html", "did not answer like an mfleet gateway"),
        ("down", "answered HTTP 502"),
        // A proxy's JSON is not a fault, even with a `kind`.
        ("json", "answered HTTP 502"),
        ("quotes", "on the gateway: Bearer [redacted]"),
    ] {
        client.gateway_connector(name, name);
        let output = client.run(&["call", name, "echo", "{}"], 4).await;
        assert!(stderr(&output).contains(expected), "{output:?}");
        // Only these answers leave open whether the tool ran.
        assert_eq!(
            stderr(&output).contains("The tool may have run."),
            ["html", "down", "json"].contains(&name),
            "{output:?}"
        );
    }
    assert_eq!(visits.load(Ordering::SeqCst), 0);
}

/// Plain HTTP is allowed only to loopback. A proxy would get the token in
/// the clear, and it could be on another host.
#[tokio::test]
async fn the_token_never_goes_through_a_proxy_without_tls() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    client.gateway_connector("ex", "ex");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let visits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&visits);
    tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let output = client
        .command(&["call", "ex", "echo", r#"{"text":"hi"}"#])
        .env("HTTP_PROXY", &proxy)
        .env("http_proxy", &proxy)
        // The shared helper sets it, which would hide the problem.
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .await
        .unwrap();
    assert_eq!(visits.load(Ordering::SeqCst), 0, "{output:?}");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "hi\n");
}

#[tokio::test]
async fn a_call_that_loses_its_connection_says_the_tool_may_have_run() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !String::from_utf8_lossy(&request).contains(r#""tool":"echo""#) {
                if stream.read_buf(&mut request).await.unwrap() == 0 {
                    break;
                }
            }
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    let Some(client) = ClientHost::new(&address, TOKEN) else {
        return;
    };
    client.gateway_connector("ex", "ex");
    let output = client.run(&["call", "ex", "echo", "{}"], 4).await;
    let message = stderr(&output);
    assert!(
        message.starts_with(&format!(
            "error: lost the connection to the gateway {address}: "
        )) && message.ends_with("\n  The tool may have run. Check before you call it again.\n"),
        "{message}"
    );
    // mfleet does not retry on its own either.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn payloads_are_limited_to_sixteen_mebibytes() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let gateway = start(&host, &[]).await;
    let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
        return;
    };
    client.gateway_connector("ex", "ex");
    let call = async |size: usize| -> Output {
        let file = client.dir.path().join("payload");
        fs::write(&file, format!(r#"{{"text":"{}"}}"#, "x".repeat(size))).unwrap();
        client
            .command(&["call", "ex", "echo", "-"])
            .stdin(Stdio::from(fs::File::open(&file).unwrap()))
            .output()
            .await
            .unwrap()
    };
    let output = call(15 * 1024 * 1024).await;
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(output.stdout.len(), 15 * 1024 * 1024 + 1);
    let output = call(16 * 1024 * 1024).await;
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("takes up to 16 MiB"));

    // The server has the same limit for clients that do not check. It may
    // close the connection before it has read everything.
    let text = "x".repeat(16 * 1024 * 1024);
    let request = format!(r#"{{"tool":"echo","arguments":{{"text":"{text}"}}}}"#);
    let sent = post_call(&gateway, "ex", request).await;
    assert!(sent.is_err() || sent.unwrap().status() == StatusCode::UNPROCESSABLE_ENTITY);
    gateway
        .logged("operation=call connector=\"ex\" outcome=usage")
        .await;
}

#[tokio::test]
async fn call_bodies_must_be_json() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let gateway = start(&host, &[]).await;
    let body = r#"{"tool":"echo","arguments":{"text":"hi"}}"#;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (kind, body, accepted) in [
        (Some("application/json"), body, true),
        (Some("Application/JSON; charset=utf-8"), body, true),
        (Some("application/problem+json"), body, true),
        (Some("text/plain"), body, false),
        (Some("application/jsonp"), body, false),
        (None, body, false),
        (Some("application/json"), r#"{"tool":"secret""#, false),
        (Some("application/json"), r#"{"tool":"secret"}"#, false),
    ] {
        let mut request = client
            .post(format!("{}/v1/connectors/ex/call", gateway.address))
            .bearer_auth(TOKEN)
            .body(body);
        if let Some(kind) = kind {
            request = request.header("content-type", kind);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let answer = response.text().await.unwrap();
        if accepted {
            assert_eq!(status, StatusCode::OK, "{kind:?} {answer}");
        } else {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{kind:?}");
            assert_eq!(
                answer, r#"{"kind":"usage","message":"invalid request body"}"#,
                "{kind:?} {body}"
            );
        }
    }
    let log = gateway.logged("outcome=usage").await;
    assert!(!log.contains("secret"), "{log}");
}

/// When nobody reads the log, requests wait for their own line, but the
/// server's thread must stay free for timers, signals and other connections.
#[cfg(unix)]
#[tokio::test]
async fn a_stalled_log_does_not_block_the_server() {
    let host = gateway_host(&[("ex", EXAMPLE)]);
    let dir = host.path();
    let mut child = mfleet(dir, &dir.join("state"), &dir.join("cache"))
        .args(["service", "gateway", "start", "--listen", "127.0.0.1:0"])
        .spawn()
        .unwrap();
    // Held open and not read after the first line, so the pipe fills up.
    let mut log = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    log.read_line(&mut line).await.unwrap();
    let address = line
        .trim()
        .split_once("listening on ")
        .unwrap()
        .1
        .to_owned();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let long = format!("{address}/v1/connectors/{}/metadata", "x".repeat(8000));
    let mut stalled = false;
    for _ in 0..200 {
        let request = client.get(&long).bearer_auth(TOKEN).send();
        if timeout(Duration::from_secs(2), request).await.is_err() {
            stalled = true;
            break;
        }
    }
    assert!(stalled, "the log never filled up");

    // One request for each place that logs outside an operation.
    let ex = format!("{address}{EX}");
    for request in [
        client.get(&ex),
        client.get(format!("{address}/nope")).bearer_auth(TOKEN),
        client.post(&ex).bearer_auth(TOKEN),
    ] {
        let request = timeout(Duration::from_millis(300), request.send()).await;
        assert!(request.is_err(), "it did not wait for its log line");
        // The server itself answers a malformed request, without logging.
        let mut stream = TcpStream::connect(address.trim_start_matches("http://"))
            .await
            .unwrap();
        stream.write_all(b"junk\r\n\r\n").await.unwrap();
        let mut answer = [0; 12];
        timeout(Duration::from_secs(5), stream.read_exact(&mut answer))
            .await
            .expect("the server's thread is blocked")
            .unwrap();
        assert_eq!(&answer, b"HTTP/1.1 400");
    }

    // The signal still closes the listener.
    let pid = child.id().unwrap().to_string();
    let kill = tokio::process::Command::new("kill").arg(pid).status().await;
    assert!(kill.unwrap().success());
    timeout(Duration::from_secs(5), async {
        while TcpStream::connect(address.trim_start_matches("http://"))
            .await
            .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the signal was not handled");
}

/// Kills the fixture's process group if the test fails.
#[cfg(target_os = "linux")]
struct KillOnFailure(String);

#[cfg(target_os = "linux")]
impl Drop for KillOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", self.0)])
                .status();
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_the_gateway_stops_running_connectors() {
    if !python3_available() {
        return;
    }
    let upstream = upstream().await;
    let stdio = format!("type: mcp\ncommand: python3\nargs: ['{STDIO_FIXTURE}', hang]\n");
    // The fixture ignores SIGTERM, so a clean stop takes several seconds. A
    // second signal kills it at once.
    for (signals, limit) in [
        (&["-TERM"][..], 27),
        (&["-INT"], 27),
        (&["-TERM", "-TERM"], 3),
    ] {
        let host = gateway_host(&[("hang", &stdio), ("http", &upstream.yaml())]);
        let mut gateway = start(&host, &[]).await;
        let Some(client) = ClientHost::new(&gateway.address, TOKEN) else {
            return;
        };
        client.gateway_connector("hang", "hang");
        client.gateway_connector("http", "http");
        let hanging = client
            .command(&["call", "hang", "x", "{}"])
            .spawn()
            .unwrap();
        let slow = client
            .command(&["call", "http", "slow", "{}"])
            .spawn()
            .unwrap();
        let started = timeout(Duration::from_secs(30), upstream.slow_started.acquire()).await;
        started.unwrap().unwrap().forget();
        let pids = timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(pids) = fs::read_to_string(host.path().join("pids"))
                    && pids.ends_with('\n')
                {
                    break pids;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();

        let leader = pids.split_whitespace().next().unwrap();
        let _cleanup = KillOnFailure(leader.to_owned());

        for (index, signal) in signals.iter().enumerate() {
            if index > 0 {
                // Let the gateway see the first signal before the next one.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            gateway.signal(signal).await;
        }
        let status = timeout(Duration::from_secs(limit), gateway.wait()).await;
        assert_eq!(status.expect("it stopped too slowly").code(), Some(0));
        for (index, pid) in pids.split_whitespace().enumerate() {
            let ps = tokio::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .await
                .unwrap();
            let state = stdout(&ps);
            let state = state.trim();
            // Whoever adopts the server's child may not have reaped it yet.
            assert!(
                state.is_empty() || (index > 0 && state.starts_with('Z')),
                "process {pid} is still running ({state})"
            );
        }
        for child in [hanging, slow] {
            let output = child.wait_with_output().await.unwrap();
            assert_eq!(output.status.code(), Some(4), "{output:?}");
        }
    }
}
