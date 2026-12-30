//! `connector access`: mints a token for a connector on this host, or asks the
//! gateway's owner for one.

use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
    time::Duration,
};

use anyhow::Context;
use chrono::{DateTime, Utc};
use mfleet_connectors::{Transport, access};
use mfleet_secrets::Secrets;

use super::{
    CliResult, Failure, ResultExt, WAIT_FOR_ACCESS_TOKEN, config_dir, gateway, read_connector,
    resolve_target, run_async,
};
use crate::{
    gateway::{AccessAnswer, client::Remote},
    operations::{
        Fault,
        access::{AccessRequest, check_enabled, discover},
        state_dir,
    },
};

/// How often in a row the client may fail to reach the gateway while it waits.
const MAX_WAIT_FAILURES: u32 = 5;

fn require_terminal(stdin: bool, stdout: bool) -> CliResult<()> {
    (stdin && stdout)
        .then_some(())
        .with_context(|| {
            format!("`mfleet connector access` is meant for the user to run in their own terminal. {WAIT_FOR_ACCESS_TOKEN}")
        })
        .code(Failure::Usage)
}

pub(super) fn run(name: &str, request: &AccessRequest) -> CliResult<ExitCode> {
    // The owner's approval replaces the terminal, but only on the gateway. Any
    // other connector, even one that cannot be loaded, needs the terminal first.
    if let Ok(config) = config_dir()
        && let Ok(Some(connector)) = mfleet_connectors::load(&config, name)
        && let Transport::Gateway(_) = connector.transport
    {
        request.parse()?;
        let secrets = Secrets::from_config_dir(&config);
        let remote = Remote::open(&config, &secrets, name, connector, None)?;
        return run_async(ask_gateway(&remote, request))
            .map_err(|failure| gateway::explain(&remote, failure));
    }
    require_terminal(io::stdin().is_terminal(), io::stdout().is_terminal())?;

    let terms = request.parse()?;
    let config = config_dir()?;
    let connector = read_connector(&config, name)?;
    check_enabled(name, &connector)?;
    let dir = state_dir().code(Failure::Config)?;
    let mut target = resolve_target(&config, &Secrets::from_config_dir(&config), name, connector)?;
    target.run(async |target, shutdown| {
        let tools = discover(target, shutdown).await?;
        let names = terms.allowed_tools(&tools, &mut io::stderr().lock())?;
        let (token, expires_at) =
            access::mint(&dir, name.to_owned(), names.clone(), terms.lifetime)
                .code(Failure::Operation)?;
        print_grant(&token, expires_at, &names).code(Failure::Operation)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn print_grant(token: &str, expires_at: DateTime<Utc>, tools: &[String]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Access token: {token}")?;
    writeln!(stdout, "Expires at: {}", expires_at.to_rfc3339())?;
    writeln!(stdout, "Allowed tools:")?;
    for name in tools {
        writeln!(stdout, "  {name:?}")?;
    }
    stdout.flush()
}

async fn ask_gateway(remote: &Remote, request: &AccessRequest) -> CliResult<ExitCode> {
    let started = remote.request_access(request).await?;
    eprint!("{}", started.warnings);
    eprintln!(
        "Waiting for the gateway's owner to approve this request, for up to {} minutes.",
        started.timeout_seconds / 60
    );
    let mut failures = 0;
    loop {
        match remote.wait_for_access(&started.id).await {
            Ok(AccessAnswer::Pending) => failures = 0,
            Ok(AccessAnswer::Granted {
                access_token,
                expires_at,
                tools,
            }) => {
                print_grant(&access_token, expires_at, &tools).code(Failure::Operation)?;
                return Ok(ExitCode::SUCCESS);
            }
            // Asking again is safe: it starts nothing on the gateway.
            Err((Failure::Connection, error))
                if !error.is::<Fault>() && failures < MAX_WAIT_FAILURES =>
            {
                failures += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(failure) => return Err(failure),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_a_terminal_on_both_streams() {
        assert!(require_terminal(true, true).is_ok());
        for (stdin, stdout) in [(true, false), (false, true), (false, false)] {
            let (code, error) = require_terminal(stdin, stdout).unwrap_err();
            assert!(matches!(code, Failure::Usage));
            assert!(error.to_string().contains("own terminal"));
            assert!(error.to_string().contains(WAIT_FOR_ACCESS_TOKEN));
        }
    }
}
