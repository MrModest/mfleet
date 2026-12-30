//! Asks the owner to approve something, with a Telegram message that has
//! Accept and Deny buttons. What is being approved is only text here, so any
//! part of mfleet can use it.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context, anyhow};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::header::CONTENT_TYPE;
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, oneshot},
    task::spawn_blocking,
    time::{Instant, sleep},
};

use mfleet_connectors::mcp::{Redactor, request_cause};
use mfleet_secrets::Secrets;

use crate::{
    cmd::{CliResult, Failure, ResultExt},
    gateway::client::parse_host,
    operations::secret_setting,
};

/// The longest text to ask about, in UTF-16 units. Telegram allows 4096, and
/// the outcome is added to the message later.
pub(crate) const MAX_TEXT: usize = 3900;

const API_URL: &str = "https://api.telegram.org";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// How long Telegram holds a poll open when nothing happens.
const POLL_SECONDS: u64 = 20;
/// How long polls may keep failing before the owner counts as unreachable.
const MAX_OUTAGE: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Decision {
    Approved,
    Denied,
    TimedOut,
    Failed(String),
}

/// The bot that asks and the one user who may answer.
pub(crate) struct Bot {
    /// The URL of the bot's methods. It contains the token.
    url: String,
    user_id: u64,
    http: reqwest::Client,
    redactor: Redactor,
    log: fn(&str),
    registry: Mutex<Registry>,
    /// Signalled when the last prompt is gone, which ends a poll early.
    idle: Notify,
}

#[derive(Default)]
struct Registry {
    /// The random value in a prompt's buttons, and where its answer goes.
    prompts: HashMap<String, oneshot::Sender<Decision>>,
    polling: bool,
}

/// Reads the approver from `config.yml`, or None if there is none. This may
/// run sops. `log` writes a line and may block.
pub(crate) fn load(config_dir: &Path, secrets: &Secrets, log: fn(&str)) -> CliResult<Option<Bot>> {
    let config = mfleet_config::load(config_dir).code(Failure::Config)?;
    let Some(approval) = config.approval else {
        return Ok(None);
    };
    let settings = approval.telegram;
    let api_url = parse_host(settings.api_url.as_deref().unwrap_or(API_URL))
        .with_context(|| {
            format!(
                "invalid approval.telegram.api_url in {}",
                config_dir.join(mfleet_config::FILE_NAME).display()
            )
        })
        .code(Failure::Config)?;
    let token = secret_setting(
        config_dir,
        secrets,
        "approval.telegram.bot_token",
        &settings.bot_token,
    )?;
    Bot::new(&api_url, &token, settings.user_id, log).map(Some)
}

impl Bot {
    fn new(api_url: &url::Url, token: &str, user_id: u64, log: fn(&str)) -> CliResult<Self> {
        // The token becomes part of a URL, so nothing else may be in it.
        let secret = token
            .split_once(':')
            .filter(|(id, secret)| {
                !id.is_empty()
                    && id.bytes().all(|byte| byte.is_ascii_digit())
                    && !secret.is_empty()
                    && secret
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            })
            .map(|(_, secret)| secret)
            .context(
                "the secret that approval.telegram.bot_token refers to is not a Telegram bot token",
            )
            .code(Failure::Config)?;
        let mut http = reqwest::Client::builder()
            // A redirect would take the token to another address.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT);
        if api_url.scheme() == "http" {
            // A proxy would see the token of a request that is not encrypted.
            http = http.no_proxy();
        }
        Ok(Self {
            url: format!("{}/bot{token}", api_url.as_str().trim_end_matches('/')),
            user_id,
            http: http
                .build()
                .map_err(|_| anyhow!("could not set up the Telegram client"))
                .code(Failure::Operation)?,
            redactor: Redactor::new(&[token.to_owned(), secret.to_owned()]),
            log,
            registry: Mutex::default(),
            idle: Notify::new(),
        })
    }

    fn registry(&self) -> MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Off this thread, and not awaited, because stderr may block.
    fn log(&self, line: String) {
        let log = self.log;
        drop(spawn_blocking(move || log(&line)));
    }

    async fn request(
        &self,
        method: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Value, ApiError> {
        // reqwest quotes the URL, and so the token, in its errors.
        let lost = |error: reqwest::Error| ApiError {
            message: self.redactor.redact(format!(
                "could not reach Telegram: {}",
                request_cause(&error)
            )),
            retry_after: Some(1),
        };
        let response = self
            .http
            .post(format!("{}/{method}", self.url))
            .header(CONTENT_TYPE, "application/json")
            .timeout(timeout)
            .body(body.to_string())
            .send()
            .await
            .map_err(lost)?;
        let status = response.status();
        let body = response.bytes().await.map_err(lost)?;
        let mut body: Value = serde_json::from_slice(&body).unwrap_or_default();
        if status.is_success() && body["ok"] == true {
            return Ok(body["result"].take());
        }
        let message = match body["description"].as_str() {
            Some(description) => format!("Telegram refused: {description}"),
            None => format!("Telegram answered HTTP {}", status.as_u16()),
        };
        // 409 means that another program polls this bot, and 429 to slow down.
        let permanent = status.is_client_error() && !matches!(status.as_u16(), 409 | 429);
        let retry_after = body["parameters"]["retry_after"].as_u64().unwrap_or(1);
        Err(ApiError {
            message: self.redactor.redact(message),
            retry_after: (!permanent).then_some(retry_after),
        })
    }

    fn forget(&self, nonce: &str) {
        let mut registry = self.registry();
        registry.prompts.remove(nonce);
        if registry.prompts.is_empty() {
            self.idle.notify_one();
        }
    }

    fn fail_prompts(&self, message: &str) {
        for (_, answer) in self.registry().prompts.drain() {
            let _ = answer.send(Decision::Failed(message.to_owned()));
        }
        self.idle.notify_one();
    }

    /// Starts the poller unless it runs. Telegram allows one per bot.
    fn start_polling(self: &Arc<Self>) {
        if !std::mem::replace(&mut self.registry().polling, true) {
            tokio::spawn(Arc::clone(self).poll());
        }
    }

    /// Receives taps for as long as a prompt is open.
    async fn poll(self: Arc<Self>) {
        // Not kept between runs: Telegram may restart its update IDs after a
        // quiet week, and a stale offset would hide every tap. A tap that is
        // delivered twice does nothing the second time.
        let mut offset = None;
        let mut failing_since = None;
        loop {
            {
                let mut registry = self.registry();
                if registry.prompts.is_empty() {
                    registry.polling = false;
                    return;
                }
            }
            let mut body = json!({"timeout": POLL_SECONDS, "allowed_updates": ["callback_query"]});
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
            }
            let started = Instant::now();
            let timeout = Duration::from_secs(POLL_SECONDS) + REQUEST_TIMEOUT;
            let result = tokio::select! {
                result = self.request("getUpdates", body, timeout) => result,
                () = self.idle.notified() => continue,
            };
            let pause = match result {
                Ok(updates) => {
                    failing_since = None;
                    let updates = updates.as_array().map_or(&[][..], Vec::as_slice);
                    for update in updates {
                        if let Some(id) = update["update_id"].as_i64() {
                            offset = offset.max(Some(id.saturating_add(1)));
                        }
                        self.receive(&update["callback_query"]);
                    }
                    // Never spin on a server that does not hold the poll open.
                    if !updates.is_empty() || started.elapsed() > Duration::from_secs(1) {
                        continue;
                    }
                    1
                }
                Err(error) => {
                    let since = *failing_since.get_or_insert(started);
                    let Some(pause) = error.retry_after.filter(|_| since.elapsed() < MAX_OUTAGE)
                    else {
                        self.fail_prompts(&error.message);
                        continue;
                    };
                    pause.clamp(1, MAX_OUTAGE.as_secs())
                }
            };
            tokio::select! {
                () = sleep(Duration::from_secs(pause)) => {}
                () = self.idle.notified() => {}
            }
        }
    }

    /// Handles a tap on a button.
    fn receive(self: &Arc<Self>, query: &Value) {
        let Some(id) = query["id"].as_str() else {
            return;
        };
        let from = query["from"]["id"].as_u64();
        if from != Some(self.user_id) {
            let from = from.map_or_else(|| "-".to_owned(), |id| id.to_string());
            self.log(format!(
                "approver=telegram user_id={from} outcome=ignored reason=\"not the configured user\""
            ));
            return;
        }
        let text = match query["data"].as_str().and_then(|data| self.settle(data)) {
            Some(Decision::Approved) => "Approved",
            Some(_) => "Denied",
            None => "This request is over.",
        };
        let body = json!({"callback_query_id": id, "text": text});
        let bot = Arc::clone(self);
        // Only stops the button's spinner, so a failure changes nothing.
        tokio::spawn(async move {
            let _ = bot
                .request("answerCallbackQuery", body, REQUEST_TIMEOUT)
                .await;
        });
    }

    /// Passes a tap on to its prompt. None if that prompt is over.
    fn settle(&self, data: &str) -> Option<Decision> {
        let (verb, nonce) = data.split_once(':')?;
        let decision = match verb {
            "accept" => Decision::Approved,
            "deny" => Decision::Denied,
            _ => return None,
        };
        let answer = self.registry().prompts.remove(nonce)?;
        answer.send(decision.clone()).ok()?;
        Some(decision)
    }
}

/// A failed Bot API request. The message does not contain the token.
struct ApiError {
    message: String,
    /// Seconds to wait before another try, or None if trying again is useless.
    retry_after: Option<u64>,
}

/// The process's open prompts.
#[derive(Default)]
pub(crate) struct Approvals {
    bot: Mutex<Option<Arc<Bot>>>,
}

impl Approvals {
    /// Sends `text`, of at most `MAX_TEXT`, to the owner.
    pub(crate) async fn ask(&self, bot: Bot, text: String) -> Result<Prompt, String> {
        let bot = self.current(bot);
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| "could not generate a random value")?;
        let nonce = URL_SAFE_NO_PAD.encode(random);
        let body = json!({
            // A private chat has the ID of its user.
            "chat_id": bot.user_id,
            "text": text,
            "link_preview_options": {"is_disabled": true},
            "reply_markup": {"inline_keyboard": [[
                {"text": "Accept", "callback_data": format!("accept:{nonce}")},
                {"text": "Deny", "callback_data": format!("deny:{nonce}")},
            ]]},
        });
        let (sender, answer) = oneshot::channel();
        // Before sending: a poller that already runs may see the tap first.
        bot.registry().prompts.insert(nonce.clone(), sender);
        let mut prompt = Prompt {
            bot,
            nonce,
            text,
            message_id: Value::Null,
            answer,
        };
        let message = prompt
            .bot
            .request("sendMessage", body, REQUEST_TIMEOUT)
            .await
            .map_err(|error| error.message)?;
        // Not `take`: mutable indexing panics unless this is an object.
        prompt.message_id = message["message_id"].clone();
        prompt.bot.start_polling();
        Ok(prompt)
    }

    /// Keeps using the same bot, so that it has one poller, until the settings
    /// change. That ends the prompts sent with the old settings.
    fn current(&self, bot: Bot) -> Arc<Bot> {
        let mut current = self.bot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = &*current {
            if current.url == bot.url && current.user_id == bot.user_id {
                return Arc::clone(current);
            }
            current.fail_prompts("the approval settings changed");
        }
        Arc::clone(current.insert(Arc::new(bot)))
    }
}

/// A message with buttons that work until this is closed or dropped.
pub(crate) struct Prompt {
    bot: Arc<Bot>,
    nonce: String,
    text: String,
    message_id: Value,
    answer: oneshot::Receiver<Decision>,
}

impl Prompt {
    pub(crate) async fn answer(&mut self, timeout: Duration) -> Decision {
        tokio::select! {
            biased;
            answer = &mut self.answer => {
                answer.unwrap_or_else(|_| Decision::Failed("the prompt was dropped".into()))
            }
            () = sleep(timeout) => Decision::TimedOut,
        }
    }

    /// Replaces the buttons with a line about the outcome.
    pub(crate) async fn close(self, outcome: &str) {
        self.bot.forget(&self.nonce);
        let body = json!({
            "chat_id": self.bot.user_id,
            "message_id": self.message_id,
            "text": format!("{}\n\n{outcome}", self.text),
            "link_preview_options": {"is_disabled": true},
        });
        let edited = self.bot.request("editMessageText", body, REQUEST_TIMEOUT);
        if let Err(error) = edited.await {
            self.bot.log(format!(
                "approver=telegram outcome=stale_message reason={:?}",
                error.message
            ));
        }
    }
}

impl Drop for Prompt {
    fn drop(&mut self) {
        self.bot.forget(&self.nonce);
    }
}

#[cfg(test)]
#[path = "../tests/support/telegram.rs"]
mod fake;

#[cfg(test)]
mod tests {
    use super::{
        fake::{BOT_TOKEN, FakeTelegram, OWNER},
        *,
    };

    const LONG: Duration = Duration::from_secs(20);

    fn bot(url: &str, user_id: u64) -> Bot {
        let Ok(bot) = Bot::new(&url.parse().unwrap(), BOT_TOKEN, user_id, |_| {}) else {
            panic!("invalid bot");
        };
        bot
    }

    async fn ask(approvals: &Approvals, telegram: &FakeTelegram, text: &str) -> Prompt {
        approvals
            .ask(bot(&telegram.url, OWNER), text.into())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_prompt_without_an_answer_times_out_and_its_buttons_stop_working() {
        let telegram = FakeTelegram::start().await;
        let approvals = Approvals::default();
        let mut old = ask(&approvals, &telegram, "old").await;
        let sent = telegram.prompt(0).await;
        assert_eq!(
            old.answer(Duration::from_millis(50)).await,
            Decision::TimedOut
        );
        old.close("Too late.").await;
        let edit = telegram.request("editMessageText", 0).await;
        assert_eq!(edit["text"], "old\n\nToo late.");
        assert_eq!(edit["message_id"], sent.message_id);
        assert!(edit.get("reply_markup").is_none());

        // The next prompt's poller receives the late tap.
        let late = telegram.tap(OWNER, &sent.accept);
        let mut new = ask(&approvals, &telegram, "new").await;
        assert_eq!(telegram.answer(&late).await, "This request is over.");
        assert_eq!(
            new.answer(Duration::from_millis(50)).await,
            Decision::TimedOut
        );
        telegram.tap(OWNER, &telegram.prompt(1).await.deny);
        assert_eq!(new.answer(LONG).await, Decision::Denied);
    }

    #[tokio::test]
    async fn prompts_share_one_poller_that_stops_with_the_last_one() {
        let telegram = FakeTelegram::start().await;
        let approvals = Approvals::default();
        let mut first = ask(&approvals, &telegram, "first").await;
        let mut second = ask(&approvals, &telegram, "second").await;
        telegram.tap(OWNER, &telegram.prompt(1).await.accept);
        assert_eq!(second.answer(LONG).await, Decision::Approved);
        telegram.tap(OWNER, &telegram.prompt(0).await.deny);
        assert_eq!(first.answer(LONG).await, Decision::Denied);
        assert_eq!(telegram.most_polls_at_once(), 1);
        drop((first, second));
        telegram.polls_stopped().await;

        let third = ask(&approvals, &telegram, "third").await;
        telegram.poll_started().await;
        drop(third);
        telegram.polls_stopped().await;
        for poll in telegram.requests("getUpdates") {
            assert_eq!(poll["allowed_updates"], json!(["callback_query"]));
        }
    }

    #[tokio::test]
    async fn failures_never_approve_and_never_show_the_token() {
        let telegram = FakeTelegram::start().await;
        let approvals = Approvals::default();
        // The fake's error quotes the token.
        telegram.fail("getUpdates", 401);
        let mut prompt = ask(&approvals, &telegram, "x").await;
        let Decision::Failed(refused) = prompt.answer(LONG).await else {
            panic!("a failed poll decided something");
        };
        assert_eq!(refused, "Telegram refused: no [redacted]");
        prompt.close("x").await;

        telegram.fail("sendMessage", 403);
        let refused = approvals.ask(bot(&telegram.url, OWNER), "x".into()).await;
        let unreachable = approvals
            .ask(bot("http://127.0.0.1:1", OWNER), "x".into())
            .await;
        for (result, expected) in [
            (refused, "Telegram refused: no [redacted]"),
            (unreachable, "could not reach Telegram: "),
        ] {
            let error = result.err().unwrap();
            assert!(error.starts_with(expected), "{error}");
            let secret = BOT_TOKEN.split_once(':').unwrap().1;
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[tokio::test]
    async fn an_answer_of_an_unexpected_shape_does_not_panic() {
        let app = axum::Router::new().fallback(|| async { r#"{"ok":true,"result":true}"# });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let prompt = Approvals::default().ask(bot(&url, OWNER), "x".into()).await;
        assert_eq!(prompt.ok().unwrap().message_id, Value::Null);
    }

    #[tokio::test]
    async fn a_short_outage_does_not_end_a_prompt() {
        let telegram = FakeTelegram::start().await;
        let approvals = Approvals::default();
        telegram.fail("getUpdates", 502);
        let mut prompt = ask(&approvals, &telegram, "x").await;
        telegram.request("getUpdates", 0).await;
        telegram.recover("getUpdates");
        telegram.tap(OWNER, &telegram.prompt(0).await.accept);
        assert_eq!(prompt.answer(LONG).await, Decision::Approved);
    }

    #[tokio::test]
    async fn new_settings_end_the_prompts_of_the_old_ones() {
        let telegram = FakeTelegram::start().await;
        let approvals = Approvals::default();
        let mut old = ask(&approvals, &telegram, "old").await;
        let mut new = approvals
            .ask(bot(&telegram.url, OWNER + 1), "new".into())
            .await
            .unwrap();
        assert_eq!(
            old.answer(LONG).await,
            Decision::Failed("the approval settings changed".into())
        );
        // The old owner cannot answer the new prompt.
        telegram.tap(OWNER, &telegram.prompt(1).await.accept);
        telegram.tap(OWNER + 1, &telegram.prompt(1).await.deny);
        assert_eq!(new.answer(LONG).await, Decision::Denied);
    }

    #[test]
    fn a_malformed_token_is_refused_without_quoting_it() {
        let url = API_URL.parse().unwrap();
        for token in [
            "",
            "hunter2",
            "1:",
            ":hunter2",
            "1:hunter2/../x",
            "1:h?x",
            "a:b",
        ] {
            let (failure, error) = Bot::new(&url, token, 1, |_| {}).err().expect(token);
            assert_eq!(failure as u8, Failure::Config as u8);
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }
}
