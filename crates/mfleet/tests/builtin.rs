//! The example built-in connector, run through the CLI like any connector.
//! No secrets file exists in these tests: a built-in connector that declares
//! no secret keys must never need one.

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};
use tempfile::TempDir;

const EXAMPLE: &str = "type: builtin\nbuiltin: example\n";

fn config_with(yaml: &str) -> TempDir {
    let config = tempfile::tempdir().unwrap();
    let dir = config.path().join("connectors");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("ex.yml"), yaml).unwrap();
    config
}

fn configure(command: &mut Command, config: &Path) {
    command
        .env("MFLEET_CONFIG_DIR", config)
        .env("MFLEET_CACHE_DIR", config.join("cache"))
        .env("MFLEET_STATE_DIR", config.join("state"));
}

fn run(config: &TempDir, args: &[&str], code: i32) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    configure(&mut command, config.path());
    let output = command
        .arg("connector")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
    output
}

fn stdout(output: &Output) -> &str {
    std::str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

#[test]
fn lists_shows_and_calls_a_builtin_connector() {
    let config = config_with(&format!(
        "{EXAMPLE}metadata:\n  source: https://example.com\n"
    ));
    assert_eq!(stdout(&run(&config, &["list"], 0)), "ex\n");

    let show = run(&config, &["show", "ex"], 0);
    let file = config.path().join("connectors/ex.yml");
    assert_eq!(
        stdout(&show),
        format!(
            "File: {}\nType: builtin\nMetadata: source (mfleet connector show ex --metadata=full)\nBuilt-in: example\nReachable: yes\nTools:\n  echo  Return the given text.\n  now  Return the current Unix time in seconds.\n",
            file.display()
        )
    );
    let source = run(&config, &["show", "ex", "--metadata=source"], 0);
    assert_eq!(stdout(&source), "https://example.com\n");

    let echo = run(&config, &["call", "ex", "echo", r#"{"text":"hi"}"#], 0);
    assert_eq!(stdout(&echo), "hi\n");
    let now = run(&config, &["call", "ex", "now", "{}", "--json"], 0);
    let now: Value = serde_json::from_slice(&now.stdout).unwrap();
    assert_eq!(now["isError"], false);
    let seconds: u64 = now["content"][0]["text"].as_str().unwrap().parse().unwrap();
    assert!(seconds > 1_700_000_000, "{seconds}");

    // A tool that reports an error exits 1; a failing connector exits 4.
    let bad_arguments = run(&config, &["call", "ex", "echo", "{}"], 1);
    assert_eq!(
        stdout(&bad_arguments),
        "echo needs a string argument \"text\"\n"
    );
    let unknown = run(&config, &["call", "ex", "missing", "{}"], 4);
    assert_eq!(
        stderr(&unknown),
        "error: built-in tool call failed: unknown tool \"missing\"\n"
    );

    let help = run(&config, &["call", "ex", "echo", "--help"], 0);
    assert!(
        stdout(&help).starts_with("echo\n\nReturn the given text.\n\nInput schema:\n"),
        "{}",
        stdout(&help)
    );
    assert!(stdout(&help).contains("\"required\": [\n    \"text\"\n  ]"));
}

#[test]
fn search_finds_and_caches_builtin_tools() {
    let config = config_with(EXAMPLE);
    let search = run(&config, &["search", "unix time", "--json"], 0);
    let report: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(
        report,
        json!({
            "results": [{
                "connector": "ex",
                "tool": "now",
                "description": "Return the current Unix time in seconds.",
            }],
            "problems": [],
        })
    );
    let cache = config.path().join("cache/connector-tools-v1/ex.json");
    let cached: Value = serde_json::from_slice(&fs::read(cache).unwrap()).unwrap();
    assert_eq!(cached["tools"][0]["name"], "echo");
}

#[test]
fn invalid_builtin_files_are_config_errors() {
    for (yaml, expected) in [
        (
            "type: builtin\nbuiltin: gmail\n",
            "unknown built-in connector \"gmail\"; available: example",
        ),
        (
            "type: builtin\nbuiltin: example\nurl: https://example.com\n",
            "url cannot be used with type: builtin",
        ),
        (
            "type: builtin\nbuiltin: example\nextra: 1\n",
            "unknown field `extra`",
        ),
    ] {
        let config = config_with(yaml);
        for args in [
            &["list"][..],
            &["show", "ex"],
            &["call", "ex", "echo", "{}"],
        ] {
            let output = run(&config, args, 3);
            assert!(stderr(&output).contains("ex.yml"), "{}", stderr(&output));
            assert!(stderr(&output).contains(expected), "{}", stderr(&output));
        }
        let search = run(&config, &["search", "time"], 3);
        assert!(stdout(&search).contains(expected), "{}", stdout(&search));
    }
}

#[test]
fn login_explains_that_a_builtin_connector_has_no_oauth() {
    let config = config_with(EXAMPLE);
    let output = run(&config, &["login", "ex"], 3);
    assert_eq!(
        stderr(&output),
        "error: connector \"ex\" does not use OAuth\n"
    );
}

fn python3_available() -> bool {
    let found = Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !found {
        eprintln!("skipping: python3 is not on PATH");
    }
    found
}

#[test]
fn access_tokens_gate_builtin_tool_calls_by_read_only_hint() {
    if !python3_available() {
        return;
    }
    let config = config_with(&format!("{EXAMPLE}require_access_token: true\n"));
    let denied = run(&config, &["call", "ex", "now", "{}"], 5);
    assert!(
        stderr(&denied).contains("ex needs an access token from the user."),
        "{}",
        stderr(&denied)
    );

    let mut command = Command::new("python3");
    configure(&mut command, config.path());
    let access = command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/with_terminal.py"
        ))
        .arg("io")
        .arg(env!("CARGO_BIN_EXE_mfleet"))
        .args(["connector", "access", "ex", "--read-only"])
        .output()
        .unwrap();
    assert_eq!(access.status.code(), Some(0), "{access:?}");
    assert!(
        stderr(&access).contains("--read-only skipped \"echo\""),
        "{}",
        stderr(&access)
    );
    let (_, listed) = stdout(&access).split_once("Allowed tools:\n").unwrap();
    assert_eq!(listed, "  \"now\"\n");
    let token = stdout(&access)
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Access token: "))
        .unwrap();

    run(
        &config,
        &["call", "ex", "now", "{}", "--access-token", token],
        0,
    );
    let echo = run(
        &config,
        &[
            "call",
            "ex",
            "echo",
            r#"{"text":"hi"}"#,
            "--access-token",
            token,
        ],
        5,
    );
    assert!(
        stderr(&echo).contains("does not allow this tool"),
        "{}",
        stderr(&echo)
    );
}
