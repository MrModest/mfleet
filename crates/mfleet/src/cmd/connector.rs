mod search;

use std::{
    future::Future,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{self, ExitCode, Stdio},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{CommandFactory, Subcommand};
use serde_json::Value;

use mfleet_connectors::{
    Connector, Endpoint, Transport,
    cache::{ToolCache, ToolSummary},
    mcp::{CallToolResult, ContentBlock, JsonObject, McpClient, MissingCommand, Tool},
    oauth::{self, Login, LoginRequired, LoginState, Redirect, TokenStore},
};
use mfleet_secrets::Secrets;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::{Instant, timeout},
};

use tokio_util::sync::CancellationToken;

use super::{CliResult, Failure, ResultExt};

#[derive(Subcommand)]
pub enum Command {
    /// List configured connectors.
    List,
    /// Show a connector's configuration, login state, reachability, and tools.
    Show { name: String },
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
        Command::Search {
            query,
            limit,
            refresh,
            json,
        } => run_interruptible(|interrupt| search::run(&query, limit, refresh, json, interrupt)),
        Command::Show { name } => {
            let mut target = load(&name)?;
            target.run(show)
        }
        Command::Login { name } => {
            let target = load(&name)?;
            run_network(login(&target))
        }
        Command::Logout { name } => {
            let target = load(&name)?;
            let removed = tokens(&target)?.logout().code(Failure::Operation)?;
            let mut stdout = io::stdout().lock();
            if removed {
                writeln!(stdout, "Logged out of {name}.")
            } else {
                writeln!(stdout, "{name} had no stored tokens.")
            }
            .code(Failure::Operation)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call {
            name: Some(name),
            tool: Some(tool),
            help: true,
            ..
        } => {
            let mut target = load(&name)?;
            target.run(async |target, interrupt| help_for_tool(target, &tool, interrupt).await)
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
            let mut target = load(&name)?;
            target.run(async |target, interrupt| call(target, tool, args, json, interrupt).await)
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
    connector: Connector,
    endpoint: Endpoint,
    /// Set when the connector uses OAuth.
    tokens: Option<TokenStore>,
    /// Keyed on the endpoint as resolved, before an OAuth access token joins
    /// its headers: the token changes on every refresh and must not change the key.
    cache: Option<ToolCache>,
}

fn tokens(target: &Target) -> CliResult<&TokenStore> {
    target.tokens.as_ref().ok_or_else(|| {
        (
            Failure::Config,
            anyhow!(
                "connector {:?} does not use OAuth{}",
                target.name,
                if target.is_stdio() {
                    String::new()
                } else {
                    format!("; add `auth: oauth` to {}", target.connector.path.display())
                }
            ),
        )
    })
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
fn network_failure(name: &str, error: anyhow::Error) -> (Failure, anyhow::Error) {
    if error.downcast_ref::<LoginRequired>().is_some() {
        (
            Failure::Login,
            anyhow!("connector {name:?} needs authorization\n  run: mfleet connector login {name}"),
        )
    } else if error.downcast_ref::<MissingCommand>().is_some() {
        (Failure::Config, error)
    } else {
        (Failure::Connection, error)
    }
}

fn load(name: &str) -> CliResult<Target> {
    let config_dir = config_dir()?;
    // Decrypts the secrets file only if the connector references a secret.
    let secrets = Secrets::from_config_dir(&config_dir);
    if let Some(target) = load_target(&config_dir, &secrets, name)? {
        return Ok(target);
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
    let Some(connector) = mfleet_connectors::load(config_dir, name).code(Failure::Config)? else {
        return Ok(None);
    };
    let endpoint = connector
        .resolve(|key| secrets.get(key))
        .code(Failure::Config)?;
    let tokens = match (&connector.transport, &endpoint) {
        (Transport::Http(http), Endpoint::Http(endpoint)) if http.auth.is_some() => {
            Some(open_tokens(config_dir, name, &endpoint.url).code(Failure::Config)?)
        }
        _ => None,
    };
    let cache = mfleet_config::cache_dir().map(|dir| ToolCache::new(&dir, name, &endpoint));
    Ok(Some(Target {
        name: name.to_owned(),
        connector,
        endpoint,
        tokens,
        cache,
    }))
}

impl Target {
    fn run(
        &mut self,
        operation: impl AsyncFnOnce(&mut Self, CancellationToken) -> CliResult<ExitCode>,
    ) -> CliResult<ExitCode> {
        if self.is_stdio() {
            run_interruptible(|interrupt| operation(self, interrupt))
        } else {
            run_network(operation(self, CancellationToken::new()))
        }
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

fn run_network<T>(operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the network runtime")
        .code(Failure::Operation)?;
    runtime.block_on(operation)
}

fn run_interruptible<F: Future<Output = CliResult<ExitCode>>>(
    operation: impl FnOnce(CancellationToken) -> F,
) -> CliResult<ExitCode> {
    run_network(async {
        let interrupt = CancellationToken::new();
        let operation = operation(interrupt.clone());
        tokio::pin!(operation);
        tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => {
                signal.context("could not listen for Ctrl-C").code(Failure::Operation)?;
                interrupt.cancel();
                // Let stdio sessions close and reap their children before the runtime exits.
                let _ = operation.await;
                Ok(ExitCode::from(130))
            }
            result = &mut operation => result,
        }
    })
}

/// McpClient redacts secret values, OAuth tokens included, from errors and replies.
async fn connect(
    target: &mut Target,
    interrupt: CancellationToken,
    deadline: Option<Instant>,
) -> CliResult<McpClient> {
    let result = match &mut target.endpoint {
        Endpoint::Http(endpoint) => {
            if let Some(tokens) = &target.tokens {
                oauth::authorize(endpoint, tokens)
                    .await
                    .map_err(|error| network_failure(&target.name, error))?;
            }
            McpClient::connect(endpoint).await
        }
        Endpoint::Stdio(endpoint) => {
            let path = state_dir()
                .code(Failure::Config)?
                .join("logs")
                .join(format!("{}.log", target.name));
            McpClient::connect_stdio(endpoint, &path, interrupt, deadline).await
        }
    };
    result.map_err(|error| network_failure(&target.name, error))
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

async fn show(target: &mut Target, interrupt: CancellationToken) -> CliResult<ExitCode> {
    let connector = &target.connector;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "File: {}", connector.path.display()).code(Failure::Operation)?;
    writeln!(stdout, "Type: mcp").code(Failure::Operation)?;
    // Templates print as written, so resolved secrets never reach stdout.
    match (&connector.transport, &target.endpoint) {
        (Transport::Http(http), Endpoint::Http(_)) => {
            writeln!(stdout, "URL: {}", http.url).code(Failure::Operation)?;
            if !http.headers.is_empty() {
                writeln!(stdout, "Headers:").code(Failure::Operation)?;
                for (name, value) in &http.headers {
                    writeln!(stdout, "  {name}: {value}").code(Failure::Operation)?;
                }
            }
        }
        (Transport::Stdio(stdio), Endpoint::Stdio(endpoint)) => {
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
        _ => unreachable!("a resolved connector uses the configured transport"),
    }
    if let Transport::Http(http) = &connector.transport
        && let (Some(auth), Some(tokens)) = (&http.auth, &target.tokens)
    {
        writeln!(stdout, "Auth: oauth").code(Failure::Operation)?;
        if let Some(client_id) = &auth.client_id {
            writeln!(stdout, "  Client ID: {client_id}").code(Failure::Operation)?;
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
    let client = connect(target, interrupt, None).await;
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
        .map_err(|error| network_failure(&target.name, error))?;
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

async fn help_for_tool(
    target: &mut Target,
    name: &str,
    interrupt: CancellationToken,
) -> CliResult<ExitCode> {
    let client = connect(target, interrupt, None).await?;
    let tools = client.list_tools().await;
    let tools = client
        .finish(tools)
        .await
        .map_err(|error| network_failure(&target.name, error))?;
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
    interrupt: CancellationToken,
) -> CliResult<ExitCode> {
    let client = connect(target, interrupt, None).await?;
    let result = client.call_tool(tool, args).await;
    let result = client
        .finish(result)
        .await
        .map_err(|error| network_failure(&target.name, error))?;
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
    let tokens = tokens(target)?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("could not listen for the login redirect")
        .code(Failure::Operation)?;
    let port = listener.local_addr().code(Failure::Operation)?.port();
    let redirect_uri =
        url::Url::parse(&format!("http://127.0.0.1:{port}/callback")).code(Failure::Operation)?;
    let (Transport::Http(http), Endpoint::Http(endpoint)) =
        (&target.connector.transport, &target.endpoint)
    else {
        unreachable!("only HTTP connectors have a token store");
    };
    let login = Login::start(endpoint, tokens, redirect_uri)
        .await
        .with_context(|| format!("could not start the login to {}", http.url))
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
            Failure::Login,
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
