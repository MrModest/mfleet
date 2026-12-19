use std::{
    fs, io,
    path::Path,
    process::{Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    extract::Request,
    http::Method,
    middleware::{self, Next},
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        DiscoverRequestMethod, DiscoverResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, Resource, ResourceContents, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpSocket},
    process::Command,
};

const PAYLOAD: &str = r#"{"message":"  hello\nworld  "}"#;
const MESSAGE: &str = "  hello\nworld  ";

fn write_connector(config: &Path, name: &str, yaml: &str) {
    let dir = config.join("connectors");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{name}.yml")), yaml).unwrap();
}

fn connector_command(config: &TempDir, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    command
        .env("MFLEET_CONFIG_DIR", config.path())
        .env("NO_PROXY", "127.0.0.1")
        .arg("connector")
        .args(args);
    command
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

struct TestServer;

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
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "echo",
            "Echo a message.\nThe full description has a second line.",
            schema.as_object().unwrap().clone(),
        )]))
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

async fn serve() -> TempDir {
    let service = StreamableHttpService::new(
        || Ok(TestServer),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    serve_app(Router::new().nest_service("/mcp", service)).await
}

async fn serve_app(app: Router) -> TempDir {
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
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    config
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
    let output = run(&config, &["list"], None, 3).await;
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("broken.yml"), "{stderr}");
    assert!(stderr.contains("unexpected"), "{stderr}");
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
    let output = run(&config, &["call", "test", "fail", "{}"], None, 1).await;
    assert_eq!(output.stdout, b"tool failed\n");

    let json = run(&config, &["call", "test", "fail", "{}", "--json"], None, 1).await;
    let result: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(result["isError"], true);
}

#[tokio::test]
async fn protocol_error_exits_four() {
    let config = serve().await;
    let output = run(&config, &["call", "test", "missing", "{}"], None, 4).await;
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown tool"));
}
