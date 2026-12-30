//! The terms of an access token. The CLI uses them for its own connectors, and
//! the gateway for requests from clients.

use std::io::Write;

use anyhow::{Context, Result, anyhow, ensure};
use chrono::{TimeDelta, Utc};
use mfleet_connectors::{
    Connector,
    mcp::{Shutdown, Tool},
};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{Target, connect, connector_failure};
use crate::cmd::{CliResult, Failure, ResultExt};

/// The flags of `connector access` as typed. This is also the body of
/// `POST /v1/connectors/<name>/access`.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessRequest {
    pub(crate) expires_in: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_matches: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tool_not_matches: Option<String>,
    #[serde(default)]
    pub(crate) read_only: bool,
}

/// An `AccessRequest` that passed its checks.
pub(crate) struct Terms {
    pub(crate) lifetime: TimeDelta,
    include: Option<Regex>,
    exclude: Option<Regex>,
    read_only: bool,
}

impl AccessRequest {
    pub(crate) fn parse(&self) -> CliResult<Terms> {
        Ok(Terms {
            lifetime: parse_duration(&self.expires_in).code(Failure::Usage)?,
            include: parse_pattern(self.tool_matches.as_deref(), "--tool-matches")?,
            exclude: parse_pattern(self.tool_not_matches.as_deref(), "--tool-not-matches")?,
            read_only: self.read_only,
        })
    }
}

impl Terms {
    /// The sorted names of the tools that pass the filters, at least one.
    pub(crate) fn allowed_tools(
        &self,
        tools: &[Tool],
        warnings: &mut impl Write,
    ) -> CliResult<Vec<String>> {
        allowed_tools(
            tools,
            self.include.as_ref(),
            self.exclude.as_ref(),
            self.read_only,
            warnings,
        )
        .code(Failure::Operation)
    }
}

pub(crate) fn check_enabled(name: &str, connector: &Connector) -> CliResult<()> {
    if connector.require_access_token {
        return Ok(());
    }
    Err((
        Failure::Config,
        anyhow!("connector {name:?} does not have require_access_token enabled"),
    ))
}

fn parse_pattern(value: Option<&str>, flag: &str) -> CliResult<Option<Regex>> {
    value
        .map(Regex::new)
        .transpose()
        .with_context(|| format!("invalid {flag} regexp"))
        .code(Failure::Usage)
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

/// Always a fresh list, so a grant covers the tools the server has now.
pub(crate) async fn discover(target: &mut Target, shutdown: Shutdown) -> CliResult<Vec<Tool>> {
    let client = connect(target, shutdown, None).await?;
    let tools = client.list_tools_for_access().await;
    client.finish(tools).await.map_err(connector_failure)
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
    use std::io;

    use super::*;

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
