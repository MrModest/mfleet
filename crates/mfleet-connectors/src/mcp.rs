use std::{cmp::Reverse, error::Error as _, fmt, future::Future, path::Path, time::Duration};

use anyhow::{Context, Result, anyhow};
use rmcp::{
    ClientServiceExt, RoleClient, ServiceError,
    model::{CallToolRequestParams, ProtocolVersion},
    service::{ClientInitializeError, ClientLifecycleMode, RunningService},
    transport::{
        DynamicTransportError, StreamableHttpClientTransport,
        streamable_http_client::{StreamableHttpClientTransportConfig, StreamableHttpError},
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::time::{Instant, timeout, timeout_at};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    HttpEndpoint, StdioEndpoint,
    builtin::{Builtin, BuiltinEndpoint, Context as BuiltinContext},
    oauth::LoginRequired,
    stdio::StdioSession,
};

pub use crate::stdio::StdioConfigError;

pub use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);

// The default serve sends initialize with a version that has no initialize method.
fn client_lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    }
}

/// A lost or unavailable MCP transport. The message is already redacted.
#[derive(Debug)]
pub struct ServerUnavailable(pub(crate) String);

impl fmt::Display for ServerUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerUnavailable {}

fn mark_unavailable(error: anyhow::Error, unavailable: bool) -> anyhow::Error {
    if unavailable {
        ServerUnavailable(format!("{error:#}")).into()
    } else {
        error
    }
}

#[derive(Clone, Copy)]
enum RequestKind {
    Discovery,
    Tool,
}

impl RequestKind {
    fn timeout(self) -> Duration {
        match self {
            Self::Discovery => DISCOVERY_TIMEOUT,
            Self::Tool => TOOL_TIMEOUT,
        }
    }

    fn elapsed_error(self, error: anyhow::Error) -> anyhow::Error {
        let unavailable =
            matches!(self, Self::Discovery) && error.is::<tokio::time::error::Elapsed>();
        mark_unavailable(error, unavailable)
    }

    fn service_unavailable(self, error: &ServiceError, status: Option<u16>) -> bool {
        match error {
            ServiceError::TransportSend(_) => status.is_none(),
            ServiceError::TransportClosed => true,
            ServiceError::Timeout { .. } => matches!(self, Self::Discovery),
            _ => false,
        }
    }
}

/// A connected MCP server or built-in connector. Nothing it returns, neither
/// errors nor the server's replies, contains a secret value from the endpoint:
/// those are replaced with `[redacted]`.
pub struct McpClient {
    service: Service,
    redactor: Redactor,
    oauth: bool,
    stdio: Option<(StdioSession, StdioRequests)>,
}

enum Service {
    Mcp(RunningService<RoleClient, ()>),
    Builtin(&'static dyn Builtin, BuiltinContext),
}

#[derive(Clone, Default)]
pub struct Shutdown {
    pub interrupt: CancellationToken,
    pub force: CancellationToken,
}

struct StdioRequests {
    shutdown: Shutdown,
    deadline: Option<Instant>,
}

async fn wait_for_reply<T>(
    stdio: Option<&StdioRequests>,
    duration: Duration,
    request: impl Future<Output = T>,
    elapsed: &'static str,
) -> Result<T> {
    let local = Instant::now() + duration;
    if let Some(stdio) = stdio {
        let deadline = stdio.deadline.map_or(local, |deadline| deadline.min(local));
        tokio::select! {
            biased;
            _ = stdio.shutdown.interrupt.cancelled() => Err(anyhow!("interrupted")),
            result = timeout_at(deadline, request) => result.context(elapsed),
        }
    } else {
        timeout_at(local, request).await.context(elapsed)
    }
}

impl McpClient {
    /// Connects to the endpoint. Errors read `could not connect to <URL>: <cause>`,
    /// where the URL has no credentials, query or fragment.
    pub async fn connect(endpoint: &HttpEndpoint) -> Result<Self> {
        let redactor = Redactor::new(&endpoint.secrets);
        let oauth = endpoint.oauth.is_some();
        let config = StreamableHttpClientTransportConfig::with_uri(endpoint.url.as_str())
            .custom_headers(endpoint.headers.clone());
        let transport = StreamableHttpClientTransport::from_config(config);
        // The context is redacted on its own: redacting the whole chain would
        // turn it into plain text and lose a LoginRequired inside it.
        let place = redactor.redact(display_url(&endpoint.url));
        let failed = |error: anyhow::Error| {
            redactor
                .error(error)
                .context(format!("could not connect to {place}"))
        };
        let service = match timeout(
            DISCOVERY_TIMEOUT,
            ().serve_with_lifecycle(transport, client_lifecycle()),
        )
        .await
        .map_err(|_| mark_unavailable(failed(anyhow!("timed out")), true))?
        {
            Ok(service) => service,
            Err(error) => {
                let error = match error {
                    ClientInitializeError::TransportError { error, .. } => {
                        let status = rejected_status(&error);
                        let cause = insufficient_scope(&error)
                            .unwrap_or_else(|| anyhow!(transport_cause(&error)));
                        let error = failed(with_credentials_hint(status, oauth, cause));
                        mark_unavailable(error, status.is_none())
                    }
                    error @ ClientInitializeError::ConnectionClosed(_) => {
                        mark_unavailable(failed(error.into()), true)
                    }
                    error => failed(error.into()),
                };
                return Err(error);
            }
        };
        Ok(Self {
            service: Service::Mcp(service),
            redactor,
            oauth,
            stdio: None,
        })
    }

    /// "Connects" to a built-in connector, which runs in this process.
    /// `state_dir` is mfleet's state directory, if it resolves.
    pub fn connect_builtin(endpoint: &BuiltinEndpoint, state_dir: Option<&Path>) -> Self {
        let connector = endpoint.config.connector;
        let context = BuiltinContext::new(connector.name(), endpoint.values.clone(), state_dir);
        Self {
            service: Service::Builtin(connector, context),
            redactor: Redactor::new(&endpoint.secrets),
            oauth: false,
            stdio: None,
        }
    }

    pub async fn connect_stdio(
        endpoint: &StdioEndpoint,
        log_path: &Path,
        shutdown: Shutdown,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        if shutdown.interrupt.is_cancelled() {
            return Err(anyhow!("interrupted"));
        }
        let redactor = Redactor::new(&endpoint.secrets);
        let (transport, stdio) = StdioSession::spawn(endpoint, log_path, &redactor)?;
        let requests = StdioRequests { shutdown, deadline };
        let service = wait_for_reply(
            Some(&requests),
            DISCOVERY_TIMEOUT,
            ().serve_with_lifecycle(transport, client_lifecycle()),
            "timed out initializing MCP",
        )
        .await
        .and_then(|result| result.map_err(anyhow::Error::from));
        match service {
            Ok(service) => Ok(Self {
                service: Service::Mcp(service),
                redactor,
                oauth: false,
                stdio: Some((stdio, requests)),
            }),
            Err(error) => {
                let unavailable = error.is::<tokio::time::error::Elapsed>()
                    || error
                        .downcast_ref::<ClientInitializeError>()
                        .is_some_and(|error| {
                            matches!(
                                error,
                                ClientInitializeError::ConnectionClosed(_)
                                    | ClientInitializeError::TransportError { .. }
                            )
                        });
                let error = error.context(format!(
                    "could not initialize {:?}",
                    endpoint.config.command
                ));
                let error = redactor.error(error);
                let error = mark_unavailable(error, unavailable);
                stdio
                    .finish(Err(error), &requests.shutdown.force, &redactor)
                    .await
            }
        }
    }

    async fn request<T>(
        &self,
        kind: RequestKind,
        request: impl std::future::Future<Output = Result<T, ServiceError>>,
        failure: &'static str,
        elapsed: &'static str,
    ) -> Result<T> {
        wait_for_reply(
            self.stdio.as_ref().map(|(_, requests)| requests),
            kind.timeout(),
            request,
            elapsed,
        )
        .await
        .map_err(|error| kind.elapsed_error(error))?
        .map_err(|error| self.service_error(error, failure, kind))
    }

    pub async fn list_tools(&self) -> Result<Vec<Tool>> {
        self.redactor.scrub(self.fetch_tools().await?)
    }

    /// Grants need exact tool names. A redacted name must never become an
    /// allowed name in its own right.
    pub async fn list_tools_for_access(&self) -> Result<Vec<Tool>> {
        let tools = self.fetch_tools().await?;
        anyhow::ensure!(
            tools
                .iter()
                .all(|tool| self.redactor.text(&tool.name).is_none()),
            "a tool name contains a credential and cannot be used in an access grant"
        );
        self.redactor.scrub(tools)
    }

    async fn fetch_tools(&self) -> Result<Vec<Tool>> {
        let service = match &self.service {
            Service::Mcp(service) => service,
            Service::Builtin(connector, context) => {
                return self
                    .builtin_request(
                        connector.list_tools(context),
                        RequestKind::Discovery,
                        "could not list built-in tools",
                        "timed out listing built-in tools",
                    )
                    .await;
            }
        };
        // A server can be reachable without advertising tools.
        if service
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_none())
        {
            return Ok(Vec::new());
        }
        self.request(
            RequestKind::Discovery,
            service.list_all_tools(),
            "could not list MCP tools",
            "timed out listing MCP tools",
        )
        .await
    }

    pub async fn call_tool(&self, name: String, args: JsonObject) -> Result<CallToolResult> {
        let service = match &self.service {
            Service::Mcp(service) => service,
            Service::Builtin(connector, context) => {
                // Like an MCP server, refuse a tool the connector does not list.
                let call = async {
                    let tools = connector.list_tools(context).await?;
                    anyhow::ensure!(
                        tools.iter().any(|tool| tool.name == name),
                        "unknown tool {name:?}"
                    );
                    connector.call_tool(context, &name, args).await
                };
                let result = self
                    .builtin_request(
                        call,
                        RequestKind::Tool,
                        "built-in tool call failed",
                        "timed out waiting for the built-in tool",
                    )
                    .await?;
                return self.redactor.scrub(result);
            }
        };
        let request = CallToolRequestParams::new(name).with_arguments(args);
        let peer = service.peer();
        let result = self
            .request(
                RequestKind::Tool,
                peer.call_tool(request),
                "MCP tool request failed",
                "timed out waiting for the MCP tool",
            )
            .await?;
        self.redactor.scrub(result)
    }

    /// Errors from a built-in connector are redacted like a server's.
    /// A discovery timeout marks the connector unavailable, as for an MCP
    /// server, so `show`, `call --help` and search point to its prerequisites.
    async fn builtin_request<T>(
        &self,
        request: impl Future<Output = Result<T>>,
        kind: RequestKind,
        failure: &'static str,
        elapsed: &'static str,
    ) -> Result<T> {
        wait_for_reply(None, kind.timeout(), request, elapsed)
            .await
            .map_err(|error| kind.elapsed_error(error))
            .and_then(|result| result.context(failure))
            .map_err(|error| self.redactor.error(error))
    }

    pub async fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        let Service::Mcp(service) = &mut self.service else {
            return result;
        };
        if let Some((stdio, requests)) = self.stdio.take() {
            if let Err(error) = service
                .close()
                .await
                .context("could not close MCP connection")
            {
                stdio.warn(&self.redactor, &error);
            }
            stdio
                .finish(result, &requests.shutdown.force, &self.redactor)
                .await
        } else {
            // Give the SDK time to close the HTTP session before the runtime exits.
            let _ = service.close_with_timeout(Duration::from_secs(2)).await;
            result
        }
    }

    fn service_error(
        &self,
        error: ServiceError,
        context: &'static str,
        kind: RequestKind,
    ) -> anyhow::Error {
        let status = match &error {
            ServiceError::TransportSend(error) => rejected_status(error),
            _ => None,
        };
        let unavailable = kind.service_unavailable(&error, status);
        let scope_error = match &error {
            ServiceError::TransportSend(error) => insufficient_scope(error),
            _ => None,
        };
        let error = with_credentials_hint(
            status,
            self.oauth,
            scope_error.unwrap_or_else(|| error.into()),
        );
        let error = self.redactor.error(error.context(context));
        mark_unavailable(error, unavailable)
    }
}

/// The URL without userinfo, query and fragment, which may hold credentials.
fn display_url(url: &Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// A transport error without rmcp's type names. For a failed request it is
/// the request's summary plus the deepest cause, such as
/// `error sending request (connection refused)`.
fn transport_cause(error: &DynamicTransportError) -> String {
    let Some(StreamableHttpError::Client(request)) = error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    else {
        return error.error.to_string();
    };
    request_cause(request)
}

/// A failed HTTP request without its URL, such as
/// `error sending request (connection refused)`.
pub fn request_cause(request: &reqwest::Error) -> String {
    // reqwest quotes the URL, which the caller already names.
    let text = request.to_string();
    let summary = text.split(" for url").next().unwrap_or(&text);
    let mut deepest = None;
    let mut source = request.source();
    while let Some(error) = source {
        deepest = Some(error);
        source = error.source();
    }
    let Some(cause) = deepest else {
        return summary.to_owned();
    };
    let cause = cause.to_string();
    // Drop the errno that io errors append, and lowercase a sentence start.
    let cause = cause.split(" (os error").next().unwrap_or(&cause);
    let mut chars = cause.chars();
    let cause = match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if first.is_uppercase() && second.is_lowercase() => {
            first.to_lowercase().chain([second]).chain(chars).collect()
        }
        _ => cause.to_owned(),
    };
    format!("{summary} ({cause})")
}

/// Replaces a transport error for HTTP 401 or 403 with a hint about the token.
/// For an OAuth connector a 401 means the user has to log in again.
fn with_credentials_hint(status: Option<u16>, oauth: bool, error: anyhow::Error) -> anyhow::Error {
    if let Some(scope) = error.downcast_ref::<InsufficientScope>() {
        return InsufficientScope {
            scopes: scope.scopes.clone(),
            oauth,
        }
        .into();
    }
    match status {
        Some(401) if oauth => LoginRequired.into(),
        // The transport error only repeats the status with rmcp type names.
        Some(status) => anyhow!(
            "the server rejected the credentials (HTTP {status}); \
             the token may be wrong or expired"
        ),
        None => error,
    }
}

/// The server rejected a login because it lacks a required scope.
#[derive(Debug)]
pub struct InsufficientScope {
    pub scopes: Option<String>,
    pub oauth: bool,
}

impl fmt::Display for InsufficientScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the login does not grant the access this tool needs (HTTP 403, insufficient_scope)",
        )?;
        if let Some(scopes) = &self.scopes {
            write!(f, "\n  The server accepts any of these scopes: {scopes}")?;
        }
        Ok(())
    }
}

impl std::error::Error for InsufficientScope {}

fn insufficient_scope(error: &DynamicTransportError) -> Option<anyhow::Error> {
    let StreamableHttpError::InsufficientScope(challenge) = error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()?
    else {
        return None;
    };
    let scopes = challenge
        .www_authenticate_header
        .split(',')
        .find_map(|part| {
            part.trim()
                .strip_prefix("scope=\"")?
                .split_once('"')
                .map(|(value, _)| value.to_owned())
        });
    Some(
        InsufficientScope {
            scopes,
            oauth: false,
        }
        .into(),
    )
}

/// Returns 401 or 403 when the server refused the request's credentials.
fn rejected_status(error: &DynamicTransportError) -> Option<u16> {
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()?
    {
        StreamableHttpError::AuthRequired(_) => Some(401),
        StreamableHttpError::InsufficientScope(_) => Some(403),
        // Without a WWW-Authenticate challenge, rmcp keeps only the status line.
        StreamableHttpError::UnexpectedServerResponse(message)
            if message.starts_with("HTTP 401 ") =>
        {
            Some(401)
        }
        StreamableHttpError::UnexpectedServerResponse(message)
            if message.starts_with("HTTP 403 ") =>
        {
            Some(403)
        }
        _ => None,
    }
}

/// Replaces secret values in errors and server replies. A server can echo a
/// token back, and reqwest quotes the full URL in its errors.
pub struct Redactor {
    /// Longest first, so a value that contains another is replaced whole.
    secrets: Vec<String>,
}

impl Redactor {
    pub fn new(secrets: &[String]) -> Self {
        let mut secrets: Vec<String> = secrets
            .iter()
            .filter(|secret| !secret.is_empty())
            .cloned()
            .collect();
        secrets.sort_by_key(|secret| Reverse(secret.len()));
        Self { secrets }
    }

    /// Returns the redacted text, or None when it holds no secret.
    fn text(&self, text: &str) -> Option<String> {
        if !self
            .secrets
            .iter()
            .any(|secret| text.contains(secret.as_str()))
        {
            return None;
        }
        Some(self.secrets.iter().fold(text.to_owned(), |text, secret| {
            text.replace(secret.as_str(), "[redacted]")
        }))
    }

    pub fn redact(&self, text: String) -> String {
        self.text(&text).unwrap_or(text)
    }

    pub(crate) fn error(&self, error: anyhow::Error) -> anyhow::Error {
        match self.text(&format!("{error:#}")) {
            Some(text) => anyhow!(text),
            None => error,
        }
    }

    /// Redacts every string in a reply, through its JSON form.
    pub fn scrub<T: Serialize + DeserializeOwned>(&self, reply: T) -> Result<T> {
        if self.secrets.is_empty() {
            return Ok(reply);
        }
        let mut json = serde_json::to_value(&reply).context("could not check the reply")?;
        if !self.redact_json(&mut json) {
            return Ok(reply);
        }
        serde_json::from_value(json).context("could not redact the reply")
    }

    /// Redacts strings and object keys in place; returns whether anything changed.
    pub fn redact_json(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) => match self.text(text) {
                Some(redacted) => {
                    *text = redacted;
                    true
                }
                None => false,
            },
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |changed, item| self.redact_json(item) | changed),
            Value::Object(map) => {
                let mut changed = false;
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut item)| {
                        changed |= self.redact_json(&mut item);
                        match self.text(&key) {
                            Some(key) => {
                                changed = true;
                                (key, item)
                            }
                            None => (key, item),
                        }
                    })
                    .collect();
                changed
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::builtin::tests::{Broken, Hangs, Plain, Probe};

    #[test]
    fn lifecycle_offers_latest_with_initialize_fallback() {
        match client_lifecycle() {
            ClientLifecycleMode::Auto {
                preferred_versions,
                legacy_version,
            } => {
                assert_eq!(preferred_versions, vec![ProtocolVersion::LATEST]);
                assert_eq!(
                    legacy_version,
                    Some(ProtocolVersion::LATEST_WITH_INITIALIZE)
                );
            }
            _ => panic!("expected automatic lifecycle negotiation"),
        }
    }

    fn redactor() -> Redactor {
        Redactor::new(&["tok".into(), "tok%2Fen".into(), String::new()])
    }

    #[tokio::test]
    async fn only_discovery_timeouts_mark_the_server_unavailable() {
        for (kind, expected) in [(RequestKind::Discovery, true), (RequestKind::Tool, false)] {
            let error = wait_for_reply(
                None,
                Duration::ZERO,
                std::future::pending::<()>(),
                "request timed out",
            )
            .await
            .unwrap_err();
            let error = kind.elapsed_error(error);
            assert_eq!(error.is::<ServerUnavailable>(), expected);
            assert!(format!("{error:#}").starts_with("request timed out"));
            let sdk_timeout = ServiceError::Timeout {
                timeout: kind.timeout(),
            };
            assert_eq!(kind.service_unavailable(&sdk_timeout, None), expected);
            assert!(kind.service_unavailable(&ServiceError::TransportClosed, None));
        }
    }

    #[test]
    fn redacts_text_longest_value_first() {
        assert_eq!(
            redactor().text("a tok%2Fen b tok").unwrap(),
            "a [redacted] b [redacted]"
        );
        assert_eq!(redactor().text("nothing here"), None);
        // An empty secret would match everywhere; it is ignored.
        assert_eq!(redactor().text(""), None);
    }

    #[test]
    fn insufficient_scope_message_includes_scopes_when_present() {
        let error = InsufficientScope {
            scopes: Some("read write".into()),
            oauth: true,
        };
        assert_eq!(
            error.to_string(),
            "the login does not grant the access this tool needs (HTTP 403, insufficient_scope)\n  The server accepts any of these scopes: read write"
        );
        let error = InsufficientScope {
            scopes: None,
            oauth: false,
        };
        assert!(!error.to_string().contains("The server accepts"));
    }

    #[test]
    fn oauth_connectors_turn_401_into_login_required() {
        let error = with_credentials_hint(Some(401), true, anyhow!("x"));
        assert!(error.downcast_ref::<LoginRequired>().is_some());
        for (status, oauth) in [(Some(401), false), (Some(403), true), (None, true)] {
            let error = with_credentials_hint(status, oauth, anyhow!("x"));
            assert!(error.downcast_ref::<LoginRequired>().is_none());
        }
    }

    #[test]
    fn redacts_errors_only_when_needed() {
        let error = redactor().error(anyhow!("inner tok").context("outer"));
        assert_eq!(format!("{error:#}"), "outer: inner [redacted]");
        let error = redactor().error(std::io::Error::other("plain").into());
        assert!(error.downcast_ref::<std::io::Error>().is_some());
    }

    #[test]
    fn scrubs_nested_strings_and_keys() {
        let reply = json!({"a": ["x", {"tok": "y tok"}], "n": 1, "b": true});
        assert_eq!(
            redactor().scrub(reply).unwrap(),
            json!({"a": ["x", {"[redacted]": "y [redacted]"}], "n": 1, "b": true})
        );
        // Two hits in one array must still count as a change.
        assert_eq!(
            redactor().scrub(json!(["tok", "tok"])).unwrap(),
            json!(["[redacted]", "[redacted]"])
        );
        let clean = json!({"a": ["x"], "k": "v"});
        assert_eq!(redactor().scrub(clean.clone()).unwrap(), clean);
    }

    fn builtin(connector: &'static dyn Builtin) -> BuiltinEndpoint {
        crate::builtin::BuiltinConnector { connector }
            .resolve(|_| Ok("s3cret".into()))
            .unwrap()
    }

    #[tokio::test]
    async fn builtin_tool_lists_and_replies_are_redacted() {
        let tools = client_tools(&builtin(&Probe)).await.unwrap();
        assert_eq!(tools[0].description.as_deref(), Some("Knows [redacted]."));
        let client = McpClient::connect_builtin(&builtin(&Probe), None);
        let result = client.call_tool("reveal".into(), JsonObject::new()).await;
        let result = client.finish(result).await.unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap()["content"][0]["text"],
            "token is [redacted]"
        );
    }

    async fn client_tools(endpoint: &BuiltinEndpoint) -> Result<Vec<Tool>> {
        let client = McpClient::connect_builtin(endpoint, None);
        let tools = client.list_tools().await;
        client.finish(tools).await
    }

    #[tokio::test(start_paused = true)]
    async fn builtin_discovery_timeouts_mark_the_connector_unavailable() {
        let error = client_tools(&builtin(&Hangs)).await.unwrap_err();
        assert!(error.is::<ServerUnavailable>(), "{error:#}");
        assert_eq!(
            format!("{error:#}"),
            "timed out listing built-in tools: deadline has elapsed"
        );
        // A slow tool is not an unavailable connector.
        let error = call_error(&builtin(&Hangs), "slow").await;
        assert_eq!(
            error,
            "timed out waiting for the built-in tool: deadline has elapsed"
        );
        let client = McpClient::connect_builtin(&builtin(&Hangs), None);
        let error = client
            .call_tool("slow".into(), JsonObject::new())
            .await
            .unwrap_err();
        assert!(!error.is::<ServerUnavailable>(), "{error:#}");
    }

    #[tokio::test]
    async fn builtin_tool_list_failures_name_the_step() {
        let error = client_tools(&builtin(&Broken)).await.unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "could not list built-in tools: the tool list is broken"
        );
        assert_eq!(
            call_error(&builtin(&Broken), "any").await,
            "built-in tool call failed: the tool list is broken"
        );
    }

    async fn call_error(endpoint: &BuiltinEndpoint, tool: &str) -> String {
        let client = McpClient::connect_builtin(endpoint, None);
        let result = client.call_tool(tool.into(), JsonObject::new()).await;
        format!("{:#}", client.finish(result).await.unwrap_err())
    }

    #[tokio::test]
    async fn builtin_tools_and_call_failures_pass_through() {
        let tools = client_tools(&builtin(&Plain)).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "noop");
        assert_eq!(
            call_error(&builtin(&Plain), "noop").await,
            "built-in tool call failed: plain has no tools"
        );
        assert_eq!(
            call_error(&builtin(&Plain), "missing").await,
            "built-in tool call failed: unknown tool \"missing\""
        );
        // A secret added later, such as an access token, is redacted too.
        let mut endpoint = crate::Endpoint::Builtin(builtin(&Plain));
        endpoint.redact_secret("no tools".into());
        let crate::Endpoint::Builtin(endpoint) = endpoint else {
            unreachable!()
        };
        assert_eq!(
            call_error(&endpoint, "noop").await,
            "built-in tool call failed: plain has [redacted]"
        );
    }

    #[test]
    fn scrubs_tool_results() {
        let result = CallToolResult::success(vec![ContentBlock::text("echo tok")]);
        let result = redactor().scrub(result).unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap()["content"][0]["text"],
            "echo [redacted]"
        );
    }
}
