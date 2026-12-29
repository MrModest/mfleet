//! A gateway process and a client host for the gateway tests.

use std::{
    fs, io,
    path::Path,
    process::{ExitStatus, Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

pub fn mfleet(config: &Path, state: &Path, cache: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mfleet"));
    command
        .env("MFLEET_CONFIG_DIR", config)
        .env("MFLEET_STATE_DIR", state)
        .env("MFLEET_CACHE_DIR", cache)
        .env("NO_PROXY", "127.0.0.1")
        .env("SOPS_AGE_KEY_FILE", config.join("age.key"))
        .env_remove("SOPS_AGE_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

pub fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A `clients.yml` entry that allows this host.
pub fn client_entry(name: &str, token: &str) -> String {
    format!(
        "  - name: {name}\n    token_hash: {}\n    allowed_ips: [127.0.0.1]\n",
        token_hash(token)
    )
}

pub fn write_clients(config: &Path, entries: &[String]) {
    let yaml = format!("clients:\n{}", entries.concat());
    fs::write(config.join("clients.yml"), yaml).unwrap();
}

/// A running `mfleet service gateway start`.
pub struct Gateway {
    child: Child,
    pub address: String,
    log: Arc<Mutex<String>>,
}

impl Gateway {
    /// `command` is a bare mfleet command with the gateway host's directories.
    pub async fn start(mut command: Command, args: &[&str]) -> Self {
        let mut child = command
            .args(["service", "gateway", "start", "--listen", "127.0.0.1:0"])
            .args(args)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let first = timeout(Duration::from_secs(30), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("the gateway did not start");
        let address = first
            .split_once("listening on ")
            .unwrap_or_else(|| panic!("{first}"))
            .1
            .to_owned();
        let log = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });
        Self {
            child,
            address,
            log,
        }
    }

    /// Waits for a log line with `text` and returns the whole log.
    pub async fn logged(&self, text: &str) -> String {
        for _ in 0..500 {
            let log = self.log.lock().unwrap().clone();
            if log.contains(text) {
                return log;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{text:?} was not logged:\n{}", self.log.lock().unwrap());
    }

    pub async fn signal(&mut self, signal: &str) {
        let pid = self.child.id().unwrap().to_string();
        let status = Command::new("kill").args([signal, &pid]).status().await;
        assert!(status.unwrap().success());
    }

    pub async fn wait(&mut self) -> ExitStatus {
        timeout(Duration::from_secs(30), self.child.wait())
            .await
            .expect("the gateway did not stop")
            .unwrap()
    }
}

/// A host that holds only a gateway token.
pub struct ClientHost {
    pub dir: TempDir,
    pub token: String,
}

impl ClientHost {
    /// Returns None, so the caller can skip, without sops or age-keygen.
    pub fn new(gateway: &str, token: &str) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("connectors")).unwrap();
        let host = Self {
            dir,
            token: token.to_owned(),
        };
        host.config(&format!(
            "gateway:\n  host: {gateway}\n  token: ${{secret:gateway.token}}\n"
        ));
        write_secrets(host.dir.path(), &format!("gateway:\n  token: {token}\n")).then_some(host)
    }

    pub fn config(&self, yaml: &str) {
        fs::write(self.dir.path().join("config.yml"), yaml).unwrap();
    }

    pub fn connector(&self, name: &str, yaml: &str) {
        let file = format!("connectors/{name}.yml");
        fs::write(self.dir.path().join(file), yaml).unwrap();
    }

    pub fn gateway_connector(&self, name: &str, connector: &str) {
        self.connector(name, &format!("type: gateway\nconnector: {connector}\n"));
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let dir = self.dir.path();
        let mut command = mfleet(dir, &dir.join("state"), &dir.join("cache"));
        command.arg("connector").args(args);
        command
    }

    /// Runs a connector command, and checks its exit code and that it never
    /// prints the gateway token.
    pub async fn run(&self, args: &[&str], code: i32) -> Output {
        let output = timeout(Duration::from_secs(60), self.command(args).output())
            .await
            .expect("mfleet did not finish")
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}\n{output:?}");
        assert!(!all_text(&output).contains(&self.token), "{output:?}");
        output
    }
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

pub fn all_text(output: &Output) -> String {
    stdout(output) + &stderr(output)
}

/// Encrypts `yaml` into the secrets file with a throwaway age key. Returns
/// false when sops or age-keygen is missing.
pub fn write_secrets(config: &Path, yaml: &str) -> bool {
    let run = |command: &mut std::process::Command| match command.output() {
        Ok(output) => {
            assert!(output.status.success(), "{output:?}");
            Some(output)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("skipping: {command:?} is not on PATH");
            None
        }
        Err(error) => panic!("{error}"),
    };
    let key = config.join("age.key");
    let _ = fs::remove_file(&key);
    let Some(keygen) = run(std::process::Command::new("age-keygen").arg("-o").arg(&key)) else {
        return false;
    };
    let printed = String::from_utf8(keygen.stderr).unwrap();
    let public = printed.split("Public key: ").nth(1).unwrap().trim();
    let path = config.join("secrets.sops.yml");
    fs::write(&path, yaml).unwrap();
    run(std::process::Command::new("sops")
        .args(["--encrypt", "--in-place", "--age", public])
        .arg(&path))
    .is_some()
}
