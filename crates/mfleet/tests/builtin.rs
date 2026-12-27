//! Built-in connectors, run through the CLI like any connector. Only the
//! secrets tests write a secrets file: a built-in connector that declares no
//! secret keys must never need one.

use std::{
    fs, io,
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
        .env("MFLEET_STATE_DIR", config.join("state"))
        .env("SOPS_AGE_KEY_FILE", config.join("age.key"))
        .env_remove("SOPS_AGE_KEY");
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
fn search_finds_builtin_tools_without_caching_them() {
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
    // The list comes from the binary, so a cached copy could only be stale.
    run(&config, &["show", "ex"], 0);
    assert!(!config.path().join("cache").exists());
}

#[test]
fn invalid_builtin_files_are_config_errors() {
    for (yaml, expected) in [
        (
            "type: builtin\nbuiltin: gmail\n",
            "unknown built-in connector \"gmail\"; available: example, test-secrets",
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
            let text = if args == ["list"] {
                stdout(&output)
            } else {
                stderr(&output)
            };
            assert!(text.contains("ex.yml"), "{text}");
            assert!(text.contains(expected), "{text}");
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

const TOKEN: &str = "builtin-token-7c1d";

/// Encrypts `yaml` into the config's secrets file with a throwaway age key.
/// Returns false, so the caller can skip, when sops or age-keygen is missing.
fn write_secrets(config: &TempDir, yaml: &str) -> bool {
    let key = config.path().join("age.key");
    let keygen = match Command::new("age-keygen").arg("-o").arg(&key).output() {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping: age-keygen is not on PATH");
            return false;
        }
        Err(error) => panic!("{error}"),
    };
    assert!(keygen.status.success(), "{keygen:?}");
    let stderr = String::from_utf8(keygen.stderr).unwrap();
    let public = stderr.split("Public key: ").nth(1).unwrap().trim();

    let path = config.path().join("secrets.sops.yml");
    fs::write(&path, yaml).unwrap();
    let sops = match Command::new("sops")
        .args(["--encrypt", "--in-place", "--age", public])
        .arg(&path)
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping: sops is not on PATH");
            return false;
        }
        Err(error) => panic!("{error}"),
    };
    assert!(sops.status.success(), "{sops:?}");
    true
}

/// `test-secrets` needs `token`. Only the binary that `cargo test` builds has
/// it; see the `test-fixtures` feature of mfleet-connectors.
const TEST_SECRETS: &str = "type: builtin\nbuiltin: test-secrets\n";

#[test]
fn a_missing_builtin_secret_fails_only_that_connector() {
    let config = config_with(TEST_SECRETS);
    fs::write(config.path().join("connectors/other.yml"), EXAMPLE).unwrap();
    // A token outside the connector's namespace must not be used.
    let secrets =
        format!("token: {TOKEN}\nconnectors:\n  builtin:\n    test-secrets:\n      other: x\n");
    if !write_secrets(&config, &secrets) {
        return;
    }
    let call = run(&config, &["call", "ex", "reveal", "{}"], 3);
    let expected = format!(
        "error: built-in connector \"test-secrets\" needs token under connectors.builtin.test-secrets in the secrets file: secret \"connectors.builtin.test-secrets.token\" not found in {path}\n  run: sops {path}\n",
        path = config.path().join("secrets.sops.yml").display()
    );
    assert_eq!(stderr(&call), expected);

    let search = run(&config, &["search", "unix time", "--json"], 0);
    let report: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(report["results"][0]["connector"], "other");
    let problems = report["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{report}");
    assert_eq!(problems[0]["connector"], "ex");
    assert_eq!(problems[0]["kind"], "config");
    let path = config.path().join("secrets.sops.yml");
    assert_eq!(
        problems[0]["reason"],
        format!(
            "built-in connector \"test-secrets\" needs token under connectors.builtin.test-secrets in the secrets file: secret \"connectors.builtin.test-secrets.token\" not found in {}",
            path.display()
        )
    );
    assert_eq!(problems[0]["fix"], format!("sops {}", path.display()));
    let text = run(&config, &["search", "unix time"], 0);
    assert!(
        stdout(&text).contains(&format!("    Run: sops {}\n", path.display())),
        "{}",
        stdout(&text)
    );
}

#[test]
#[cfg(unix)]
fn a_failed_decryption_runs_sops_once_and_fails_each_connector_that_needs_it() {
    let config = config_with(TEST_SECRETS);
    let connectors = config.path().join("connectors");
    fs::write(connectors.join("other.yml"), EXAMPLE).unwrap();
    fs::write(
        connectors.join("remote.yml"),
        "type: mcp\nurl: https://example.invalid/${secret:remote.path}\n",
    )
    .unwrap();
    fs::write(config.path().join("secrets.sops.yml"), "encrypted").unwrap();
    // A stand-in for sops that counts its runs and cannot decrypt.
    let bin = config.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let runs = config.path().join("runs");
    let script = format!(
        "#!/bin/sh\necho run >> '{}'\necho 'no matching key' >&2\nexit 1\n",
        runs.display()
    );
    let status = Command::new("sh")
        .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod +x \"$2\"", "sh"])
        .arg(&script)
        .arg(bin.join("sops"))
        .status()
        .unwrap();
    assert!(status.success());

    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    configure(&mut command, config.path());
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let search = command
        .env("PATH", path)
        .args(["connector", "search", "unix time", "--json"])
        .output()
        .unwrap();
    assert_eq!(search.status.code(), Some(0), "{search:?}");
    let report: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(report["results"][0]["connector"], "other");
    let problems = report["problems"].as_array().unwrap();
    let names: Vec<_> = problems
        .iter()
        .map(|problem| &problem["connector"])
        .collect();
    assert_eq!(names, ["ex", "remote"], "{report}");
    for problem in problems {
        assert_eq!(problem["kind"], "config");
        assert!(
            problem["reason"]
                .as_str()
                .unwrap()
                .contains("no matching key"),
            "{report}"
        );
        // A file that cannot be decrypted is not fixed by editing a key.
        assert!(
            problem["fix"]
                .as_str()
                .unwrap()
                .starts_with("mfleet connector show")
        );
    }
    assert_eq!(fs::read_to_string(runs).unwrap(), "run\n");
}

#[test]
fn a_builtin_secret_reaches_its_connector_and_is_redacted() {
    let config = config_with(TEST_SECRETS);
    let secrets = format!("connectors:\n  builtin:\n    test-secrets:\n      token: {TOKEN}\n");
    if !write_secrets(&config, &secrets) {
        return;
    }
    let show = run(&config, &["show", "ex"], 0);
    assert!(stdout(&show).contains("  reveal  Quote the secret token back.\n"));
    let call = run(&config, &["call", "ex", "reveal", "{}"], 0);
    let state = config.path().join("state/builtin/test-secrets");
    assert_eq!(
        stdout(&call),
        format!("token is [redacted]\nstate in {}\n", state.display())
    );
    let json = run(&config, &["call", "ex", "reveal", "{}", "--json"], 0);
    assert!(!stdout(&json).contains(TOKEN), "{}", stdout(&json));
}
