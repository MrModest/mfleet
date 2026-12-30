//! `connector access` for gateway connectors: the real binary as gateway and
//! client, and a fake Telegram Bot API that the owner answers through.

#[allow(dead_code)] // Other test files use the rest.
mod support;
#[path = "support/telegram.rs"]
mod telegram;

use std::{
    fs,
    path::Path,
    process::Output,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, extract::Path as UrlPath, http::StatusCode, routing::post};
use serde_json::{Value, json};
use support::{
    ClientHost, Gateway, all_text, client_entry, mfleet, stderr, stdout, write_clients,
    write_secrets,
};
use telegram::{BOT_TOKEN, FakeTelegram, OWNER};
use tempfile::TempDir;
use tokio::{net::TcpListener, process::Child, time::timeout};

const TOKEN: &str = "mfg_test-client-token";
const OTHER_TOKEN: &str = "mfg_other-client-token";
const PROTECTED: &str = "type: builtin\nbuiltin: example\nrequire_access_token: true\n";
const WAITING: &str =
    "Waiting for the gateway's owner to approve this request, for up to 5 minutes.\n";

struct Setup {
    host: TempDir,
    gateway: Gateway,
    client: ClientHost,
    telegram: FakeTelegram,
}

fn approval(api_url: &str) -> String {
    format!(
        "approval:\n  telegram:\n    bot_token: ${{secret:telegram.bot_token}}\n    user_id: {OWNER}\n    api_url: {api_url}\n"
    )
}

/// None without sops or age-keygen.
async fn setup() -> Option<Setup> {
    let telegram = FakeTelegram::start().await;
    let host = tempfile::tempdir().unwrap();
    let dir = host.path();
    fs::create_dir(dir.join("connectors")).unwrap();
    for (name, yaml) in [
        ("mail", PROTECTED),
        ("other", PROTECTED),
        ("open", "type: builtin\nbuiltin: example\n"),
    ] {
        fs::write(dir.join(format!("connectors/{name}.yml")), yaml).unwrap();
    }
    let secrets = format!("telegram:\n  bot_token: {BOT_TOKEN}\n");
    if !write_secrets(dir, &secrets) {
        return None;
    }
    fs::write(dir.join("config.yml"), approval(&telegram.url)).unwrap();
    write_clients(
        dir,
        &[
            client_entry("laptop", TOKEN),
            client_entry("sandbox", OTHER_TOKEN),
        ],
    );
    let mut command = mfleet(dir, &dir.join("state"), &dir.join("cache"));
    command.current_dir(dir);
    let gateway = Gateway::start(command, &[]).await;
    let client = ClientHost::new(&gateway.address, TOKEN)?;
    client.gateway_connector("inbox", "mail");
    client.gateway_connector("other", "other");
    client.gateway_connector("open", "open");
    Some(Setup {
        host,
        gateway,
        client,
        telegram,
    })
}

impl Setup {
    fn access(&self, args: &[&str]) -> Child {
        let args = [&["access"], args].concat();
        self.client.command(&args).spawn().unwrap()
    }

    fn grants(&self) -> Option<String> {
        fs::read_to_string(self.host.path().join("state/access-tokens.yml")).ok()
    }

    /// Posts to an access route the way a client does.
    async fn post(&self, token: &str, route: &str, body: Option<&Value>) -> (StatusCode, Value) {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut request = client
            .post(format!("{}/v1/connectors/{route}", self.gateway.address))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    /// Starts a request without waiting for its outcome, and returns its ID.
    async fn start(&self, token: &str, connector: &str) -> String {
        let body = json!({"expires_in": "1h"});
        let (status, answer) = self
            .post(token, &format!("{connector}/access"), Some(&body))
            .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer["id"].as_str().unwrap().to_owned()
    }

    /// Checks that the bot token is nowhere but in the encrypted file.
    async fn assert_no_bot_token(&self, outputs: &[&Output]) {
        let secret = BOT_TOKEN.split_once(':').unwrap().1;
        for output in outputs {
            assert!(!all_text(output).contains(secret), "{output:?}");
        }
        let log = self.gateway.logged("operation=access").await;
        assert!(!log.contains(secret), "{log}");
        assert!(!log.contains("mfa_") && !log.contains("mfg_"), "{log}");
    }
}

async fn finish(child: Child, code: i32) -> Output {
    let output = timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("mfleet did not finish")
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    output
}

fn granted_token(output: &Output) -> String {
    let text = stdout(output);
    let token = text.lines().next().unwrap();
    token.strip_prefix("Access token: ").unwrap().to_owned()
}

#[tokio::test]
async fn an_approved_request_prints_a_token_that_works() {
    let Some(setup) = setup().await else { return };
    let running = setup.access(&["inbox", "--expires-in", "2h"]);
    let prompt = setup.telegram.prompt(0).await;
    assert_eq!(
        prompt.text,
        "mfleet access request\n\nClient: \"laptop\"\nConnector: \"mail\"\nValid for: 2 hours\nTools: 2\n  \"echo\"\n  \"now\""
    );
    assert!(setup.grants().is_none());
    let sent = setup.telegram.request("sendMessage", 0).await;
    assert_eq!(sent["chat_id"], OWNER);
    let before = chrono::Utc::now();
    let tap = setup.telegram.tap(OWNER, &prompt.accept);
    let output = finish(running, 0).await;
    assert_eq!(stderr(&output), WAITING);

    // The format that a local connector prints.
    let token = granted_token(&output);
    assert!(token.starts_with("mfa_"));
    let text = stdout(&output);
    let lines: Vec<_> = text.lines().collect();
    let expires = lines[1].strip_prefix("Expires at: ").unwrap();
    assert!(expires.ends_with("+00:00"), "{expires}");
    let expires: chrono::DateTime<chrono::Utc> = expires.parse().unwrap();
    let lifetime = (expires - before).num_seconds();
    assert!((7199..=7260).contains(&lifetime), "{lifetime}");
    assert_eq!(lines[2..], ["Allowed tools:", "  \"echo\"", "  \"now\""]);

    let grants = setup.grants().unwrap();
    assert!(!grants.contains(&token) && grants.contains("connector: mail"));
    let call = ["echo", r#"{"text":"hi"}"#, "--access-token", &token];
    let output = setup
        .client
        .run(&[&["call", "inbox"][..], &call].concat(), 0)
        .await;
    assert_eq!(stdout(&output), "hi\n");
    setup
        .client
        .run(&[&["call", "other"][..], &call].concat(), 5)
        .await;

    let edit = setup.telegram.request("editMessageText", 0).await;
    assert_eq!(edit["text"], format!("{}\n\nApproved.", prompt.text));
    assert_eq!(edit["message_id"], prompt.message_id);
    assert_eq!(setup.telegram.answer(&tap).await, "Approved");
    setup.telegram.polls_stopped().await;
    setup
        .gateway
        .logged("client=\"laptop\" operation=approval connector=\"mail\" outcome=approved")
        .await;
    setup.assert_no_bot_token(&[&output]).await;
}

#[tokio::test]
async fn a_denied_request_creates_nothing_and_other_users_do_not_count() {
    let Some(setup) = setup().await else { return };
    let mut running = setup.access(&["inbox"]);
    let prompt = setup.telegram.prompt(0).await;
    assert!(prompt.text.contains("\nValid for: 1 day\n"));
    setup.telegram.tap(OWNER + 1, &prompt.accept);
    setup
        .gateway
        .logged("approver=telegram user_id=5000000002 outcome=ignored")
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running.try_wait().unwrap().is_none());
    assert!(setup.telegram.requests("answerCallbackQuery").is_empty());

    setup.telegram.tap(OWNER, &prompt.deny);
    let output = finish(running, 5).await;
    assert_eq!(
        stderr(&output),
        format!("{WAITING}error: the gateway's owner denied this access request\n")
    );
    assert_eq!(stdout(&output), "");
    assert!(setup.grants().is_none());
    let edit = setup.telegram.request("editMessageText", 0).await;
    assert_eq!(edit["text"], format!("{}\n\nDenied.", prompt.text));

    // The old buttons do nothing for the next request.
    let mut running = setup.access(&["inbox"]);
    let next = setup.telegram.prompt(1).await;
    let stale = setup.telegram.tap(OWNER, &prompt.accept);
    assert_eq!(setup.telegram.answer(&stale).await, "This request is over.");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(running.try_wait().unwrap().is_none());
    setup.telegram.tap(OWNER, &next.accept);
    let output = finish(running, 0).await;
    setup.assert_no_bot_token(&[&output]).await;
}

#[tokio::test]
async fn filters_apply_on_the_gateway_and_only_shown_tools_are_minted() {
    let Some(setup) = setup().await else { return };
    let running = setup.access(&["inbox", "--read-only", "--expires-in", "30m"]);
    let prompt = setup.telegram.prompt(0).await;
    assert!(
        prompt
            .text
            .ends_with("\nValid for: 30 minutes\nTools: 1\n  \"now\""),
        "{}",
        prompt.text
    );
    setup.telegram.tap(OWNER, &prompt.accept);
    let output = finish(running, 0).await;
    assert_eq!(
        stderr(&output),
        format!(
            "warning: --read-only skipped \"echo\" because readOnlyHint is missing or false\n{WAITING}"
        )
    );
    assert!(stdout(&output).ends_with("Allowed tools:\n  \"now\"\n"));
    let token = granted_token(&output);
    let call = |tool| ["call", "inbox", tool, "{}", "--access-token", &token];
    setup.client.run(&call("now"), 0).await;
    let output = setup.client.run(&call("echo"), 5).await;
    assert!(
        stderr(&output).contains("Run `mfleet connector access inbox` to request one."),
        "{output:?}"
    );

    // None of these reaches the owner.
    for (args, code, expected) in [
        (&["inbox", "--expires-in", "1s"][..], 2, "--expires-in must"),
        (
            &["inbox", "--tool-matches", "["],
            2,
            "invalid --tool-matches",
        ),
        (
            &["inbox", "--tool-not-matches", "["],
            2,
            "invalid --tool-not-matches",
        ),
        (
            &["inbox", "--tool-matches", "^nope$"],
            1,
            "on the gateway: no tools match",
        ),
        (
            &["inbox", "--read-only", "--tool-not-matches", "now"],
            1,
            "no tools match the access token filters\nwarning: --read-only skipped \"echo\"",
        ),
        (&["open"], 3, "does not have require_access_token enabled"),
    ] {
        let output = setup.client.run(&[&["access"], args].concat(), code).await;
        assert!(stderr(&output).contains(expected), "{output:?}");
    }
    // The gateway checks again, whatever the client sends.
    for (body, kind) in [
        (json!({"expires_in": "1s"}), "usage"),
        (json!({"expires_in": "1h", "tool_matches": "["}), "usage"),
        (json!({"expires_in": "1h", "tools": ["x"]}), "usage"),
        (
            json!({"expires_in": "1h", "tool_matches": "x".repeat(70_000)}),
            "usage",
        ),
    ] {
        let (status, answer) = setup.post(TOKEN, "mail/access", Some(&body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(answer["kind"], kind, "{answer}");
    }
    assert_eq!(setup.telegram.requests("sendMessage").len(), 1);
}

#[tokio::test]
async fn no_approver_or_an_unreachable_one_refuses_access() {
    let Some(setup) = setup().await else { return };
    let config = setup.host.path().join("config.yml");
    let literal = approval(&setup.telegram.url)
        .replace("${secret:telegram.bot_token}", "'100000001:hunter2'");
    let insecure = approval("http://telegram.example.com");
    let closed = approval("http://127.0.0.1:1");
    for (yaml, code, expected) in [
        (
            "",
            3,
            "on the gateway: nobody is configured to approve access requests. Add an `approval` section to ",
        ),
        (&literal, 3, "approval.telegram.bot_token in "),
        (&insecure, 3, "invalid approval.telegram.api_url in "),
        (
            &closed,
            4,
            "on the gateway: could not ask the gateway's owner for approval: could not reach Telegram: ",
        ),
    ] {
        fs::write(&config, yaml).unwrap();
        let output = setup.client.run(&["access", "inbox"], code).await;
        assert!(stderr(&output).contains(expected), "{output:?}");
        assert!(!stderr(&output).contains("hunter2"), "{output:?}");
        assert_eq!(stdout(&output), "");
        setup.assert_no_bot_token(&[&output]).await;
    }

    fs::write(&config, approval(&setup.telegram.url)).unwrap();
    setup.telegram.fail("sendMessage", 403);
    let output = setup.client.run(&["access", "inbox"], 4).await;
    assert!(
        stderr(&output).ends_with("approval: Telegram refused: no [redacted]\n"),
        "{output:?}"
    );
    setup.telegram.recover("sendMessage");
    setup.telegram.fail("getUpdates", 401);
    let polled = setup.client.run(&["access", "inbox"], 4).await;
    setup.assert_no_bot_token(&[&output, &polled]).await;
    assert!(setup.grants().is_none());
}

#[tokio::test]
async fn a_request_belongs_to_its_client_and_its_token_is_handed_out_once() {
    let Some(setup) = setup().await else { return };
    let id = setup.start(TOKEN, "mail").await;
    let prompt = setup.telegram.prompt(0).await;
    let own = format!("mail/access/{id}");

    // One request per client and connector; other pairs are free.
    let body = json!({"expires_in": "1h"});
    let (_, busy) = setup.post(TOKEN, "mail/access", Some(&body)).await;
    assert_eq!(busy["kind"], "operation");
    assert!(
        busy["message"]
            .as_str()
            .unwrap()
            .contains("already waiting for approval")
    );
    setup.start(OTHER_TOKEN, "mail").await;
    setup.start(TOKEN, "other").await;

    setup.telegram.tap(OWNER, &prompt.accept);
    setup.telegram.request("editMessageText", 0).await;
    let unknown = setup
        .post(TOKEN, &format!("mail/access/{}", "A".repeat(43)), None)
        .await;
    assert_eq!(unknown.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(setup.post(OTHER_TOKEN, &own, None).await, unknown);
    let elsewhere = format!("other/access/{id}");
    assert_eq!(setup.post(TOKEN, &elsewhere, None).await, unknown);
    // Approved, but nothing is minted before its client collects it.
    assert!(setup.grants().is_none());

    let answers = tokio::join!(setup.post(TOKEN, &own, None), setup.post(TOKEN, &own, None));
    let (granted, refused) = if answers.0.0 == StatusCode::OK {
        answers
    } else {
        (answers.1, answers.0)
    };
    assert_eq!(granted.1["state"], "granted");
    assert_eq!(granted.1["tools"], json!(["echo", "now"]));
    assert_eq!(refused, unknown);
    assert_eq!(setup.post(TOKEN, &own, None).await, unknown);
    assert_eq!(setup.grants().unwrap().matches("connector:").count(), 1);
}

#[tokio::test]
async fn the_owner_is_asked_about_a_limited_number_of_requests() {
    let Some(setup) = setup().await else { return };
    let connectors = setup.host.path().join("connectors");
    for index in 0..9 {
        fs::write(connectors.join(format!("c{index}.yml")), PROTECTED).unwrap();
    }
    for index in 0..8 {
        setup.start(TOKEN, &format!("c{index}")).await;
    }
    let body = json!({"expires_in": "1h"});
    let (status, answer) = setup.post(OTHER_TOKEN, "c8/access", Some(&body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        answer["message"]
            .as_str()
            .unwrap()
            .starts_with("too many access requests")
    );
    setup
        .telegram
        .tap(OWNER, &setup.telegram.prompt(0).await.deny);
    setup.telegram.request("editMessageText", 0).await;
    // The place is free once the message says that its request is over.
    for _ in 0..100 {
        let (status, _) = setup.post(OTHER_TOKEN, "c8/access", Some(&body)).await;
        if status == StatusCode::OK {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the place was not freed");
}

#[tokio::test]
async fn a_client_that_goes_away_withdraws_its_prompt() {
    let Some(setup) = setup().await else { return };
    let mut running = setup.access(&["inbox"]);
    let prompt = setup.telegram.prompt(0).await;
    running.kill().await.unwrap();
    // The client counts as gone after 30 seconds.
    let logged = async {
        loop {
            if !setup.telegram.requests("editMessageText").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(Duration::from_secs(50), logged).await.unwrap();
    let edit = setup.telegram.request("editMessageText", 0).await;
    assert_eq!(
        edit["text"],
        format!(
            "{}\n\nWithdrawn, because the client stopped waiting.",
            prompt.text
        )
    );
    setup.gateway.logged("outcome=withdrawn").await;
    setup.telegram.polls_stopped().await;

    let running = setup.access(&["inbox"]);
    let next = setup.telegram.prompt(1).await;
    setup.telegram.tap(OWNER, &prompt.accept);
    setup.telegram.tap(OWNER, &next.deny);
    finish(running, 5).await;
    assert!(setup.grants().is_none());
}

#[tokio::test]
async fn stopping_the_gateway_ends_open_requests() {
    let Some(mut setup) = setup().await else {
        return;
    };
    let running = setup.access(&["inbox"]);
    let prompt = setup.telegram.prompt(0).await;
    setup.telegram.poll_started().await;
    // Let the client start to wait, so that it gets the reason.
    tokio::time::sleep(Duration::from_millis(500)).await;
    setup.gateway.signal("-TERM").await;
    let stopped = timeout(Duration::from_secs(5), setup.gateway.wait()).await;
    assert_eq!(stopped.expect("it stopped too slowly").code(), Some(0));
    let edits = setup.telegram.requests("editMessageText");
    assert_eq!(edits.len(), 1);
    assert_eq!(
        edits[0]["text"],
        format!(
            "{}\n\nWithdrawn, because the gateway was stopped.",
            prompt.text
        )
    );
    let output = finish(running, 4).await;
    assert!(
        stderr(&output)
            .ends_with("error: on the gateway: the gateway shut down before its owner answered\n"),
        "{output:?}"
    );
    assert!(setup.grants().is_none());
}

/// Runs `access` against a fake gateway that gives `answers` to its waits in
/// turn, and then repeats the last one. Returns the number of waits too.
async fn access_with_answers(
    answers: &'static [(u16, &'static str)],
    code: i32,
) -> Option<(Output, usize)> {
    let waits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&waits);
    let app = Router::new()
        .route(
            "/v1/connectors/mail/access",
            post(|| async { r#"{"id":"a b","timeout_seconds":300,"warnings":""}"# }),
        )
        .route(
            "/v1/connectors/mail/access/{id}",
            post(move |UrlPath(id): UrlPath<String>| async move {
                assert_eq!(id, "a b");
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let (status, body) = answers[index.min(answers.len() - 1)];
                (StatusCode::from_u16(status).unwrap(), body)
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = ClientHost::new(&address, TOKEN)?;
    client.gateway_connector("inbox", "mail");
    let output = client.run(&["access", "inbox"], code).await;
    Some((output, waits.load(Ordering::SeqCst)))
}

#[tokio::test]
async fn a_client_survives_lost_answers_but_not_a_restarted_gateway() {
    const PENDING: (u16, &str) = (200, r#"{"state":"pending"}"#);
    const LOST: (u16, &str) = (502, "bad gateway");
    let granted = r#"{"state":"granted","access_token":"mfa_x","expires_at":"2999-01-01T00:00:00Z","tools":["read"]}"#;
    let Some((output, _)) = access_with_answers(
        Box::leak(Box::new([PENDING, LOST, PENDING, (200, granted)])),
        0,
    )
    .await
    else {
        return;
    };
    assert_eq!(
        stdout(&output),
        "Access token: mfa_x\nExpires at: 2999-01-01T00:00:00+00:00\nAllowed tools:\n  \"read\"\n"
    );

    let unknown = r#"{"kind":"operation","message":"unknown access request."}"#;
    let answers = Box::leak(Box::new([LOST, (422, unknown)]));
    let (output, waits) = access_with_answers(answers, 1).await.unwrap();
    assert!(stderr(&output).ends_with("error: on the gateway: unknown access request.\n"));
    assert_eq!(waits, 2);

    let (output, waits) = access_with_answers(&[LOST], 4).await.unwrap();
    assert!(
        stderr(&output).ends_with("answered HTTP 502\n"),
        "{output:?}"
    );
    assert_eq!(waits, 6);
}

/// Only the gateway's owner replaces the terminal, so the gateway host itself
/// and every local connector still need one.
#[tokio::test]
async fn local_connectors_still_need_a_terminal() {
    let Some(setup) = setup().await else { return };
    let dir: &Path = setup.host.path();
    let output = mfleet(dir, &dir.join("state"), &dir.join("cache"))
        .args(["connector", "access", "mail"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("in their own terminal. Never run"));
    setup.client.connector("local", PROTECTED);
    let output = setup.client.run(&["access", "local"], 2).await;
    assert!(stderr(&output).contains("in their own terminal. Never run"));
    let output = setup
        .client
        .run(&["call", "local", "echo", r#"{"text":"x"}"#], 5)
        .await;
    assert!(stderr(&output).contains("Never run `mfleet connector access` yourself."));
    assert!(setup.telegram.requests("sendMessage").is_empty());
}
