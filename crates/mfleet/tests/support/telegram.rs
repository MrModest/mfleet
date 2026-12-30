//! A fake Telegram Bot API on loopback. The unit tests of `src/approval.rs`
//! use it too, and neither they nor the integration tests need all of it.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, time::timeout};

pub const BOT_TOKEN: &str = "100000001:fake-bot-secret_for-tests";
/// The Telegram user who may answer.
pub const OWNER: u64 = 5_000_000_001;

const LIMIT: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Inner {
    /// Every request in order, as method and body.
    requests: Vec<(String, Value)>,
    updates: Vec<Value>,
    /// The status that a method fails with.
    failures: HashMap<String, u16>,
    polls: usize,
    most_polls: usize,
}

type Shared = Arc<(Mutex<Inner>, Notify)>;

pub struct FakeTelegram {
    pub url: String,
    shared: Shared,
}

/// A message with buttons, by what each one sends.
pub struct Sent {
    pub text: String,
    pub message_id: Value,
    pub accept: String,
    pub deny: String,
}

/// Counts a poll until it is answered or its client goes away.
struct Poll(Shared);

impl Drop for Poll {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().polls -= 1;
        self.0.1.notify_waiters();
    }
}

impl FakeTelegram {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let app = Router::new()
            .route("/{bot}/{method}", post(answer))
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, shared }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.shared.0.lock().unwrap()
    }

    /// Waits until `check` returns something.
    async fn until<T>(&self, what: &str, check: impl Fn(&Inner) -> Option<T>) -> T {
        timeout(LIMIT, async {
            loop {
                let changed = self.shared.1.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(value) = check(&self.inner()) {
                    return value;
                }
                changed.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"))
    }

    pub fn requests(&self, method: &str) -> Vec<Value> {
        let inner = self.inner();
        let matching = inner.requests.iter().filter(|(name, _)| name == method);
        matching.map(|(_, body)| body.clone()).collect()
    }

    /// Waits for the request to `method` with this index.
    pub async fn request(&self, method: &str, index: usize) -> Value {
        self.until(&format!("{method} number {index}"), |inner| {
            let mut matching = inner.requests.iter().filter(|(name, _)| name == method);
            matching.nth(index).map(|(_, body)| body.clone())
        })
        .await
    }

    /// Waits for the prompt with this index.
    pub async fn prompt(&self, index: usize) -> Sent {
        let body = self.request("sendMessage", index).await;
        let buttons = &body["reply_markup"]["inline_keyboard"][0];
        assert_eq!(buttons[0]["text"], "Accept");
        assert_eq!(buttons[1]["text"], "Deny");
        let data = |index: usize| buttons[index]["callback_data"].as_str().unwrap().to_owned();
        assert!(data(0).len() <= 64);
        assert!(body.get("parse_mode").is_none());
        Sent {
            text: body["text"].as_str().unwrap().to_owned(),
            message_id: json!(index + 1),
            accept: data(0),
            deny: data(1),
        }
    }

    /// Taps a button and returns the ID that an answer would name.
    pub fn tap(&self, user: u64, data: &str) -> String {
        let mut inner = self.inner();
        let id = inner.updates.len() + 1;
        inner.updates.push(json!({
            "update_id": id,
            "callback_query": {"id": id.to_string(), "from": {"id": user}, "data": data},
        }));
        drop(inner);
        self.shared.1.notify_waiters();
        id.to_string()
    }

    /// Waits for what the bot shows after a tap.
    pub async fn answer(&self, tap: &str) -> String {
        self.until(&format!("an answer to tap {tap}"), |inner| {
            let mut answers = inner.requests.iter();
            answers
                .find(|(name, body)| {
                    name == "answerCallbackQuery" && body["callback_query_id"] == tap
                })
                .map(|(_, body)| body["text"].as_str().unwrap().to_owned())
        })
        .await
    }

    /// Makes a method fail with an error that quotes the token.
    pub fn fail(&self, method: &str, status: u16) {
        self.inner().failures.insert(method.into(), status);
    }

    pub fn recover(&self, method: &str) {
        self.inner().failures.remove(method);
    }

    pub fn most_polls_at_once(&self) -> usize {
        self.inner().most_polls
    }

    pub async fn poll_started(&self) {
        self.until("a poll", |inner| (inner.polls > 0).then_some(()))
            .await;
    }

    pub async fn polls_stopped(&self) {
        self.until("the end of polling", |inner| {
            (inner.polls == 0).then_some(())
        })
        .await;
    }
}

async fn answer(
    State(shared): State<Shared>,
    Path((bot, method)): Path<(String, String)>,
    body: Bytes,
) -> (StatusCode, String) {
    assert_eq!(bot, format!("bot{BOT_TOKEN}"));
    let body: Value = serde_json::from_slice(&body).unwrap();
    let (failure, count) = {
        let mut inner = shared.0.lock().unwrap();
        inner.requests.push((method.clone(), body.clone()));
        let count = inner.requests.iter().filter(|(name, _)| *name == method);
        (inner.failures.get(&method).copied(), count.count())
    };
    shared.1.notify_waiters();
    if let Some(status) = failure {
        let error =
            json!({"ok": false, "error_code": status, "description": format!("no {BOT_TOKEN}")});
        return (StatusCode::from_u16(status).unwrap(), error.to_string());
    }
    let result = match method.as_str() {
        "sendMessage" => {
            let text = body["text"].as_str().unwrap();
            assert!(text.encode_utf16().count() <= 4096);
            json!({"message_id": count})
        }
        "getUpdates" => updates(&shared, &body).await,
        _ => json!(true),
    };
    (
        StatusCode::OK,
        json!({"ok": true, "result": result}).to_string(),
    )
}

async fn updates(shared: &Shared, body: &Value) -> Value {
    {
        let mut inner = shared.0.lock().unwrap();
        inner.polls += 1;
        inner.most_polls = inner.most_polls.max(inner.polls);
    }
    let _poll = Poll(Arc::clone(shared));
    shared.1.notify_waiters();
    let offset = body["offset"].as_u64().unwrap_or(0);
    let wait = Duration::from_secs(body["timeout"].as_u64().unwrap());
    timeout(wait, async {
        loop {
            let changed = shared.1.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let new: Vec<Value> = {
                let inner = shared.0.lock().unwrap();
                let new = inner.updates.iter();
                new.filter(|update| update["update_id"].as_u64() >= Some(offset))
                    .cloned()
                    .collect()
            };
            if !new.is_empty() {
                return json!(new);
            }
            changed.await;
        }
    })
    .await
    .unwrap_or_else(|_| json!([]))
}
