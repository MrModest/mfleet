mod access;
mod gateway;
mod search;

use std::{
    future::Future,
    io::{self, Read, Write},
    path::Path,
    process::{self, ExitCode, Stdio},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::Value;

use mfleet_connectors::{
    Connector, ConnectorMetadata, Endpoint, HttpEndpoint, Transport,
    cache::ToolSummary,
    mcp::{CallToolResult, ContentBlock, JsonObject, Shutdown, Tool},
    oauth::{Login, LoginState, Redirect, TokenStore},
};
use mfleet_secrets::Secrets;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::timeout,
};

use crate::{
    gateway::client::Remote,
    operations::{
        self, Fault, FaultKind, Target, access::AccessRequest, config_dir, connect,
        connector_failure, resolve_target, run_async,
    },
};

use super::{CliResult, Failure, ResultExt};

#[derive(Subcommand)]
pub enum Command {
    /// List configured connectors.
    List,
    /// Show a connector's configuration, login state, reachability, and tools.
    Show {
        name: String,
        /// Read metadata from the file without connecting.
        #[arg(long, value_enum)]
        metadata: Option<MetadataField>,
        /// Refetch a gateway connector's tools even if cached.
        #[arg(long)]
        refresh: bool,
    },
    /// Search tools across configured connectors.
    Search {
        query: String,
        /// Maximum number of matches.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Refetch tool lists even if cached.
        #[arg(long)]
        refresh: bool,
        /// Print results and connector problems as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Log in to a connector that uses OAuth.
    Login { name: String },
    /// Delete a connector's stored OAuth tokens.
    Logout { name: String },
    /// Create a time-limited access token.
    ///
    /// For a connector on this host, run this in your own terminal. For a gateway connector, the gateway's owner is asked to approve the request.
    Access {
        name: String,
        /// Grant lifetime, for example 30m, 2h, or 1d.
        #[arg(long, default_value = "24h")]
        expires_in: String,
        /// Match anywhere in a tool name unless anchored with ^ or $.
        ///
        /// For example, get_ also matches forget_all_mail. Use ^get_ to match names starting with get_.
        #[arg(long, value_name = "REGEXP")]
        tool_matches: Option<String>,
        /// Exclude tools that match anywhere in the name unless anchored with ^ or $.
        ///
        /// For example, delete excludes undelete too. Use ^delete to exclude names starting with delete.
        #[arg(long, value_name = "REGEXP")]
        tool_not_matches: Option<String>,
        /// Allow only tools whose server sets readOnlyHint to true.
        #[arg(long)]
        read_only: bool,
    },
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
        /// Access token for a connector that requires one.
        #[arg(long, value_name = "TOKEN")]
        access_token: Option<String>,
        /// Print the MCP result as JSON.
        #[arg(long)]
        json: bool,
        /// With --help, refetch a gateway connector's tools even if cached.
        #[arg(long, requires = "help")]
        refresh: bool,
        /// Show help for the selected tool.
        #[arg(short, long)]
        help: bool,
    },
}

impl Command {
    pub fn access_token(&self) -> Option<&str> {
        match self {
            Self::Call { access_token, .. } => access_token.as_deref(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub enum MetadataField {
    Source,
    Prerequisites,
    Full,
}

pub fn run(command: Command) -> CliResult<ExitCode> {
    match command {
        Command::List => {
            let config = config_dir()?;
            let names =
                mfleet_connectors::list_names(&config.join("connectors")).code(Failure::Config)?;
            let mut valid = Vec::new();
            let mut problems = Vec::new();
            for name in names {
                match read_connector(&config, &name) {
                    Ok(_) => valid.push(name),
                    Err((_, error)) => problems.push((name, format!("{error:#}"))),
                }
            }
            let mut stdout = io::stdout().lock();
            for name in &valid {
                writeln!(stdout, "{name}").code(Failure::Operation)?;
            }
            if !problems.is_empty() {
                if !valid.is_empty() {
                    writeln!(stdout).code(Failure::Operation)?;
                }
                writeln!(stdout, "Connector problems").code(Failure::Operation)?;
                writeln!(stdout, "These connectors could not be listed.")
                    .code(Failure::Operation)?;
                for (name, error) in &problems {
                    writeln!(stdout, "  {name}: {error}").code(Failure::Operation)?;
                    writeln!(stdout, "    Check: mfleet connector show {name}")
                        .code(Failure::Operation)?;
                }
            }
            stdout.flush().code(Failure::Operation)?;
            Ok(list_exit_code(valid.len(), problems.len()))
        }
        Command::Search {
            query,
            limit,
            refresh,
            json,
        } => run_interruptible(|shutdown| search::run(&query, limit, refresh, json, shutdown)),
        Command::Show {
            name,
            metadata: Some(field),
            ..
        } => {
            let config = config_dir()?;
            let connector = read_connector(&config, &name)?;
            if let Transport::Gateway(_) = connector.transport {
                let secrets = Secrets::from_config_dir(&config);
                let remote = Remote::open(&config, &secrets, &name, connector, None)?;
                let metadata = run_async(remote.metadata())
                    .map_err(|failure| gateway::explain(&remote, failure))?;
                return show_metadata(&name, &metadata, field);
            }
            show_metadata(&name, &connector.metadata, field)
        }
        Command::Show {
            name,
            metadata: None,
            refresh,
        } => match open(&name, None)? {
            Source::Local(mut target) => target.run(show),
            Source::Gateway(remote) => run_async(gateway::show(&remote, refresh))
                .map_err(|failure| gateway::explain(&remote, failure)),
        },
        Command::Login { name } => {
            let target = load_local(&name, "login")?;
            run_async(login(&target))
        }
        Command::Logout { name } => {
            let target = load_local(&name, "logout")?;
            let (_, tokens) = oauth_target(&target)?;
            let removed = tokens.logout().code(Failure::Operation)?;
            let mut stdout = io::stdout().lock();
            if removed {
                writeln!(stdout, "Logged out of {name}.")
            } else {
                writeln!(stdout, "{name} had no stored tokens.")
            }
            .code(Failure::Operation)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Access {
            name,
            expires_in,
            tool_matches,
            tool_not_matches,
            read_only,
        } => access::run(
            &name,
            &AccessRequest {
                expires_in,
                tool_matches,
                tool_not_matches,
                read_only,
            },
        ),
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            help: true,
            access_token,
            refresh,
            ..
        } => match open(&name, access_token)? {
            Source::Local(mut target) => target.run(async |target, shutdown| {
                let tools = operations::tools(target, shutdown).await?;
                cache_tools(target, &tools);
                print_tool_help(tools, &tool)
            }),
            Source::Gateway(remote) => run_async(gateway::tool_help(&remote, &tool, refresh))
                .map_err(|failure| gateway::explain(&remote, failure)),
        },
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
            access_token,
            json,
            help: false,
            ..
        } => {
            let loaded = config_dir().and_then(|config| {
                read_connector(&config, &name).map(|connector| (config, connector))
            });
            // Protected calls must authorize before reading a payload from stdin.
            // For existing calls, report payload errors before config errors.
            if let Ok((_, connector)) = &loaded
                && connector.require_access_token
            {
                operations::authorize(&name, &tool, access_token.as_deref())
                    .map_err(|failure| explain(&name, &connector.metadata, failure))?;
            }
            let args = parse_payload(payload).code(Failure::Usage)?;
            let (config, connector) = loaded?;
            let secrets = Secrets::from_config_dir(&config);
            match open_source(&config, &secrets, &name, connector, access_token)? {
                Source::Local(mut target) => target.run(async |target, shutdown| {
                    let result = operations::call(target, tool, args, shutdown).await?;
                    print_result(&result, json)
                }),
                Source::Gateway(remote) => run_async(remote.call(tool, args))
                    .and_then(|result| print_result(&result, json))
                    .map_err(|failure| gateway::explain(&remote, failure)),
            }
        }
        Command::Call { .. } => Err((
            Failure::Usage,
            anyhow!("expected a connector, tool, and payload"),
        )),
    }
}

/// Where a connector's operations run.
enum Source {
    Local(Box<Target>),
    Gateway(Box<Remote>),
}

fn open(name: &str, access_token: Option<String>) -> CliResult<Source> {
    let config_dir = config_dir()?;
    let connector = read_connector(&config_dir, name)?;
    // Decrypts the secrets file only if the connector references a secret.
    let secrets = Secrets::from_config_dir(&config_dir);
    open_source(&config_dir, &secrets, name, connector, access_token)
}

fn open_source(
    config_dir: &Path,
    secrets: &Secrets,
    name: &str,
    connector: Connector,
    access_token: Option<String>,
) -> CliResult<Source> {
    if let Transport::Gateway(_) = connector.transport {
        return Remote::open(config_dir, secrets, name, connector, access_token)
            .map(|remote| Source::Gateway(Box::new(remote)));
    }
    let mut target = resolve_target(config_dir, secrets, name, connector)?;
    if let Some(token) = access_token {
        target.endpoint.redact_secret(token);
    }
    Ok(Source::Local(Box::new(target)))
}

fn oauth_target(target: &Target) -> CliResult<(&HttpEndpoint, &TokenStore)> {
    if let Endpoint::Http(endpoint) = &target.endpoint
        && let Some(tokens) = &target.tokens
    {
        return Ok((endpoint, tokens));
    }
    Err((
        Failure::Config,
        anyhow!(
            "connector {:?} does not use OAuth{}",
            target.name,
            if let Endpoint::Http(_) = target.endpoint {
                format!("; add `auth: oauth` to {}", target.path.display())
            } else {
                String::new()
            },
        ),
    ))
}

/// Loads a connector for a command that works only where the connector runs.
fn load_local(name: &str, command: &str) -> CliResult<Target> {
    let config_dir = config_dir()?;
    let connector = read_connector(&config_dir, name)?;
    refuse_gateway(name, &connector, command)?;
    resolve_target(
        &config_dir,
        &Secrets::from_config_dir(&config_dir),
        name,
        connector,
    )
}

fn refuse_gateway(name: &str, connector: &Connector, command: &str) -> CliResult<()> {
    let Transport::Gateway(gateway) = &connector.transport else {
        return Ok(());
    };
    Err((
        Failure::Config,
        anyhow!(
            "connector {name:?} runs on the mfleet gateway, where its logins and grants are kept\n  run on the gateway host: mfleet connector {command} {}",
            shell_arg(&gateway.connector)
        ),
    ))
}

fn list_exit_code(valid: usize, problems: usize) -> ExitCode {
    if valid == 0 && problems > 0 {
        ExitCode::from(Failure::Config as u8)
    } else {
        ExitCode::SUCCESS
    }
}

fn read_connector(config_dir: &Path, name: &str) -> CliResult<Connector> {
    if let Some(connector) = mfleet_connectors::load(config_dir, name).code(Failure::Config)? {
        return Ok(connector);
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

impl Target {
    fn run(
        &mut self,
        operation: impl AsyncFnOnce(&mut Self, Shutdown) -> CliResult<ExitCode>,
    ) -> CliResult<ExitCode> {
        let result = if self.is_stdio() {
            run_interruptible(|shutdown| operation(self, shutdown))
        } else {
            run_async(operation(self, Shutdown::default()))
        };
        result.map_err(|failure| explain(&self.name, &self.metadata, failure))
    }
}

fn cache_tools(target: &Target, tools: &[Tool]) {
    let Some(cache) = &target.cache else {
        return;
    };
    let summaries: Vec<_> = tools.iter().map(ToolSummary::from).collect();
    if let Err(error) = cache.write(&summaries, SystemTime::now()) {
        eprintln!("warning: connector {:?}: {error:#}", target.name);
    }
}

/// Adds advice to the failure of an operation that ran on this host.
fn explain(
    name: &str,
    metadata: &ConnectorMetadata,
    (failure, error): (Failure, anyhow::Error),
) -> (Failure, anyhow::Error) {
    let fault = Fault::classify(failure, &error, metadata);
    let plain = matches!(
        fault.kind,
        FaultKind::Operation | FaultKind::Usage | FaultKind::Config | FaultKind::Connection
    );
    if plain && fault.prerequisites.is_none() {
        // main looks for a closed stdout in the original error.
        return (failure, error);
    }
    (failure, anyhow!(advise(&fault, name, None)))
}

const WAIT_FOR_ACCESS_TOKEN: &str = "Never run `mfleet connector access` yourself. Raise the issue with the user and wait for the token.";

/// Describes a fault with what repairs it. `name` is the connector's name on
/// this host, and `gateway` its name on the gateway if it runs there, in
/// which case the repair belongs on the gateway host.
fn advise(fault: &Fault, name: &str, gateway: Option<&str>) -> String {
    let there = gateway.unwrap_or(name);
    let on = gateway.map_or("", |_| " on the gateway host");
    let message = &fault.message;
    match fault.kind {
        FaultKind::LoginRequired => format!(
            "connector {name:?} needs authorization\n  run{on}: mfleet connector login {}",
            shell_arg(there)
        ),
        // The client wrote the message for a connector the gateway lacks.
        FaultKind::InsufficientScope
        | FaultKind::ConnectorNotFound
        | FaultKind::AccessNotApproved => message.clone(),
        FaultKind::InsufficientOauthScope => format!(
            "{message}\n  Check{on}: auth.oauth.scopes in the connector file, then run: mfleet connector login {}",
            shell_arg(there)
        ),
        FaultKind::AccessTokenRequired | FaultKind::ToolNotAllowed => {
            let not_allowed = fault.kind == FaultKind::ToolNotAllowed;
            let reason = match (not_allowed, gateway) {
                (true, _) => format!("The access token for {name} does not allow this tool."),
                (false, None) => format!("{name} needs an access token from the user."),
                (false, Some(_)) => format!("{name} needs an access token."),
            };
            let command = format!("`mfleet connector access {}`", shell_arg(name));
            if gateway.is_some() {
                format!(
                    "{reason} Run {command} to request one. The gateway's owner will be asked to approve it."
                )
            } else {
                format!("{reason} {WAIT_FOR_ACCESS_TOKEN} The user creates one with {command}.")
            }
        }
        _ => {
            let place = gateway.map_or("", |_| "on the gateway: ");
            let mut text = format!("{place}{message}");
            if let Some(command) = &fault.command {
                text.push_str(&format!("\n  run{on}: {command}"));
            }
            if let Some(prerequisites) = &fault.prerequisites {
                text.push_str(&format!("\n  Prerequisites{on}:"));
                for line in prerequisites.trim_end_matches(['\r', '\n']).lines() {
                    text.push_str("\n  ");
                    text.push_str(line);
                }
            }
            text
        }
    }
}

fn metadata_command(name: &str, field: &str) -> String {
    let argument = shell_arg(name);
    if argument.starts_with("-- ") {
        format!("mfleet connector show --metadata={field} {argument}")
    } else {
        format!("mfleet connector show {argument} --metadata={field}")
    }
}

pub(crate) fn shell_arg(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && !name.starts_with('-')
    {
        name.into()
    } else {
        format!("-- '{}'", name.replace('\'', "'\\''"))
    }
}

fn show_metadata(
    name: &str,
    metadata: &ConnectorMetadata,
    field: MetadataField,
) -> CliResult<ExitCode> {
    let mut stdout = io::stdout().lock();
    let result = match field {
        MetadataField::Source => metadata
            .source
            .as_deref()
            .map(|value| write_metadata(&mut stdout, value)),
        MetadataField::Prerequisites => metadata
            .prerequisites
            .as_deref()
            .map(|value| write_metadata(&mut stdout, value)),
        MetadataField::Full => {
            if let Some(source) = &metadata.source {
                writeln!(stdout, "Source: {source}").code(Failure::Operation)?;
            }
            if let Some(text) = &metadata.prerequisites {
                writeln!(stdout, "Prerequisites:").code(Failure::Operation)?;
                write_metadata(&mut stdout, text).code(Failure::Operation)?;
            }
            (metadata.source.is_some() || metadata.prerequisites.is_some()).then_some(Ok(()))
        }
    };
    if let Some(result) = result {
        result
            .and_then(|()| stdout.flush())
            .code(Failure::Operation)?;
    } else {
        let missing = match field {
            MetadataField::Source => "source metadata",
            MetadataField::Prerequisites => "prerequisites metadata",
            MetadataField::Full => "metadata",
        };
        eprintln!("Connector {name:?} has no {missing}.");
    }
    Ok(ExitCode::SUCCESS)
}

fn write_metadata(out: &mut impl Write, value: &str) -> io::Result<()> {
    out.write_all(value.as_bytes())?;
    if !value.ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn shutdown_signals() -> io::Result<impl AsyncFnMut() -> io::Result<u8>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move || {
        let kind = tokio::select! {
            _ = interrupt.recv() => SignalKind::interrupt(),
            _ = terminate.recv() => SignalKind::terminate(),
            _ = hangup.recv() => SignalKind::hangup(),
        };
        Ok(128 + kind.as_raw_value() as u8)
    })
}

#[cfg(not(unix))]
pub(crate) fn shutdown_signals() -> io::Result<impl AsyncFnMut() -> io::Result<u8>> {
    Ok(async || tokio::signal::ctrl_c().await.map(|()| 130))
}

fn run_interruptible<F: Future<Output = CliResult<ExitCode>>>(
    operation: impl FnOnce(Shutdown) -> F,
) -> CliResult<ExitCode> {
    run_async(async {
        let mut signal = shutdown_signals()
            .context("could not listen for shutdown signals")
            .code(Failure::Operation)?;
        let shutdown = Shutdown::default();
        let operation = operation(shutdown.clone());
        tokio::pin!(operation);
        let code = tokio::select! {
            biased;
            received = signal() => received.context("could not receive shutdown signal").code(Failure::Operation)?,
            result = &mut operation => return result,
        };
        shutdown.interrupt.cancel();
        tokio::select! {
            received = signal() => {
                if received.is_ok() {
                    shutdown.force.cancel();
                }
                let _ = operation.await;
            }
            _ = &mut operation => {}
        }
        Ok(ExitCode::from(code))
    })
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

fn metadata_fields(metadata: &ConnectorMetadata) -> Option<&'static str> {
    match (&metadata.source, &metadata.prerequisites) {
        (Some(_), Some(_)) => Some("source, prerequisites"),
        (Some(_), None) => Some("source"),
        (None, Some(_)) => Some("prerequisites"),
        (None, None) => None,
    }
}

async fn show(target: &mut Target, shutdown: Shutdown) -> CliResult<ExitCode> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "File: {}", target.path.display()).code(Failure::Operation)?;
    let kind = match &target.endpoint {
        Endpoint::Builtin(_) => "builtin",
        Endpoint::Http(_) | Endpoint::Stdio(_) => "mcp",
    };
    writeln!(stdout, "Type: {kind}").code(Failure::Operation)?;
    if target.require_access_token {
        writeln!(stdout, "Tool calls require an access token.").code(Failure::Operation)?;
    }
    if let Some(fields) = metadata_fields(&target.metadata) {
        let command = metadata_command(&target.name, "full");
        writeln!(stdout, "Metadata: {fields} ({command})").code(Failure::Operation)?;
    }
    // Templates print as written, so resolved secrets never reach stdout.
    match &target.endpoint {
        Endpoint::Http(endpoint) => {
            let http = &endpoint.config;
            writeln!(stdout, "URL: {}", http.url).code(Failure::Operation)?;
            if !http.headers.is_empty() {
                writeln!(stdout, "Headers:").code(Failure::Operation)?;
                for (name, value) in &http.headers {
                    writeln!(stdout, "  {name}: {value}").code(Failure::Operation)?;
                }
            }
        }
        Endpoint::Stdio(endpoint) => {
            let stdio = &endpoint.config;
            writeln!(stdout, "Command: {:?}", stdio.command).code(Failure::Operation)?;
            writeln!(stdout, "Args: {:?}", stdio.args).code(Failure::Operation)?;
            writeln!(stdout, "Cwd: {}", endpoint.cwd.display()).code(Failure::Operation)?;
            if !stdio.env.is_empty() {
                writeln!(stdout, "Env:").code(Failure::Operation)?;
                for (name, value) in &stdio.env {
                    writeln!(stdout, "  {name}: {value}").code(Failure::Operation)?;
                }
            }
        }
        Endpoint::Builtin(endpoint) => {
            let name = endpoint.config.connector.name();
            writeln!(stdout, "Built-in: {name}").code(Failure::Operation)?;
        }
    }
    if let Endpoint::Http(endpoint) = &target.endpoint
        && let (Some(auth), Some(tokens)) = (&endpoint.config.auth, &target.tokens)
    {
        writeln!(stdout, "Auth: oauth").code(Failure::Operation)?;
        if let Some(client_id) = &auth.client_id {
            writeln!(stdout, "  Client ID: {client_id}").code(Failure::Operation)?;
        }
        if let Some(scopes) = &auth.scopes {
            writeln!(stdout, "  Scopes: {}", scopes.join(" ")).code(Failure::Operation)?;
        }
        // A secret may be written literally in the file, so never print it.
        if auth.client_secret.is_some() {
            writeln!(stdout, "  Client secret: configured").code(Failure::Operation)?;
        }
        let state = match tokens.state().code(Failure::Config)? {
            LoginState::LoggedIn => "logged in".to_owned(),
            LoginState::Refreshable => {
                "access token due for a refresh, which happens on the next use".to_owned()
            }
            LoginState::LoginRequired => {
                format!(
                    "login required (run: mfleet connector login {})",
                    shell_arg(&target.name)
                )
            }
        };
        writeln!(stdout, "Login: {state}").code(Failure::Operation)?;
    }
    stdout.flush().code(Failure::Operation)?;
    drop(stdout);
    let client = connect(target, shutdown, None).await;
    let mut stdout = io::stdout().lock();
    let reachable = writeln!(
        stdout,
        "Reachable: {}",
        if client.is_ok() { "yes" } else { "no" }
    );
    if let Err(error) = reachable {
        // Even a broken stdout must let the child shut down.
        if let Ok(client) = client {
            let _ = client.finish(Ok(())).await;
        }
        return Err((Failure::Operation, error.into()));
    }
    let client = client?;
    let tools = client.list_tools().await;
    let tools = client.finish(tools).await.map_err(connector_failure)?;
    cache_tools(target, &tools);

    writeln!(stdout, "Tools:").code(Failure::Operation)?;
    write_tools(&mut stdout, &tools).code(Failure::Operation)?;
    stdout.flush().code(Failure::Operation)?;
    Ok(ExitCode::SUCCESS)
}

fn write_tools(out: &mut impl Write, tools: &[Tool]) -> io::Result<()> {
    for tool in tools {
        let summary = tool
            .description
            .as_deref()
            .and_then(|description| description.lines().next());
        match summary {
            Some(summary) if !summary.is_empty() => writeln!(out, "  {}  {summary}", tool.name),
            _ => writeln!(out, "  {}", tool.name),
        }?;
    }
    Ok(())
}

fn print_tool_help(tools: Vec<Tool>, name: &str) -> CliResult<ExitCode> {
    let tool = tools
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

fn print_result(result: &CallToolResult, json: bool) -> CliResult<ExitCode> {
    write_result(result, json).code(Failure::Operation)?;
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

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Runs the browser login. The authorization server redirects the browser to
/// a loopback port; on a host without a browser, the user can paste the
/// address the browser ended up on instead. Only a redirect that belongs to
/// this login counts, and whichever arrives first wins.
async fn login(target: &Target) -> CliResult<ExitCode> {
    let (endpoint, tokens) = oauth_target(target)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("could not listen for the login redirect")
        .code(Failure::Operation)?;
    let port = listener.local_addr().code(Failure::Operation)?.port();
    let redirect_uri =
        url::Url::parse(&format!("http://127.0.0.1:{port}/callback")).code(Failure::Operation)?;
    let login = Login::start(endpoint, tokens, redirect_uri)
        .await
        .with_context(|| format!("could not start the login to {}", endpoint.config.url))
        .code(Failure::Connection)?;

    eprintln!(
        "Open this URL to log in to {}:\n\n  {}\n\nWaiting for the browser. Without one on this host, open the URL elsewhere and paste the address it ends up on here.",
        target.name,
        login.url()
    );
    open_browser(login.url());
    let mut pasted = stdin_lines();
    let retry = |error: anyhow::Error| {
        (
            Failure::Authorization,
            anyhow!(
                "{error:#}\n  run: mfleet connector login {}",
                shell_arg(&target.name)
            ),
        )
    };
    let redirect = timeout(LOGIN_TIMEOUT, async {
        tokio::select! {
            redirect = wait_for_redirect(&listener, &login) => redirect,
            redirect = read_pasted_redirect(&mut pasted, &login) => Ok(redirect),
        }
    })
    .await
    .map_err(|_| {
        retry(anyhow!(
            "the login did not finish within {} minutes",
            LOGIN_TIMEOUT.as_secs() / 60
        ))
    })?
    .code(Failure::Operation)?;
    login.finish(redirect).await.map_err(retry)?;
    println!("Logged in to {}.", target.name);
    Ok(ExitCode::SUCCESS)
}

/// Answers requests on the loopback port until one is this login's redirect.
async fn wait_for_redirect(listener: &TcpListener, login: &Login) -> Result<Redirect> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .context("could not accept the login redirect")?;
        // A browser may open a connection and send nothing on it.
        let Ok(Ok(head)) = timeout(Duration::from_secs(5), read_request_head(&mut stream)).await
        else {
            continue;
        };
        let path = head
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or_default();
        let redirect = login.accept(&format!("http://127.0.0.1:{}{path}", port_of(listener)));
        let (status, body) = match &redirect {
            Ok(_) => ("200 OK", "Login received. You can close this tab."),
            Err(_) => (
                "404 Not Found",
                "This is not the redirect for the running login.",
            ),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes()).await;
        if let Ok(redirect) = redirect {
            return Ok(redirect);
        }
    }
}

fn port_of(listener: &TcpListener) -> u16 {
    listener.local_addr().map_or(0, |address| address.port())
}

async fn read_request_head(stream: &mut tokio::net::TcpStream) -> io::Result<String> {
    let mut head = vec![0; 8192];
    let mut len = 0;
    while len < head.len() && !head[..len].windows(4).any(|end| end == b"\r\n\r\n") {
        let read = stream.read(&mut head[len..]).await?;
        if read == 0 {
            break;
        }
        len += read;
    }
    Ok(String::from_utf8_lossy(&head[..len]).into_owned())
}

/// Reads stdin on its own thread. Tokio cannot cancel a blocking stdin read,
/// so reading it inside the runtime would keep the process waiting for Enter
/// after the browser redirect won; a plain thread just ends with the process.
fn stdin_lines() -> mpsc::UnboundedReceiver<String> {
    let (sender, receiver) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    receiver
}

/// Returns the first pasted line that is this login's redirect. Without one
/// it never returns, so the loopback redirect can still win.
async fn read_pasted_redirect(
    lines: &mut mpsc::UnboundedReceiver<String>,
    login: &Login,
) -> Redirect {
    while let Some(line) = lines.recv().await {
        if line.trim().is_empty() {
            continue;
        }
        match login.accept(&line) {
            Ok(redirect) => return redirect,
            Err(error) => eprintln!(
                "That is not the redirect for this login ({error:#}). Paste the full URL from the browser's address bar."
            ),
        }
    }
    std::future::pending().await
}

/// Opens the URL with `$BROWSER`, else the desktop's opener. Failing is fine:
/// the URL is printed too.
fn open_browser(url: &str) {
    let program = std::env::var_os("BROWSER").unwrap_or_else(|| {
        if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        }
        .into()
    });
    let _ = process::Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    #[test]
    fn list_exit_depends_on_valid_connectors_and_problems() {
        assert_eq!(super::list_exit_code(0, 0), std::process::ExitCode::SUCCESS);
        assert_eq!(super::list_exit_code(1, 0), std::process::ExitCode::SUCCESS);
        assert_eq!(super::list_exit_code(1, 1), std::process::ExitCode::SUCCESS);
        assert_eq!(super::list_exit_code(0, 1), std::process::ExitCode::from(3));
    }
}
