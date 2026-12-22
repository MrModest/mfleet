use std::{
    collections::VecDeque,
    fmt,
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{TokioChildProcess, Transport},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{ChildStderr, Command},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{StdioEndpoint, mcp::Redactor};

const LOG_LIMIT: u64 = 1024 * 1024;
const MAX_LINE: usize = 16 * 1024;
const TAIL_LINES: usize = 5;

#[derive(Debug)]
pub enum StdioConfigError {
    MissingCommand,
    WorkingDirectory,
}

impl fmt::Display for StdioConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingCommand => "command not found",
            Self::WorkingDirectory => "working directory is unavailable",
        })
    }
}

impl std::error::Error for StdioConfigError {}

/// rmcp owns the transport while it initializes and serves the connection.
/// Return the child when rmcp is done, including when initialization fails,
/// so the calling command can wait for shutdown before leaving the runtime.
pub(crate) struct ChildTransport {
    child: Option<(TokioChildProcess, oneshot::Sender<TokioChildProcess>)>,
}

impl Transport<RoleClient> for ChildTransport {
    type Error = io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        self.child.as_mut().unwrap().0.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        self.child.as_mut().unwrap().0.receive().await
    }

    async fn close(&mut self) -> io::Result<()> {
        // StdioSession owns the shutdown sequence.
        Ok(())
    }
}

impl Drop for ChildTransport {
    fn drop(&mut self) {
        let (child, return_child) = self.child.take().unwrap();
        let _ = return_child.send(child);
    }
}

pub(crate) struct StdioSession {
    path: String,
    child: oneshot::Receiver<TokioChildProcess>,
    stderr: JoinHandle<(VecDeque<String>, io::Result<()>)>,
}

impl StdioSession {
    pub(crate) fn spawn(
        endpoint: &StdioEndpoint,
        log_path: &Path,
        redactor: &Redactor,
    ) -> Result<(ChildTransport, Self)> {
        let path = redactor.redact(log_path.display().to_string());
        let command = redactor.redact(format!("{:?}", endpoint.config.command));
        let check_cwd = || {
            // Looking up "." also checks search permission on the directory.
            fs::metadata(endpoint.cwd.join(".")).map_err(|error| {
                let cwd = redactor.redact(endpoint.cwd.display().to_string());
                redactor
                    .error(error.into())
                    .context(cwd)
                    .context(StdioConfigError::WorkingDirectory)
            })
        };
        check_cwd()?;
        let log =
            Log::new(log_path).with_context(|| format!("could not open stderr log {path}"))?;
        let mut process = Command::new(&endpoint.config.command);
        process
            .args(&endpoint.config.args)
            .envs(&endpoint.env)
            .current_dir(&endpoint.cwd)
            .kill_on_drop(true);
        let spawned = TokioChildProcess::builder(process)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                if let Err(cwd) = check_cwd() {
                    return cwd;
                }
                let missing = error.kind() == io::ErrorKind::NotFound;
                let error = redactor.error(error.into());
                if missing {
                    error.context(StdioConfigError::MissingCommand)
                } else {
                    error
                }
            });
        let pid = spawned.as_ref().ok().and_then(|(child, _)| child.id());
        if let Err(error) = log.header(pid, &command) {
            warn_cleanup(
                &path,
                redactor,
                &anyhow::Error::new(error).context("could not write stderr log header"),
            );
        }
        let (child, stderr) =
            spawned.with_context(|| format!("could not start {command} (stderr log: {path})"))?;
        let stderr = stderr.expect("the stdio connector pipes stderr");
        let log_redactor = Redactor::new(
            &endpoint
                .secrets
                .iter()
                // If a server prints a multiline secret, redact each line before writing it.
                .flat_map(|secret| secret.split('\n').map(str::to_owned))
                .collect::<Vec<_>>(),
        );
        let stderr = tokio::spawn(log.capture(stderr, log_redactor, pid));
        let (return_child, child_rx) = oneshot::channel();
        let transport = ChildTransport {
            child: Some((child, return_child)),
        };
        Ok((
            transport,
            Self {
                path,
                child: child_rx,
                stderr,
            },
        ))
    }

    pub(crate) async fn finish<T>(
        self,
        result: Result<T>,
        force: &CancellationToken,
        redactor: &Redactor,
    ) -> Result<T> {
        let shutdown = match self.child.await {
            Ok(mut child) => {
                tokio::select! {
                    biased;
                    _ = force.cancelled() => {
                        // Kill the process group and reap its leader before the runtime exits.
                        match child.into_inner() {
                            Some(mut child) => Box::into_pin(child.kill()).await,
                            None => Ok(()),
                        }
                    }
                    result = child.graceful_shutdown() => result,
                }
                .context("could not shut down MCP server")
            }
            Err(error) => Err(error).context("could not recover MCP child process"),
        };
        let mut stderr = self.stderr;
        let captured = tokio::select! {
            _ = force.cancelled() => None,
            result = timeout(Duration::from_secs(1), &mut stderr) => Some(result),
        };
        let (tail, logged) = match captured {
            Some(Ok(Ok((tail, result)))) => {
                (tail, result.context("could not capture server stderr"))
            }
            Some(Ok(Err(error))) => (
                VecDeque::new(),
                Err(error).context("could not capture server stderr"),
            ),
            Some(Err(_)) => {
                stderr.abort();
                (
                    VecDeque::new(),
                    Err(anyhow!("timed out draining server stderr")),
                )
            }
            None => {
                stderr.abort();
                (VecDeque::new(), Ok(()))
            }
        };
        for error in [shutdown, logged].into_iter().filter_map(Result::err) {
            warn_cleanup(&self.path, redactor, &error);
        }
        result.map_err(|error| {
            let path = self.path;
            let mut message = format!("{error:#}\n  stderr log: {path}");
            for line in tail {
                message.push_str("\n  ");
                message.push_str(&line);
            }
            anyhow!(message)
        })
    }

    pub(crate) fn warn(&self, redactor: &Redactor, error: &anyhow::Error) {
        warn_cleanup(&self.path, redactor, error);
    }
}

fn warn_cleanup(path: &str, redactor: &Redactor, error: &anyhow::Error) {
    let message = redactor.redact(format!("{error:#}"));
    let _ = writeln!(
        io::stderr().lock(),
        "warning: {message} (stderr log: {path})"
    );
}

struct Log {
    path: PathBuf,
    previous: PathBuf,
    lock: File,
}

impl Log {
    fn new(path: &Path) -> io::Result<Self> {
        let dir = path.parent().expect("stderr log has a parent directory");
        let name = path.file_name().expect("stderr log has a filename");
        let sibling = |suffix: &str| {
            let mut filename = name.to_os_string();
            filename.push(suffix);
            dir.join(filename)
        };
        fs::create_dir_all(dir)?;
        Ok(Self {
            path: path.to_owned(),
            previous: sibling(".1"),
            lock: open_append(&sibling(".lock"))?,
        })
    }

    fn header(&self, pid: Option<u32>, command: &str) -> io::Result<()> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let pid = pid.map_or_else(|| "-".to_owned(), |pid| pid.to_string());
        self.append(
            format!(
                "--- {} pid={pid} command={command} ---\n",
                timestamp.as_secs()
            )
            .as_bytes(),
        )
    }

    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        // Lock the rotation and append together across concurrent mfleet runs.
        self.lock.lock()?;
        let write = (|| {
            let mut file = open_append(&self.path)?;
            let len = file.metadata()?.len();
            if len > 0 && len.saturating_add(bytes.len() as u64) > LOG_LIMIT {
                drop(file);
                fs::rename(&self.path, &self.previous)?;
                file = open_append(&self.path)?;
            }
            file.write_all(bytes)
        })();
        let unlock = self.lock.unlock();
        write.and(unlock)
    }

    async fn capture(
        self,
        stderr: ChildStderr,
        redactor: Redactor,
        pid: Option<u32>,
    ) -> (VecDeque<String>, io::Result<()>) {
        let prefix = pid.map_or_else(|| "[pid=-] ".to_owned(), |pid| format!("[pid={pid}] "));
        let mut reader = BufReader::new(stderr);
        let mut tail = VecDeque::new();
        let mut line = Vec::new();
        let mut batch = Vec::new();
        let mut oversized = false;
        let mut log_result = Ok(());
        let result = async {
            loop {
                let chunk = reader.fill_buf().await?;
                let eof = chunk.is_empty();
                for part in chunk.split_inclusive(|&byte| byte == b'\n') {
                    if line.len() + part.len() > MAX_LINE {
                        oversized = true;
                    }
                    if !oversized {
                        line.extend_from_slice(part);
                    }
                    if part.ends_with(b"\n") {
                        record_line(&line, oversized, &redactor, &prefix, &mut batch, &mut tail);
                        line.clear();
                        oversized = false;
                    }
                }
                let read = chunk.len();
                reader.consume(read);
                if eof && (!line.is_empty() || oversized) {
                    record_line(&line, oversized, &redactor, &prefix, &mut batch, &mut tail);
                }
                if !batch.is_empty() {
                    if log_result.is_ok() {
                        log_result = self.append(&batch);
                    }
                    batch.clear();
                }
                if eof {
                    return Ok(());
                }
            }
        }
        .await;
        (tail, result.and(log_result))
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn record_line(
    bytes: &[u8],
    oversized: bool,
    redactor: &Redactor,
    prefix: &str,
    batch: &mut Vec<u8>,
    tail: &mut VecDeque<String>,
) {
    let line = if oversized {
        "[stderr line omitted because it exceeds 16 KiB]".to_owned()
    } else {
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        redactor.redact(String::from_utf8_lossy(bytes).into_owned())
    };
    batch.extend_from_slice(prefix.as_bytes());
    batch.extend_from_slice(line.as_bytes());
    batch.push(b'\n');
    if tail.len() == TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(line.replace(char::is_control, " "));
}
