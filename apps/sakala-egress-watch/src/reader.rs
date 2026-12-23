//! The `conntrack` child process.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{self, AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
};
use tracing::{info, warn};

/// Events are read in blocks, not one line at a time.
const READ_BYTES: usize = 64 * 1_024;

/// `conntrack` repeats its buffer warning for every overrun. The number of lost
/// events is in the summary, so the log keeps only the first lines.
const MAX_LOGGED_LINES: usize = 5;
const MAX_LOGGED_CHARACTERS: usize = 200;

/// How `conntrack` starts a message that is no problem.
const NOTICE: &str = "NOTICE";

/// How long a child gets to end after it closed its output.
const EXIT_TIMEOUT: Duration = Duration::from_secs(1);

pub struct EventReader {
    child: Child,
    stdout: ChildStdout,
    buffer: Vec<u8>,
}

impl EventReader {
    /// Starts `conntrack`, subscribed to new IPv4 connections only. It is
    /// killed when the reader is dropped.
    pub fn start(conntrack: &Path, buffer_bytes: u32) -> io::Result<Self> {
        let mut child = Command::new(conntrack)
            .args(["-E", "-e", "NEW", "-f", "ipv4", "--buffer-size"])
            .arg(buffer_bytes.to_string())
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(log_messages(stderr));
        }
        Ok(Self {
            child,
            stdout,
            buffer: vec![0; READ_BYTES],
        })
    }

    /// `None` once the child has ended and was collected.
    pub fn process(&self) -> Option<u32> {
        self.child.id()
    }

    /// The next block of output, empty when the child closed it. Nothing is
    /// lost when the returned future is dropped before it finishes.
    pub async fn read(&mut self) -> io::Result<&[u8]> {
        let read = self.stdout.read(&mut self.buffer).await?;
        Ok(&self.buffer[..read])
    }

    /// Ends the child and says how it ended, for the log.
    pub async fn finish(mut self) -> String {
        match tokio::time::timeout(EXIT_TIMEOUT, self.child.wait()).await {
            Ok(Ok(status)) => status.to_string(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => "closed its output without ending".to_owned(),
        }
    }
}

/// Copies the first messages of the child to the log and discards the rest, so
/// the child never blocks on them. They are about sockets and permissions and
/// hold no address.
async fn log_messages(stderr: ChildStderr) {
    let mut messages = BufReader::new(stderr).split(b'\n');
    let mut logged = 0;
    while let Ok(Some(message)) = messages.next_segment().await {
        let message = String::from_utf8_lossy(&message);
        let message = message.trim();
        if message.is_empty() || logged >= MAX_LOGGED_LINES {
            continue;
        }
        logged += 1;
        let message = message
            .chars()
            .take(MAX_LOGGED_CHARACTERS)
            .collect::<String>();
        if message.starts_with(NOTICE) {
            info!(detail = %message, "conntrack said");
        } else {
            warn!(detail = %message, "conntrack reported a problem");
        }
    }
}
