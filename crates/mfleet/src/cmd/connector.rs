use std::{
    future::Future,
    io::{self, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory, Subcommand};
use serde_json::Value;

use mfleet_connectors::{
    Connector, Endpoint,
    mcp::{CallToolResult, ContentBlock, JsonObject, McpClient},
};
use mfleet_secrets::Secrets;

use super::{CliResult, Failure, ResultExt};

#[derive(Subcommand)]
pub enum Command {
    /// List configured connectors.
    List,
    /// Show a connector's configuration, reachability, and tools.
    Show { name: String },
    /// Call a connector tool.
    #[command(
        disable_help_flag = true,
        after_help = "A tool call requires NAME, TOOL, and PAYLOAD. Use NAME TOOL --help to inspect a tool."
    )]
    Call {
        #[arg(required_unless_present = "help")]
        name: Option<String>,
        #[arg(required_unless_present = "help")]
        tool: Option<String>,
        /// A JSON object, or - to read the object from stdin.
        #[arg(required_unless_present = "help")]
        payload: Option<String>,
        /// Print the MCP result as JSON.
        #[arg(long)]
        json: bool,
        /// Show help for the selected tool.
        #[arg(short, long)]
        help: bool,
    },
}

pub fn run(command: Command) -> CliResult<ExitCode> {
    match command {
        Command::List => {
            let names = mfleet_connectors::list(&config_dir()?).code(Failure::Config)?;
            let mut stdout = io::stdout().lock();
            for name in names {
                writeln!(stdout, "{name}").code(Failure::Operation)?;
            }
            stdout.flush().code(Failure::Operation)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Show { name } => {
            let target = load(&name)?;
            run_network(&target, show(&target))
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            help: true,
            ..
        } => {
            let target = load(&name)?;
            run_network(&target, help_for_tool(&target, &tool))
        }
        Command::Call { help: true, .. } => {
            let mut cli = crate::Cli::command();
            cli.build();
            cli.find_subcommand_mut("connector")
                .and_then(|connector| connector.find_subcommand_mut("call"))
                .expect("call is a connector subcommand")
                .print_long_help()
                .code(Failure::Operation)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            payload: Some(payload),
            json,
            help: false,
        } => {
            let args = parse_payload(payload).code(Failure::Usage)?;
            let target = load(&name)?;
            run_network(&target, call(&target, tool, args, json))
        }
        Command::Call { .. } => Err((
            Failure::Usage,
            anyhow!("expected a connector, tool, and payload"),
        )),
    }
}

fn config_dir() -> CliResult<PathBuf> {
    mfleet_config::config_dir().ok_or_else(|| {
        (
            Failure::Config,
            anyhow!("could not resolve the config directory; set MFLEET_CONFIG_DIR"),
        )
    })
}

/// A loaded connector together with its resolved endpoint.
struct Target {
    connector: Connector,
    endpoint: Endpoint,
    /// Secret values used by the endpoint, to keep them out of error messages.
    secrets: Vec<String>,
}

fn load(name: &str) -> CliResult<Target> {
    let config_dir = config_dir()?;
    if let Some(connector) = mfleet_connectors::load(&config_dir, name).code(Failure::Config)? {
        // Decrypts the secrets file only if the connector references a secret.
        let store = Secrets::from_config_dir(&config_dir);
        let mut secrets = Vec::new();
        let endpoint = connector
            .resolve(|key| {
                let value = store.get(key)?;
                secrets.push(value.clone());
                Ok(value)
            })
            .code(Failure::Config)?;
        return Ok(Target {
            connector,
            endpoint,
            secrets,
        });
    }
    let directory = config_dir.join("connectors");
    let names = mfleet_connectors::list_names(&directory).code(Failure::Config)?;
    let configured = if names.is_empty() {
        format!("none (add files to {})", directory.display())
    } else {
        names.join(", ")
    };
    Err((
        Failure::Config,
        anyhow!("connector {name:?} not found\n  configured: {configured}"),
    ))
}

fn run_network<T>(target: &Target, operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the network runtime")
        .code(Failure::Operation)?;
    runtime
        .block_on(operation)
        .map_err(|(failure, error)| (failure, redact(error, &target.secrets)))
}

/// Replaces secret values in an error message, in case a library quoted one,
/// for example a URL with a secret in its query.
fn redact(error: anyhow::Error, secrets: &[String]) -> anyhow::Error {
    let message = format!("{error:#}");
    if !secrets
        .iter()
        .any(|secret| !secret.is_empty() && message.contains(secret.as_str()))
    {
        return error;
    }
    let redacted = secrets
        .iter()
        .filter(|secret| !secret.is_empty())
        .fold(message, |message, secret| {
            message.replace(secret.as_str(), "[redacted]")
        });
    anyhow!(redacted)
}

async fn connect(target: &Target) -> CliResult<McpClient> {
    McpClient::connect(&target.endpoint)
        .await
        .with_context(|| format!("could not connect to {}", target.connector.url))
        .code(Failure::Connection)
}

fn parse_payload(mut payload: String) -> Result<JsonObject> {
    if payload == "-" {
        payload.clear();
        io::stdin()
            .read_to_string(&mut payload)
            .context("reading the payload from stdin")?;
    }
    let value = serde_json::from_str(&payload).context("invalid JSON payload")?;
    let Value::Object(object) = value else {
        bail!("payload must be a JSON object");
    };
    Ok(object)
}

async fn show(target: &Target) -> CliResult<ExitCode> {
    let connector = &target.connector;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "File: {}", connector.path.display()).code(Failure::Operation)?;
    writeln!(stdout, "Type: mcp").code(Failure::Operation)?;
    // Templates print as written, so resolved secrets never reach stdout.
    writeln!(stdout, "URL: {}", connector.url).code(Failure::Operation)?;
    if !connector.headers.is_empty() {
        writeln!(stdout, "Headers:").code(Failure::Operation)?;
        for (name, value) in &connector.headers {
            writeln!(stdout, "  {name}: {value}").code(Failure::Operation)?;
        }
    }
    let client = connect(target).await;
    writeln!(
        stdout,
        "Reachable: {}",
        if client.is_ok() { "yes" } else { "no" }
    )
    .code(Failure::Operation)?;
    let client = client?;
    let tools = client.list_tools().await;
    client.close().await;
    let tools = tools.code(Failure::Connection)?;

    writeln!(stdout, "Tools:").code(Failure::Operation)?;
    for tool in tools {
        let summary = tool
            .description
            .as_deref()
            .and_then(|description| description.lines().next());
        match summary {
            Some(summary) if !summary.is_empty() => writeln!(stdout, "  {}  {summary}", tool.name),
            _ => writeln!(stdout, "  {}", tool.name),
        }
        .code(Failure::Operation)?;
    }
    stdout.flush().code(Failure::Operation)?;
    Ok(ExitCode::SUCCESS)
}

async fn help_for_tool(target: &Target, name: &str) -> CliResult<ExitCode> {
    let client = connect(target).await?;
    let tools = client.list_tools().await;
    client.close().await;
    let tool = tools
        .code(Failure::Connection)?
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| (Failure::Usage, anyhow!("unknown tool {name:?}")))?;
    let schema =
        serde_json::to_string_pretty(tool.input_schema.as_ref()).code(Failure::Operation)?;

    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", tool.name).code(Failure::Operation)?;
    if let Some(description) = tool.description {
        writeln!(stdout, "\n{description}").code(Failure::Operation)?;
    }
    writeln!(stdout, "\nInput schema:\n{schema}").code(Failure::Operation)?;
    stdout.flush().code(Failure::Operation)?;
    Ok(ExitCode::SUCCESS)
}

async fn call(target: &Target, tool: String, args: JsonObject, json: bool) -> CliResult<ExitCode> {
    let client = connect(target).await?;
    let result = client.call_tool(tool, args).await;
    client.close().await;
    let result = result.code(Failure::Connection)?;
    write_result(&result, json).code(Failure::Operation)?;
    Ok(if result.is_error == Some(true) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn write_result(result: &CallToolResult, json: bool) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, result)?;
        writeln!(stdout)?;
        return stdout.flush();
    }
    if result.content.is_empty()
        && let Some(content) = &result.structured_content
    {
        serde_json::to_writer_pretty(&mut stdout, content)?;
        writeln!(stdout)?;
        return stdout.flush();
    }

    let mut needs_newline = false;
    for block in &result.content {
        match block {
            ContentBlock::Text(content) => {
                if needs_newline {
                    writeln!(stdout)?;
                }
                stdout.write_all(content.text.as_bytes())?;
                needs_newline = !content.text.ends_with('\n');
            }
            ContentBlock::Image(content) => {
                eprintln!("[image, {} base64 bytes]", content.data.len())
            }
            ContentBlock::Audio(content) => {
                eprintln!("[audio, {} base64 bytes]", content.data.len())
            }
            ContentBlock::Resource(_) => eprintln!("[embedded resource]"),
            ContentBlock::ResourceLink(content) => eprintln!("[resource link: {}]", content.uri),
            _ => eprintln!("[non-text content]"),
        }
    }
    if needs_newline {
        writeln!(stdout)?;
    }
    stdout.flush()
}
