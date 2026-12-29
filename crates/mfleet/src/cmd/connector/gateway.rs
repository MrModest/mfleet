//! Shows connectors that run on the gateway.

use std::{
    io::{self, Write},
    process::ExitCode,
    time::{Duration, SystemTime},
};

use anyhow::{Context, anyhow};
use tokio::time::{Instant, timeout_at};

use mfleet_connectors::{cache::ToolSummary, mcp::Shutdown, oauth::LoginState};

use super::{
    CliResult, Failure, ResultExt, advise, metadata_command, metadata_fields, print_tool_help,
    search::{CacheUse, Completed, Fix, REFRESH_TIMEOUT},
    write_tools,
};
use crate::{
    gateway::client::Remote,
    operations::{Details, Fault, FaultKind, TransportKind},
};

/// Adds advice to a failure the gateway reported. Failures on this host, such
/// as an unreachable gateway, already carry theirs.
pub(super) fn explain(
    remote: &Remote,
    (failure, error): (Failure, anyhow::Error),
) -> (Failure, anyhow::Error) {
    match error.downcast_ref::<Fault>() {
        Some(fault) => (
            failure,
            anyhow!(advise(fault, &remote.name, Some(&remote.connector))),
        ),
        None => (failure, error),
    }
}

pub(super) async fn tool_help(remote: &Remote, tool: &str, refresh: bool) -> CliResult<ExitCode> {
    let (mut tools, age) = remote.tools(refresh).await?;
    // The tool may be newer than the cached list.
    if age.is_some() && !tools.iter().any(|known| known.name == tool) {
        tools = remote.tools(true).await?.0;
    }
    print_tool_help(tools, tool)
}

pub(super) async fn show(remote: &Remote, refresh: bool) -> CliResult<ExitCode> {
    let mut stdout = io::stdout();
    write_local(&mut stdout, remote).code(Failure::Operation)?;
    let details = remote.details().await;
    // Any answer from the gateway, a failure of the connector included.
    let reachable = match &details {
        Ok(_) => "yes",
        Err((_, error)) if error.is::<Fault>() => "yes",
        Err(_) => "no",
    };
    writeln!(stdout, "Gateway reachable: {reachable}").code(Failure::Operation)?;
    write_details(&mut stdout, remote, &details?).code(Failure::Operation)?;
    stdout.flush().code(Failure::Operation)?;

    let (tools, age) = remote.tools(refresh).await?;
    match age {
        Some(age) => writeln!(
            stdout,
            "Tools (cached {} ago; --refresh fetches them again):",
            age_text(age)
        ),
        None => writeln!(stdout, "Tools:"),
    }
    .and_then(|()| write_tools(&mut stdout, &tools))
    .and_then(|()| stdout.flush())
    .code(Failure::Operation)?;
    Ok(ExitCode::SUCCESS)
}

fn write_local(out: &mut impl Write, remote: &Remote) -> io::Result<()> {
    writeln!(out, "File: {}", remote.path.display())?;
    writeln!(out, "Type: gateway")?;
    writeln!(out, "Gateway: {}", remote.host)?;
    writeln!(out, "Connector on the gateway: {}", remote.connector)?;
    out.flush()
}

fn write_details(out: &mut impl Write, remote: &Remote, details: &Details) -> io::Result<()> {
    let transport = match details.transport {
        TransportKind::Http => "mcp (http)",
        TransportKind::Stdio => "mcp (stdio)",
        TransportKind::Builtin => "builtin",
    };
    writeln!(out, "Type on the gateway: {transport}")?;
    if details.require_access_token {
        writeln!(out, "Tool calls require an access token.")?;
    }
    if let Some(fields) = metadata_fields(&details.metadata) {
        let command = metadata_command(&remote.name, "full");
        writeln!(out, "Metadata: {fields} ({command})")?;
    }
    if let Some(url) = &details.url {
        writeln!(out, "URL, without path and query: {url}")?;
    }
    for (label, names) in [
        ("Header", &details.header_names),
        ("Environment", &details.env_names),
    ] {
        if !names.is_empty() {
            writeln!(out, "{label} names: {}", names.join(", "))?;
        }
    }
    if let Some(oauth) = &details.oauth {
        writeln!(out, "Auth: oauth")?;
        if let Some(scopes) = &oauth.scopes {
            writeln!(out, "  Scopes: {}", scopes.join(" "))?;
        }
        let state = match oauth.login {
            LoginState::LoggedIn => "logged in".to_owned(),
            LoginState::Refreshable => {
                "access token due for a refresh, which happens on the next use".to_owned()
            }
            LoginState::LoginRequired => format!(
                "login required (run on the gateway host: mfleet connector login {})",
                remote.connector
            ),
        };
        writeln!(out, "Login: {state}")?;
    }
    Ok(())
}

/// An age in its largest whole unit. Cached lists are at most a day old.
fn age_text(age: Duration) -> String {
    let seconds = age.as_secs();
    let (count, unit) = match seconds {
        0..60 => (seconds, "second"),
        60..3600 => (seconds / 60, "minute"),
        _ => (seconds / 3600, "hour"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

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
            ..done(cached.map(|entry| entry.tools), Err((failure, error)))
        },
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
                format!(
                    "mfleet connector login {}",
                    super::shell_arg(&remote.connector)
                ),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_use_the_largest_whole_unit() {
        for (seconds, expected) in [
            (0, "0 seconds"),
            (1, "1 second"),
            (59, "59 seconds"),
            (60, "1 minute"),
            (3599, "59 minutes"),
            (3600, "1 hour"),
            (86_399, "23 hours"),
        ] {
            assert_eq!(age_text(Duration::from_secs(seconds)), expected);
        }
    }
}
