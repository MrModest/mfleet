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
    Connector,
    mcp::{CallToolResult, ContentBlock, JsonObject, McpClient},
};

#[derive(Subcommand)]
pub enum Command {
    /// List configured connectors.
    List,
    /// Show a connector's configuration, reachability, and tools.
    Show { name: String },
    /// Call a connector tool.
    #[command(disable_help_flag = true)]
    Call {
        #[arg(required_unless_present = "help")]
        name: Option<String>,
        #[arg(required_unless_present = "help")]
        tool: Option<String>,
        /// A JSON object, or - to read the object from stdin.
        #[arg(required_unless_present = "help", conflicts_with = "help")]
        payload: Option<String>,
        /// Print the MCP result as JSON.
        #[arg(long, conflicts_with = "help")]
        json: bool,
        /// Show help for the selected tool.
        #[arg(short, long)]
        help: bool,
    },
}

pub enum Failure {
    Operation = 1,
    Usage = 2,
    Config = 3,
    Connection = 4,
}

type CliResult<T> = Result<T, (Failure, anyhow::Error)>;

pub fn run(command: Command) -> CliResult<ExitCode> {
    match command {
        Command::List => {
            let names = mfleet_connectors::list(&config_dir()?)
                .map_err(|error| (Failure::Config, error))?;
            let mut stdout = io::stdout().lock();
            for name in names {
                writeln!(stdout, "{name}").map_err(|error| (Failure::Operation, error.into()))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Show { name } => {
            let connector = load(&name)?;
            run_network(show(&connector))
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            help: true,
            ..
        } => {
            let connector = load(&name)?;
            run_network(help_for_tool(&connector, &tool))
        }
        Command::Call { help: true, .. } => {
            let mut cli = crate::Cli::command();
            cli.build();
            cli.find_subcommand_mut("connector")
                .and_then(|connector| connector.find_subcommand_mut("call"))
                .expect("call is a connector subcommand")
                .print_long_help()
                .map_err(|error| (Failure::Operation, error.into()))?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            payload: Some(payload),
            json,
            help: false,
        } => {
            let args = parse_payload(payload).map_err(|error| (Failure::Usage, error))?;
            let connector = load(&name)?;
            run_network(call(&connector, tool, args, json))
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

fn load(name: &str) -> CliResult<Connector> {
    let config_dir = config_dir()?;
    let result = mfleet_connectors::load(&config_dir, name);
    if let Err(error) = &result
        && error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
    {
        let directory = config_dir.join("connectors");
        let names =
            mfleet_connectors::list_names(&directory).map_err(|error| (Failure::Config, error))?;
        let configured = if names.is_empty() {
            format!("none (add files to {})", directory.display())
        } else {
            names.join(", ")
        };
        return Err((
            Failure::Config,
            anyhow!("connector {name:?} not found\n  configured: {configured}"),
        ));
    }
    result.map_err(|error| (Failure::Config, error))
}

fn run_network<T>(operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the network runtime")
        .map_err(|error| (Failure::Operation, error))?;
    runtime.block_on(operation)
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

async fn show(connector: &Connector) -> CliResult<ExitCode> {
    println!("File: {}", connector.path.display());
    println!("Type: mcp");
    println!("URL: {}", connector.url);
    let client = McpClient::connect(&connector.url).await;
    println!("Reachable: {}", if client.is_ok() { "yes" } else { "no" });
    let client = client.map_err(|error| (Failure::Connection, error))?;
    let tools = client.list_tools().await;
    client.close().await;
    let tools = tools.map_err(|error| (Failure::Connection, error))?;

    println!("Tools:");
    for tool in tools {
        let summary = tool
            .description
            .as_deref()
            .and_then(|description| description.lines().next());
        match summary {
            Some(summary) if !summary.is_empty() => println!("  {}  {summary}", tool.name),
            _ => println!("  {}", tool.name),
        }
    }
    Ok(ExitCode::SUCCESS)
}

async fn help_for_tool(connector: &Connector, name: &str) -> CliResult<ExitCode> {
    let client = McpClient::connect(&connector.url)
        .await
        .map_err(|error| (Failure::Connection, error))?;
    let tools = client.list_tools().await;
    client.close().await;
    let tool = tools
        .map_err(|error| (Failure::Connection, error))?
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| (Failure::Usage, anyhow!("unknown tool {name:?}")))?;
    let schema = serde_json::to_string_pretty(tool.input_schema.as_ref())
        .map_err(|error| (Failure::Operation, error.into()))?;

    println!("{}", tool.name);
    if let Some(description) = tool.description {
        println!("\n{description}");
    }
    println!("\nInput schema:\n{schema}");
    Ok(ExitCode::SUCCESS)
}

async fn call(
    connector: &Connector,
    tool: String,
    args: JsonObject,
    json: bool,
) -> CliResult<ExitCode> {
    let client = McpClient::connect(&connector.url)
        .await
        .map_err(|error| (Failure::Connection, error))?;
    let result = client.call_tool(tool, args).await;
    client.close().await;
    let result = result.map_err(|error| (Failure::Connection, error))?;
    write_result(&result, json).map_err(|error| (Failure::Operation, error))?;
    Ok(if result.is_error == Some(true) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn write_result(result: &CallToolResult, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, result)?;
        writeln!(stdout)?;
        return Ok(());
    }

    for block in &result.content {
        match block {
            ContentBlock::Text(content) => stdout.write_all(content.text.as_bytes())?,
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
    stdout.flush()?;
    Ok(())
}
