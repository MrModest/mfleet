mod ranking;

use std::{
    collections::BTreeSet,
    io::{self, Write},
    process::ExitCode,
    time::{Duration, SystemTime},
};

use anyhow::{Context, anyhow};
use serde::{Serialize, Serializer};
use tokio::{
    task::JoinSet,
    time::{Instant, timeout_at},
};

use mfleet_connectors::{
    Endpoint,
    cache::{ToolCache, ToolSummary},
    oauth::LoginState,
};
use mfleet_secrets::Secrets;

use super::{
    CliResult, Failure, ResultExt, Shutdown, Source, config_dir, connect, connector_failure,
    gateway, metadata_command, open_source, shell_arg,
};
use crate::operations::{Fault, SecretsFix, Target, prerequisites_for};

const PARALLEL_REFRESHES: usize = 8;
pub(super) const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize)]
struct Match<'a> {
    connector: &'a str,
    tool: &'a str,
    description: &'a str,
}

#[derive(Serialize)]
struct Problem {
    #[serde(serialize_with = "serialize_kind")]
    kind: Failure,
    connector: Option<String>,
    reason: String,
    fix: Fix,
    tools_searched: bool,
    cached_age_seconds: Option<u64>,
    #[serde(skip)]
    stale_cache: bool,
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
}

impl Search {
    fn exit_code(&self) -> ExitCode {
        if !self.catalogs.is_empty() {
            return ExitCode::SUCCESS;
        }
        // Connection failures take precedence over configuration failures.
        ExitCode::from(
            self.problems
                .iter()
                .map(|problem| problem.kind as u8)
                .max()
                .unwrap_or(Failure::Config as u8),
        )
    }

    fn record(&mut self, completed: Completed) {
        let Completed {
            name,
            tools,
            result,
            cache_used,
            fix,
        } = completed;
        if let Err((kind, error)) = result {
            self.problems.push(Problem {
                kind,
                connector: Some(name.clone()),
                reason: connector_reason(kind, &error),
                fix: fix.unwrap_or_else(|| connector_fix(kind, &name)),
                tools_searched: tools.is_some(),
                cached_age_seconds: cache_used.as_ref().map(|cache| cache.age.as_secs()),
                stale_cache: cache_used.is_some_and(|cache| cache.stale),
            });
        }
        if let Some(tools) = tools {
            self.catalogs.push((name, tools));
        }
    }
}

pub(super) struct Completed {
    pub(super) name: String,
    pub(super) tools: Option<Vec<ToolSummary>>,
    pub(super) result: CliResult<()>,
    pub(super) cache_used: Option<CacheUse>,
    pub(super) fix: Option<Fix>,
}

pub(super) struct CacheUse {
    pub(super) age: Duration,
    pub(super) stale: bool,
}

pub(super) async fn run(
    query: &str,
    limit: usize,
    refresh: bool,
    json: bool,
    shutdown: Shutdown,
) -> CliResult<ExitCode> {
    let words = ranking::tokenize(query);
    if words.is_empty() {
        return Err((
            Failure::Usage,
            anyhow!("search query must contain a word or number"),
        ));
    }
    let terms: BTreeSet<_> = words
        .into_iter()
        .filter(|word| !ranking::is_stopword(word))
        .collect();

    let mut search = Search::default();
    gather(&mut search, refresh, &shutdown).await?;
    if shutdown.interrupt.is_cancelled() {
        return Ok(ExitCode::SUCCESS);
    }
    search.problems.sort_by(|a, b| {
        a.connector
            .cmp(&b.connector)
            .then_with(|| a.reason.cmp(&b.reason))
    });
    let code = search.exit_code();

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
    write_report(query, &report, json).code(Failure::Operation)?;
    Ok(code)
}

async fn gather(search: &mut Search, refresh: bool, shutdown: &Shutdown) -> CliResult<()> {
    let dir = match config_dir() {
        Ok(dir) => dir,
        Err((kind, error)) => {
            search.problems.push(Problem {
                kind,
                connector: None,
                reason: problem_reason(&error),
                fix: Fix::new("Fix", "set MFLEET_CONFIG_DIR"),
                tools_searched: false,
                cached_age_seconds: None,
                stale_cache: false,
            });
            return Ok(());
        }
    };
    let directory = dir.join("connectors");
    let names = match mfleet_connectors::scan_names(&directory) {
        Ok(names) => names,
        Err(error) => {
            search.problems.push(Problem {
                kind: Failure::Config,
                connector: None,
                reason: problem_reason(&error),
                fix: Fix::new("Fix", "check access to the connectors directory"),
                tools_searched: false,
                cached_age_seconds: None,
                stale_cache: false,
            });
            return Ok(());
        }
    };
    if names.is_empty() {
        search.problems.push(Problem {
            kind: Failure::Config,
            connector: None,
            reason: "No connectors are configured.".into(),
            fix: Fix::new(
                "Fix",
                format!("add connector files to {}", directory.display()),
            ),
            tools_searched: false,
            cached_age_seconds: None,
            stale_cache: false,
        });
        return Ok(());
    }

    let secrets = Secrets::from_config_dir(&dir);
    let mut pending = JoinSet::new();
    for name in names {
        if shutdown.interrupt.is_cancelled() {
            break;
        }
        let name = match name {
            Ok(name) => name,
            Err(error) => {
                search.problems.push(Problem {
                    kind: Failure::Config,
                    connector: None,
                    reason: problem_reason(&error),
                    fix: Fix::new("Fix", "correct the connector file named in the reason"),
                    tools_searched: false,
                    cached_age_seconds: None,
                    stale_cache: false,
                });
                continue;
            }
        };
        let source = mfleet_connectors::load(&dir, &name)
            .and_then(|connector| {
                connector.context("The connector file disappeared during search.")
            })
            .code(Failure::Config)
            .and_then(|connector| open_source(&dir, &secrets, &name, connector, None));
        let source = match source {
            Ok(source) => source,
            Err((kind, error)) => {
                let (reason, fix) = match error.downcast_ref::<SecretsFix>() {
                    Some(missing) => (
                        one_line(&missing.message),
                        Fix::new("Run", missing.command.clone()),
                    ),
                    None => (problem_reason(&error), connector_fix(kind, &name)),
                };
                search.problems.push(Problem {
                    kind,
                    reason,
                    fix,
                    connector: Some(name),
                    tools_searched: false,
                    cached_age_seconds: None,
                    stale_cache: false,
                });
                continue;
            }
        };
        pending.spawn(refresh_tools(source, refresh, shutdown.clone()));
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

async fn refresh_tools(source: Source, refresh: bool, shutdown: Shutdown) -> Completed {
    let mut target = match source {
        Source::Local(target) => target,
        Source::Gateway(remote) => {
            return gateway::refresh_tools(&remote, refresh, shutdown).await;
        }
    };
    let cache = target.cache.take();
    let cached = cache
        .as_ref()
        .and_then(|cache| cache.read(SystemTime::now()));
    if !refresh && cached.as_ref().is_some_and(|tools| tools.is_fresh()) {
        // A fresh list can be searched, but a connector that needs a login is
        // still broken, so say so instead of letting the cache hide it.
        let result = check_login(&target);
        let cache_used = cached
            .as_ref()
            .filter(|_| result.is_err())
            .map(|entry| CacheUse {
                age: entry.age,
                stale: false,
            });
        return Completed {
            name: target.name,
            tools: cached.map(|entry| entry.tools),
            result,
            cache_used,
            fix: None,
        };
    }

    let deadline = Instant::now() + REFRESH_TIMEOUT;
    let is_stdio = target.is_stdio();
    let fetch = async {
        let client = connect(&mut target, shutdown.clone(), Some(deadline)).await?;
        let tools = client.list_tools().await;
        client.finish(tools).await.map_err(|error| {
            if is_stdio {
                connector_failure(error)
            } else {
                (Failure::Connection, error)
            }
        })
    };
    let outcome = if is_stdio {
        // The client applies the deadline to discovery and then reaps the child.
        fetch.await
    } else {
        tokio::select! {
            _ = shutdown.interrupt.cancelled() => Err((Failure::Connection, anyhow!("interrupted"))),
            result = timeout_at(deadline, fetch) => {
                result.context("timed out refreshing MCP tools").code(Failure::Connection)
                    .and_then(|result| result)
            }
        }
    };

    match outcome {
        Ok(tools) => {
            let tools: Vec<_> = tools.iter().map(ToolSummary::from).collect();
            let result = store(cache.as_ref(), &target.endpoint, &tools);
            Completed {
                name: target.name,
                tools: Some(tools),
                result,
                cache_used: None,
                fix: None,
            }
        }
        Err((kind, error)) => Completed {
            fix: prerequisites_for(&target.metadata, &error)
                .map(|_| Fix::new("Check", metadata_command(&target.name, "prerequisites"))),
            name: target.name,
            cache_used: cached.as_ref().map(|entry| CacheUse {
                age: entry.age,
                stale: !entry.is_fresh(),
            }),
            tools: cached.map(|entry| entry.tools),
            result: Err((kind, error)),
        },
    }
}

/// Writes a fetched tool list to the cache. Built-in tool lists are never
/// cached, so only an MCP connector without a cache directory is a problem.
fn store(cache: Option<&ToolCache>, endpoint: &Endpoint, tools: &[ToolSummary]) -> CliResult<()> {
    match cache {
        Some(cache) => cache.write(tools, SystemTime::now()),
        None if matches!(endpoint, Endpoint::Builtin(_)) => Ok(()),
        None => Err(anyhow!("could not resolve the cache directory")),
    }
    .code(Failure::Operation)
}

/// Reads an OAuth connector's login state from the token file, without
/// contacting any server. Search never starts a login: it reports one is needed.
fn check_login(target: &Target) -> CliResult<()> {
    let Some(tokens) = &target.tokens else {
        return Ok(());
    };
    match tokens.state() {
        Ok(LoginState::LoginRequired) => Err((Failure::Authorization, anyhow!(LOGIN_REQUIRED))),
        Ok(_) => Ok(()),
        // The error may quote the token file, so it says only that it failed.
        Err(_) => Err((
            Failure::Config,
            anyhow!("could not read the stored OAuth login"),
        )),
    }
}

const LOGIN_REQUIRED: &str = "login required: no valid authorization is stored";

fn connector_reason(kind: Failure, error: &anyhow::Error) -> String {
    match kind {
        // The error carries the fix, which has a field of its own.
        Failure::Authorization if error.is::<Fault>() => {
            format!("on the gateway: {LOGIN_REQUIRED}")
        }
        Failure::Authorization => LOGIN_REQUIRED.into(),
        _ if error.is::<Fault>() => format!("on the gateway: {}", problem_reason(error)),
        _ => problem_reason(error),
    }
}

fn kind_name(kind: Failure) -> &'static str {
    match kind {
        Failure::Authorization => "login_required",
        Failure::Connection => "unreachable",
        Failure::Config => "config",
        Failure::Operation => "cache",
        Failure::Usage => "usage",
    }
}

fn serialize_kind<S: Serializer>(kind: &Failure, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(kind_name(*kind))
}

fn problem_reason(error: &anyhow::Error) -> String {
    one_line(&format!("{error:#}"))
}

/// What would repair a problem. The text format puts `verb` in front; `--json`
/// has the text alone, a command wherever one exists.
pub(super) struct Fix {
    verb: &'static str,
    text: String,
}

impl Fix {
    pub(super) fn new(verb: &'static str, text: impl Into<String>) -> Self {
        Self {
            verb,
            text: text.into(),
        }
    }
}

impl Serialize for Fix {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

fn connector_fix(kind: Failure, name: &str) -> Fix {
    let name = shell_arg(name);
    match kind {
        Failure::Operation => Fix::new("Fix", "point MFLEET_CACHE_DIR at a writable directory"),
        Failure::Usage => Fix::new("Check", "mfleet connector search --help"),
        Failure::Config | Failure::Connection => {
            Fix::new("Check", format!("mfleet connector show {name}"))
        }
        Failure::Authorization => Fix::new("Run", format!("mfleet connector login {name}")),
    }
}

fn write_report(query: &str, report: &Report<'_>, json: bool) -> io::Result<()> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut out, report)?;
        writeln!(out)?;
    } else {
        if report.results.is_empty() && report.problems.is_empty() {
            writeln!(out, "No tools matched {query:?}.")?;
        }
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
                summary(row.description),
            )?;
        }
        if !report.problems.is_empty() {
            if !report.results.is_empty() {
                writeln!(out)?;
            }
            writeln!(out, "Connector problems")?;
            writeln!(
                out,
                "These connectors could not be searched. If your task needs one, ask the user to fix it."
            )?;
        }
        for problem in &report.problems {
            let label = problem.connector.as_deref().unwrap_or("Search");
            writeln!(out, "  {}: {}", one_line(label), problem.reason)?;
            if let Some(seconds) = problem.cached_age_seconds {
                let freshness = if problem.stale_cache {
                    "stale cached"
                } else {
                    "cached"
                };
                let login = match problem.kind {
                    Failure::Authorization => " Login is required.",
                    _ => "",
                };
                writeln!(
                    out,
                    "    Used {freshness} tools ({seconds} seconds old).{login}"
                )?;
            } else if !problem.tools_searched {
                writeln!(out, "    Tools could not be searched.")?;
            }
            writeln!(
                out,
                "    {}: {}",
                problem.fix.verb,
                one_line(&problem.fix.text)
            )?;
        }
    }
    out.flush()
}

fn one_line(text: &str) -> String {
    text.replace(char::is_control, " ")
}

const SUMMARY_WIDTH: usize = 120;

/// The first sentence of a description, cut with `…` to fit one result row.
/// `connector show` and `call --help` print the whole description.
fn summary(description: &str) -> String {
    let line = one_line(description.lines().next().unwrap_or_default());
    let end = line
        .char_indices()
        .find(|&(index, c)| {
            matches!(c, '.' | '!' | '?')
                && line[index + c.len_utf8()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
        .map_or(line.len(), |(index, c)| index + c.len_utf8());
    let sentence = line[..end].trim();
    if sentence.chars().count() <= SUMMARY_WIDTH {
        return sentence.into();
    }
    let cut: String = sentence.chars().take(SUMMARY_WIDTH - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_command_quotes_shell_characters_and_disambiguates_options() {
        assert_eq!(shell_arg("github-main"), "github-main");
        assert_eq!(shell_arg("team's tools"), "-- 'team'\\''s tools'");
        assert_eq!(shell_arg("--help"), "-- '--help'");
    }

    /// Loads `yaml` as a connector file and resolves it without secrets.
    fn endpoint(dir: &std::path::Path, yaml: &str) -> Endpoint {
        std::fs::create_dir_all(dir.join("connectors")).unwrap();
        std::fs::write(dir.join("connectors/c.yml"), yaml).unwrap();
        mfleet_connectors::load(dir, "c")
            .unwrap()
            .unwrap()
            .resolve(|_| unreachable!())
            .unwrap()
    }

    #[test]
    fn mcp_tool_lists_are_cached_and_builtin_ones_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let mcp = endpoint(dir.path(), "type: mcp\nurl: https://example.com/mcp\n");
        let builtin = endpoint(dir.path(), "type: builtin\nbuiltin: example\n");
        let cache_dir = dir.path().join("cache");
        let cache = ToolCache::new(&cache_dir, "c", &mcp).unwrap();
        store(Some(&cache), &mcp, &[]).unwrap();
        assert!(cache.read(SystemTime::now()).is_some());
        assert!(ToolCache::new(&cache_dir, "c", &builtin).is_none());

        let (kind, error) = store(None, &mcp, &[]).unwrap_err();
        assert!(matches!(kind, Failure::Operation));
        assert_eq!(error.to_string(), "could not resolve the cache directory");
        assert!(store(None, &builtin, &[]).is_ok());
    }

    #[test]
    fn summary_keeps_the_first_sentence_only() {
        assert_eq!(summary("Create a page. Then link it."), "Create a page.");
        assert_eq!(summary("Is it up? Check."), "Is it up?");
        assert_eq!(summary("No full stop"), "No full stop");
        assert_eq!(summary("Ends with a stop."), "Ends with a stop.");
        // A dot inside a word or number does not end the sentence.
        assert_eq!(
            summary("Use v1.2 or e.g.x here. More."),
            "Use v1.2 or e.g.x here."
        );
        assert_eq!(summary("First line.\nSecond line."), "First line.");
        assert_eq!(summary(""), "");
        assert_eq!(summary("tab\there"), "tab here");
    }

    #[test]
    fn summary_is_capped_with_an_ellipsis() {
        let exact = "x".repeat(SUMMARY_WIDTH);
        assert_eq!(summary(&exact), exact);
        let long = format!("{} word", "x".repeat(SUMMARY_WIDTH));
        let cut = summary(&long);
        assert_eq!(cut.chars().count(), SUMMARY_WIDTH);
        assert!(cut.ends_with("x…"), "{cut}");
        // Multi-byte characters are cut on character boundaries, and a space
        // before the cut does not leave a gap.
        let wide = format!("{} {}", "é".repeat(SUMMARY_WIDTH - 2), "tail".repeat(10));
        let cut = summary(&wide);
        assert!(cut.ends_with("é…"), "{cut}");
        assert_eq!(cut.chars().count(), SUMMARY_WIDTH - 1);
    }
}
