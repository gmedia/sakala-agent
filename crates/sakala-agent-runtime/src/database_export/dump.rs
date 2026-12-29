//! `pg_dump` in a throwaway container, its output streamed into a file without
//! a name.

use std::{path::PathBuf, process::Stdio, time::Duration};

use sakala_agent_core::ports::RuntimeExecutionError;
use sakala_agent_protocol::{ExportDatabasePayload, ExportLimits, export_error_codes};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{cancelled, role::ExportLogin};
use crate::{
    CommandSpec, NullOutputSink, ProcessOutput, ProcessRunner, TokioProcessRunner,
    process::inherited_by_children,
};

/// Marks the container of an export, with its own name as the value. Not
/// `dev.sakala.managed`, which is for workloads.
pub const EXPORT_CONTAINER_LABEL: &str = "dev.sakala.database-export";

const CONTAINER_PREFIX: &str = "sakala-db-export-";

/// One large row is held in memory whole, several times over; 60 MB rows
/// needed more than 128 MB in the lab.
const MEMORY_LIMIT: &str = "512m";

/// `docker run` reports a container killed for memory with this status.
const KILLED_EXIT: i32 = 137;

/// The command's own deadline is 15 minutes, so no payload may ask for more
/// than this for the dump alone.
const MAX_DUMP_TIME: Duration = Duration::from_secs(600);

const DOCKER_TIMEOUT: Duration = Duration::from_secs(20);
const DISK_TIMEOUT: Duration = Duration::from_secs(10);

/// `pg_dump` messages kept for classification, from the end. Never logged or
/// reported: they can hold a tenant's table names.
const STDERR_TAIL_BYTES: usize = 8 * 1_024;

const CHUNK_BYTES: usize = 64 * 1_024;
const MIB: u64 = 1_024 * 1_024;

/// A finished dump. The file has no name and disappears with this value.
pub struct DumpFile {
    pub file: std::fs::File,
    pub size_bytes: u64,
    pub sha256: String,
}

pub struct DumpRunner {
    runner: TokioProcessRunner,
    database_container: String,
    spool_dir: PathBuf,
    min_free_bytes: u64,
}

/// Constant: `pg_dump` gets its arguments as they are, and the password from
/// the first line of stdin.
const START_PG_DUMP: &str =
    r#"IFS= read -r PGPASSWORD && export PGPASSWORD && exec pg_dump "$@" </dev/null"#;

pub fn container(id: Uuid) -> String {
    format!("{CONTAINER_PREFIX}{}", id.simple())
}

/// The time the dump gets.
pub fn limit(limits: &ExportLimits) -> Duration {
    Duration::from_secs(limits.timeout_seconds).min(MAX_DUMP_TIME)
}

/// Why the output stopped before `pg_dump` finished by itself.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stop {
    Cancelled,
    TimedOut,
    TooLarge,
    Unwritable,
}

impl DumpRunner {
    pub fn new(database_container: String, spool_dir: PathBuf, min_free_bytes: u64) -> Self {
        Self {
            runner: TokioProcessRunner::new(DOCKER_TIMEOUT),
            database_container,
            spool_dir,
            min_free_bytes,
        }
    }

    /// The image PostgreSQL runs, by ID, so `pg_dump` is never older than the
    /// server and nothing is pulled.
    pub async fn image(&self) -> Result<String, RuntimeExecutionError> {
        let output = docker(
            &self.runner,
            &[
                "container",
                "inspect",
                "--format",
                "{{.Image}}",
                &self.database_container,
            ],
        )
        .await?;
        let image = output.stdout.trim();
        if output.success && image.starts_with("sha256:") {
            Ok(image.to_owned())
        } else {
            Err(failed(format!(
                "the PostgreSQL container {} could not be read",
                self.database_container
            )))
        }
    }

    /// An empty file without a name, on a disk with room for the dump twice:
    /// here and, for a moment, in the export bucket on the same disk.
    pub async fn spool(&self, file_bytes: u64) -> Result<std::fs::File, RuntimeExecutionError> {
        std::fs::create_dir_all(&self.spool_dir)
            .map_err(|error| failed(format!("the spool directory could not be made: {error}")))?;
        let spec = CommandSpec::new("df")
            .arg("-Pk")
            .arg(self.spool_dir.as_os_str())
            .timeout(DISK_TIMEOUT);
        let free = match self.runner.run(&spec, &NullOutputSink).await {
            Ok(output) if output.success => {
                crate::workspace::parse_available_disk_bytes(&output.stdout).ok()
            }
            _ => None,
        }
        .ok_or_else(|| failed("the node's free disk could not be read".to_owned()))?;
        let needed = file_bytes
            .saturating_mul(2)
            .saturating_add(self.min_free_bytes);
        if free < needed {
            return Err(RuntimeExecutionError::new(
                export_error_codes::DISK_FULL,
                format!(
                    "the node has {} MiB free, below the {} MiB an export needs",
                    free / MIB,
                    needed / MIB
                ),
            ));
        }
        tempfile::tempfile_in(&self.spool_dir)
            .map_err(|error| failed(format!("the spool file could not be made: {error}")))
    }

    /// Runs `pg_dump` to the end, or stops it at the first limit. The
    /// container is removed before this returns.
    pub async fn run(
        &self,
        id: Uuid,
        image: &str,
        login: &ExportLogin,
        payload: &ExportDatabasePayload,
        spool: std::fs::File,
        cancellation: &CancellationToken,
    ) -> Result<DumpFile, RuntimeExecutionError> {
        let name = container(id);
        let time_limit = limit(&payload.limits);
        let mut child = Command::new("docker")
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| {
                name.to_str()
                    .is_some_and(|name| inherited_by_children(name, true))
            }))
            .args(arguments(&name, image, login, payload))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| failed(format!("docker could not start: {error}")))?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(failed("docker could not be read or written".to_owned()));
        };
        // Fits the pipe, so it does not wait for the container. When docker
        // is gone already, its exit code and message say why.
        let _ = stdin
            .write_all(format!("{}\n", login.password.expose()).as_bytes())
            .await;
        drop(stdin);
        let messages = tokio::spawn(tail(stderr));
        let mut spool = tokio::fs::File::from_std(spool);
        let outcome = {
            let copied = copy(stdout, &mut spool, payload.limits.file_bytes);
            tokio::select! {
                biased;
                () = cancellation.cancelled() => Err(Stop::Cancelled),
                () = tokio::time::sleep(time_limit) => Err(Stop::TimedOut),
                result = async {
                    let digest = copied.await?;
                    Ok((digest, child.wait().await))
                } => result,
            }
        };
        let ((size_bytes, sha256), status) = match outcome {
            Ok(finished) => finished,
            Err(stop) => {
                remove(&name).await;
                let _ = child.kill().await;
                return Err(stopped(stop, payload, time_limit));
            }
        };
        let status = status.map_err(|error| failed(format!("docker did not finish: {error}")))?;
        if !status.success() {
            let messages = messages.await.unwrap_or_default();
            return Err(classify(status.code(), &messages));
        }
        spool
            .sync_all()
            .await
            .map_err(|error| failed(format!("the spool file could not be written: {error}")))?;
        Ok(DumpFile {
            file: spool.into_std().await,
            size_bytes,
            sha256,
        })
    }
}

/// The containers of every export, running or left behind.
pub async fn leftovers() -> Result<Vec<String>, RuntimeExecutionError> {
    let filter = format!("label={EXPORT_CONTAINER_LABEL}");
    let output = docker(
        &TokioProcessRunner::new(DOCKER_TIMEOUT),
        &["ps", "-a", "--filter", &filter, "--format", "{{.Names}}"],
    )
    .await?;
    if !output.success {
        return Err(failed("docker ps failed".to_owned()));
    }
    Ok(output
        .stdout
        .lines()
        .filter(|name| name.starts_with(CONTAINER_PREFIX))
        .map(str::to_owned)
        .collect())
}

/// Stops and removes a container. A failure is left to the next sweep.
pub async fn remove(name: &str) {
    let _ = docker(
        &TokioProcessRunner::new(DOCKER_TIMEOUT),
        &["rm", "-f", name],
    )
    .await;
}

async fn docker(
    runner: &TokioProcessRunner,
    args: &[&str],
) -> Result<ProcessOutput, RuntimeExecutionError> {
    let spec = args
        .iter()
        .fold(CommandSpec::new("docker"), |spec, arg| spec.arg(*arg));
    runner
        .run(&spec, &NullOutputSink)
        .await
        .map_err(|error| failed(format!("docker could not run: {error}")))
}

/// Every value is a validated name, a port, or an image ID, and each is its
/// own argument. The password is not among them: it goes through stdin, so
/// that `docker inspect` does not show it either.
fn arguments(
    name: &str,
    image: &str,
    login: &ExportLogin,
    payload: &ExportDatabasePayload,
) -> Vec<String> {
    let role = login.role.as_str();
    let mut arguments = [
        "run",
        "--rm",
        "--interactive",
        "--pull=never",
        "--network=host",
        // The dump goes through stdout; Docker's log would keep a copy.
        "--log-driver=none",
        "--user=postgres",
        "--read-only",
        "--tmpfs=/tmp:size=1m",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--cpus=0.5",
        "--pids-limit=32",
        "--env=LC_ALL=C",
        "--entrypoint=sh",
    ]
    .map(str::to_owned)
    .to_vec();
    arguments.extend([
        format!("--memory={MEMORY_LIMIT}"),
        format!("--memory-swap={MEMORY_LIMIT}"),
        format!("--name={name}"),
        format!("--label={EXPORT_CONTAINER_LABEL}={name}"),
        // Wins over a `SET role` the tenant put on its database.
        format!("--env=PGOPTIONS=-c role={role}"),
        image.to_owned(),
        "-c".to_owned(),
        START_PG_DUMP.to_owned(),
        "pg_dump".to_owned(),
        "--format=custom".to_owned(),
        "--no-password".to_owned(),
        "--lock-wait-timeout=30s".to_owned(),
        "--host=127.0.0.1".to_owned(),
        format!("--port={}", login.port),
        format!("--username={role}"),
        format!("--dbname={}", payload.database),
    ]);
    arguments
}

/// Copies up to `limit` bytes and returns the size and the SHA-256.
async fn copy(
    mut source: impl AsyncRead + Unpin,
    spool: &mut tokio::fs::File,
    limit: u64,
) -> Result<(u64, String), Stop> {
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut chunk = vec![0; CHUNK_BYTES];
    loop {
        let read = source
            .read(&mut chunk)
            .await
            .map_err(|_| Stop::Unwritable)?;
        if read == 0 {
            spool.flush().await.map_err(|_| Stop::Unwritable)?;
            return Ok((size, hex(&hasher.finalize())));
        }
        size = size.saturating_add(read as u64);
        if size > limit {
            return Err(Stop::TooLarge);
        }
        hasher.update(&chunk[..read]);
        spool
            .write_all(&chunk[..read])
            .await
            .map_err(|_| Stop::Unwritable)?;
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn tail(mut stderr: impl AsyncRead + Unpin) -> String {
    let mut kept = Vec::new();
    let mut chunk = vec![0; CHUNK_BYTES];
    while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
        kept.extend_from_slice(&chunk[..read]);
        kept.drain(..kept.len().saturating_sub(STDERR_TAIL_BYTES));
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn stopped(
    stop: Stop,
    payload: &ExportDatabasePayload,
    time_limit: Duration,
) -> RuntimeExecutionError {
    match stop {
        Stop::Cancelled => cancelled(),
        Stop::TimedOut => RuntimeExecutionError::new(
            export_error_codes::TIMEOUT,
            format!(
                "pg_dump did not finish within {} seconds",
                time_limit.as_secs()
            ),
        ),
        Stop::TooLarge => RuntimeExecutionError::new(
            export_error_codes::FILE_TOO_LARGE,
            format!(
                "the export file passed {} bytes and was stopped",
                payload.limits.file_bytes
            ),
        ),
        Stop::Unwritable => failed("the dump could not be written to the spool file".to_owned()),
    }
}

/// Reads why `pg_dump` failed without passing on what it printed. The server
/// answers in the language of `lc_messages`, which the deployment leaves at
/// English; another language only makes the reason less specific.
fn classify(code: Option<i32>, messages: &str) -> RuntimeExecutionError {
    let says = |patterns: &[&str]| patterns.iter().any(|pattern| messages.contains(pattern));
    if code == Some(KILLED_EXIT) || says(&["out of memory", "invalid memory alloc request size"]) {
        return RuntimeExecutionError::new(
            export_error_codes::ROW_TOO_LARGE,
            "pg_dump ran out of memory on a large row",
        );
    }
    // `--lock-wait-timeout` is a `statement_timeout` around `LOCK TABLE`;
    // everything else `pg_dump` runs has none.
    if says(&["due to statement timeout", "due to lock timeout"]) {
        return RuntimeExecutionError::new(
            export_error_codes::LOCK_TIMEOUT,
            "a table stayed locked for 30 seconds",
        );
    }
    if says(&[
        "permission denied",
        "FATAL:",
        "row-level security",
        "connection to server",
    ]) {
        return RuntimeExecutionError::new(
            export_error_codes::REFUSED,
            "PostgreSQL refused the export's connection or a read",
        );
    }
    failed(format!(
        "pg_dump failed ({})",
        crate::error::describe_exit(code)
    ))
}

fn failed(message: String) -> RuntimeExecutionError {
    RuntimeExecutionError::new(export_error_codes::FAILED, message)
}

#[cfg(test)]
mod tests {
    use sakala_agent_core::ports::SecretString;

    use super::*;
    use crate::database_export::ExportRoleName;

    fn payload(file_bytes: u64) -> ExportDatabasePayload {
        ExportDatabasePayload::from_value(&serde_json::json!({
            "database": "p_0123456789abcdef",
            "role": "p_fedcba9876543210",
            "upload_url": "https://s3.example.test/x-database-exports/e4000000000-0123456789abcdef0123456789abcdef.dump?X-Amz-Signature=5ecre7",
            "limits": { "database_bytes": 1, "file_bytes": file_bytes, "timeout_seconds": 6000 },
        }))
        .expect("payload")
    }

    #[test]
    fn the_container_holds_no_secret_in_its_arguments_and_keeps_no_log() {
        let login = ExportLogin {
            role: ExportRoleName::new(Uuid::nil()),
            password: SecretString::new("5ecre7-password"),
            port: 5433,
        };
        let name = container(Uuid::nil());
        let arguments = arguments(&name, "sha256:abc", &login, &payload(1));
        let line = arguments.join(" ");
        assert!(!line.contains("5ecre7"), "{line}");
        for expected in [
            "--log-driver=none",
            "--read-only",
            "--cap-drop=ALL",
            "--memory=512m",
            "--memory-swap=512m",
            "--pull=never",
            "--env=PGOPTIONS=-c role=x_00000000000000000000000000000000",
            "--port=5433",
            "--dbname=p_0123456789abcdef",
        ] {
            assert!(
                arguments.iter().any(|argument| argument == expected),
                "{expected}"
            );
        }
        let image = arguments
            .iter()
            .position(|argument| argument == "sha256:abc")
            .expect("image");
        assert_eq!(
            arguments[image + 1..image + 5],
            ["-c", START_PG_DUMP, "pg_dump", "--format=custom"]
        );
        assert!(!line.contains("--env=PGPASSWORD"), "{line}");
    }

    #[test]
    fn a_payload_cannot_outlast_the_command() {
        assert_eq!(limit(&payload(1).limits), MAX_DUMP_TIME);
    }

    #[tokio::test]
    async fn a_dump_is_hashed_and_stops_at_the_byte_limit() {
        let mut spool = tokio::fs::File::from_std(tempfile::tempfile().expect("file"));
        assert_eq!(
            copy(&b"abc"[..], &mut spool, 3).await,
            Ok((
                3,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned()
            ))
        );
        assert_eq!(copy(&b"abcd"[..], &mut spool, 3).await, Err(Stop::TooLarge));
    }

    #[tokio::test]
    async fn only_the_end_of_the_messages_is_kept() {
        let long = [vec![b'a'; 100_000], b"the end".to_vec()].concat();
        let kept = tail(&long[..]).await;
        assert_eq!(kept.len(), STDERR_TAIL_BYTES);
        assert!(kept.ends_with("the end"));
    }

    #[test]
    fn failures_are_classified_without_repeating_the_messages() {
        for (code, messages, expected) in [
            (137, "", export_error_codes::ROW_TOO_LARGE),
            (
                1,
                "pg_dump: error: out of memory",
                export_error_codes::ROW_TOO_LARGE,
            ),
            (
                1,
                "ERROR:  canceling statement due to statement timeout\nquery was: LOCK TABLE public.rahasia",
                export_error_codes::LOCK_TIMEOUT,
            ),
            (
                1,
                "FATAL:  too many connections for database, rahasia",
                export_error_codes::REFUSED,
            ),
            (
                1,
                "ERROR:  permission denied for table rahasia",
                export_error_codes::REFUSED,
            ),
            (1, "something about rahasia", export_error_codes::FAILED),
        ] {
            let error = classify(Some(code), messages);
            assert_eq!(error.code(), expected, "{messages}");
            assert!(!error.to_string().contains("rahasia"));
        }
    }
}
