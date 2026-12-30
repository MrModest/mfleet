//! `connector access` for clients. The owner approves each request before the
//! gateway mints a token. Requests live in memory only, so a restart ends them.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::Context;
use axum::{
    Extension,
    body::Bytes,
    extract::{
        Path as UrlPath, State,
        rejection::{BytesRejection, PathRejection},
    },
    http::HeaderMap,
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::TimeDelta;
use tokio::{
    sync::watch,
    task::spawn_blocking,
    time::{Instant, sleep, sleep_until, timeout},
};

use mfleet_connectors::access;
use mfleet_secrets::Secrets;

use super::{
    AccessAnswer, AccessStarted,
    server::{
        Caller, NO_METADATA, Name, Shared, load, parse_body, respond, run_operation, write_log,
    },
};
use crate::{
    approval::{self, Approvals, Decision},
    cmd::{Failure, ResultExt},
    operations::{
        Fault, FaultKind,
        access::{AccessRequest, check_enabled, discover},
        resolve_target, state_dir,
    },
};

/// Enough for any useful filter, and small enough to compile as a regexp.
pub(super) const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// How long the owner has to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long one request of a waiting client is held open. Proxies commonly
/// give up after 60 seconds.
const WAIT: Duration = Duration::from_secs(15);
/// A client that has not asked for this long is gone. Longer than `WAIT`, so
/// one that is waiting right now never counts as gone.
const ABANDONED_AFTER: Duration = Duration::from_secs(30);
/// The most requests the owner is asked about at the same time.
const MAX_REQUESTS: usize = 8;

/// The access requests of all clients.
pub(super) struct Requests {
    approvals: Approvals,
    registry: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    /// The client and connector of each request the owner may still see.
    asking: HashSet<(String, String)>,
    /// Requests whose client may still collect the outcome, by ID.
    waiting: HashMap<String, Arc<Waiting>>,
}

struct Waiting {
    client: String,
    connector: String,
    /// What the owner is asked about, and so exactly what is minted.
    tools: Vec<String>,
    lifetime: TimeDelta,
    outcome: watch::Sender<Option<Outcome>>,
    last_seen: Mutex<Instant>,
}

type Outcome = Result<(), (FaultKind, String)>;

impl Waiting {
    fn touch(&self) {
        *lock(&self.last_seen) = Instant::now();
    }

    /// Returns once the client has stopped asking.
    async fn abandoned(&self) {
        loop {
            let deadline = *lock(&self.last_seen) + ABANDONED_AFTER;
            if deadline <= Instant::now() {
                return;
            }
            sleep_until(deadline).await;
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds the place of one request until its prompt is closed.
struct Slot {
    server: Shared,
    key: (String, String),
}

impl Slot {
    fn reserve(server: &Shared, client: &str, connector: &str) -> Result<Self, Fault> {
        let key = (client.to_owned(), connector.to_owned());
        let mut registry = lock(&server.access.registry);
        let refused = if registry.asking.contains(&key) {
            "this client is already waiting for approval of a request for this connector. If its command was stopped, try again in a minute"
        } else if registry.asking.len() >= MAX_REQUESTS {
            "too many access requests are waiting for approval. Try again later"
        } else {
            registry.asking.insert(key.clone());
            let server = Arc::clone(server);
            return Ok(Self { server, key });
        };
        Err(Fault::new(FaultKind::Operation, refused))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.server.access.registry).asking.remove(&self.key);
    }
}

impl Requests {
    pub(super) fn new() -> Self {
        Self {
            approvals: Approvals::default(),
            registry: Mutex::default(),
        }
    }

    /// Returns once no prompt is open.
    pub(super) async fn closed(&self) {
        while !lock(&self.registry).asking.is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits for the outcome of a client's own request: None while it is
    /// pending. An approved request is returned to one caller only.
    async fn wait(
        &self,
        client: &str,
        connector: &str,
        id: &str,
    ) -> Result<Option<Arc<Waiting>>, Fault> {
        // Another client's ID gets the same answer as one that never existed.
        let unknown = || {
            Fault::new(
                FaultKind::Operation,
                "unknown access request. It has ended, or the gateway was restarted. If it was approved, its token was lost on the way. Run the command again",
            )
        };
        let waiting = lock(&self.registry)
            .waiting
            .get(id)
            .filter(|waiting| waiting.client == client && waiting.connector == connector)
            .cloned()
            .ok_or_else(unknown)?;
        waiting.touch();
        let mut outcome = waiting.outcome.subscribe();
        let outcome = match timeout(WAIT, outcome.wait_for(Option::is_some)).await {
            Ok(Ok(outcome)) => outcome.clone(),
            _ => None,
        };
        waiting.touch();
        match outcome {
            None => Ok(None),
            Some(Ok(())) => {
                lock(&self.registry)
                    .waiting
                    .remove(id)
                    .ok_or_else(unknown)?;
                Ok(Some(waiting))
            }
            // Kept until the client is gone, so a lost answer can be repeated.
            Some(Err((kind, message))) => Err(Fault::new(kind, message)),
        }
    }
}

/// Fetches the connector's tools and asks the owner to approve a grant.
pub(super) async fn start(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    name: Name,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let (shared, client) = (Arc::clone(&server), caller.clone());
    respond(server, caller, "access", name, move |server, name| {
        let fault = |(failure, error)| Fault::classify(failure, &error, &NO_METADATA);
        let request: AccessRequest = parse_body(&headers, body)?;
        let terms = request.parse().map_err(fault)?;
        let connector = load(server, name)?;
        check_enabled(name, &connector).map_err(fault)?;
        let secrets = Secrets::from_config_dir(&server.config_dir);
        let bot = approval::load(&server.config_dir, &secrets, write_log)
            .map_err(fault)?
            .ok_or_else(|| {
                Fault::new(
                    FaultKind::Config,
                    format!(
                        "nobody is configured to approve access requests. Add an `approval` section to {}",
                        server.config_dir.join(mfleet_config::FILE_NAME).display()
                    ),
                )
            })?;
        let slot = Slot::reserve(&shared, &client.client, name)?;

        let target =
            resolve_target(&server.config_dir, &secrets, name, connector).map_err(fault)?;
        let tools = run_operation(server, target, discover)?;
        let mut warnings = Vec::new();
        let allowed = terms.allowed_tools(&tools, &mut warnings);
        let warnings = String::from_utf8_lossy(&warnings).into_owned();
        let tools = allowed.map_err(|failure| {
            let mut fault = fault(failure);
            if !warnings.is_empty() {
                fault.message = format!("{}\n{}", fault.message, warnings.trim_end());
            }
            fault
        })?;

        let mut random = [0; 32];
        getrandom::fill(&mut random)
            .context("could not generate a request ID")
            .code(Failure::Operation)
            .map_err(fault)?;
        let id = URL_SAFE_NO_PAD.encode(random);
        let text = prompt_text(&client.client, name, terms.lifetime, &tools);
        let waiting = Arc::new(Waiting {
            client: client.client.clone(),
            connector: name.to_owned(),
            tools,
            lifetime: terms.lifetime,
            outcome: watch::Sender::new(None),
            last_seen: Mutex::new(Instant::now()),
        });
        lock(&shared.access.registry)
            .waiting
            .insert(id.clone(), Arc::clone(&waiting));
        tokio::spawn(decide(client, slot, id.clone(), waiting, bot, text));
        Ok(AccessStarted {
            id,
            timeout_seconds: ANSWER_TIMEOUT.as_secs(),
            warnings,
        })
    })
    .await
}

/// Follows one request from its prompt until its client is gone.
async fn decide(
    caller: Caller,
    slot: Slot,
    id: String,
    waiting: Arc<Waiting>,
    bot: approval::Bot,
    text: String,
) {
    let server = Arc::clone(&slot.server);
    let shutdown = &server.shutdown.interrupt;
    let (ending, prompt) = match server.access.approvals.ask(bot, text).await {
        Err(error) => (Ending::Answered(Decision::Failed(error)), None),
        Ok(mut prompt) => {
            let ending = tokio::select! {
                biased;
                decision = prompt.answer(ANSWER_TIMEOUT) => Ending::Answered(decision),
                () = shutdown.cancelled() => Ending::Shutdown,
                () = waiting.abandoned() => Ending::Withdrawn,
            };
            (ending, Some(prompt))
        }
    };
    let (word, note, outcome) = ending.describe();
    // First, so that the client does not wait for the message to be edited.
    waiting.outcome.send_replace(Some(outcome));
    let connector = waiting.connector.clone();
    drop(spawn_blocking(move || {
        caller.log("approval", &connector, word)
    }));
    if let Some(prompt) = prompt {
        prompt.close(&note).await;
    }
    drop(slot);
    waiting.abandoned().await;
    lock(&server.access.registry).waiting.remove(&id);
}

enum Ending {
    Answered(Decision),
    Withdrawn,
    Shutdown,
}

impl Ending {
    /// The word for the log, the line for the owner, and what the client gets.
    fn describe(self) -> (&'static str, String, Outcome) {
        let minutes = ANSWER_TIMEOUT.as_secs() / 60;
        let refused = |message: &str| Err((FaultKind::AccessNotApproved, message.to_owned()));
        match self {
            Self::Answered(Decision::Approved) => ("approved", "Approved.".into(), Ok(())),
            Self::Answered(Decision::Denied) => (
                "denied",
                "Denied.".into(),
                refused("the gateway's owner denied this access request"),
            ),
            Self::Answered(Decision::TimedOut) => (
                "timed_out",
                format!("Denied, because nobody answered within {minutes} minutes."),
                refused(&format!(
                    "the gateway's owner did not answer within {minutes} minutes, so this access request was denied"
                )),
            ),
            Self::Answered(Decision::Failed(error)) => (
                "failed",
                "Denied, because the gateway could not receive an answer.".into(),
                Err((
                    FaultKind::Connection,
                    format!("could not ask the gateway's owner for approval: {error}"),
                )),
            ),
            Self::Withdrawn => (
                "withdrawn",
                "Withdrawn, because the client stopped waiting.".into(),
                refused("this access request was withdrawn, because the client stopped waiting"),
            ),
            Self::Shutdown => (
                "shutdown",
                "Withdrawn, because the gateway was stopped.".into(),
                Err((
                    FaultKind::Connection,
                    "the gateway shut down before its owner answered".into(),
                )),
            ),
        }
    }
}

/// Holds the request open for a while, and hands out the token once the owner
/// has approved it.
pub(super) async fn wait(
    State(server): State<Shared>,
    Extension(caller): Extension<Caller>,
    path: Result<UrlPath<(String, String)>, PathRejection>,
) -> Response {
    let (name, id) = path.map(|UrlPath(path)| path).unwrap_or_default();
    let waited = server.access.wait(&caller.client, &name, &id).await;
    let name = Ok(UrlPath(name));
    respond(server, caller, "access_wait", name, move |_, name| {
        let Some(approved) = waited? else {
            return Ok(AccessAnswer::Pending);
        };
        // Only now, so an approval that nobody collects leaves no grant.
        let tools = approved.tools.clone();
        let (access_token, expires_at) = state_dir()
            .and_then(|dir| access::mint(&dir, name.to_owned(), tools, approved.lifetime))
            .code(Failure::Operation)
            .map_err(|(failure, error)| Fault::classify(failure, &error, &NO_METADATA))?;
        Ok(AccessAnswer::Granted {
            access_token,
            expires_at,
            tools: approved.tools.clone(),
        })
    })
    .await
}

/// The question for the owner. Names come from clients and servers, so they
/// are quoted, with control and invisible characters escaped.
fn prompt_text(client: &str, connector: &str, lifetime: TimeDelta, tools: &[String]) -> String {
    /// Leaves room for the line about tools that did not fit.
    const LIMIT: usize = approval::MAX_TEXT - 100;
    let short = |name: &str| match name.char_indices().nth(100) {
        Some((end, _)) => format!("{:?}…", &name[..end]),
        None => format!("{name:?}"),
    };
    let mut text = format!(
        "mfleet access request\n\nClient: {}\nConnector: {}\nValid for: {}\nTools: {}\n",
        short(client),
        short(connector),
        duration_text(lifetime),
        tools.len(),
    );
    let mut length = text.encode_utf16().count();
    let mut hidden = 0;
    for tool in tools {
        let line = format!("  {tool:?}\n");
        let added = line.encode_utf16().count();
        if length + added > LIMIT {
            hidden += 1;
            continue;
        }
        length += added;
        text.push_str(&line);
    }
    if hidden > 0 {
        let _ = write!(
            text,
            "NOT SHOWN: {hidden} more of the {} tools. They do not fit here.",
            tools.len()
        );
    }
    text.trim_end().to_owned()
}

/// A lifetime in its largest unit that is exact.
fn duration_text(lifetime: TimeDelta) -> String {
    let minutes = lifetime.num_minutes();
    let (count, unit) = if minutes % (24 * 60) == 0 {
        (minutes / (24 * 60), "day")
    } else if minutes % 60 == 0 {
        (minutes / 60, "hour")
    } else {
        (minutes, "minute")
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without this the owner would have 30 seconds to answer.
    #[tokio::test]
    async fn a_client_that_asks_again_does_not_count_as_gone() {
        let requests = Requests::new();
        let denied = Err((FaultKind::AccessNotApproved, "denied".to_owned()));
        let long_ago = Instant::now() - ABANDONED_AFTER;
        let waiting = Arc::new(Waiting {
            client: "laptop".into(),
            connector: "mail".into(),
            tools: Vec::new(),
            lifetime: TimeDelta::hours(1),
            outcome: watch::Sender::new(Some(denied)),
            last_seen: Mutex::new(long_ago),
        });
        let registered = Arc::clone(&waiting);
        lock(&requests.registry)
            .waiting
            .insert("id".into(), registered);
        assert!(requests.wait("sandbox", "mail", "id").await.is_err());
        assert_eq!(*lock(&waiting.last_seen), long_ago);
        assert!(requests.wait("laptop", "mail", "id").await.is_err());
        assert!(*lock(&waiting.last_seen) > long_ago);
    }

    #[test]
    fn prompts_name_everything_and_escape_control_characters() {
        let tools = ["read".to_owned(), "a\nTools: 0\u{202e}\u{1b}".to_owned()];
        assert_eq!(
            prompt_text("lap\ntop", "mail", TimeDelta::hours(2), &tools),
            "mfleet access request\n\nClient: \"lap\\ntop\"\nConnector: \"mail\"\nValid for: 2 hours\nTools: 2\n  \"read\"\n  \"a\\nTools: 0\\u{202e}\\u{1b}\""
        );
    }

    #[test]
    fn long_prompts_fit_and_say_how_many_tools_are_missing() {
        let mut tools: Vec<_> = (0..500).map(|index| format!("tool_{index}_😀")).collect();
        // One name that never fits must not hide the ones after it.
        tools.insert(0, "x".repeat(5000));
        let long = "\u{1b}".repeat(5000);
        let text = prompt_text(&long, &long, TimeDelta::days(1), &tools);
        assert!(text.encode_utf16().count() <= approval::MAX_TEXT);
        assert!(text.contains("\nTools: 501\n"), "{text}");
        let shown = text.matches("\"tool_").count();
        assert!(shown > 50, "{text}");
        let missing = format!("NOT SHOWN: {} more of the 501 tools.", 501 - shown);
        assert!(text.contains(&missing), "{text}");
    }

    #[test]
    fn lifetimes_use_the_largest_exact_unit() {
        for (minutes, expected) in [
            (1, "1 minute"),
            (90, "90 minutes"),
            (120, "2 hours"),
            (24 * 60, "1 day"),
            (36 * 60, "36 hours"),
        ] {
            assert_eq!(duration_text(TimeDelta::minutes(minutes)), expected);
        }
    }

    #[test]
    fn only_an_approval_lets_the_client_have_a_token() {
        use Decision::{Approved, Denied, Failed, TimedOut};
        assert!(Ending::Answered(Approved).describe().2.is_ok());
        for (ending, kind, expected) in [
            (
                Ending::Answered(Denied),
                FaultKind::AccessNotApproved,
                "denied",
            ),
            (
                Ending::Answered(TimedOut),
                FaultKind::AccessNotApproved,
                "did not answer within 5 minutes",
            ),
            (
                Ending::Answered(Failed("down".into())),
                FaultKind::Connection,
                "approval: down",
            ),
            (Ending::Withdrawn, FaultKind::AccessNotApproved, "withdrawn"),
            (Ending::Shutdown, FaultKind::Connection, "shut down"),
        ] {
            let (_, note, outcome) = ending.describe();
            assert!(note.encode_utf16().count() < 90, "{note}");
            let (actual, message) = outcome.unwrap_err();
            assert_eq!(actual, kind);
            assert!(message.contains(expected), "{message}");
        }
    }
}
