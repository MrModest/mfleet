mod ranking;

use std::{
    collections::BTreeSet,
    io::{self, Write},
    process::ExitCode,
    time::{Duration, SystemTime},
};

use anyhow::{Context, anyhow};
use serde::Serialize;
use tokio::{task::JoinSet, time::timeout};

use mfleet_connectors::cache::{ToolCache, ToolSummary};
use mfleet_secrets::Secrets;

use super::{CliResult, Failure, ResultExt, Target, config_dir, connect, load_target};

const PARALLEL_REFRESHES: usize = 8;
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct Match<'a> {
    connector: &'a str,
    tool: &'a str,
    description: &'a str,
}

#[derive(Serialize)]
struct Problem {
    connector: Option<String>,
    reason: String,
    fix: String,
    tools_searched: bool,
    cached_age_seconds: Option<u64>,
}

#[derive(Serialize)]
struct Report<'a> {
    results: Vec<Match<'a>>,
    problems: Vec<Problem>,
}

#[derive(Default)]
struct Search {
    catalogs: Vec<(String, Vec<ToolSummary>)>,
    problems: Vec<Problem>,
    connection_failed: bool,
}

impl Search {
    fn problem(
        &mut self,
        connector: Option<String>,
        reason: String,
        fix: String,
        tools_searched: bool,
        cached_age_seconds: Option<u64>,
    ) {
        self.problems.push(Problem {
            connector,
            reason,
            fix: format!("Stop and ask the user to {fix}"),
            tools_searched,
            cached_age_seconds,
        });
    }

    fn record(&mut self, completed: Completed) {
        let Completed {
            name,
            tools,
            result,
            cached_age_seconds,
        } = completed;
        let searched = tools.is_some();
        if let Err((kind, error)) = result {
            self.connection_failed |= matches!(kind, Failure::Connection);
            let fix = match kind {
                Failure::Operation => {
                    "check that MFLEET_CACHE_DIR points to a writable directory.".into()
                }
                _ => format!(
                    "restore server reachability or update the connector credentials. Check the connector with `mfleet connector show {}`.",
                    shell_arg(&name),
                ),
            };
            self.problem(
                Some(name.clone()),
                format!("{error:#}"),
                fix,
                searched,
                cached_age_seconds,
            );
        }
        if let Some(tools) = tools {
            self.catalogs.push((name, tools));
        }
    }
}

struct Completed {
    name: String,
    tools: Option<Vec<ToolSummary>>,
    result: CliResult<()>,
    cached_age_seconds: Option<u64>,
}

pub(super) async fn run(
    query: &str,
    limit: usize,
    refresh: bool,
    json: bool,
) -> CliResult<ExitCode> {
    let terms: BTreeSet<_> = ranking::tokenize(query).into_iter().collect();
    if terms.is_empty() {
        return Err((
            Failure::Usage,
            anyhow!("search query must contain a word or number"),
        ));
    }

    let mut search = Search::default();
    gather(&mut search, refresh).await?;
    search.problems.sort_by(|a, b| {
        a.connector
            .cmp(&b.connector)
            .then_with(|| a.reason.cmp(&b.reason))
    });
    let code = if search.catalogs.is_empty() {
        ExitCode::from(if search.connection_failed {
            Failure::Connection
        } else {
            Failure::Config
        } as u8)
    } else {
        ExitCode::SUCCESS
    };

    let results = ranking::rank(query, &terms, &search.catalogs, limit)
        .into_iter()
        .map(|(connector, tool)| Match {
            connector,
            tool: &tool.name,
            description: tool
                .description
                .as_deref()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default(),
        })
        .collect();
    let report = Report {
        results,
        problems: search.problems,
    };
    write_report(&report, json).code(Failure::Operation)?;
    Ok(code)
}

async fn gather(search: &mut Search, refresh: bool) -> CliResult<()> {
    let dir = match config_dir() {
        Ok(dir) => dir,
        Err((_, error)) => {
            search.problem(
                None,
                error.to_string(),
                "set MFLEET_CONFIG_DIR.".into(),
                false,
                None,
            );
            return Ok(());
        }
    };
    let directory = dir.join("connectors");
    let names = match mfleet_connectors::scan_names(&directory) {
        Ok(names) => names,
        Err(error) => {
            search.problem(
                None,
                format!("{error:#}"),
                "fix access to the connectors directory.".into(),
                false,
                None,
            );
            return Ok(());
        }
    };
    if names.is_empty() {
        search.problem(
            None,
            "No connectors are configured.".into(),
            format!("add connector files to {}.", directory.display()),
            false,
            None,
        );
        return Ok(());
    }

    let secrets = Secrets::from_config_dir(&dir);
    let cache_dir = mfleet_config::cache_dir();
    let mut pending = JoinSet::new();
    for name in names {
        let name = match name {
            Ok(name) => name,
            Err(error) => {
                search.problem(
                    None,
                    format!("{error:#}"),
                    "fix the connector file named in the error.".into(),
                    false,
                    None,
                );
                continue;
            }
        };
        let target = match load_target(&dir, &secrets, &name) {
            Ok(Some(target)) => target,
            outcome => {
                let reason = match outcome {
                    Err((_, error)) => error.to_string().lines().next().unwrap_or_default().into(),
                    _ => "The connector file disappeared during search.".into(),
                };
                search.problem(
                    Some(name.clone()),
                    reason,
                    format!(
                        "fix the connector configuration and any referenced secrets, then run `mfleet connector show {}`.",
                        shell_arg(&name),
                    ),
                    false,
                    None,
                );
                continue;
            }
        };
        let cache = cache_dir.as_deref().map(|dir| target.tool_cache(dir));
        pending.spawn(refresh_tools(target, cache, refresh));
        if pending.len() == PARALLEL_REFRESHES
            && let Some(result) = pending.join_next().await
        {
            search.record(result.code(Failure::Operation)?);
        }
    }
    while let Some(result) = pending.join_next().await {
        search.record(result.code(Failure::Operation)?);
    }
    Ok(())
}

async fn refresh_tools(mut target: Target, cache: Option<ToolCache>, refresh: bool) -> Completed {
    let cached = cache
        .as_ref()
        .and_then(|cache| cache.read(SystemTime::now()));
    if !refresh && cached.as_ref().is_some_and(|tools| tools.is_fresh()) {
        return Completed {
            name: target.name,
            tools: cached.map(|entry| entry.tools),
            result: Ok(()),
            cached_age_seconds: None,
        };
    }

    let outcome = timeout(REFRESH_TIMEOUT, async {
        let client = connect(&mut target).await?;
        let tools = client.list_tools().await;
        client.close().await;
        tools.code(Failure::Connection)
    })
    .await
    .context("timed out refreshing MCP tools")
    .code(Failure::Connection)
    .and_then(|result| result);

    match outcome {
        Ok(tools) => {
            let result = cache
                .as_ref()
                .map_or_else(
                    || Err(anyhow!("could not resolve the cache directory")),
                    |cache| cache.write(&tools, SystemTime::now()),
                )
                .code(Failure::Operation);
            Completed {
                name: target.name,
                tools: Some(
                    tools
                        .into_iter()
                        .map(|tool| ToolSummary {
                            name: tool.name.into_owned(),
                            description: tool
                                .description
                                .map(|description| description.into_owned()),
                        })
                        .collect(),
                ),
                result,
                cached_age_seconds: None,
            }
        }
        Err(error) => Completed {
            name: target.name,
            cached_age_seconds: cached.as_ref().map(|entry| entry.age.as_secs()),
            tools: cached.map(|entry| entry.tools),
            result: Err(error),
        },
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

fn write_report(report: &Report<'_>, json: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut out, report)?;
        writeln!(out)?;
    } else {
        let connector_width = report
            .results
            .iter()
            .map(|row| row.connector.chars().count())
            .max()
            .unwrap_or(0);
        let tool_width = report
            .results
            .iter()
            .map(|row| row.tool.chars().count())
            .max()
            .unwrap_or(0);
        for row in &report.results {
            writeln!(
                out,
                "{:<connector_width$}  {:<tool_width$}  {}",
                one_line(row.connector),
                one_line(row.tool),
                one_line(row.description),
            )?;
        }
        if !report.problems.is_empty() {
            if !report.results.is_empty() {
                writeln!(out)?;
            }
            writeln!(out, "Connector problems")?;
        }
        for problem in &report.problems {
            let label = problem.connector.as_deref().unwrap_or("Search");
            writeln!(out, "  {}: {}", one_line(label), one_line(&problem.reason))?;
            if let Some(seconds) = problem.cached_age_seconds {
                let freshness = if seconds >= 86_400 {
                    "stale cached"
                } else {
                    "cached"
                };
                writeln!(out, "    Used {freshness} tools ({seconds} seconds old).")?;
            } else if !problem.tools_searched {
                writeln!(out, "    Tools could not be searched.")?;
            }
            writeln!(out, "    {}", one_line(&problem.fix))?;
        }
    }
    out.flush()
}

fn one_line(text: &str) -> String {
    text.replace(char::is_control, " ")
}
