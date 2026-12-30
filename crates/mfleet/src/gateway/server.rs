//! The gateway's HTTP server. Authentication, errors and logging cover every
//! route; what is specific to connectors sits under `/v1/connectors/`.

use std::{
    future::IntoFuture,
    io::{self, Write},
    net::SocketAddr,
    path::PathBuf,
    pin::pin,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, DefaultBodyLimit, Path as UrlPath, Request, State,
        rejection::{BytesRejection, PathRejection},
    },
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ipnet::IpNet;
use serde::{Serialize, de::DeserializeOwned};
use tokio::{net::TcpListener, runtime::Handle, task::spawn_blocking, time::timeout};

use mfleet_connectors::{
    Connector, ConnectorMetadata, Endpoint, Transport, mcp::Shutdown, oauth::Login,
};
use mfleet_secrets::Secrets;

use super::{
    CallRequest, FinishLogin, LoginStarted, MAX_REQUEST_BYTES, StartLogin, clients,
    logins::PendingLogins,
};
use crate::{
    cmd::{
        CliResult, Failure, ResultExt,
        connector::{shell_arg, shutdown_signals},
    },
    operations::{self, Fault, FaultKind, Target, resolve_target, run_async},
};

/// How long open connections, and then running operations, get to finish
/// once the server is told to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

struct Server {
    config_dir: PathBuf,
    trusted_proxies: Vec<IpNet>,
    shutdown: Shutdown,
    logins: PendingLogins<StartedLogin>,
}

struct StartedLogin {
    login: Login,
    /// The connector server's host and path, for `hide_path`.
    address: (String, String),
}

type Shared = Arc<Server>;

/// An authenticated request, for the log.
#[derive(Clone)]
struct Caller {
    client: String,
    started: Instant,
}

pub(crate) fn serve(listen: SocketAddr, trusted_proxies: Vec<IpNet>) -> CliResult<ExitCode> {
    let server = Arc::new(Server {
        config_dir: operations::config_dir()?,
        trusted_proxies,
        shutdown: Shutdown::default(),
        logins: PendingLogins::new(),
    });
    if let Err(error) = clients::check_file(&server.config_dir) {
        write_log(&format!("every request will be rejected: {error:#}"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start the async runtime")
        .code(Failure::Operation)?;
    let result = runtime.block_on(run(listen, server));
    // Operations run on the blocking pool. Each stops its own stdio server.
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
    result.map(|()| ExitCode::SUCCESS)
}

async fn run(listen: SocketAddr, server: Shared) -> CliResult<()> {
    let mut signal = shutdown_signals()
        .context("could not listen for shutdown signals")
        .code(Failure::Operation)?;
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("could not listen on {listen}"))
        .code(Failure::Operation)?;
    let address = listener.local_addr().code(Failure::Operation)?;
    // Off this thread and not awaited, so a stalled stderr cannot hold up signals.
    spawn_blocking(move || write_log(&format!("listening on http://{address}")));

    let shutdown = server.shutdown.clone();
    let stop = shutdown.interrupt.clone();
    let app = routes(server).into_make_service_with_connect_info::<SocketAddr>();
    // ponytail: no limit on how slowly a client may send its headers; the
    // reverse proxy in front is expected to enforce one.
    let serving = axum::serve(listener, app).with_graceful_shutdown(stop.cancelled_owned());
    let mut serving = pin!(serving.into_future());
    tokio::select! {
        result = &mut serving => return result.code(Failure::Operation),
        received = signal() => {
            received.context("could not receive shutdown signal").code(Failure::Operation)?
        }
    };
    shutdown.interrupt.cancel();
    let logged = spawn_blocking(|| write_log("shutting down"));
    tokio::select! {
        _ = timeout(SHUTDOWN_GRACE, &mut serving) => {}
        // A second signal kills stdio servers instead of waiting for them.
        _ = signal() => shutdown.force.cancel(),
    }
    // Stopping the runtime could drop the line if it has not been written yet.
    let _ = timeout(Duration::from_secs(1), logged).await;
    Ok(())
}

fn routes(server: Shared) -> Router {
    let connectors = Router::new()
        .route("/{name}", get(connector_details))
        .route("/{name}/metadata", get(connector_metadata))
        .route("/{name}/tools", get(connector_tools))
        .route("/{name}/call", post(connector_call))
        .route("/{name}/login", post(connector_login_start))
        .route("/{name}/login/finish", post(connector_login_finish))
        .route("/{name}/logout", post(connector_logout))
        .method_not_allowed_fallback(wrong_method);
    Router::new()
        .nest("/v1/connectors", connectors)
        .fallback(unknown_route)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        // Outermost, so nothing else sees a request from a stranger.
        .layer(middleware::from_fn_with_state(server.clone(), authenticate))
        .with_state(server)
}

async fn authenticate(
    State(server): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let headers = request.headers().clone();
    let checked = spawn_blocking(move || {
        clients::authenticate(
            &server.config_dir,
            peer.ip(),
            &server.trusted_proxies,
            &headers,
        )
        .map_err(|rejection| {
            write_log(&format!(
                "client={} peer={} outcome=rejected reason={:?} duration_ms={}",
                rejection
                    .client
                    .map_or_else(|| "-".to_owned(), |name| format!("{name:?}")),
                peer.ip(),
                rejection.reason,
                started.elapsed().as_millis(),
            ));
        })
    })
    .await;
    let Ok(Ok(client)) = checked else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(Caller { client, started });
    next.run(request).await
}

async fn unknown_route(Extension(caller): Extension<Caller>) -> StatusCode {
    let _ = spawn_blocking(move || caller.log("-", "-", "unknown_route")).await;
    StatusCode::NOT_FOUND
}

async fn wrong_method(Extension(caller): Extension<Caller>) -> StatusCode {
    let _ = spawn_blocking(move || caller.log("-", "-", "method_not_allowed")).await;
    StatusCode::METHOD_NOT_ALLOWED
}

impl Caller {
    /// `connector` comes from the request, so it is quoted.
    fn log(&self, operation: &str, connector: &str, outcome: &str) {
        write_log(&format!(
            "client={:?} operation={operation} connector={connector:?} outcome={outcome} duration_ms={}",
            self.client,
            self.started.elapsed().as_millis(),
        ));
    }
}

/// One line on stderr, which may block, so call it off the server's thread.
/// Unlike `eprintln!`, it does not panic, which would stop the release build,
/// when stderr is closed.
fn write_log(line: &str) {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = writeln!(io::stderr().lock(), "{now} {line}");
}

type Name = Result<UrlPath<String>, PathRejection>;

async fn connector_details(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
) -> Response {
    respond(server, caller, "details", name, |server, name| {
        let target = open(server, name, load(server, name)?)?;
        operations::details(target)
            .map_err(|(failure, error)| Fault::classify(failure, &error, &NO_METADATA))
    })
    .await
}

async fn connector_metadata(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
) -> Response {
    respond(server, caller, "metadata", name, |server, name| {
        load(server, name).map(|connector| connector.metadata)
    })
    .await
}

async fn connector_tools(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
) -> Response {
    respond(server, caller, "tools", name, |server, name| {
        let target = open(server, name, load(server, name)?)?;
        run_operation(server, target, operations::tools)
    })
    .await
}

async fn connector_call(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    respond(server, caller, "call", name, move |server, name| {
        let request: CallRequest = parse_body(&headers, body)?;
        let connector = load(server, name)?;
        // Before the secrets file is decrypted or the server is contacted.
        if connector.require_access_token {
            operations::authorize(name, &request.tool, request.access_token.as_deref())
                .map_err(|(failure, error)| Fault::classify(failure, &error, &NO_METADATA))?;
        }
        let mut target = open(server, name, connector)?;
        if let Some(token) = request.access_token {
            target.endpoint.redact_secret(token);
        }
        run_operation(server, target, async |target, shutdown| {
            operations::call(target, request.tool, request.arguments, shutdown).await
        })
    })
    .await
}

async fn connector_login_start(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let client = caller.client.clone();
    respond(server, caller, "login_start", name, move |server, name| {
        let StartLogin { port } = parse_body(&headers, body)?;
        let target = open(server, name, load(server, name)?)?;
        let login = run_login(server, operations::start_login(&target, port.get()))
            .map_err(|failure| target_fault(&target, failure))?;
        let id = clients::random_text()
            .map_err(|_| Fault::new(FaultKind::Operation, "could not generate a login ID"))?;
        let started = LoginStarted {
            id: id.clone(),
            url: login.url().to_owned(),
            issuer: login.issuer().map(str::to_owned),
        };
        let address = match &target.endpoint {
            Endpoint::Http(endpoint) => endpoint.redacted_host_and_path(),
            _ => Default::default(),
        };
        let login = StartedLogin { login, address };
        server
            .logins
            .insert(id, client, name, Instant::now(), login);
        Ok(started)
    })
    .await
}

async fn connector_login_finish(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let client = caller.client.clone();
    respond(server, caller, "login_finish", name, move |server, name| {
        let FinishLogin { id, redirect } = parse_body(&headers, body)?;
        // The connector may have been removed since the login started.
        load(server, name)?;
        let taken = server
            .logins
            .take(&id, &client, name, Instant::now(), |started| {
                started.login.accept(&redirect)
            });
        let (started, redirect) = match taken {
            Some(Ok(taken)) => taken,
            // The reason can quote the redirect, so it is not passed on.
            Some(Err(_)) => {
                return Err(Fault::new(
                    FaultKind::Usage,
                    "the return URL does not belong to this login",
                ));
            }
            None => {
                return Err(Fault::new(
                    FaultKind::LoginFailed,
                    "the gateway does not have this login. It may have expired, or the gateway may have restarted.",
                ));
            }
        };
        let StartedLogin { login, address } = started;
        run_login(server, async { Ok(login.finish(redirect).await) })
            .map_err(|(failure, error)| Fault::classify(failure, &error, &NO_METADATA))?
            .map_err(|error| {
                let message = hide_path(&format!("{error:#}"), &address.0, &address.1);
                Fault::new(FaultKind::LoginFailed, message)
            })
    })
    .await
}

async fn connector_logout(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
) -> Response {
    respond(server, caller, "logout", name, |server, name| {
        let target = open(server, name, load(server, name)?)?;
        operations::logout(&target).map_err(|failure| target_fault(&target, failure))
    })
    .await
}

fn parse_body<T: DeserializeOwned>(
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<T, Fault> {
    // A parse error can quote the body, so it is not passed on.
    body.ok()
        .filter(|_| is_json(headers))
        .and_then(|body| serde_json::from_slice(&body).ok())
        .ok_or_else(|| Fault::new(FaultKind::Usage, "invalid request body"))
}

/// Whether the content type is JSON, as axum's own extractor defines it.
fn is_json(headers: &HeaderMap) -> bool {
    let Some(value) = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let kind = value.split(';').next().unwrap_or_default();
    let kind = kind.trim().to_ascii_lowercase();
    kind.strip_prefix("application/")
        .is_some_and(|subtype| subtype == "json" || subtype.ends_with("+json"))
}

const NO_METADATA: ConnectorMetadata = ConnectorMetadata {
    source: None,
    prerequisites: None,
};

/// Runs `work` on its own blocking-pool thread, as a CLI process would run
/// it: it may wait for sops or a file lock without holding up other requests.
async fn respond<T: Serialize>(
    server: Shared,
    caller: Caller,
    operation: &'static str,
    name: Name,
    work: impl FnOnce(&Server, &str) -> Result<T, Fault> + Send + 'static,
) -> Response {
    let task = spawn_blocking(move || {
        let name = name.map(|UrlPath(name)| name).unwrap_or_default();
        let result = work(&server, &name).and_then(|value| {
            serde_json::to_vec(&value)
                .map_err(|_| Fault::new(FaultKind::Operation, "could not encode the result"))
        });
        // Logged here, so a client that hangs up still leaves a line.
        match &result {
            Ok(_) => caller.log(operation, &name, "ok"),
            Err(fault) => caller.log(operation, &name, fault_name(fault.kind)),
        }
        result
    });
    let result = task
        .await
        .unwrap_or_else(|_| Err(Fault::new(FaultKind::Operation, "the operation failed")));
    match result {
        Ok(body) => ([(CONTENT_TYPE, "application/json")], body).into_response(),
        // Not a 5xx status: some proxies replace the body of those.
        Err(fault) => (StatusCode::UNPROCESSABLE_ENTITY, Json(fault)).into_response(),
    }
}

fn fault_name(kind: FaultKind) -> &'static str {
    match kind {
        FaultKind::Operation => "operation",
        FaultKind::Usage => "usage",
        FaultKind::Config => "config",
        FaultKind::ConnectorNotFound => "connector_not_found",
        FaultKind::MissingSecret => "missing_secret",
        FaultKind::LoginRequired => "login_required",
        FaultKind::LoginFailed => "login_failed",
        FaultKind::InsufficientScope => "insufficient_scope",
        FaultKind::InsufficientOauthScope => "insufficient_oauth_scope",
        FaultKind::AccessTokenRequired => "access_token_required",
        FaultKind::ToolNotAllowed => "tool_not_allowed",
        FaultKind::Connection => "connection",
    }
}

/// Reads one of the gateway's own connector files.
fn load(server: &Server, name: &str) -> Result<Connector, Fault> {
    match mfleet_connectors::load(&server.config_dir, name) {
        Ok(Some(connector)) if matches!(connector.transport, Transport::Gateway(_)) => {
            Err(Fault::new(
                FaultKind::Config,
                format!("connector {name:?} has type: gateway itself; gateways cannot be chained"),
            ))
        }
        Ok(Some(connector)) => Ok(connector),
        Ok(None) => Err(Fault::new(
            FaultKind::ConnectorNotFound,
            format!("connector {name:?} not found"),
        )),
        // The error can quote the file, which may hold literal credentials.
        Err(_) => Err(Fault {
            command: Some(format!("mfleet connector show {}", shell_arg(name))),
            ..Fault::new(
                FaultKind::Config,
                format!("the file of connector {name:?} is invalid or unreadable"),
            )
        }),
    }
}

fn open(server: &Server, name: &str, connector: Connector) -> Result<Target, Fault> {
    let secrets = Secrets::from_config_dir(&server.config_dir);
    resolve_target(&server.config_dir, &secrets, name, connector)
        .map_err(|(failure, error)| Fault::classify(failure, &error, &NO_METADATA))
}

fn run_operation<T>(
    server: &Server,
    mut target: Target,
    operation: impl AsyncFnOnce(&mut Target, Shutdown) -> CliResult<T>,
) -> Result<T, Fault> {
    let shutdown = server.shutdown.clone();
    let stdio = target.is_stdio();
    run_async(async {
        let running = operation(&mut target, shutdown.clone());
        if stdio {
            // It watches the signal itself and then reaps its process.
            return running.await;
        }
        until_shutdown(&shutdown, running).await
    })
    .map_err(|failure| target_fault(&target, failure))
}

/// Runs part of a login on this blocking-pool thread, but with the server's
/// runtime for its connections and timers. A login keeps an HTTP client from
/// one request to the next, and a runtime of its own would end with the first.
///
/// Timers panic once the server's runtime is gone. Shutdown is signalled
/// before that and checked first, so nothing polls them by then.
fn run_login<T>(server: &Server, operation: impl Future<Output = CliResult<T>>) -> CliResult<T> {
    Handle::current().block_on(until_shutdown(&server.shutdown, operation))
}

async fn until_shutdown<T>(
    shutdown: &Shutdown,
    running: impl Future<Output = CliResult<T>>,
) -> CliResult<T> {
    tokio::select! {
        biased;
        _ = shutdown.interrupt.cancelled() => {
            Err((Failure::Connection, anyhow!("the gateway shut down before the operation finished")))
        }
        result = running => result,
    }
}

fn target_fault(target: &Target, (failure, error): (Failure, anyhow::Error)) -> Fault {
    let mut fault = Fault::classify(failure, &error, &target.metadata);
    if let Endpoint::Http(endpoint) = &target.endpoint {
        let (host, path) = endpoint.redacted_host_and_path();
        fault.message = hide_path(&fault.message, &host, &path);
    }
    fault
}

/// Cuts the server's URLs in an error down to their origin, and removes its
/// path where the server quotes it alone, as in `Cannot POST /s/token/mcp`.
/// Some servers take their token in the path. This is for errors only: in a
/// tool result, a path such as `/mcp` may be part of the data.
fn hide_path(message: &str, host: &str, path: &str) -> String {
    let start = format!("://{host}");
    let mut parts = message.split(&start);
    let mut text = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        text.push_str(&start);
        let port = part.strip_prefix(':').map_or(0, |rest| {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 { 0 } else { digits + 1 }
        });
        let (port, rest) = part.split_at(port);
        text.push_str(port);
        if !rest.starts_with(['/', '?', '#']) {
            text.push_str(rest);
            continue;
        }
        // URLs percent-encode these, so the first one ends the URL. What
        // punctuation precedes it belongs to the sentence.
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`'))
            .unwrap_or(rest.len());
        let (url, after) = rest.split_at(end);
        let kept = url
            .trim_end_matches([')', ']', '\'', ':', ';', ',', '.'])
            .len();
        text.push_str(&url[kept..]);
        text.push_str(after);
    }
    if path.len() > 1 {
        text = text.replace(path, "[path]");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_only_the_origin() {
        for (message, expected) in [
            (
                "could not connect to https://example.com/s/tok/mcp: refused",
                "could not connect to https://example.com: refused",
            ),
            (
                "error sending request for url (https://example.com:8443/s/tok/mcp?a=b), again",
                "error sending request for url (https://example.com:8443), again",
            ),
            // A redirect on the same host.
            (
                "\"http://example.com/s/tok/other)x/\" and https://example.com/tok",
                "\"http://example.com\" and https://example.com",
            ),
            (
                "HTTP 404: Cannot POST /s/tok/mcp",
                "HTTP 404: Cannot POST [path]",
            ),
            (
                "see https://docs.example.net/mcp, https://example.com and https://example.com.",
                "see https://docs.example.net/mcp, https://example.com and https://example.com.",
            ),
            ("https://example.com: x", "https://example.com: x"),
        ] {
            assert_eq!(hide_path(message, "example.com", "/s/tok/mcp"), expected);
        }
        assert_eq!(hide_path("a/b", "example.com", "/"), "a/b");
    }
}
