use std::{
    io::{self, Write},
    process::ExitCode,
};

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{TimeDelta, Utc};
use mfleet_connectors::{
    access::{self, Authorization},
    mcp::{Shutdown, Tool},
};
use mfleet_secrets::Secrets;
use regex::Regex;

use super::{
    CliResult, Failure, ResultExt, Target, config_dir, connect, connector_failure, read_connector,
    resolve_target, shell_arg, state_dir,
};

const WAIT_FOR_ACCESS_TOKEN: &str = "Never run `mfleet connector access` yourself. Raise the issue with the user and wait for the token.";

pub(super) fn require_terminal(stdin: bool, stdout: bool) -> CliResult<()> {
    (stdin && stdout)
        .then_some(())
        .with_context(|| {
            format!("`mfleet connector access` is meant for the user to run in their own terminal. {WAIT_FOR_ACCESS_TOKEN}")
        })
        .code(Failure::Usage)
}

pub(super) fn run(
    name: &str,
    expires_in: &str,
    tool_matches: Option<&str>,
    tool_not_matches: Option<&str>,
    read_only: bool,
) -> CliResult<ExitCode> {
    let lifetime = parse_duration(expires_in).code(Failure::Usage)?;
    let include = parse_pattern(tool_matches, "--tool-matches")?;
    let exclude = parse_pattern(tool_not_matches, "--tool-not-matches")?;

    let config = config_dir()?;
    let connector = read_connector(&config, name)?;
    if !connector.require_access_token {
        return Err((
            Failure::Config,
            anyhow!("connector {name:?} does not have require_access_token enabled"),
        ));
    }
    let dir = state_dir().code(Failure::Config)?;
    let mut target = resolve_target(&config, &Secrets::from_config_dir(&config), name, connector)?;
    target.run(async |target, shutdown| {
        let tools = discover(target, shutdown).await?;
        let names = allowed_tools(
            &tools,
            include.as_ref(),
            exclude.as_ref(),
            read_only,
            &mut io::stderr().lock(),
        )
        .code(Failure::Operation)?;
        let (token, expires_at) = access::mint(&dir, name.to_owned(), names.clone(), lifetime)
            .code(Failure::Operation)?;

        let mut stdout = io::stdout().lock();
        writeln!(stdout, "Access token: {token}").code(Failure::Operation)?;
        writeln!(stdout, "Expires at: {}", expires_at.to_rfc3339()).code(Failure::Operation)?;
        writeln!(stdout, "Allowed tools:").code(Failure::Operation)?;
        for name in names {
            writeln!(stdout, "  {name:?}").code(Failure::Operation)?;
        }
        stdout.flush().code(Failure::Operation)?;
        Ok(ExitCode::SUCCESS)
    })
}

fn parse_pattern(value: Option<&str>, flag: &str) -> CliResult<Option<Regex>> {
    value
        .map(Regex::new)
        .transpose()
        .with_context(|| format!("invalid {flag} regexp"))
        .code(Failure::Usage)
}

pub(super) fn authorize(name: &str, tool: &str, token: Option<&str>) -> CliResult<()> {
    let authorization = match token {
        Some(token) => {
            let dir = state_dir().code(Failure::Config)?;
            access::authorize(&dir, name, tool, token).code(Failure::Config)?
        }
        None => Authorization::InvalidToken,
    };
    let reason = match authorization {
        Authorization::Granted => return Ok(()),
        Authorization::InvalidToken => format!("{name} needs an access token from the user."),
        Authorization::ToolNotAllowed => {
            format!("The access token for {name} does not allow this tool.")
        }
    };
    Err((
        Failure::Authorization,
        anyhow!(
            "{reason} {WAIT_FOR_ACCESS_TOKEN} The user creates one with `mfleet connector access {}`.",
            shell_arg(name)
        ),
    ))
}

fn parse_duration(value: &str) -> Result<TimeDelta> {
    let invalid = || anyhow!("--expires-in must be a positive duration such as 30m, 2h, or 1d");
    let (amount, unit) = value
        .split_at_checked(value.len().saturating_sub(1))
        .ok_or_else(invalid)?;
    let seconds_per_unit = match unit {
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return Err(invalid()),
    };
    let duration = amount
        .parse::<i64>()
        .ok()
        .filter(|&amount| amount > 0)
        .and_then(|amount| amount.checked_mul(seconds_per_unit))
        .and_then(TimeDelta::try_seconds)
        .ok_or_else(invalid)?;
    Utc::now()
        .checked_add_signed(duration)
        .context("--expires-in is too large")?;
    Ok(duration)
}

async fn discover(target: &mut Target, shutdown: Shutdown) -> CliResult<Vec<Tool>> {
    let client = connect(target, shutdown, None).await?;
    let tools = client.list_tools_for_access().await;
    client
        .finish(tools)
        .await
        .map_err(|error| connector_failure(&target.name, error))
}

fn allowed_tools(
    tools: &[Tool],
    include: Option<&Regex>,
    exclude: Option<&Regex>,
    read_only: bool,
    warnings: &mut impl Write,
) -> Result<Vec<String>> {
    let read_only_hint = |tool: &Tool| {
        tool.annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint)
    };
    let mut names = Vec::new();
    let mut excluded = Vec::new();
    for tool in tools
        .iter()
        .filter(|tool| include.is_none_or(|pattern| pattern.is_match(&tool.name)))
        .filter(|tool| !exclude.is_some_and(|pattern| pattern.is_match(&tool.name)))
    {
        if read_only && read_only_hint(tool) != Some(true) {
            excluded.push(tool.name.as_ref());
        } else {
            names.push(tool.name.to_string());
        }
    }
    excluded.sort_unstable();
    excluded.dedup();
    for name in excluded {
        writeln!(
            warnings,
            "warning: --read-only skipped {name:?} because readOnlyHint is missing or false"
        )?;
    }
    ensure!(
        !read_only || tools.iter().any(|tool| read_only_hint(tool).is_some()),
        "the server provides no readOnlyHint annotations"
    );
    ensure!(!names.is_empty(), "no tools match the access token filters");
    names.sort_unstable();
    names.dedup();
    Ok(names)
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

    #[test]
    fn accepts_positive_minutes_hours_and_days() {
        for (value, seconds) in [("30m", 1800), ("2h", 7200), ("1d", 86400), ("24h", 86400)] {
            assert_eq!(parse_duration(value).unwrap().num_seconds(), seconds);
        }
        for value in [
            "",
            "0m",
            "-2h",
            "30",
            "1.5h",
            "1s",
            "1é",
            "9223372036854775807d",
        ] {
            assert!(parse_duration(value).is_err(), "{value:?}");
        }
        assert!(
            parse_duration("1000000000d")
                .unwrap_err()
                .to_string()
                .contains("too large")
        );
    }

    fn tool(name: &str, annotation: serde_json::Value) -> Tool {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "inputSchema": {"type": "object"},
            "annotations": annotation,
        }))
        .unwrap()
    }

    #[test]
    fn matches_full_tool_names_and_requires_explicit_read_only_hints() {
        use serde_json::json;

        let tools = [
            tool("mail.read", json!({"readOnlyHint": true})),
            tool("mail.write", json!({"readOnlyHint": false})),
            tool("mail.guess", json!({"title": "Read"})),
            tool("other.read", json!({"readOnlyHint": true})),
            tool("mail.unknown", json!(null)),
        ];
        let pattern = Regex::new(r"^mail\.").unwrap();
        assert_eq!(
            allowed_tools(&tools, None, None, false, &mut io::sink()).unwrap(),
            [
                "mail.guess",
                "mail.read",
                "mail.unknown",
                "mail.write",
                "other.read"
            ]
        );
        assert_eq!(
            allowed_tools(&tools, Some(&pattern), None, false, &mut io::sink()).unwrap(),
            ["mail.guess", "mail.read", "mail.unknown", "mail.write"]
        );
        assert_eq!(
            allowed_tools(&tools, None, None, true, &mut io::sink()).unwrap(),
            ["mail.read", "other.read"]
        );
        assert_eq!(
            allowed_tools(&tools, Some(&pattern), None, true, &mut io::sink()).unwrap(),
            ["mail.read"]
        );
    }

    #[test]
    fn distinguishes_no_matches_from_no_read_only_annotations() {
        use serde_json::json;

        let tools = [tool("edit", json!({"readOnlyHint": false}))];
        let pattern = Regex::new("^missing$").unwrap();
        for error in [
            allowed_tools(&tools, Some(&pattern), None, false, &mut io::sink()).unwrap_err(),
            allowed_tools(&tools, None, None, true, &mut io::sink()).unwrap_err(),
        ] {
            assert_eq!(error.to_string(), "no tools match the access token filters");
        }

        let tools = [tool("unknown", json!({"title": "Unknown"}))];
        let error = allowed_tools(&tools, None, None, true, &mut io::sink()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "the server provides no readOnlyHint annotations"
        );
    }

    #[test]
    fn regexp_searches_tool_names_unless_anchored() {
        let tools = [
            tool("get_inbox", serde_json::Value::Null),
            tool("forget_all_mail", serde_json::Value::Null),
        ];
        let pattern = Regex::new("get_").unwrap();
        assert_eq!(
            allowed_tools(&tools, Some(&pattern), None, false, &mut io::sink()).unwrap(),
            ["forget_all_mail", "get_inbox"]
        );
        let pattern = Regex::new("^get_").unwrap();
        assert_eq!(
            allowed_tools(&tools, Some(&pattern), None, false, &mut io::sink()).unwrap(),
            ["get_inbox"]
        );
    }
}
