//! Lists the tools of connectors that run on the gateway, for search.

use std::time::SystemTime;

use anyhow::{Context, anyhow};
use tokio::time::{Instant, timeout_at};

use mfleet_connectors::cache::ToolSummary;

use super::{
    CacheUse, Completed, Failure, Fix, LOGIN_REQUIRED, REFRESH_TIMEOUT, ResultExt, Shutdown,
    metadata_command, one_line, shell_arg,
};
use crate::{
    gateway::client::Remote,
    operations::{Fault, FaultKind},
};

/// Search's tool list for one gateway connector. The gateway is asked only
/// when the cached list is missing or old, so a login that has expired there
/// goes unnoticed until then.
pub(super) async fn refresh_tools(remote: &Remote, refresh: bool, shutdown: Shutdown) -> Completed {
    let done = |tools, result| Completed {
        name: remote.name.clone(),
        tools,
        result,
        cache_used: None,
        fix: None,
    };
    let cached = remote
        .cache()
        .ok()
        .and_then(|cache| cache.read(SystemTime::now()));
    let cached = match cached {
        Some(entry) if !refresh && entry.is_fresh() => return done(Some(entry.tools), Ok(())),
        cached => cached,
    };
    let deadline = Instant::now() + REFRESH_TIMEOUT;
    let outcome = tokio::select! {
        _ = shutdown.interrupt.cancelled() => Err((Failure::Connection, anyhow!("interrupted"))),
        result = timeout_at(deadline, remote.fetch_tools()) => result
            .context("timed out waiting for the gateway")
            .code(Failure::Connection)
            .and_then(|result| result),
    };
    match outcome {
        Ok(tools) => done(
            Some(tools.iter().map(ToolSummary::from).collect()),
            remote.store(&tools).code(Failure::Operation),
        ),
        Err((failure, error)) => Completed {
            fix: error
                .downcast_ref::<Fault>()
                .and_then(|fault| fix(remote, fault)),
            cache_used: cached.as_ref().map(|entry| CacheUse {
                age: entry.age,
                stale: !entry.is_fresh(),
            }),
            ..done(
                cached.map(|entry| entry.tools),
                Err((problem_kind(failure, &error), error)),
            )
        },
    }
}

/// A credential in the connector's file that lacks a scope is a config problem.
/// There is no login to repair it, although `call` exits 5 for it.
fn problem_kind(failure: Failure, error: &anyhow::Error) -> Failure {
    match error.downcast_ref::<Fault>() {
        Some(fault) if fault.kind == FaultKind::InsufficientScope => Failure::Config,
        _ => failure,
    }
}

/// Why the gateway could not list the tools, without the fix, which has a
/// field of its own.
pub(super) fn reason(fault: &Fault) -> String {
    let message = one_line(&fault.message);
    match fault.kind {
        FaultKind::LoginRequired => format!("on the gateway: {LOGIN_REQUIRED}"),
        FaultKind::InsufficientOauthScope => format!(
            "on the gateway: {message} Check auth.oauth.scopes in the connector file there before logging in again."
        ),
        // The client wrote this message, not the gateway.
        FaultKind::ConnectorNotFound => message,
        _ => format!("on the gateway: {message}"),
    }
}

/// What repairs a fault, if that is something other than `connector show`.
fn fix(remote: &Remote, fault: &Fault) -> Option<Fix> {
    const THERE: &str = "Run on the gateway host";
    if let Some(command) = &fault.command {
        return Some(Fix::new(THERE, command));
    }
    if fault.prerequisites.is_some() {
        return Some(Fix::new(
            "Check",
            metadata_command(&remote.name, "prerequisites"),
        ));
    }
    (fault.kind == FaultKind::LoginRequired || fault.kind == FaultKind::InsufficientOauthScope)
        .then(|| {
            Fix::new(
                THERE,
                format!("mfleet connector login {}", shell_arg(&remote.connector)),
            )
        })
}
