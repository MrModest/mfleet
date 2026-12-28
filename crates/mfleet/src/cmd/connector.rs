mod access;
mod search;

use std::{
    future::Future,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{self, ExitCode, Stdio},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory, Subcommand, ValueEnum};
use serde_json::Value;

use mfleet_connectors::{
    Connector, ConnectorMetadata, Endpoint, HttpEndpoint,
    cache::{ToolCache, ToolSummary},
    mcp::{
        CallToolResult, ContentBlock, JsonObject, McpClient, ServerUnavailable, Shutdown,
        StdioConfigError, Tool,
    },
    oauth::{self, Login, LoginRequired, LoginState, Redirect, TokenStore},
};
use mfleet_secrets::{MissingSecret, Secrets};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::{Instant, timeout},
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
    /// Create a time-limited access token in your terminal.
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
        } => {
            let connector = read_connector(&config_dir()?, &name)?;
            show_metadata(&name, &connector.metadata, field)
        }
        Command::Show {
            name,
            metadata: None,
        } => {
            let mut target = load(&name)?;
            target.run(show)
        }
        Command::Login { name } => {
            let target = load(&name)?;
            run_async(login(&target))
        }
        Command::Logout { name } => {
            let target = load(&name)?;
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
        } => {
            access::require_terminal(io::stdin().is_terminal(), io::stdout().is_terminal())?;
            access::run(
                &name,
                &expires_in,
                tool_matches.as_deref(),
                tool_not_matches.as_deref(),
                read_only,
            )
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            help: true,
            access_token,
            ..
        } => {
            let mut target = load(&name)?;
            if let Some(token) = access_token {
                target.endpoint.redact_secret(token);
            }
            target.run(async |target, shutdown| help_for_tool(target, &tool, shutdown).await)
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
            access_token,
            json,
            help: false,
        } => {
            let loaded = config_dir().and_then(|config| {
                read_connector(&config, &name).map(|connector| (config, connector))
            });
            // Protected calls must authorize before reading a payload from stdin.
            // For existing calls, report payload errors before config errors.
            if let Ok((_, connector)) = &loaded
                && connector.require_access_token
            {
                access::authorize(&name, &tool, access_token.as_deref())?;
            }
            let args = parse_payload(payload).code(Failure::Usage)?;
            let (config, connector) = loaded?;
            let mut target = resolve_target(
                &config,
                &Secrets::from_config_dir(&config),
                &name,
                connector,
            )?;
            if let Some(token) = access_token {
                target.endpoint.redact_secret(token);
            }
            target.run(async |target, shutdown| call(target, tool, args, json, shutdown).await)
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
    name: String,
    path: PathBuf,
    metadata: ConnectorMetadata,
    require_access_token: bool,
    endpoint: Endpoint,
    /// Set when the connector uses OAuth.
    tokens: Option<TokenStore>,
    /// Keyed on the endpoint as resolved, before an OAuth access token joins
    /// its headers: the token changes on every refresh and must not change the key.
    cache: Option<ToolCache>,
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

/// Opens the token store, checking first that tokens can be encrypted.
fn open_tokens(config_dir: &Path, name: &str, url: &url::Url) -> Result<TokenStore> {
    let recipients = mfleet_secrets::age_recipients(config_dir)?;
    let state_dir = state_dir()?;
    Ok(TokenStore::new(&state_dir, name, url, recipients))
}

fn state_dir() -> Result<PathBuf> {
    mfleet_config::state_dir()
        .context("could not resolve the state directory; set MFLEET_STATE_DIR")
}

/// Maps connector errors to exit codes and adds the login hint when needed.
fn connector_failure(name: &str, error: anyhow::Error) -> (Failure, anyhow::Error) {
    if let Some(scope) = error.downcast_ref::<mfleet_connectors::mcp::InsufficientScope>() {
        let hint = if scope.oauth {
            format!(
                "\n  Check: auth.oauth.scopes in the connector file, then run: mfleet connector login {name}"
            )
        } else {
            String::new()
        };
        (Failure::Authorization, anyhow!("{error:#}{hint}"))
    } else if error.downcast_ref::<LoginRequired>().is_some() {
        (
            Failure::Authorization,
            anyhow!("connector {name:?} needs authorization\n  run: mfleet connector login {name}"),
        )
    } else if error.downcast_ref::<StdioConfigError>().is_some() {
        (Failure::Config, error)
    } else {
        (Failure::Connection, error)
    }
}

fn load(name: &str) -> CliResult<Target> {
    let config_dir = config_dir()?;
    let connector = read_connector(&config_dir, name)?;
    // Decrypts the secrets file only if the connector references a secret.
    let secrets = Secrets::from_config_dir(&config_dir);
    resolve_target(&config_dir, &secrets, name, connector)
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

fn load_target(config_dir: &Path, secrets: &Secrets, name: &str) -> CliResult<Option<Target>> {
    mfleet_connectors::load(config_dir, name)
        .code(Failure::Config)?
        .map(|connector| resolve_target(config_dir, secrets, name, connector))
        .transpose()
}

fn resolve_target(
    config_dir: &Path,
    secrets: &Secrets,
    name: &str,
    mut connector: Connector,
) -> CliResult<Target> {
    let path = connector.path.clone();
    let metadata = std::mem::take(&mut connector.metadata);
    let require_access_token = connector.require_access_token;
    let endpoint = connector.resolve(|key| secrets.get(key)).map_err(|error| {
        if error.is::<MissingSecret>() {
            let fix = SecretsFix {
                message: format!("{error:#}"),
                command: format!("sops {}", shell_path(secrets.path())),
            };
            (Failure::Config, fix.into())
        } else {
            (Failure::Config, error)
        }
    })?;
    let tokens = match &endpoint {
        Endpoint::Http(endpoint) if endpoint.config.auth.is_some() => {
            Some(open_tokens(config_dir, name, &endpoint.url).code(Failure::Config)?)
        }
        _ => None,
    };
    let cache = mfleet_config::cache_dir().and_then(|dir| ToolCache::new(&dir, name, &endpoint));
    Ok(Target {
        name: name.to_owned(),
        path,
        metadata,
        require_access_token,
        endpoint,
        tokens,
        cache,
    })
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
        result.map_err(|(kind, error)| {
            let error = match prerequisites_for(&self.metadata, &error) {
                Some(text) => {
                    let mut message = format!("{error:#}\n  Prerequisites:");
                    for line in text.trim_end_matches(['\r', '\n']).lines() {
                        message.push_str("\n  ");
                        message.push_str(line);
                    }
                    anyhow!(message)
                }
                None => error,
            };
            (kind, error)
        })
    }

    fn is_stdio(&self) -> bool {
        matches!(self.endpoint, Endpoint::Stdio(_))
    }

    fn cache_tools(&self, tools: &[Tool]) {
        let Some(cache) = &self.cache else {
            return;
        };
        let summaries: Vec<_> = tools.iter().map(ToolSummary::from).collect();
        if let Err(error) = cache.write(&summaries, SystemTime::now()) {
            eprintln!("warning: connector {:?}: {error:#}", self.name);
        }
    }
}

fn prerequisites_for<'a>(
    metadata: &'a ConnectorMetadata,
    error: &anyhow::Error,
) -> Option<&'a str> {
    if error.is::<StdioConfigError>() || error.is::<ServerUnavailable>() {
        metadata.prerequisites.as_deref()
    } else {
        None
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

/// A secret that is missing from the secrets file, with the command that
/// opens the file for editing. Search shows the command as the fix.
#[derive(Debug)]
struct SecretsFix {
    message: String,
    command: String,
}

impl std::fmt::Display for SecretsFix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n  run: {}", self.message, self.command)
    }
}

impl std::error::Error for SecretsFix {}

/// A path as one shell word, quoted only when it needs to be.
fn shell_path(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = !text.is_empty()
        && !text.starts_with('-')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'));
    if plain {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn shell_arg(name: &str) -> String {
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

fn run_async<T>(operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")
        .code(Failure::Operation)?;
    runtime.block_on(operation)
}

#[cfg(unix)]
fn shutdown_signals() -> io::Result<impl AsyncFnMut() -> io::Result<u8>> {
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
fn shutdown_signals() -> io::Result<impl AsyncFnMut() -> io::Result<u8>> {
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

/// McpClient redacts secret values, OAuth tokens included, from errors and replies.
async fn connect(
    target: &mut Target,
    shutdown: Shutdown,
    deadline: Option<Instant>,
) -> CliResult<McpClient> {
    let result = match &mut target.endpoint {
        Endpoint::Http(endpoint) => {
            if let Some(tokens) = &target.tokens {
                oauth::authorize(endpoint, tokens)
                    .await
                    .map_err(|error| connector_failure(&target.name, error))?;
            }
            McpClient::connect(endpoint).await
        }
        Endpoint::Stdio(endpoint) => {
            let path = state_dir()
                .code(Failure::Config)?
                .join("logs")
                .join(format!("{}.log", target.name));
            McpClient::connect_stdio(endpoint, &path, shutdown, deadline).await
        }
        Endpoint::Builtin(endpoint) => Ok(McpClient::connect_builtin(
            endpoint,
            mfleet_config::state_dir().as_deref(),
        )),
    };
    result.map_err(|error| connector_failure(&target.name, error))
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
    let fields = match (&target.metadata.source, &target.metadata.prerequisites) {
        (Some(_), Some(_)) => "source, prerequisites",
        (Some(_), None) => "source",
        (None, Some(_)) => "prerequisites",
        (None, None) => "",
    };
    if !fields.is_empty() {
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
                    target.name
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
    let tools = client
        .finish(tools)
        .await
        .map_err(|error| connector_failure(&target.name, error))?;
    target.cache_tools(&tools);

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

async fn help_for_tool(target: &mut Target, name: &str, shutdown: Shutdown) -> CliResult<ExitCode> {
    let client = connect(target, shutdown, None).await?;
    let tools = client.list_tools().await;
    let tools = client
        .finish(tools)
        .await
        .map_err(|error| connector_failure(&target.name, error))?;
    target.cache_tools(&tools);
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

async fn call(
    target: &mut Target,
    tool: String,
    args: JsonObject,
    json: bool,
    shutdown: Shutdown,
) -> CliResult<ExitCode> {
    let client = connect(target, shutdown, None).await?;
    let result = client.call_tool(tool, args).await;
    let result = client
        .finish(result)
        .await
        .map_err(|error| connector_failure(&target.name, error))?;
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
            anyhow!("{error:#}\n  run: mfleet connector login {}", target.name),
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

    use super::*;

    #[test]
    fn shell_path_quotes_only_when_needed() {
        assert_eq!(
            shell_path(Path::new("/home/a/.config/mfleet/secrets.sops.yml")),
            "/home/a/.config/mfleet/secrets.sops.yml"
        );
        assert_eq!(shell_path(Path::new("/a b/it's")), "'/a b/it'\\''s'");
        assert_eq!(shell_path(Path::new("-x")), "'-x'");
        assert_eq!(shell_path(Path::new("")), "''");
    }
}
