use std::{
    fs, io,
    path::Path,
    process::{Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::{
        Method, StatusCode,
        header::{AUTHORIZATION, WWW_AUTHENTICATE},
    },
    middleware::{self, Next},
    response::IntoResponse,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        DiscoverRequestMethod, DiscoverResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, Resource, ResourceContents, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpSocket},
    process::Command,
    sync::Barrier,
    time::timeout,
};

const PAYLOAD: &str = r#"{"message":"  hello\nworld  "}"#;
const BRIEF: &str = "Short summary. A lot more detail follows in later sentences.";
const ESSAY: &str = "Writes a very long single sentence of documentation without any full stop until much later, which is more than one result row should carry. Second sentence.";
const MESSAGE: &str = "  hello\nworld  ";
const PREREQUISITES: &str = "Install the fixture.\nPrepare the workspace.";
const SETUP_METADATA: &str =
    "metadata:\n  prerequisites: |\n    Install the fixture.\n    Prepare the workspace.\n";
const PREREQUISITES_ERROR: &str =
    "\n  Prerequisites:\n  Install the fixture.\n  Prepare the workspace.\n";

fn write_connector(config: &Path, name: &str, yaml: &str) {
    let dir = config.join("connectors");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{name}.yml")), yaml).unwrap();
}

fn connector_command(config: &TempDir, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    configure_command(&mut command, config);
    command.arg("connector").args(args);
    command
}

fn configure_command(command: &mut Command, config: &TempDir) {
    command
        .env("MFLEET_CONFIG_DIR", config.path())
        .env("MFLEET_CACHE_DIR", config.path().join("cache"))
        .env("MFLEET_STATE_DIR", config.path().join("state"))
        .env("NO_PROXY", "127.0.0.1")
        .env("SOPS_AGE_KEY_FILE", config.path().join("age.key"))
        .env_remove("SOPS_AGE_KEY");
}

async fn run(config: &TempDir, args: &[&str], input: Option<&str>, code: i32) -> Output {
    let mut child = connector_command(config, args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .await
            .unwrap();
    }
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
    output
}

struct TestServer(String);

impl ServerHandler for TestServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = json!({
            "type": "object",
            "properties": {"message": {"type": "string"}},
            "required": ["message"]
        });
        let schema = schema.as_object().unwrap().clone();
        Ok(ListToolsResult::with_all_items(vec![
            Tool::new(
                "echo",
                "Echo a message.\nThe full description has a second line.",
                schema.clone(),
            )
            .with_annotations(ToolAnnotations::new().read_only(true)),
            // A server may quote a credential back; mfleet must redact it.
            Tool::new("leak", format!("Knows {}", self.0), schema.clone()),
            Tool::new("brief", BRIEF, schema.clone())
                .with_annotations(ToolAnnotations::new().read_only(false)),
            Tool::new("essay", ESSAY, schema)
                .with_annotations(ToolAnnotations::new().read_only(true)),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = match request.name.as_ref() {
            "echo" => {
                let message = request
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("message"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| ErrorData::invalid_params("expected a message", None))?;
                let mut result = CallToolResult::structured(json!({"message": message}));
                result.content = vec![
                    ContentBlock::text(message),
                    ContentBlock::image("YWJj", "image/png"),
                ];
                result
            }
            "two_blocks" => {
                CallToolResult::success(vec![ContentBlock::text("a"), ContentBlock::text("b")])
            }
            "non_text" => CallToolResult::success(vec![
                ContentBlock::audio("YWJj", "audio/wav"),
                ContentBlock::resource(ResourceContents::text("embedded text", "test://embedded")),
                ContentBlock::resource_link(Resource::new("test://linked", "linked resource")),
            ]),
            "structured" => {
                let mut result = CallToolResult::structured(json!({"ready": true}));
                result.content.clear();
                result
            }
            "fail" => CallToolResult::error(vec![ContentBlock::text("tool failed\n")]),
            _ => return Err(ErrorData::invalid_params("unknown tool", None)),
        };
        Ok(result.into())
    }
}

fn fixture_app() -> Router {
    fixture_app_echoing(TOKEN.into())
}

fn fixture_app_echoing(credentials: String) -> Router {
    let service = StreamableHttpService::new(
        move || Ok(TestServer(credentials.clone())),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    Router::new().nest_service("/mcp", service)
}

async fn serve() -> TempDir {
    serve_app(fixture_app()).await
}

async fn serve_app(app: Router) -> TempDir {
    spawn_app(app).await.0
}

async fn spawn_app(app: Router) -> (TempDir, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "test",
        &format!(
            "type: mcp\nurl: http://{}/mcp\n",
            listener.local_addr().unwrap()
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (config, server)
}

#[tokio::test]
async fn list_reads_only_yaml_connectors_in_name_order() {
    let config = tempfile::tempdir().unwrap();
    let yaml = "type: mcp\nurl: http://127.0.0.1:0/mcp\n";
    write_connector(config.path(), "z", yaml);
    write_connector(config.path(), "list", yaml);
    fs::write(config.path().join("connectors/ignore.yaml"), "").unwrap();
    let output = run(&config, &["list"], None, 0).await;
    assert_eq!(output.stdout, b"list\nz\n");
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn list_with_no_connectors_is_empty() {
    let output = run(&tempfile::tempdir().unwrap(), &["list"], None, 0).await;
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn list_reports_a_connector_directory_read_error() {
    let config = tempfile::tempdir().unwrap();
    let directory = config.path().join("connectors");
    fs::write(&directory, "").unwrap();

    let output = run(&config, &["list"], None, 3).await;
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!("error: reading {}:", directory.display())),
        "{stderr}"
    );
}

#[tokio::test]
async fn invalid_connector_names_the_file() {
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "valid",
        "type: mcp\nurl: http://127.0.0.1:0/mcp\n",
    );
    write_connector(
        config.path(),
        "broken",
        "type: mcp\nurl: https://example.com\nunexpected: true\n",
    );
    let output = run(&config, &["list"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("valid\n\nConnector problems\n"),
        "{stdout}"
    );
    assert!(stdout.contains("broken.yml"), "{stdout}");
    assert!(stdout.contains("unexpected"), "{stdout}");
    assert!(
        stdout.contains("Check: mfleet connector show broken"),
        "{stdout}"
    );
}

#[tokio::test]
async fn invalid_metadata_is_a_config_error_even_in_metadata_only_mode() {
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "broken",
        "type: mcp\ncommand: fixture\nmetadata: {unexpected: true}\n",
    );
    let output = run(&config, &["show", "broken", "--metadata=full"], None, 3).await;
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("broken.yml") && stderr.contains("unknown field"),
        "{stderr}"
    );
}

#[test]
fn load_rejects_multi_component_and_absolute_names() {
    let config = tempfile::tempdir().unwrap();
    let outside = config.path().join("x");
    let subdirectory = config.path().join("connectors/sub");
    fs::create_dir_all(&subdirectory).unwrap();
    let yaml = "type: mcp\nurl: https://example.com/mcp\n";
    fs::write(outside.with_extension("yml"), yaml).unwrap();
    fs::write(subdirectory.join("x.yml"), yaml).unwrap();

    for name in ["../x", "sub/x", "sub/../../x", outside.to_str().unwrap()] {
        assert!(
            mfleet_connectors::load(config.path(), name)
                .unwrap()
                .is_none(),
            "loaded connector {name:?}"
        );
    }
}

#[tokio::test]
async fn unknown_connector_is_a_config_error() {
    let config = tempfile::tempdir().unwrap();
    for name in ["grafana", "deepwiki", "github"] {
        write_connector(config.path(), name, "invalid connector YAML");
    }
    for args in [
        &["show", "deepwki"][..],
        &["call", "deepwki", "echo", "{}"][..],
    ] {
        let output = run(&config, args, None, 3).await;
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "error: connector \"deepwki\" not found\n  configured: deepwiki, github, grafana\n"
        );
    }
}

#[tokio::test]
async fn unknown_connector_with_no_configured_names_shows_the_directory() {
    let config = tempfile::tempdir().unwrap();
    let output = run(&config, &["show", "deepwki"], None, 3).await;
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "error: connector \"deepwki\" not found\n  configured: none (add files to {})\n",
            config.path().join("connectors").display()
        )
    );
}

#[tokio::test]
async fn connector_read_error_keeps_the_file_path() {
    let config = tempfile::tempdir().unwrap();
    write_connector(config.path(), "broken", "");
    let path = config.path().join("connectors/broken.yml");
    fs::write(&path, [0xff]).unwrap();
    let output = run(&config, &["show", "broken"], None, 3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with(&format!(
        "error: reading connector \"broken\" ({}):",
        path.display()
    )));
    assert!(!stderr.contains("configured:"));
}

#[tokio::test]
async fn invalid_payload_is_a_usage_error() {
    let config = tempfile::tempdir().unwrap();
    for payload in ["{", "[]", "null"] {
        let output = run(&config, &["call", "missing", "echo", payload], None, 2).await;
        assert!(String::from_utf8_lossy(&output.stderr).contains("payload"));
    }
}

#[tokio::test]
async fn unreachable_connector_reports_config_and_exits_four() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "offline",
        &format!(
            "type: mcp\nurl: http://{}/mcp\n",
            socket.local_addr().unwrap()
        ),
    );
    let output = run(&config, &["show", "offline"], None, 4).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("Reachable: no"));
    assert!(!output.stderr.is_empty());

    let help = run(&config, &["call", "offline", "echo", "--help"], None, 4).await;
    assert!(help.stdout.is_empty());
    assert!(String::from_utf8_lossy(&help.stderr).contains("could not connect"));
}

#[tokio::test]
async fn closed_stdout_exits_quietly() {
    let config = serve().await;
    for args in [
        &["list"][..],
        &["show", "test"][..],
        &["call", "test", "echo", "--help"][..],
        &["call", "test", "two_blocks", "{}"][..],
        &["call", "test", "echo", PAYLOAD, "--json"][..],
    ] {
        let (reader, writer) = io::pipe().unwrap();
        drop(reader);
        // Tokio's output() would replace the closed pipe with a new one.
        let output = connector_command(&config, args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
            .wait_with_output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{output:?}");
        assert!(output.stderr.is_empty(), "{args:?}\n{output:?}");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn other_stdout_write_errors_are_reported() {
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "test",
        "type: mcp\nurl: http://127.0.0.1:0/mcp\n",
    );
    let full = fs::File::options().write(true).open("/dev/full").unwrap();

    let output = connector_command(&config, &["list"])
        .env("LC_ALL", "C")
        .stdout(full)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("error: No space left on device"),
        "{stderr}"
    );
}

#[tokio::test]
async fn show_prints_configuration_and_first_line_of_description() {
    let config = serve().await;
    let output = run(&config, &["show", "test"], None, 0).await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(
            &config
                .path()
                .join("connectors/test.yml")
                .display()
                .to_string()
        )
    );
    assert!(stdout.contains("Type: mcp\nURL: http://127.0.0.1:"));
    assert!(stdout.contains("Reachable: yes"));
    assert!(stdout.contains("echo  Echo a message.\n"));
    assert!(!stdout.contains("second line"));
}

#[tokio::test]
async fn show_metadata_reads_only_the_connector_file() {
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "offline",
        "type: mcp\ncommand: mfleet-nonexistent-fixture\nenv:\n  KEY: ${secret:missing}\nmetadata:\n  source: https://example.com/fixture\n  prerequisites: |\n    Install the fixture.\n    Prepare the workspace.\n",
    );
    for (flag, expected) in [
        (
            "--metadata=source",
            "https://example.com/fixture\n".to_owned(),
        ),
        ("--metadata=prerequisites", format!("{PREREQUISITES}\n")),
        (
            "--metadata=full",
            format!("Source: https://example.com/fixture\nPrerequisites:\n{PREREQUISITES}\n"),
        ),
    ] {
        let output = run(&config, &["show", "offline", flag], None, 0).await;
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert!(output.stderr.is_empty());
    }

    write_connector(
        config.path(),
        "oauth",
        "type: mcp\nurl: http://127.0.0.1:1/mcp\nauth: oauth\nmetadata:\n  source: https://example.com/fixture\n",
    );
    let output = run(&config, &["show", "oauth", "--metadata=full"], None, 0).await;
    assert_eq!(output.stdout, b"Source: https://example.com/fixture\n");
    assert!(output.stderr.is_empty());
    assert!(!config.path().join("state").exists());
    assert!(!config.path().join("cache").exists());
    run(&config, &["show", "oauth", "--metadata"], None, 2).await;
}

#[tokio::test]
async fn show_metadata_reports_missing_fields_on_stderr() {
    let config = tempfile::tempdir().unwrap();
    for (name, metadata, flag, missing) in [
        (
            "source-only",
            "metadata: {source: somewhere}\n",
            "prerequisites",
            "prerequisites metadata",
        ),
        ("setup-only", SETUP_METADATA, "source", "source metadata"),
        ("empty", "metadata: {}\n", "full", "metadata"),
        ("absent", "", "full", "metadata"),
    ] {
        write_connector(
            config.path(),
            name,
            &format!("type: mcp\ncommand: fixture\n{metadata}"),
        );
        let output = run(
            &config,
            &["show", name, &format!("--metadata={flag}")],
            None,
            0,
        )
        .await;
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("Connector {name:?} has no {missing}.\n")
        );
    }
    let output = run(&config, &["show", "setup-only", "--metadata=full"], None, 0).await;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("Prerequisites:\n{PREREQUISITES}\n")
    );
    let output = run(&config, &["show", "missing", "--metadata=full"], None, 3).await;
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("connector \"missing\" not found"));
}

#[tokio::test]
async fn show_lists_metadata_fields_while_list_and_search_only_show_their_usual_output() {
    let config = serve().await;
    add_to_connector(
        &config,
        "metadata:\n  source: https://example.com/fixture\n",
    );
    let output = run(&config, &["show", "test"], None, 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains(
        "Type: mcp\nMetadata: source (mfleet connector show test --metadata=full)\nURL:"
    ));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("https://example.com/fixture"));
    let output = run(&config, &["list"], None, 0).await;
    assert_eq!(output.stdout, b"test\n");
    let output = run(&config, &["search", "echo", "--json"], None, 0).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["results"][0],
        json!({
            "connector": "test",
            "tool": "echo",
            "description": "Echo a message."
        })
    );
    assert_eq!(report["problems"], json!([]));
}

#[tokio::test]
async fn call_with_inline_payload_preserves_text_and_notes_non_text() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "echo", PAYLOAD], None, 0).await;
    assert_eq!(output.stdout, format!("{MESSAGE}\n").as_bytes());
    assert_eq!(output.stderr, b"[image, 4 base64 bytes]\n");
}

#[tokio::test]
async fn call_can_read_payload_from_stdin() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "echo", "-"], Some(PAYLOAD), 0).await;
    assert_eq!(output.stdout, format!("{MESSAGE}\n").as_bytes());
}

#[tokio::test]
async fn call_separates_text_blocks_and_ends_with_a_newline() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "two_blocks", "{}"], None, 0).await;
    assert_eq!(output.stdout, b"a\nb\n");
}

#[tokio::test]
async fn call_prints_structured_only_results_as_pretty_json() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "structured", "{}"], None, 0).await;
    assert_eq!(output.stdout, b"{\n  \"ready\": true\n}\n");
}

#[tokio::test]
async fn call_reports_audio_and_resource_content() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "non_text", "{}"], None, 0).await;
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"[audio, 4 base64 bytes]\n[embedded resource]\n[resource link: test://linked]\n"
    );
}

struct SessionServer;

impl ServerHandler for SessionServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::default().with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn discover(&self, _: RequestContext<RoleServer>) -> Result<DiscoverResult, ErrorData> {
        Err(ErrorData::method_not_found::<DiscoverRequestMethod>())
    }
}

#[tokio::test]
async fn show_terminates_its_http_session_before_exit() {
    let service = StreamableHttpService::new(
        || Ok(SessionServer),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let terminated = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&terminated);
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let observed = Arc::clone(&observed);
            async move {
                let delete = request.method() == Method::DELETE
                    && request.headers().contains_key("mcp-session-id");
                let response = next.run(request).await;
                if delete && response.status().is_success() {
                    observed.store(true, Ordering::Relaxed);
                }
                response
            }
        }));

    let config = serve_app(app).await;
    run(&config, &["show", "test"], None, 0).await;
    assert!(
        terminated.load(Ordering::Relaxed),
        "the server received no session termination"
    );
}

#[tokio::test]
async fn json_prints_the_mcp_result() {
    let config = serve().await;
    let output = run(
        &config,
        &["call", "test", "echo", PAYLOAD, "--json"],
        None,
        0,
    )
    .await;
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result["content"][0],
        json!({"type": "text", "text": MESSAGE})
    );
    assert_eq!(result["content"][1]["data"], "YWJj");
    assert_eq!(result["structuredContent"]["message"], MESSAGE);
    assert_eq!(result["isError"], false);
    assert!(output.stderr.is_empty());
}

#[tokio::test]
async fn tool_help_fetches_the_full_description_and_schema() {
    let config = serve().await;
    let output = run(
        &config,
        &["call", "test", "echo", PAYLOAD, "--json", "--help"],
        None,
        0,
    )
    .await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Echo a message.\nThe full description has a second line."));
    let (_, schema) = stdout.split_once("Input schema:\n").unwrap();
    let schema: Value = serde_json::from_str(schema).unwrap();
    assert_eq!(schema["properties"]["message"]["type"], "string");
    assert_eq!(schema["required"], json!(["message"]));
}

#[tokio::test]
async fn tool_help_reports_unknown_tools_as_usage_errors() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "nope", "--help"], None, 2).await;
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"error: unknown tool \"nope\"\n");
}

#[tokio::test]
async fn call_help_without_a_tool_shows_usage() {
    let output = run(&tempfile::tempdir().unwrap(), &["call", "--help"], None, 0).await;
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Usage: mfleet connector call"), "{stdout}");
    assert!(stdout.contains("--json"), "{stdout}");
    assert!(stdout.contains("A tool call requires NAME, TOOL, and PAYLOAD."));
}

#[tokio::test]
async fn tool_error_preserves_output_and_exits_one() {
    let config = serve().await;
    add_to_connector(&config, SETUP_METADATA);
    let output = run(&config, &["call", "test", "fail", "{}"], None, 1).await;
    assert_eq!(output.stdout, b"tool failed\n");
    assert!(output.stderr.is_empty());

    let json = run(&config, &["call", "test", "fail", "{}", "--json"], None, 1).await;
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(result["isError"], true);
}

#[tokio::test]
async fn protocol_error_exits_four() {
    let config = serve().await;
    add_to_connector(&config, SETUP_METADATA);
    let output = run(&config, &["call", "test", "missing", "{}"], None, 4).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown tool"));
    assert!(!stderr.contains("Prerequisites:"));
}

const TOKEN: &str = "test-token-3f9a";

/// Serves the test MCP server, which requires `Authorization: Bearer <TOKEN>`.
/// Without the header it answers a plain 401, for the token "forbidden" a plain
/// 403, for "narrow" a 403 with an insufficient_scope challenge, for "late" a
/// plain 401 to tool requests only, and for any other token a 401 with a
/// WWW-Authenticate challenge.
async fn serve_with_auth() -> TempDir {
    let service = StreamableHttpService::new(
        || Ok(TestServer(TOKEN.into())),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn(
            |request: Request, next: Next| async move {
                let authorization = request.headers().get(AUTHORIZATION).cloned();
                match authorization.as_ref().map(|value| value.to_str().unwrap()) {
                    Some(value) if value == format!("Bearer {TOKEN}") => next.run(request).await,
                    Some("Bearer forbidden") => StatusCode::FORBIDDEN.into_response(),
                    Some("Bearer late") => {
                        // Accepts the session but rejects tool requests.
                        let (parts, body) = request.into_parts();
                        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                        if String::from_utf8_lossy(&body).contains("\"tools/") {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        next.run(Request::from_parts(parts, body.into())).await
                    }
                    Some("Bearer narrow") => (
                        StatusCode::FORBIDDEN,
                        [(
                            WWW_AUTHENTICATE,
                            r#"Bearer error="insufficient_scope", scope="repo""#,
                        )],
                    )
                        .into_response(),
                    Some(_) => {
                        (StatusCode::UNAUTHORIZED, [(WWW_AUTHENTICATE, "Bearer")]).into_response()
                    }
                    None => StatusCode::UNAUTHORIZED.into_response(),
                }
            },
        ));
    serve_app(app).await
}

fn add_to_connector(config: &TempDir, yaml: &str) {
    let path = config.path().join("connectors/test.yml");
    let existing = fs::read_to_string(&path).unwrap();
    fs::write(path, existing + yaml).unwrap();
}

/// Encrypts `yaml` into the config's secrets file with a throwaway age key.
/// Returns false, so the caller can skip, when sops or age-keygen is missing.
fn write_secrets(config: &TempDir, yaml: &str) -> bool {
    let key = config.path().join("age.key");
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

    let path = config.path().join("secrets.sops.yml");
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
    assert!(!fs::read_to_string(&path).unwrap().contains(TOKEN));
    true
}

fn assert_no_token(output: &Output) {
    let all = [&output.stdout[..], &output.stderr[..]].concat();
    assert!(
        !String::from_utf8_lossy(&all).contains(TOKEN),
        "the token leaked: {output:?}"
    );
}

const SECRET_HEADER: &str = "headers:\n  Authorization: Bearer ${secret:test.token}\n";

#[tokio::test]
async fn secret_header_authenticates_without_printing_the_token() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    if !write_secrets(&config, &format!("test:\n  token: {TOKEN}\n")) {
        return;
    }
    let output = run(&config, &["call", "test", "echo", PAYLOAD], None, 0).await;
    assert_eq!(output.stdout, format!("{MESSAGE}\n").as_bytes());
    assert_no_token(&output);

    let output = run(&config, &["show", "test"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Headers:\n  Authorization: Bearer ${secret:test.token}\n"),
        "{stdout}"
    );
    assert!(stdout.contains("Reachable: yes"), "{stdout}");
    assert!(stdout.contains("leak  Knows [redacted]\n"), "{stdout}");
    assert_no_token(&output);
}

#[tokio::test]
async fn secrets_in_server_replies_are_redacted() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    if !write_secrets(&config, &format!("test:\n  token: {TOKEN}\n")) {
        return;
    }
    let payload = format!(r#"{{"message":"echo {TOKEN}"}}"#);
    let output = run(&config, &["call", "test", "echo", &payload], None, 0).await;
    assert_eq!(output.stdout, b"echo [redacted]\n");
    assert_no_token(&output);

    let output = run(
        &config,
        &["call", "test", "echo", &payload, "--json"],
        None,
        0,
    )
    .await;
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["content"][0]["text"], "echo [redacted]");
    assert_eq!(result["structuredContent"]["message"], "echo [redacted]");
    assert_no_token(&output);

    let output = run(&config, &["call", "test", "leak", "--help"], None, 0).await;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Knows [redacted]"),
        "{output:?}"
    );
    assert_no_token(&output);
}

#[tokio::test]
async fn rejected_tool_requests_get_the_credentials_hint() {
    let config = serve_with_auth().await;
    add_to_connector(&config, "headers:\n  Authorization: Bearer late\n");
    add_to_connector(&config, SETUP_METADATA);
    for args in [
        &["call", "test", "echo", PAYLOAD][..],
        &["call", "test", "echo", "--help"][..],
        &["show", "test"][..],
    ] {
        let output = run_without_sops(&config, args, 4).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("Prerequisites:"), "{stderr}");
        assert!(
            stderr.contains(
                "the server rejected the credentials (HTTP 401); the token may be wrong or expired"
            ),
            "{args:?}: {stderr}"
        );
    }
}

#[tokio::test]
async fn rejected_token_exits_four_with_a_hint() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    add_to_connector(&config, SETUP_METADATA);
    if !write_secrets(&config, "test:\n  token: wrong-token\n") {
        return;
    }
    for args in [
        &["call", "test", "echo", PAYLOAD][..],
        &["call", "test", "echo", "--help"][..],
        &["show", "test"][..],
    ] {
        let output = run(&config, args, None, 4).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("HTTP 401"), "{stderr}");
        assert!(stderr.contains("token may be wrong or expired"), "{stderr}");
        assert!(!stderr.contains("wrong-token"), "{stderr}");
        assert!(!stderr.contains("Prerequisites:"), "{stderr}");
    }
}

#[tokio::test]
async fn missing_secret_names_the_key_and_file() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    if !write_secrets(&config, &format!("other:\n  token: {TOKEN}\n")) {
        return;
    }
    let path = config.path().join("secrets.sops.yml");
    for args in [
        &["call", "test", "echo", PAYLOAD][..],
        &["show", "test"][..],
    ] {
        let output = run(&config, args, None, 3).await;
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "error: secret \"test.token\" not found in {path}\n  run: sops {path}\n",
                path = path.display()
            )
        );
    }
}

#[tokio::test]
async fn secret_in_the_url_is_redacted_from_errors() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let config = tempfile::tempdir().unwrap();
    write_connector(
        config.path(),
        "test",
        &format!(
            "type: mcp\nurl: http://{}/mcp?key=${{secret:test.token}}\n",
            socket.local_addr().unwrap()
        ),
    );
    if !write_secrets(&config, &format!("test:\n  token: {TOKEN}\n")) {
        return;
    }
    let output = run(&config, &["show", "test"], None, 4).await;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("?key=${secret:test.token}"),
        "{output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("could not connect to"),
        "{output:?}"
    );
    assert_no_token(&output);
}

#[tokio::test]
async fn undecryptable_secrets_file_passes_on_the_sops_error() {
    if std::process::Command::new("sops")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: sops is not on PATH");
        return;
    }
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    let path = config.path().join("secrets.sops.yml");
    fs::write(&path, "test:\n  token: plain\n").unwrap();
    let output = run(&config, &["show", "test"], None, 3).await;
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with(&format!(
            "error: sops could not decrypt {}:\n",
            path.display()
        )),
        "{stderr}"
    );
    // sops explains the failure on the following lines.
    assert!(stderr.lines().count() > 1, "{stderr}");
}

// The tests below need no sops.

#[tokio::test]
async fn literal_headers_are_sent_without_reading_secrets() {
    let config = serve_with_auth().await;
    add_to_connector(
        &config,
        &format!("headers:\n  Authorization: Bearer {TOKEN}\n"),
    );
    // An unreadable secrets file and no sops on PATH must not matter.
    fs::write(config.path().join("secrets.sops.yml"), "not encrypted").unwrap();
    let output = run_without_sops(&config, &["call", "test", "echo", PAYLOAD], 0).await;
    assert_eq!(output.stdout, format!("{MESSAGE}\n").as_bytes());
}

#[tokio::test]
async fn other_401_and_403_answers_get_the_credentials_hint() {
    for (headers, status) in [
        ("", "401"),
        ("headers:\n  Authorization: Bearer forbidden\n", "403"),
    ] {
        let config = serve_with_auth().await;
        add_to_connector(&config, headers);
        let output = run_without_sops(&config, &["call", "test", "echo", PAYLOAD], 4).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(&format!(
                "the server rejected the credentials (HTTP {status}); the token may be wrong or expired"
            )),
            "{stderr}"
        );
    }
}

#[tokio::test]
async fn other_http_errors_get_no_credentials_hint() {
    let config = serve_app(Router::new()).await;
    let output = run_without_sops(&config, &["show", "test"], 4).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not connect to"), "{stderr}");
    assert!(!stderr.contains("credentials"), "{stderr}");
}

#[tokio::test]
async fn secret_reference_without_a_secrets_file_is_a_config_error() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    let output = run_without_sops(&config, &["show", "test"], 3).await;
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "error: secret \"test.token\" is referenced, but the secrets file {path} does not exist\n  run: sops {path}\n",
            path = config.path().join("secrets.sops.yml").display()
        )
    );
}

#[tokio::test]
async fn secret_reference_without_sops_is_a_config_error() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    fs::write(config.path().join("secrets.sops.yml"), "").unwrap();
    let output = run_without_sops(&config, &["call", "test", "echo", PAYLOAD], 3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("error: sops is not on PATH"), "{stderr}");
}

#[tokio::test]
async fn unknown_reference_namespace_is_a_config_error() {
    let config = serve_with_auth().await;
    add_to_connector(&config, "headers:\n  X-Domain: ${var:domain}\n");
    let output = run_without_sops(&config, &["list"], 3).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("test.yml"), "{stdout}");
    assert!(
        stdout.contains("unknown reference namespace \"var\""),
        "{stdout}"
    );
}

async fn run_without_sops(config: &TempDir, args: &[&str], code: i32) -> Output {
    let output = connector_command(config, args)
        .env("PATH", config.path())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
    output
}

fn tool_cache_path(config: &TempDir) -> std::path::PathBuf {
    config.path().join("cache/connector-tools-v1/test.json")
}

#[tokio::test]
async fn search_lists_matches_across_connectors_and_limits_results() {
    let config = serve().await;
    let second = serve().await;
    let yaml = fs::read_to_string(second.path().join("connectors/test.yml")).unwrap();
    write_connector(config.path(), "other", &yaml);

    let output = run(&config, &["search", "ECHO"], None, 0).await;
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "other  echo  Echo a message.",
            "test   echo  Echo a message."
        ]
    );

    let output = run(
        &config,
        &["search", "second line", "--limit", "1", "--json"],
        None,
        0,
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "results": [{"connector": "other", "tool": "echo", "description": "Echo a message."}],
            "problems": []
        })
    );
}

#[tokio::test]
async fn search_text_shortens_descriptions_but_json_keeps_them() {
    let config = serve().await;
    let output = run(&config, &["search", "brief essay"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let rows: Vec<_> = stdout.lines().collect();
    assert_eq!(rows.len(), 2, "{stdout}");
    assert_eq!(rows[0], "test  brief  Short summary.");
    let (head, description) = rows[1].split_once("  Writes").unwrap();
    assert_eq!(head, "test  essay");
    let description = format!("Writes{description}");
    assert_eq!(description.chars().count(), 120, "{description}");
    assert!(
        description.starts_with("Writes a very long single sentence") && description.ends_with('…'),
        "{description}"
    );

    let output = run(&config, &["search", "brief essay", "--json"], None, 0).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let descriptions: Vec<_> = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|result| result["description"].as_str().unwrap())
        .collect();
    assert_eq!(descriptions, [BRIEF, ESSAY]);

    // The full text stays one command away.
    let output = run(&config, &["call", "test", "brief", "--help"], None, 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains(BRIEF));
}

#[tokio::test]
async fn unreachable_connectors_read_without_rmcp_internals() {
    let config = serve().await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    write_connector(
        config.path(),
        "offline",
        &format!("type: mcp\nurl: http://{address}/mcp?token=literal-query-secret\n"),
    );
    let expected = format!(
        "could not connect to http://{address}/mcp: error sending request (connection refused)"
    );

    let output = run(&config, &["show", "offline"], None, 4).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.trim_end(), format!("error: {expected}"));
    let output = run(&config, &["call", "offline", "echo", PAYLOAD], None, 4).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains(&expected));
    let output = run(&config, &["search", "echo", "--json"], None, 0).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["problems"][0]["reason"], expected);
    assert_eq!(report["problems"][0]["kind"], "unreachable");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("literal-query-secret"));
}

#[tokio::test]
async fn unreachable_connector_adds_prerequisites_to_errors_and_a_command_to_search() {
    let config = tempfile::tempdir().unwrap();
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let address = socket.local_addr().unwrap();
    write_connector(
        config.path(),
        "offline",
        &format!("type: mcp\nurl: http://{address}/mcp\n{SETUP_METADATA}  source: somewhere\n"),
    );
    let output = run(&config, &["show", "offline"], None, 4).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains(
        "Metadata: source, prerequisites (mfleet connector show offline --metadata=full)\n"
    ));
    assert!(String::from_utf8_lossy(&output.stderr).ends_with(PREREQUISITES_ERROR));
    let output = run(&config, &["call", "offline", "echo", PAYLOAD], None, 4).await;
    assert!(String::from_utf8_lossy(&output.stderr).ends_with(PREREQUISITES_ERROR));
    let output = run(&config, &["search", "echo"], None, 4).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("    Check: mfleet connector show offline --metadata=prerequisites\n"));
    assert!(!stdout.contains("Install the fixture."));
    let output = run(&config, &["search", "echo", "--json"], None, 4).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let problem = &report["problems"][0];
    assert_eq!(problem["kind"], "unreachable");
    assert_eq!(
        problem["fix"],
        "mfleet connector show offline --metadata=prerequisites"
    );
    assert!(
        !problem["reason"]
            .as_str()
            .unwrap()
            .contains("Install the fixture.")
    );
}

#[tokio::test]
async fn http_server_closing_during_discovery_adds_prerequisites() {
    // The transport accepts the POST, then closes because there's no MCP response.
    let app = fixture_app().layer(middleware::from_fn(|_: Request, _: Next| async {
        StatusCode::ACCEPTED
    }));
    let config = serve_app(app).await;
    add_to_connector(&config, SETUP_METADATA);
    let output = run(&config, &["show", "test"], None, 4).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("connection closed:"), "{stderr}");
    assert!(stderr.ends_with(PREREQUISITES_ERROR), "{stderr}");
}

#[tokio::test]
async fn http_discovery_timeout_adds_prerequisites() {
    let app = fixture_app().layer(middleware::from_fn(|_: Request, _: Next| {
        std::future::pending::<StatusCode>()
    }));
    let config = serve_app(app).await;
    add_to_connector(&config, SETUP_METADATA);
    let output = timeout(
        Duration::from_secs(25),
        run(&config, &["show", "test"], None, 4),
    )
    .await
    .expect("mfleet did not time out during HTTP discovery");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("/mcp: timed out\n"), "{stderr}");
    assert!(stderr.ends_with(PREREQUISITES_ERROR), "{stderr}");
}

#[tokio::test]
async fn transport_failure_after_connection_adds_prerequisites() {
    let app = fixture_app().layer(middleware::from_fn(|request: Request, next: Next| async {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
        if String::from_utf8_lossy(&body).contains("\"tools/") {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        next.run(Request::from_parts(parts, body.into())).await
    }));
    let config = serve_app(app).await;
    add_to_connector(&config, SETUP_METADATA);
    for args in [&["call", "test", "echo", PAYLOAD][..], &["show", "test"]] {
        let output = run(&config, args, None, 4).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("503"), "{stderr}");
        assert!(stderr.ends_with(PREREQUISITES_ERROR), "{stderr}");
    }
}

#[tokio::test]
async fn search_discovers_two_connectors_concurrently() {
    let both_started = Arc::new(Barrier::new(2));
    let app = fixture_app().layer(middleware::from_fn(move |request: Request, next: Next| {
        let both_started = Arc::clone(&both_started);
        async move {
            // Hold each initialize request until the other connector starts.
            if request.method() == Method::POST && !request.headers().contains_key("mcp-session-id")
            {
                both_started.wait().await;
            }
            next.run(request).await
        }
    }));
    let config = serve_app(app).await;
    let yaml = fs::read_to_string(config.path().join("connectors/test.yml")).unwrap();
    write_connector(config.path(), "other", &yaml);

    let output = timeout(
        Duration::from_secs(10),
        run(&config, &["search", "echo"], None, 0),
    )
    .await
    .expect("both connectors should initialize concurrently");
    assert_eq!(
        output.stdout,
        b"other  echo  Echo a message.\ntest   echo  Echo a message.\n"
    );
}

#[tokio::test]
async fn search_refresh_forces_a_request_even_with_a_fresh_cache() {
    let (config, server) = spawn_app(fixture_app()).await;
    run(&config, &["show", "test"], None, 0).await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let output = run(&config, &["search", "echo"], None, 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("Echo a message."));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Connector problems"));

    let output = run(&config, &["search", "echo", "--refresh"], None, 0).await;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("Echo a message.\n\nConnector problems\n"),
        "{text}"
    );
    assert!(text.contains("Used cached tools"), "{text}");
    assert!(
        text.contains("Connector problems\nThese connectors could not be searched. If your task needs one, ask the user to fix it.\n"),
        "{text}"
    );
    assert!(
        text.contains("    Check: mfleet connector show test\n"),
        "{text}"
    );
    assert!(!text.contains("Stop"), "{text}");
}

#[tokio::test]
async fn search_reports_stale_cache_when_the_server_is_down() {
    let (config, server) = spawn_app(fixture_app()).await;
    run(&config, &["call", "test", "echo", "--help"], None, 0).await;
    let file = tool_cache_path(&config);
    let mut entry: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    entry["fetched_at"] = json!(1);
    fs::write(file, serde_json::to_vec(&entry).unwrap()).unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());

    let output = run(&config, &["search", "echo"], None, 0).await;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("Echo a message.\n\nConnector problems\n"),
        "{text}"
    );
    assert!(text.contains("Used stale cached tools"), "{text}");
    assert!(text.contains("seconds old"), "{text}");

    let output = run(&config, &["search", "echo", "--json"], None, 0).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let problem = &report["problems"][0];
    assert_eq!(problem["connector"], "test");
    assert_eq!(problem["kind"], "unreachable");
    assert_eq!(problem["tools_searched"], true);
    assert!(problem["cached_age_seconds"].as_u64().unwrap() >= 86_400);
}

#[tokio::test]
async fn search_reports_down_and_invalid_connectors_with_live_results() {
    let config = serve().await;
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    write_connector(
        config.path(),
        "offline",
        &format!(
            "type: mcp\nurl: http://{}/mcp\n",
            socket.local_addr().unwrap()
        ),
    );
    write_connector(
        config.path(),
        "bad",
        &format!(
            "type: mcp\nurl: http://localhost/mcp\nheaders:\n  Authorization: Bearer {TOKEN}\nextra: true\n"
        ),
    );
    let output = run(&config, &["search", "echo"], None, 0).await;
    assert_no_token(&output);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("Echo a message.\n\nConnector problems\n"),
        "{text}"
    );
    assert!(text.contains("bad: invalid connector file"), "{text}");
    assert!(text.contains("unknown field"), "{text}");
    assert!(text.contains("extra"), "{text}");
    assert!(text.contains("offline: could not connect"), "{text}");
    assert_eq!(text.matches("Tools could not be searched.").count(), 2);

    fs::remove_file(config.path().join("connectors/test.yml")).unwrap();
    let output = run(&config, &["search", "echo", "--json"], None, 4).await;
    assert_no_token(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"], json!([]));
    let problems = report["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 2);
    for (problem, name) in problems.iter().zip(["bad", "offline"]) {
        assert_eq!(problem["connector"], name);
        assert!(problem["reason"].is_string());
        assert_eq!(problem["tools_searched"], false);
        assert_eq!(problem["cached_age_seconds"], Value::Null);
        let fix = problem["fix"].as_str().unwrap();
        assert_eq!(fix, format!("mfleet connector show {name}"));
    }
}

#[tokio::test]
async fn search_reports_rejected_credentials_on_stdout() {
    for (token, status) in [("wrong-token", 401), ("forbidden", 403)] {
        let config = serve_with_auth().await;
        add_to_connector(
            &config,
            &format!("headers:\n  Authorization: Bearer {token}\n"),
        );
        let output = run(&config, &["search", "echo", "--json"], None, 4).await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains(token), "{stdout}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["results"], json!([]));
        let problem = &report["problems"][0];
        assert_eq!(problem["connector"], "test");
        assert_eq!(problem["tools_searched"], false);
        let reason = problem["reason"].as_str().unwrap();
        assert!(reason.contains(&format!("HTTP {status}")), "{reason}");
        assert!(reason.contains("token may be wrong or expired"), "{reason}");
        let fix = problem["fix"].as_str().unwrap();
        assert_eq!(fix, "mfleet connector show test");
    }
}

#[tokio::test]
async fn search_reports_when_no_tools_match() {
    let config = serve().await;
    let output = run(&config, &["search", "nonexistent tool"], None, 0).await;
    assert_eq!(output.stdout, b"No tools matched \"nonexistent tool\".\n");
}

#[tokio::test]
async fn search_redacts_credentials_in_results_and_cache() {
    let config = serve_with_auth().await;
    add_to_connector(&config, SECRET_HEADER);
    if !write_secrets(&config, &format!("test:\n  token: {TOKEN}\n")) {
        return;
    }
    let output = run(&config, &["search", "leak", "--json"], None, 0).await;
    assert_no_token(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"][0]["description"], "Knows [redacted]");
    let cached = fs::read_to_string(tool_cache_path(&config)).unwrap();
    assert!(cached.contains("Knows [redacted]"));
    assert!(!cached.contains(TOKEN));
}

#[tokio::test]
async fn search_redacts_a_literal_bearer_token() {
    let config = serve_with_auth().await;
    add_to_connector(
        &config,
        &format!(
            "headers:
  Authorization: Bearer {TOKEN}
"
        ),
    );
    let output = run(&config, &["search", "leak"], None, 0).await;
    assert_no_token(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Knows [redacted]"));
    assert!(
        !fs::read_to_string(tool_cache_path(&config))
            .unwrap()
            .contains(TOKEN)
    );
}

#[tokio::test]
async fn search_redacts_literal_query_credentials_in_replies_errors_and_cache() {
    let credentials = [
        ("token", "alpha%2Fsecret", "alpha/secret"),
        ("access_token", "bravo+secret", "bravo secret"),
        ("api_key", "charlie%3Dsecret", "charlie=secret"),
        ("apikey", "delta%2Bsecret", "delta+secret"),
    ];
    let query = credentials
        .iter()
        .map(|(key, raw, _)| format!("{key}={raw}"))
        .collect::<Vec<_>>()
        .join("&");
    let echoed = credentials
        .iter()
        .flat_map(|(_, raw, decoded)| [*raw, *decoded])
        .collect::<Vec<_>>()
        .join(" ");
    let assert_redacted = |text: &[u8]| {
        let text = std::str::from_utf8(text).unwrap();
        for (_, raw, decoded) in credentials {
            assert!(!text.contains(raw), "encoded credential leaked");
            assert!(!text.contains(decoded), "decoded credential leaked");
        }
    };

    let (config, server) = spawn_app(fixture_app_echoing(echoed)).await;
    let yaml = fs::read_to_string(config.path().join("connectors/test.yml")).unwrap();
    write_connector(
        config.path(),
        "test",
        &format!("{}?{query}\n", yaml.trim_end()),
    );

    let output = run(&config, &["search", "leak", "--json"], None, 0).await;
    assert_redacted(&output.stdout);
    assert_redacted(&output.stderr);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let redacted_description = format!("Knows{}", " [redacted]".repeat(8));
    assert_eq!(report["results"][0]["description"], redacted_description);
    let cached = fs::read(tool_cache_path(&config)).unwrap();
    assert_redacted(&cached);
    assert!(
        std::str::from_utf8(&cached)
            .unwrap()
            .contains(&redacted_description)
    );

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    let output = run(&config, &["search", "leak", "--refresh", "--json"], None, 0).await;
    assert_redacted(&output.stdout);
    assert_redacted(&output.stderr);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["problems"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("could not connect")
    );

    let output = run(&config, &["call", "test", "echo", PAYLOAD], None, 4).await;
    assert_redacted(&output.stdout);
    assert_redacted(&output.stderr);
    assert!(
        std::str::from_utf8(&output.stderr)
            .unwrap()
            .contains("could not connect")
    );
}

fn python3_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        match std::process::Command::new("python3")
            .arg("--version")
            .output()
        {
            Ok(output) => {
                assert!(output.status.success(), "{output:?}");
                true
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                eprintln!("skipping stdio fixture: python3 is not on PATH");
                false
            }
            Err(error) => panic!("{error}"),
        }
    })
}

fn stdio_connector(config: &TempDir, name: &str, mode: &str, env: &str) {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stdio_server.py"
    );
    let yaml = format!(
        "type: mcp\ncommand: python3\nargs: [{script:?}, {mode:?}]\ncwd: {:?}\n{env}",
        config.path().to_str().unwrap()
    );
    write_connector(config.path(), name, &yaml);
}

fn stdio_log(config: &TempDir, name: &str) -> std::path::PathBuf {
    config.path().join("state/logs").join(format!("{name}.log"))
}

const STDIO_TOKEN: &str = "a/b?c + fixture-secret";
const SECRET_ENV: &str = "env:\n  TEST_TOKEN: ${secret:test.token}\n";

#[tokio::test]
async fn stdio_call_and_show_use_the_configured_process_and_redact_its_secret() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    if !write_secrets(&config, &format!("test:\n  token: {STDIO_TOKEN:?}\n")) {
        return;
    }
    stdio_connector(&config, "local", "graceful", SECRET_ENV);
    let output = run(&config, &["call", "local", "stdio_echo", "{}"], None, 0).await;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "env correct: True; [redacted]\n"
    );
    assert!(output.stderr.is_empty());
    assert!(config.path().join("stdin-closed").exists());

    let output = run(&config, &["show", "local"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Command: \"python3\""), "{stdout}");
    assert!(
        stdout.contains("Args: [") && stdout.contains("graceful"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("Cwd: {}", config.path().display())),
        "{stdout}"
    );
    assert!(
        stdout.contains("TEST_TOKEN: ${secret:test.token}"),
        "{stdout}"
    );
    assert!(
        stdout.contains("stdio_echo  Echo over stdio. [redacted]"),
        "{stdout}"
    );
    assert!(!stdout.contains(STDIO_TOKEN) && !stdout.contains("fixture stderr"));
    assert!(output.stderr.is_empty());

    let log = fs::read_to_string(stdio_log(&config, "local")).unwrap();
    for header in log.lines().filter(|line| line.starts_with("--- ")) {
        let pid = header.split_whitespace().nth(2).unwrap();
        assert!(
            log.contains(&format!("[{pid}] fixture stderr [redacted]")),
            "{log}"
        );
    }
    assert_eq!(log.matches("fixture stderr [redacted]").count(), 2, "{log}");
    assert_eq!(log.matches("command=\"python3\"").count(), 2, "{log}");
    assert!(
        !log.contains("pid=-") && !log.contains(STDIO_TOKEN),
        "{log}"
    );
}

#[tokio::test]
async fn search_mixes_stdio_and_http_and_reports_stdio_startup_failures() {
    if !python3_available() {
        return;
    }
    let config = serve().await;
    stdio_connector(&config, "local", "normal", "");
    stdio_connector(&config, "crash", "early", "");
    let output = run(&config, &["search", "echo"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stdio_echo"), "{stdout}");
    assert!(stdout.contains("Echo a message."), "{stdout}");
    assert!(
        stdout.contains("Connector problems") && stdout.contains("fixture stderr"),
        "{stdout}"
    );
    assert!(
        stdout.contains(stdio_log(&config, "crash").to_str().unwrap()),
        "{stdout}"
    );
    assert!(
        stdout.contains("Check: mfleet connector show crash"),
        "{stdout}"
    );
    assert!(output.stderr.is_empty());

    let output = run(&config, &["search", "echo"], None, 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("stdio_echo"));
    let log = fs::read_to_string(stdio_log(&config, "local")).unwrap();
    assert_eq!(log.matches("command=\"python3\"").count(), 1, "{log}");
}

#[tokio::test]
async fn stdio_failure_reports_redacted_stderr_for_initialization_and_tool_calls() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    if !write_secrets(&config, &format!("test:\n  token: {STDIO_TOKEN:?}\n")) {
        return;
    }
    let fields = format!("{SECRET_ENV}{SETUP_METADATA}");
    stdio_connector(&config, "early", "early", &fields);
    stdio_connector(&config, "crash", "crash", &fields);
    for (name, args, expected) in [
        ("early", &["show", "early"][..], "fixture stderr [redacted]"),
        (
            "crash",
            &["call", "crash", "stdio_echo", "{}"][..],
            "tool request crashed [redacted]",
        ),
    ] {
        let output = run(&config, args, None, 4).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{stderr}");
        assert!(
            stderr.contains(stdio_log(&config, name).to_str().unwrap()),
            "{stderr}"
        );
        assert!(!stderr.contains(STDIO_TOKEN), "{stderr}");
        assert!(stderr.ends_with(PREREQUISITES_ERROR), "{stderr}");
    }
}

#[tokio::test]
async fn stdio_missing_command_is_a_config_error() {
    let config = tempfile::tempdir().unwrap();
    let command = "mfleet-command-that-does-not-exist";
    write_connector(
        config.path(),
        "missing",
        &format!("type: mcp\ncommand: {command}\n"),
    );

    let output = run(&config, &["show", "missing"], None, 3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(command) && stderr.contains("command not found"),
        "{stderr}"
    );
    assert!(
        stderr.contains(stdio_log(&config, "missing").to_str().unwrap()),
        "{stderr}"
    );
    let output = run(&config, &["search", "echo"], None, 3).await;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Check: mfleet connector show missing")
    );
}

#[tokio::test]
async fn missing_command_with_prerequisites_has_a_copyable_search_fix() {
    let config = tempfile::tempdir().unwrap();
    let name = "test's fixture";
    write_connector(
        config.path(),
        name,
        &format!("type: mcp\ncommand: mfleet-nonexistent-fixture\n{SETUP_METADATA}"),
    );
    let output = run(&config, &["call", name, "echo", PAYLOAD], None, 3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("command not found"));
    assert!(stderr.ends_with(PREREQUISITES_ERROR));
    let output = run(&config, &["search", "echo", "--json"], None, 3).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["problems"][0]["fix"],
        "mfleet connector show --metadata=prerequisites -- 'test'\\''s fixture'"
    );
    let output = run(
        &config,
        &["show", "--metadata=prerequisites", "--", name],
        None,
        0,
    )
    .await;
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{PREREQUISITES}\n")
    );
}

#[tokio::test]
async fn stdio_rotates_the_log_and_keeps_only_the_previous_file() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    stdio_connector(&config, "local", "normal", "");
    let log = stdio_log(&config, "local");
    let previous = log.with_extension("log.1");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&previous, "previous run").unwrap();
    let full = vec![b'x'; 1024 * 1024];
    fs::write(&log, &full).unwrap();
    run(&config, &["show", "local"], None, 0).await;
    assert_eq!(fs::read(previous).unwrap(), full);
    let current = fs::read_to_string(log).unwrap();
    assert!(current.contains("command=\"python3\"") && current.contains("fixture stderr"));
}

#[tokio::test]
async fn stdio_unusable_working_directory_is_a_config_error() {
    let config = tempfile::tempdir().unwrap();
    let cwd = config.path().join("unusable");
    write_connector(
        config.path(),
        "bad-cwd",
        &format!("type: mcp\ncommand: mfleet-nonexistent-fixture\ncwd: {cwd:?}\n{SETUP_METADATA}"),
    );
    let output = run(&config, &["show", "bad-cwd"], None, 3).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("working directory is unavailable"),
        "{stderr}"
    );
    assert!(stderr.contains(cwd.to_str().unwrap()), "{stderr}");
    assert!(stderr.ends_with(PREREQUISITES_ERROR), "{stderr}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("Metadata: prerequisites (mfleet connector show bad-cwd --metadata=full)\n")
    );

    fs::write(&cwd, "").unwrap();
    let output = run(&config, &["search", "echo", "--json"], None, 3).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["problems"][0]["kind"], "config", "{report}");
    assert_eq!(
        report["problems"][0]["fix"],
        "mfleet connector show bad-cwd --metadata=prerequisites"
    );
    assert!(
        report["problems"][0]["reason"]
            .as_str()
            .unwrap()
            .contains(cwd.to_str().unwrap()),
        "{report}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_preserves_a_successful_call_when_stderr_drain_times_out() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    // Any resolved value that appears in cleanup diagnostics also needs redaction.
    let connector = "private-connector-name";
    let secrets = format!("test:\n  token: {STDIO_TOKEN:?}\n  name: {connector:?}\n");
    if !write_secrets(&config, &secrets) {
        return;
    }
    let env = format!("{SECRET_ENV}  TEST_NAME: ${{secret:test.name}}\n");
    stdio_connector(&config, connector, "detached", &env);
    let output = timeout(
        Duration::from_secs(5),
        run(&config, &["call", connector, "stdio_echo", "{}"], None, 0),
    )
    .await;
    // Release the fixture even if the CLI has failed to return.
    fs::write(config.path().join("detach-release"), "").unwrap();
    let output = output.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "env correct: True; [redacted]\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("warning: timed out draining server stderr"),
        "{stderr}"
    );
    let redacted_path = stdio_log(&config, "[redacted]");
    assert!(stderr.contains(redacted_path.to_str().unwrap()), "{stderr}");
    assert!(
        !stderr.contains(connector) && !stderr.contains(STDIO_TOKEN),
        "{stderr}"
    );

    let log = fs::read_to_string(stdio_log(&config, connector)).unwrap();
    assert!(log.contains("fixture stderr [redacted]"), "{log}");
    assert!(!log.contains(STDIO_TOKEN), "{log}");
}

#[cfg(unix)]
async fn assert_stdio_processes_exit(args: &[&str], signals: &[&str], code: i32) {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    stdio_connector(&config, "hang", "hang", SETUP_METADATA);
    let cli = connector_command(&config, args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid_path = config.path().join("pids");
    let pids = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(pids) = fs::read_to_string(&pid_path)
                && pids.ends_with('\n')
            {
                break pids;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for (index, signal) in signals.iter().enumerate() {
        if index > 0 {
            // Let mfleet observe the first signal before sending another of the same kind.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            Command::new("kill")
                .args([*signal, &cli.id().unwrap().to_string()])
                .status()
                .await
                .unwrap()
                .success()
        );
    }
    let limit = if signals.len() > 1 { 3 } else { 27 };
    let output = timeout(Duration::from_secs(limit), cli.wait_with_output()).await;
    for (index, pid) in pids.split_whitespace().enumerate() {
        let ps = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .await
            .unwrap();
        let state = std::str::from_utf8(&ps.stdout).unwrap().trim();
        if !(state.is_empty() || (index > 0 && state.starts_with('Z'))) {
            // Clean up the fixture before reporting a regression.
            let leader = pids.split_whitespace().next().unwrap();
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{leader}")])
                .status()
                .await;
            panic!("process {pid} is still running ({state})");
        }
    }
    let output = output.unwrap().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    if signals.is_empty() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("timed out initializing MCP") && stdout.contains("fixture stderr"),
            "{stdout}"
        );
        assert!(stdout.contains("Check: mfleet connector show hang --metadata=prerequisites"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_timeout_reaps_the_server_and_stops_its_child() {
    assert_stdio_processes_exit(&["search", "echo"], &[], 4).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_ctrl_c_reaps_the_server_and_stops_its_child() {
    assert_stdio_processes_exit(&["search", "echo"], &["-INT"], 130).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_show_sigterm_reaps_the_server_and_stops_its_child() {
    assert_stdio_processes_exit(&["show", "hang"], &["-TERM"], 143).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_sighup_reaps_the_server_and_stops_its_child() {
    assert_stdio_processes_exit(&["search", "echo"], &["-HUP"], 129).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_second_ctrl_c_skips_the_grace_period_and_reaps_the_server() {
    assert_stdio_processes_exit(&["search", "echo"], &["-INT", "-INT"], 130).await;
}

const ACCESS_REQUIRED: &str = "require_access_token: true\n";
const WAIT_FOR_ACCESS_TOKEN: &str = "Never run `mfleet connector access` yourself. Raise the issue with the user and wait for the token.";

fn access_file(config: &TempDir) -> std::path::PathBuf {
    config.path().join("state/access-tokens.yml")
}

async fn access_in_terminal(config: &TempDir, streams: &str, args: &[&str], code: i32) -> Output {
    let mut command = Command::new("python3");
    configure_command(&mut command, config);
    let output = command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/with_terminal.py"
        ))
        .arg(streams)
        .arg(env!("CARGO_BIN_EXE_mfleet"))
        .args(["connector", "access"])
        .args(args)
        .output()
        .await
        .unwrap();
    // Successful stdout contains the minted credential.
    assert_eq!(output.status.code(), Some(code));
    output
}

fn minted_access_token(output: &Output, allowed: &str) -> (String, chrono::DateTime<chrono::Utc>) {
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let (header, listed) = stdout
        .split_once("Allowed tools:\n")
        .expect("missing tool list");
    assert_eq!(listed, allowed);
    let (token, expiry) = header.split_once("\nExpires at: ").expect("missing expiry");
    let token = token.strip_prefix("Access token: ").expect("missing token");
    assert!(token.starts_with("mfa_"));
    (
        token.to_owned(),
        expiry.trim().parse().expect("invalid expiry"),
    )
}

async fn call_with_token(
    config: &TempDir,
    connector: &str,
    tool: &str,
    token: Option<&str>,
    payload: &str,
    options: &[&str],
    code: i32,
) -> Output {
    let mut command = connector_command(config, &["call", connector, tool, payload]);
    if let Some(token) = token {
        command.arg("--access-token").arg(token);
    }
    let output = command.args(options).output().await.unwrap();
    assert_eq!(output.status.code(), Some(code));
    if let Some(token) = token {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    }
    output
}

#[tokio::test]
async fn access_refuses_redirected_streams_before_reading_configuration() {
    let config = tempfile::tempdir().unwrap();
    let expected = format!(
        "error: `mfleet connector access` is meant for the user to run in their own terminal. {WAIT_FOR_ACCESS_TOKEN}\n"
    );
    let output = run(&config, &["access", "test"], None, 2).await;
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, expected.as_bytes());
    assert!(!config.path().join("state").exists());

    if !python3_available() {
        return;
    }
    for streams in ["i", "o"] {
        let output = access_in_terminal(&config, streams, &["test"], 2).await;
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, expected.as_bytes());
    }
}

#[tokio::test]
async fn access_help_explains_regexp_anchors() {
    let config = tempfile::tempdir().unwrap();
    let output = run(&config, &["access", "--help"], None, 0).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Match anywhere in a tool name unless anchored with ^ or $"));
    assert!(stdout.contains("get_ also matches forget_all_mail"));
    assert!(stdout.contains("--tool-not-matches <REGEXP>"));
    assert!(
        stdout
            .contains("Exclude tools that match anywhere in the name unless anchored with ^ or $")
    );
}

#[tokio::test]
async fn access_combines_exclusion_with_the_other_filters() {
    if !python3_available() {
        return;
    }
    let config = serve().await;
    add_to_connector(&config, ACCESS_REQUIRED);

    let invalid = access_in_terminal(&config, "io", &["test", "--tool-not-matches", "["], 2).await;
    assert!(invalid.stdout.is_empty());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("invalid --tool-not-matches regexp"));
    assert!(!access_file(&config).exists());

    let empty = access_in_terminal(&config, "io", &["test", "--tool-not-matches", ".*"], 1).await;
    assert!(empty.stdout.is_empty());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no tools match"));
    assert!(!access_file(&config).exists());

    let exclusion =
        access_in_terminal(&config, "io", &["test", "--tool-not-matches", "say"], 0).await;
    assert!(exclusion.stderr.is_empty());
    minted_access_token(&exclusion, "  \"brief\"\n  \"echo\"\n  \"leak\"\n");

    let include_and_exclude = access_in_terminal(
        &config,
        "io",
        &[
            "test",
            "--tool-matches",
            "^(echo|essay)$",
            "--tool-not-matches",
            "cho",
        ],
        0,
    )
    .await;
    assert!(include_and_exclude.stderr.is_empty());
    let (token, _) = minted_access_token(&include_and_exclude, "  \"essay\"\n");
    call_with_token(&config, "test", "echo", Some(&token), PAYLOAD, &[], 5).await;

    let all_filters = access_in_terminal(
        &config,
        "io",
        &[
            "test",
            "--tool-matches",
            "^(echo|brief|essay|leak)$",
            "--tool-not-matches",
            "^(brief|essay)$",
            "--read-only",
        ],
        0,
    )
    .await;
    assert_eq!(
        all_filters.stderr,
        b"warning: --read-only skipped \"leak\" because readOnlyHint is missing or false\n"
    );
    let (token, _) = minted_access_token(&all_filters, "  \"echo\"\n");
    call_with_token(&config, "test", "echo", Some(&token), PAYLOAD, &[], 0).await;
}

#[tokio::test]
async fn access_denials_do_not_contact_the_server() {
    let contacted = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&contacted);
    let app = fixture_app().layer(middleware::from_fn(move |request: Request, next: Next| {
        let observed = Arc::clone(&observed);
        async move {
            observed.store(true, Ordering::SeqCst);
            next.run(request).await
        }
    }));
    let config = serve_app(app).await;
    add_to_connector(&config, ACCESS_REQUIRED);

    let expired = "fixture-expired-grant";
    let different = "fixture-other-connector";
    let wrong_tool = "fixture-different-tool";
    let digest = |token: &str| URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
    let past = "2001-01-02T00:00:00Z";
    let future = (chrono::Utc::now() + chrono::TimeDelta::hours(1)).to_rfc3339();
    let grants = json!({
        (digest(expired)): {
            "connector": "test", "tools": ["echo"],
            "created_at": "2001-01-01T00:00:00Z", "expires_at": past,
        },
        (digest(different)): {
            "connector": "another", "tools": ["echo"],
            "created_at": past, "expires_at": future,
        },
        (digest(wrong_tool)): {
            "connector": "test", "tools": ["private-tool"],
            "created_at": past, "expires_at": future,
        },
    });
    let store = access_file(&config);
    fs::create_dir(store.parent().unwrap()).unwrap();
    fs::write(&store, grants.to_string()).unwrap();

    for token in [
        None,
        Some(expired),
        Some(different),
        Some("fixture-unknown"),
        Some(wrong_tool),
    ] {
        let output = call_with_token(&config, "test", "echo", token, PAYLOAD, &[], 5).await;
        assert!(!contacted.load(Ordering::SeqCst));
        assert!(output.stdout.is_empty());
        let reason = if token == Some(wrong_tool) {
            "The access token for test does not allow this tool."
        } else {
            "test needs an access token from the user."
        };
        let expected = format!(
            "error: {reason} {WAIT_FOR_ACCESS_TOKEN} The user creates one with `mfleet connector access test`.\n"
        );
        assert_eq!(output.stderr, expected.as_bytes());
    }
    let stored = fs::read_to_string(store).unwrap();
    assert!(!stored.contains(&digest(expired)));
    assert!(stored.contains(&digest(wrong_tool)));
}

#[tokio::test]
async fn access_mints_a_frozen_grant_and_redacts_a_call_reply() {
    if !python3_available() {
        return;
    }
    let config = serve().await;
    let output = access_in_terminal(&config, "io", &["test"], 3).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("require_access_token"));
    add_to_connector(&config, ACCESS_REQUIRED);

    for args in [["--expires-in", "0m"], ["--tool-matches", "["]] {
        let output = access_in_terminal(&config, "io", &["test", args[0], args[1]], 2).await;
        assert!(String::from_utf8_lossy(&output.stderr).contains(args[0]));
    }
    let output = access_in_terminal(&config, "io", &["test", "--tool-matches", "^none$"], 1).await;
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no tools match"));
    let store = access_file(&config);
    assert!(!store.exists());

    let output = access_in_terminal(
        &config,
        "io",
        &["test", "--tool-matches", "^leak$", "--read-only"],
        1,
    )
    .await;
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"warning: --read-only skipped \"leak\" because readOnlyHint is missing or false\nerror: no tools match the access token filters\n"
    );
    assert!(!store.exists());

    let start = chrono::Utc::now();
    let output = access_in_terminal(
        &config,
        "io",
        &[
            "test",
            "--tool-matches",
            "^(echo|brief|leak)$",
            "--read-only",
        ],
        0,
    )
    .await;
    assert_eq!(
        output.stderr,
        b"warning: --read-only skipped \"brief\" because readOnlyHint is missing or false\nwarning: --read-only skipped \"leak\" because readOnlyHint is missing or false\n"
    );
    let (token, expiry) = minted_access_token(&output, "  \"echo\"\n");
    let lifetime = chrono::TimeDelta::hours(24);
    assert!((start + lifetime..=chrono::Utc::now() + lifetime).contains(&expiry));
    let yaml = fs::read_to_string(&store).unwrap();
    assert!(!yaml.contains(&token));
    assert!(yaml.contains(&URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))));

    // The fixture can call this name, but it never listed it when the token was minted.
    call_with_token(&config, "test", "two_blocks", Some(&token), "{}", &[], 5).await;
    let payload = json!({"message": format!("echo {token}")}).to_string();
    let output = call_with_token(
        &config,
        "test",
        "echo",
        Some(&token),
        &payload,
        &["--json"],
        0,
    )
    .await;
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value["content"][0]["text"].as_str() == Some("echo [redacted]"));
    assert!(value["structuredContent"]["message"].as_str() == Some("echo [redacted]"));
}

#[tokio::test]
async fn gated_connectors_can_be_inspected_without_a_grant() {
    let config = serve().await;
    add_to_connector(&config, ACCESS_REQUIRED);
    add_to_connector(&config, "metadata:\n  source: fixture\n");
    let output = run(&config, &["show", "test"], None, 0).await;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Tool calls require an access token.")
    );
    let output = run(&config, &["show", "test", "--metadata=source"], None, 0).await;
    assert_eq!(output.stdout, b"fixture\n");
    let output = run(&config, &["call", "test", "echo", "--help"], None, 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("Echo a message."));
    let output = run(&config, &["search", "echo", "--json"], None, 0).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"][0]["tool"], "echo");
    assert_eq!(report["problems"], json!([]));
    let output = run(&config, &["list"], None, 0).await;
    assert_eq!(output.stdout, b"test\n");
    assert!(!access_file(&config).exists());
}

#[tokio::test]
async fn explicit_false_keeps_access_grants_optional() {
    let config = serve().await;
    add_to_connector(&config, "require_access_token: false\n");
    let output = run(&config, &["show", "test"], None, 0).await;
    assert!(!String::from_utf8_lossy(&output.stdout).contains("require an access token"));
    let output = call_with_token(
        &config,
        "test",
        "echo",
        Some("fixture-unused"),
        PAYLOAD,
        &[],
        0,
    )
    .await;
    assert_eq!(output.stdout, format!("{MESSAGE}\n").as_bytes());
    assert!(!access_file(&config).exists());
}

#[tokio::test]
async fn stdio_grants_redact_output_and_logs() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    stdio_connector(&config, "local", "access-echo", ACCESS_REQUIRED);

    let output = call_with_token(&config, "local", "stdio_echo", None, "{}", &[], 5).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("mfleet connector access local"));
    let log = stdio_log(&config, "local");
    assert!(!log.exists());

    let output = access_in_terminal(&config, "io", &["local", "--read-only"], 1).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("--read-only skipped \"stdio_echo\""));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("the server provides no readOnlyHint annotations")
    );
    assert!(!access_file(&config).exists());

    let start = chrono::Utc::now();
    let output = access_in_terminal(&config, "io", &["local", "--expires-in", "30m"], 0).await;
    assert!(output.stderr.is_empty());
    let (token, expiry) = minted_access_token(&output, "  \"stdio_echo\"\n");
    let lifetime = chrono::TimeDelta::minutes(30);
    assert!((start + lifetime..=chrono::Utc::now() + lifetime).contains(&expiry));
    let payload = json!({"message": token}).to_string();
    let output = call_with_token(
        &config,
        "local",
        "stdio_echo",
        Some(&token),
        &payload,
        &[],
        0,
    )
    .await;
    assert_eq!(output.stdout, b"[redacted]\n");
    assert!(output.stderr.is_empty());
    let log = fs::read_to_string(log).unwrap();
    assert!(!log.contains(&token));
    assert!(log.contains("fixture echoed [redacted]"));
}

#[tokio::test]
async fn malformed_calls_do_not_echo_the_supplied_access_token() {
    let config = tempfile::tempdir().unwrap();
    let token = "fixture-secret-in-extra-argument";
    let combined = format!("--access-token={token}");
    for flags in [&["--access-token", token][..], &[&combined]] {
        let output = connector_command(&config, &["call", "test", "echo", "{}"])
            .args(flags)
            .arg(token)
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("unexpected argument"));
        assert!(stderr.contains("[redacted]"));
        assert!(!stderr.contains(token));
    }

    let output = call_with_token(&config, token, "echo", Some(token), "{}", &[], 3).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("connector \"[redacted]\" not found"));
}

#[tokio::test]
async fn access_never_saves_a_redacted_tool_name_as_a_grant() {
    if !python3_available() {
        return;
    }
    let config = tempfile::tempdir().unwrap();
    let tool_secret = "fixture-secret-tool-name";
    if !write_secrets(&config, &format!("test:\n  token: {tool_secret}\n")) {
        return;
    }
    stdio_connector(
        &config,
        "local",
        "access-secret-name",
        &format!("{ACCESS_REQUIRED}{SECRET_ENV}"),
    );
    let output = access_in_terminal(&config, "io", &["local"], 4).await;
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("a tool name contains a credential"));
    assert!(!stderr.contains(tool_secret));
    assert!(!access_file(&config).exists());
}

#[tokio::test]
async fn tool_help_redacts_a_supplied_token_without_checking_its_grant() {
    let token = "fixture-token-in-tool-description";
    let config = serve_app(fixture_app_echoing(token.into())).await;
    add_to_connector(&config, ACCESS_REQUIRED);
    let output = call_with_token(&config, "test", "leak", Some(token), "{}", &["--help"], 0).await;
    assert!(String::from_utf8_lossy(&output.stdout).contains("Knows [redacted]"));
    assert!(!access_file(&config).exists());
}

#[tokio::test]
async fn list_reports_unknown_builtin() {
    let config = tempfile::tempdir().unwrap();
    write_connector(config.path(), "broken", "type: builtin\nbuiltin: gmail\n");
    let output = run(&config, &["list"], None, 3).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Connector problems"), "{stdout}");
    assert!(stdout.contains("gmail"), "{stdout}");
    assert!(
        stdout.contains("Check: mfleet connector show broken"),
        "{stdout}"
    );
}

#[tokio::test]
async fn insufficient_scope_exits_five_with_scope_hint() {
    let config = serve_with_auth().await;
    add_to_connector(&config, "headers:\n  Authorization: Bearer narrow\n");
    let output = run_without_sops(&config, &["call", "test", "echo", PAYLOAD], 5).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "the login does not grant the access this tool needs (HTTP 403, insufficient_scope)"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("The server accepts any of these scopes: repo"),
        "{stderr}"
    );
}
