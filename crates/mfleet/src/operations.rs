//! Connector operations that run in this process. They return data or a typed
//! failure and print nothing: the CLI formats the outcome, and the gateway
//! sends it to a client.

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use mfleet_connectors::{
    Connector, ConnectorMetadata, Endpoint, HttpEndpoint,
    access::{self, Authorization},
    cache::ToolCache,
    mcp::{
        CallToolResult, InsufficientScope, JsonObject, McpClient, ServerUnavailable, Shutdown,
        StdioConfigError, Tool,
    },
    oauth::{self, Login, LoginRequired, LoginState, TokenStore},
};
use mfleet_secrets::{MissingSecret, Secrets};

use crate::cmd::{CliResult, Failure, ResultExt};

/// A loaded connector together with its resolved endpoint.
pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) metadata: ConnectorMetadata,
    pub(crate) require_access_token: bool,
    pub(crate) endpoint: Endpoint,
    /// Set when the connector uses OAuth.
    pub(crate) tokens: Option<TokenStore>,
    /// Keyed on the endpoint as resolved, before an OAuth access token joins
    /// its headers: the token changes on every refresh and must not change the key.
    pub(crate) cache: Option<ToolCache>,
}

impl Target {
    pub(crate) fn is_stdio(&self) -> bool {
        matches!(self.endpoint, Endpoint::Stdio(_))
    }
}

pub(crate) fn config_dir() -> CliResult<PathBuf> {
    mfleet_config::config_dir().ok_or_else(|| {
        (
            Failure::Config,
            anyhow!("could not resolve the config directory; set MFLEET_CONFIG_DIR"),
        )
    })
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    mfleet_config::state_dir()
        .context("could not resolve the state directory; set MFLEET_STATE_DIR")
}

/// Opens the token store, checking first that tokens can be encrypted.
fn open_tokens(config_dir: &Path, name: &str, url: &url::Url) -> Result<TokenStore> {
    let recipients = mfleet_secrets::age_recipients(config_dir)?;
    let state_dir = state_dir()?;
    Ok(TokenStore::new(&state_dir, name, url, recipients))
}

pub(crate) fn resolve_target(
    config_dir: &Path,
    secrets: &Secrets,
    name: &str,
    mut connector: Connector,
) -> CliResult<Target> {
    let path = connector.path.clone();
    let metadata = std::mem::take(&mut connector.metadata);
    let require_access_token = connector.require_access_token;
    let endpoint = connector
        .resolve(|key| secrets.get(key))
        .map_err(|error| secret_failure(secrets, error))?;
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

/// A config error that carries the `sops` command when a secret is missing.
pub(crate) fn secret_failure(secrets: &Secrets, error: anyhow::Error) -> (Failure, anyhow::Error) {
    if error.is::<MissingSecret>() {
        let fix = SecretsFix {
            message: format!("{error:#}"),
            command: format!("sops {}", shell_path(secrets.path())),
        };
        (Failure::Config, fix.into())
    } else {
        (Failure::Config, error)
    }
}

/// A secret that is missing from the secrets file, with the command that
/// opens the file for editing. Search shows the command as the fix.
#[derive(Debug)]
pub(crate) struct SecretsFix {
    pub(crate) message: String,
    pub(crate) command: String,
}

impl fmt::Display for SecretsFix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

/// The supplied access token does not allow this call.
#[derive(Debug)]
pub(crate) enum AccessDenied {
    InvalidToken,
    ToolNotAllowed,
}

impl fmt::Display for AccessDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidToken => "this connector needs an access token",
            Self::ToolNotAllowed => "the access token does not allow this tool",
        })
    }
}

impl std::error::Error for AccessDenied {}

/// Checks the grant for a connector with `require_access_token`.
pub(crate) fn authorize(name: &str, tool: &str, token: Option<&str>) -> CliResult<()> {
    let authorization = match token {
        Some(token) => {
            let dir = state_dir().code(Failure::Config)?;
            access::authorize(&dir, name, tool, token).code(Failure::Config)?
        }
        None => Authorization::InvalidToken,
    };
    match authorization {
        Authorization::Granted => Ok(()),
        Authorization::InvalidToken => Err(AccessDenied::InvalidToken),
        Authorization::ToolNotAllowed => Err(AccessDenied::ToolNotAllowed),
    }
    .code(Failure::Authorization)
}

/// Maps connector errors to exit codes.
pub(crate) fn connector_failure(error: anyhow::Error) -> (Failure, anyhow::Error) {
    let failure = if error.is::<InsufficientScope>() || error.is::<LoginRequired>() {
        Failure::Authorization
    } else if error.is::<StdioConfigError>() {
        Failure::Config
    } else {
        Failure::Connection
    };
    (failure, error)
}

/// McpClient redacts secret values, OAuth tokens included, from errors and replies.
pub(crate) async fn connect(
    target: &mut Target,
    shutdown: Shutdown,
    deadline: Option<Instant>,
) -> CliResult<McpClient> {
    let result = match &mut target.endpoint {
        Endpoint::Http(endpoint) => {
            if let Some(tokens) = &target.tokens {
                oauth::authorize(endpoint, tokens)
                    .await
                    .map_err(connector_failure)?;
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
    result.map_err(connector_failure)
}

pub(crate) async fn tools(target: &mut Target, shutdown: Shutdown) -> CliResult<Vec<Tool>> {
    let client = connect(target, shutdown, None).await?;
    let tools = client.list_tools().await;
    client.finish(tools).await.map_err(connector_failure)
}

pub(crate) async fn call(
    target: &mut Target,
    tool: String,
    arguments: JsonObject,
    shutdown: Shutdown,
) -> CliResult<CallToolResult> {
    let client = connect(target, shutdown, None).await?;
    let result = client.call_tool(tool, arguments).await;
    client.finish(result).await.map_err(connector_failure)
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

/// Starts a login whose redirect goes to `port` on the browser's own host.
pub(crate) async fn start_login(target: &Target, port: u16) -> CliResult<Login> {
    let (endpoint, tokens) = oauth_target(target)?;
    Login::start(endpoint, tokens, port)
        .await
        .with_context(|| format!("could not start the login to {}", endpoint.config.url))
        .code(Failure::Connection)
}

/// Deletes the stored tokens; returns whether there were any. Blocks the
/// thread while it waits for the token file's lock.
pub(crate) fn logout(target: &Target) -> CliResult<bool> {
    oauth_target(target)?.1.logout().code(Failure::Operation)
}

/// What the gateway tells a client about a connector. Values in a connector
/// file may be literal credentials, so this holds only what cannot be one: no
/// URL path or query, no header or environment values, no command line.
#[derive(Deserialize, Serialize)]
pub(crate) struct Details {
    pub(crate) transport: TransportKind,
    /// Scheme, host and port as written, with references unresolved.
    pub(crate) url: Option<String>,
    pub(crate) header_names: Vec<String>,
    pub(crate) env_names: Vec<String>,
    pub(crate) oauth: Option<OAuthDetails>,
    pub(crate) metadata: ConnectorMetadata,
    pub(crate) require_access_token: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransportKind {
    Http,
    Stdio,
    Builtin,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct OAuthDetails {
    pub(crate) scopes: Option<Vec<String>>,
    #[serde(with = "LoginStateDef")]
    pub(crate) login: LoginState,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "LoginState", rename_all = "snake_case")]
enum LoginStateDef {
    LoggedIn,
    Refreshable,
    LoginRequired,
}

/// Reads local files only, without contacting the connector's server.
pub(crate) fn details(target: Target) -> CliResult<Details> {
    let mut details = Details {
        transport: TransportKind::Builtin,
        url: None,
        header_names: Vec::new(),
        env_names: Vec::new(),
        oauth: None,
        metadata: target.metadata,
        require_access_token: target.require_access_token,
    };
    match &target.endpoint {
        Endpoint::Http(endpoint) => {
            let http = &endpoint.config;
            details.transport = TransportKind::Http;
            // Resolving the endpoint already refused a URL with userinfo.
            details.url = written_origin(&http.url.to_string());
            details.header_names = http.headers.keys().cloned().collect();
            if let (Some(auth), Some(tokens)) = (&http.auth, &target.tokens) {
                details.oauth = Some(OAuthDetails {
                    scopes: auth.scopes.as_deref().cloned(),
                    // The error may quote the token file, so it is dropped.
                    login: tokens
                        .state()
                        .map_err(|_| anyhow!("could not read the stored OAuth login"))
                        .code(Failure::Config)?,
                });
            }
        }
        Endpoint::Stdio(endpoint) => {
            details.transport = TransportKind::Stdio;
            details.env_names = endpoint.config.env.keys().cloned().collect();
        }
        Endpoint::Builtin(_) => {}
    }
    Ok(details)
}

/// The scheme, host and port of a URL as written in a connector file. Some
/// servers take their token in the path, so the rest is left out. None for
/// spellings such as `https:host/path`, which URL parsing also accepts.
fn written_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let known = ["http", "https"]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known));
    // URL parsing treats `\` like `/`.
    let host = rest.split(['/', '\\', '?', '#']).next()?;
    known.then(|| format!("{scheme}://{host}"))
}

/// Why an operation failed, without advice: whoever shows it knows the
/// connector's local name and which host a fix belongs on. The gateway sends
/// it to clients as the body of an error response.
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Fault {
    pub(crate) kind: FaultKind,
    pub(crate) message: String,
    /// A command that fixes the problem on the host the connector runs on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    /// The connector's setup instructions, when they may be what is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prerequisites: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FaultKind {
    Operation,
    Usage,
    Config,
    ConnectorNotFound,
    MissingSecret,
    LoginRequired,
    /// A login that was refused, expired or did not get its tokens.
    LoginFailed,
    InsufficientScope,
    /// The login of a connector with `auth: oauth` lacks a scope.
    InsufficientOauthScope,
    AccessTokenRequired,
    ToolNotAllowed,
    /// Also any kind a newer gateway knows and this client does not.
    #[serde(other)]
    Connection,
}

impl Fault {
    pub(crate) fn new(kind: FaultKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            command: None,
            prerequisites: None,
        }
    }

    pub(crate) fn classify(
        failure: Failure,
        error: &anyhow::Error,
        metadata: &ConnectorMetadata,
    ) -> Self {
        if let Some(missing) = error.downcast_ref::<SecretsFix>() {
            return Self {
                command: Some(missing.command.clone()),
                ..Self::new(FaultKind::MissingSecret, &missing.message)
            };
        }
        let kind = if let Some(scope) = error.downcast_ref::<InsufficientScope>() {
            if scope.oauth {
                FaultKind::InsufficientOauthScope
            } else {
                FaultKind::InsufficientScope
            }
        } else {
            match (error.downcast_ref::<AccessDenied>(), failure) {
                (Some(AccessDenied::InvalidToken), _) => FaultKind::AccessTokenRequired,
                (Some(AccessDenied::ToolNotAllowed), _) => FaultKind::ToolNotAllowed,
                (None, Failure::Authorization) => FaultKind::LoginRequired,
                (None, Failure::Operation) => FaultKind::Operation,
                (None, Failure::Usage) => FaultKind::Usage,
                (None, Failure::Config) => FaultKind::Config,
                (None, Failure::Connection) => FaultKind::Connection,
            }
        };
        Self {
            prerequisites: prerequisites_for(metadata, error).map(str::to_owned),
            ..Self::new(kind, format!("{error:#}"))
        }
    }

    pub(crate) fn failure(&self) -> Failure {
        match self.kind {
            FaultKind::Operation => Failure::Operation,
            FaultKind::Usage => Failure::Usage,
            FaultKind::Config | FaultKind::ConnectorNotFound | FaultKind::MissingSecret => {
                Failure::Config
            }
            FaultKind::LoginRequired
            | FaultKind::LoginFailed
            | FaultKind::InsufficientScope
            | FaultKind::InsufficientOauthScope
            | FaultKind::AccessTokenRequired
            | FaultKind::ToolNotAllowed => Failure::Authorization,
            FaultKind::Connection => Failure::Connection,
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Fault {}

pub(crate) fn prerequisites_for<'a>(
    metadata: &'a ConnectorMetadata,
    error: &anyhow::Error,
) -> Option<&'a str> {
    if error.is::<StdioConfigError>() || error.is::<ServerUnavailable>() {
        metadata.prerequisites.as_deref()
    } else {
        None
    }
}

pub(crate) fn run_async<T>(operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")
        .code(Failure::Operation)?;
    runtime.block_on(operation)
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn origins_leave_out_path_and_query() {
        for (url, expected) in [
            ("https://example.com", Some("https://example.com")),
            (
                "https://example.com:8443/s/x/mcp",
                Some("https://example.com:8443"),
            ),
            ("https://example.com?t=x", Some("https://example.com")),
            ("https://example.com#x", Some("https://example.com")),
            ("https://example.com\\x", Some("https://example.com")),
            ("HTTP://${secret:host}/x", Some("HTTP://${secret:host}")),
            ("https:example.com/x", None),
            ("https:example.com/x://y", None),
        ] {
            assert_eq!(written_origin(url).as_deref(), expected, "{url}");
        }
    }

    #[test]
    fn faults_survive_the_wire_and_unknown_kinds_exit_four() {
        let missing = SecretsFix {
            message: "secret \"a\" not found".into(),
            command: "sops /x".into(),
        };
        for (failure, error, kind) in [
            (Failure::Config, missing.into(), FaultKind::MissingSecret),
            (
                Failure::Authorization,
                LoginRequired.into(),
                FaultKind::LoginRequired,
            ),
            (
                Failure::Authorization,
                AccessDenied::InvalidToken.into(),
                FaultKind::AccessTokenRequired,
            ),
            (
                Failure::Authorization,
                AccessDenied::ToolNotAllowed.into(),
                FaultKind::ToolNotAllowed,
            ),
            (Failure::Operation, anyhow!("x"), FaultKind::Operation),
            (Failure::Usage, anyhow!("x"), FaultKind::Usage),
            (Failure::Config, anyhow!("x"), FaultKind::Config),
            (Failure::Connection, anyhow!("x"), FaultKind::Connection),
        ] {
            let fault = Fault::classify(failure, &error, &ConnectorMetadata::default());
            let json = serde_json::to_string(&fault).unwrap();
            let fault: Fault = serde_json::from_str(&json).unwrap();
            assert_eq!(fault.kind, kind);
            assert_eq!(fault.failure() as u8, failure as u8, "{json}");
            assert_eq!(
                fault.command.as_deref(),
                (kind == FaultKind::MissingSecret).then_some("sops /x")
            );
        }
        let newer: Fault = serde_json::from_str(r#"{"kind":"new","message":"m"}"#).unwrap();
        assert_eq!(newer.failure() as u8, Failure::Connection as u8);
    }
}
