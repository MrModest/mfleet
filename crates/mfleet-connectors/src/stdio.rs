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
    io::{AsyncBufRead, AsyncBufReadExt, BufReader},
    process::Command,
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    StdioEndpoint,
    mcp::{Redactor, ServerUnavailable},
};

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
        let stderr = tokio::spawn(log.capture(BufReader::new(stderr), log_redactor, pid));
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
        mut self,
        result: Result<T>,
        force: &CancellationToken,
        redactor: &Redactor,
    ) -> Result<T> {
        let shutdown = match (&mut self.child).await {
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
        let stderr = &mut self.stderr;
        let captured = tokio::select! {
            _ = force.cancelled() => None,
            result = timeout(Duration::from_secs(1), &mut *stderr) => Some(result),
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
            self.warn(redactor, &error);
        }
        result.map_err(|error| {
            let path = self.path;
            let mut message = format!("{error:#}\n  stderr log: {path}");
            for line in tail {
                message.push_str("\n  ");
                message.push_str(&line);
            }
            if error.is::<ServerUnavailable>() {
                ServerUnavailable(message).into()
            } else {
                anyhow!(message)
            }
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
        mut reader: impl AsyncBufRead + Unpin,
        redactor: Redactor,
        pid: Option<u32>,
    ) -> (VecDeque<String>, io::Result<()>) {
        let prefix = pid.map_or_else(|| "[pid=-] ".to_owned(), |pid| format!("[pid={pid}] "));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_log_rotates_only_after_exceeding_one_mebibyte() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(&dir.path().join("connector.log")).unwrap();
        log.append(&vec![b'a'; 1_048_575]).unwrap();
        assert!(!log.previous.exists());
        log.append(b"b").unwrap();
        assert!(!log.previous.exists());
        assert_eq!(fs::metadata(&log.path).unwrap().len(), 1_048_576);

        log.append(b"c").unwrap();
        let previous = fs::read(&log.previous).unwrap();
        assert_eq!(previous.len(), 1_048_576);
        assert!(previous.starts_with(b"a") && previous.ends_with(b"b"));
        assert_eq!(fs::read(&log.path).unwrap(), b"c");
    }

    #[test]
    fn stdio_log_never_rotates_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = Log::new(&dir.path().join("connector.log")).unwrap();
        let oversized_batch = vec![b'a'; 1_048_577];
        log.append(&oversized_batch).unwrap();
        assert!(!log.previous.exists());
        assert_eq!(fs::read(&log.path).unwrap(), oversized_batch);
    }

    async fn capture(input: &[u8], chunk_size: usize) -> (String, VecDeque<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connector.log");
        let (tail, result) = Log::new(&path)
            .unwrap()
            .capture(
                BufReader::with_capacity(chunk_size, input),
                Redactor::new(&["secret".into()]),
                Some(42),
            )
            .await;
        result.unwrap();
        (fs::read_to_string(path).unwrap(), tail)
    }

    #[tokio::test]
    async fn stdio_stderr_line_limit_includes_the_newline() {
        let under = "a".repeat(16_382);
        let at = "b".repeat(16_383);
        let over = "c".repeat(16_384);
        let input = format!("{under}\n{at}\n{over}\nend\n");
        let (logged, tail) = capture(input.as_bytes(), 8192).await;
        let omitted = "[stderr line omitted because it exceeds 16 KiB]";
        assert_eq!(
            logged,
            format!("[pid=42] {under}\n[pid=42] {at}\n[pid=42] {omitted}\n[pid=42] end\n")
        );
        assert_eq!(tail, [under.as_str(), at.as_str(), omitted, "end"]);
    }

    #[tokio::test]
    async fn stdio_stderr_splits_chunks_and_keeps_only_the_last_five_lines() {
        let (logged, tail) =
            capture(b"one\n\ntwo\nthree\nfour\nfive\nsix secret\nlast secret", 3).await;
        assert_eq!(
            logged,
            concat!(
                "[pid=42] one\n[pid=42] \n[pid=42] two\n[pid=42] three\n",
                "[pid=42] four\n[pid=42] five\n[pid=42] six [redacted]\n[pid=42] last [redacted]\n",
            )
        );
        assert_eq!(
            tail,
            ["three", "four", "five", "six [redacted]", "last [redacted]"]
        );
    }

    #[tokio::test]
    async fn stdio_stderr_eof_neither_adds_a_line_nor_drops_an_oversized_partial_line() {
        let (logged, tail) = capture(b"complete\n", 4).await;
        assert_eq!(logged, "[pid=42] complete\n");
        assert_eq!(tail, ["complete"]);

        // This read crosses the limit before any bytes enter the line buffer.
        let (logged, tail) = capture(&vec![b'x'; 16_385], 16_385).await;
        let omitted = "[stderr line omitted because it exceeds 16 KiB]";
        assert_eq!(logged, format!("[pid=42] {omitted}\n"));
        assert_eq!(tail, [omitted]);
    }
}
