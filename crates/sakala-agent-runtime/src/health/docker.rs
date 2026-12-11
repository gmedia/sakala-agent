use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use serde::Deserialize;
use tokio::time::{Instant, sleep, timeout};
use tracing::debug;

use crate::{
    CommandSpec, NullOutputSink, ProcessOutput, ProcessRunner, RuntimeError,
    docker_json::{self, DockerRow, Go},
    health::{
        HealthChecker, ReadinessRequest, StabilityRequest,
        host_check::{self, HOST_CHECK_STATUSES},
        http_request::{
            self, EXIT_DOCKER_EXEC_FAILED, EXIT_DONE, EXIT_NO_CONNECTION, EXIT_NOT_EXECUTABLE,
            EXIT_TOOL_MISSING, EXIT_UNRESOLVED,
        },
    },
};

/// What [`ContainerState`] holds for a container without a HEALTHCHECK.
const NO_HEALTHCHECK: &str = "none";
/// The attribute of a `die` event that holds the exit code.
const EXIT_CODE_ATTRIBUTE: &str = "exitCode";
/// Exit code of a SIGKILL, which is what the kernel OOM killer sends.
const SIGKILL_EXIT_CODE: i32 = 137;
pub(super) const FIRST_SERVER_ERROR: u16 = 500;
const BYTES_PER_MB: u64 = 1_048_576;
/// Slowest network read one probe attempt tolerates before trying again.
pub(super) const MAX_PROBE_READ_SECONDS: u64 = 5;
/// Lets the request's own `timeout` end it before the process is killed.
pub(super) const PROBE_PROCESS_GRACE: Duration = Duration::from_secs(2);
/// Every attempt gets this long even at the deadline, so a zero window still
/// performs one complete check.
const MIN_ATTEMPT: Duration = Duration::from_secs(1);
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// `Accept` of the readiness probe, as BusyBox `wget` sent it before.
pub(super) const PROBE_ACCEPT: &str = "*/*";
const EXIT_HISTORY_TIMEOUT: Duration = Duration::from_secs(3);

/// Decides readiness from Docker's state and an HTTP probe of the app, sent
/// from the router container (see [`http_request`]).
pub struct DockerHealthChecker {
    runner: Arc<dyn ProcessRunner>,
    router_container: String,
    interval: Duration,
}

impl DockerHealthChecker {
    #[must_use]
    pub fn new(
        runner: Arc<dyn ProcessRunner>,
        router_container: String,
        interval: Duration,
    ) -> Self {
        Self {
            runner,
            router_container,
            interval,
        }
    }

    async fn inspect(
        &self,
        container: &str,
        remaining: Duration,
    ) -> Result<ContainerState, RuntimeError> {
        let bound = remaining.max(MIN_ATTEMPT);
        let command = CommandSpec::new("docker")
            .arg("inspect")
            .arg("--format")
            .arg(StateRow::template())
            .arg(container)
            .timeout(bound);
        let output = self.run_within(&command, bound).await?;
        if !output.success {
            return Err(RuntimeError::Container(format!(
                "docker inspect failed with {}",
                crate::error::describe_exit(output.code)
            )));
        }
        ContainerState::parse(&output.stdout).ok_or_else(|| {
            RuntimeError::Container("docker inspect returned an unknown state format".to_owned())
        })
    }

    async fn probe(&self, request: &ReadinessRequest, remaining: Duration) -> ProbeOutcome {
        let read_seconds = probe_read_seconds(remaining);
        let bound = Duration::from_secs(read_seconds) + PROBE_PROCESS_GRACE;
        let command = http_request::command(
            &self.router_container,
            &request.container,
            request.port,
            &http_request::RequestHeaders {
                host: &format!("{}:{}", request.container, request.port),
                accept: PROBE_ACCEPT,
                user_agent: http_request::READINESS_USER_AGENT,
            },
            read_seconds,
        )
        .timeout(bound);
        match self.run_within(&command, bound).await {
            Ok(output) => ProbeOutcome::classify(&output),
            Err(error) => {
                debug!(%error, "readiness probe process did not finish");
                ProbeOutcome::Inconclusive
            }
        }
    }

    /// Asks once more with the visitors' `Host` and fails only when the reply is a
    /// framework's host refusal. A request that cannot be made leaves readiness
    /// as the probe decided it.
    async fn check_host(
        &self,
        request: &ReadinessRequest,
        remaining: Duration,
    ) -> Result<(), RuntimeError> {
        let Some(host) = &request.host else {
            return Ok(());
        };
        let read_seconds = probe_read_seconds(remaining);
        let bound = Duration::from_secs(read_seconds) + PROBE_PROCESS_GRACE;
        let command = host_check::request_command(
            &self.router_container,
            &request.container,
            request.port,
            host,
            read_seconds,
        )
        .timeout(bound);
        match self.run_within(&command, bound).await {
            Ok(output) => match host_check::refused_by(&output.stdout) {
                Some(check) => Err(RuntimeError::AppHostBlocked {
                    host: host.clone(),
                    check,
                }),
                None => Ok(()),
            },
            Err(error) => {
                debug!(%error, "host check request did not finish");
                Ok(())
            }
        }
    }

    async fn run_within(
        &self,
        command: &CommandSpec,
        bound: Duration,
    ) -> Result<ProcessOutput, RuntimeError> {
        timeout(bound, self.runner.run(command, &NullOutputSink))
            .await
            .unwrap_or_else(|_| {
                Err(RuntimeError::Timeout {
                    operation: command.program.clone(),
                    seconds: bound.as_secs(),
                })
            })
    }

    /// Docker clears the exit code and the OOM flag as soon as a restart
    /// succeeds, so a crash seen between restarts has to be read from history.
    async fn crash_error(
        &self,
        request: &ReadinessRequest,
        state: &ContainerState,
    ) -> RuntimeError {
        let exit = self
            .last_exit(&request.container, request.started_at, state)
            .await;
        if exit.oom_killed {
            RuntimeError::AppOutOfMemory {
                memory_limit_mb: state.memory_limit_mb(),
            }
        } else {
            RuntimeError::AppCrashed {
                exit_code: exit.exit_code,
            }
        }
    }

    /// How the container last ended, from its state when Docker still holds
    /// it and from its history otherwise.
    async fn last_exit(
        &self,
        container: &str,
        started_at: Instant,
        state: &ContainerState,
    ) -> ExitHistory {
        let mut exit_code = (state.status != "running").then_some(state.exit_code);
        let mut oom_killed = state.oom_killed;
        if exit_code.is_none() || (exit_code == Some(SIGKILL_EXIT_CODE) && !oom_killed) {
            let history = self.exit_history(container, started_at).await;
            exit_code = history.exit_code.or(exit_code);
            oom_killed |= history.oom_killed;
        }
        ExitHistory {
            exit_code,
            oom_killed,
        }
    }

    async fn exit_history(&self, container: &str, started_at: Instant) -> ExitHistory {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let since = now.saturating_sub(started_at.elapsed().as_secs());
        let command = CommandSpec::new("docker")
            .arg("events")
            .arg("--since")
            .arg(since.to_string())
            // `--until` excludes the current second, and a later value only
            // holds the stream open until then.
            .arg("--until")
            .arg((now + 1).to_string())
            .arg("--filter")
            .arg(format!("container={container}"))
            .arg("--filter")
            .arg("event=die")
            .arg("--filter")
            .arg("event=oom")
            .arg("--format")
            .arg(ExitEventRow::template())
            .timeout(EXIT_HISTORY_TIMEOUT);
        match self.run_within(&command, EXIT_HISTORY_TIMEOUT).await {
            Ok(output) if output.success => ExitHistory::parse(&output.stdout),
            Ok(output) => {
                debug!(status = ?output.code, "docker events exited without history");
                ExitHistory::default()
            }
            Err(error) => {
                debug!(%error, "docker events did not finish");
                ExitHistory::default()
            }
        }
    }
}

#[async_trait]
impl HealthChecker for DockerHealthChecker {
    async fn wait_until_ready(&self, request: &ReadinessRequest) -> Result<(), RuntimeError> {
        let deadline = request.started_at + request.timeout;
        let mut expected_restarts = request.expected_restarts;
        let mut progress = Progress::default();

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.inspect(&request.container, remaining).await {
                Ok(state) => {
                    let baseline = *expected_restarts.get_or_insert(state.restart_count);
                    if state.has_exited() || state.restart_count > baseline {
                        return Err(self.crash_error(request, &state).await);
                    }
                    progress.oom_killed = state.oom_killed;
                    progress.memory_limit_mb = state.memory_limit_mb();
                    match (state.status.as_str(), state.health.as_str()) {
                        (_, "unhealthy") => {
                            return Err(RuntimeError::Health(
                                "the HEALTHCHECK declared by the image reports unhealthy"
                                    .to_owned(),
                            ));
                        }
                        (_, "starting") => progress.healthcheck_starting = true,
                        ("running", _) => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            match self.probe(request, remaining).await {
                                ProbeOutcome::Answered(status) if status >= FIRST_SERVER_ERROR => {
                                    progress.last_server_error = Some(status);
                                }
                                ProbeOutcome::Answered(status)
                                    if HOST_CHECK_STATUSES.contains(&status) =>
                                {
                                    let remaining =
                                        deadline.saturating_duration_since(Instant::now());
                                    return self.check_host(request, remaining).await;
                                }
                                ProbeOutcome::Answered(_) => return Ok(()),
                                ProbeOutcome::NoAnswer => progress.no_answer = true,
                                ProbeOutcome::Unresolved => progress.unresolved = true,
                                ProbeOutcome::Inconclusive => progress.inconclusive = true,
                                ProbeOutcome::RouterUnavailable(reason) => {
                                    return Err(RuntimeError::Dependency(format!(
                                        "router container {} cannot run the readiness probe: {reason}",
                                        self.router_container
                                    )));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Err(error) => debug!(%error, "container state is not available yet"),
            }

            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(progress.verdict(request, &self.router_container));
            }
            sleep(
                request
                    .poll_interval(self.interval, now)
                    .max(MIN_POLL_INTERVAL)
                    .min(remaining),
            )
            .await;
        }
    }

    async fn wait_until_stable(&self, request: &StabilityRequest) -> Result<(), RuntimeError> {
        let until = request.started_at + request.window;
        loop {
            let remaining = until.saturating_duration_since(Instant::now());
            let inspected = self.inspect(&request.container, remaining).await;
            match &inspected {
                // Any end counts, code 0 included: a worker that is done
                // before the route switches has not started.
                Ok(state) if state.has_exited() || state.restart_count > 0 => {
                    let exit = self
                        .last_exit(&request.container, request.started_at, state)
                        .await;
                    return Err(RuntimeError::WorkerStartFailed {
                        process: request.process.clone(),
                        exit_code: exit.exit_code,
                        out_of_memory_limit_mb: exit
                            .oom_killed
                            .then(|| state.memory_limit_mb())
                            .flatten(),
                    });
                }
                Ok(_) => {}
                Err(error) => debug!(%error, "worker state is not available yet"),
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The last look decides: one that failed proves nothing.
                return inspected.map(|_| ());
            }
            sleep(self.interval.max(MIN_POLL_INTERVAL).min(remaining)).await;
        }
    }
}

fn probe_read_seconds(remaining: Duration) -> u64 {
    remaining
        .as_secs_f64()
        .ceil()
        .clamp(1.0, MAX_PROBE_READ_SECONDS as f64) as u64
}

#[derive(Debug, Default)]
struct Progress {
    last_server_error: Option<u16>,
    no_answer: bool,
    unresolved: bool,
    inconclusive: bool,
    healthcheck_starting: bool,
    oom_killed: bool,
    memory_limit_mb: Option<u64>,
}

impl Progress {
    /// The failure at the deadline. Blames the app only for what was observed
    /// about the app: a probe that could not reach it says nothing about it.
    fn verdict(&self, request: &ReadinessRequest, router_container: &str) -> RuntimeError {
        let waited_seconds = request.timeout.as_secs();
        let port = request.port;
        if self.oom_killed {
            RuntimeError::AppOutOfMemory {
                memory_limit_mb: self.memory_limit_mb,
            }
        } else if let Some(status) = self.last_server_error {
            RuntimeError::AppUnhealthy {
                port,
                status,
                waited_seconds,
            }
        } else if self.no_answer {
            RuntimeError::AppNotListening {
                port,
                waited_seconds,
            }
        } else if self.unresolved {
            RuntimeError::Dependency(format!(
                "router container {router_container} cannot resolve the workload; check that it is attached to the runtime network"
            ))
        } else if self.inconclusive {
            RuntimeError::Dependency(format!(
                "router container {router_container} returned an unrecognised readiness probe result"
            ))
        } else if self.healthcheck_starting {
            RuntimeError::Health(format!(
                "the HEALTHCHECK declared by the image was still starting after {waited_seconds} seconds"
            ))
        } else {
            RuntimeError::Timeout {
                operation: request.operation.to_owned(),
                seconds: waited_seconds,
            }
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
struct ContainerState {
    status: String,
    restart_count: u32,
    exit_code: i32,
    oom_killed: bool,
    health: String,
    memory_bytes: u64,
}

/// What `docker inspect` prints of a container for [`ContainerState`].
#[derive(Deserialize)]
struct StateRow {
    status: String,
    restart_count: u32,
    exit_code: i32,
    oom_killed: bool,
    /// `null` for a container without a HEALTHCHECK.
    health: Option<HealthRow>,
    memory: u64,
}

impl DockerRow for StateRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("status", Go::Path(".State.Status")),
        ("restart_count", Go::Path(".RestartCount")),
        ("exit_code", Go::Path(".State.ExitCode")),
        ("oom_killed", Go::Path(".State.OOMKilled")),
        ("health", Go::Path(".State.Health")),
        ("memory", Go::Path(".HostConfig.Memory")),
    ];
}

/// Docker's own health object; only its status is read, not the probe log.
#[derive(Deserialize)]
struct HealthRow {
    #[serde(rename = "Status")]
    status: String,
}

impl ContainerState {
    fn parse(stdout: &str) -> Option<Self> {
        let row = docker_json::row::<StateRow>(stdout).ok()?;
        Some(Self {
            status: row.status,
            restart_count: row.restart_count,
            exit_code: row.exit_code,
            oom_killed: row.oom_killed,
            health: row
                .health
                .map_or_else(|| NO_HEALTHCHECK.to_owned(), |health| health.status),
            memory_bytes: row.memory,
        })
    }

    /// Under the `unless-stopped` policy a crash shows up as `restarting`.
    fn has_exited(&self) -> bool {
        matches!(self.status.as_str(), "restarting" | "exited" | "dead")
    }

    fn memory_limit_mb(&self) -> Option<u64> {
        (self.memory_bytes > 0).then_some(self.memory_bytes / BYTES_PER_MB)
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
struct ExitHistory {
    exit_code: Option<i32>,
    oom_killed: bool,
}

/// One `die` or `oom` line of `docker events`. Only a `die` has an exit code.
#[derive(Deserialize)]
struct ExitEventRow {
    action: String,
    #[serde(default)]
    exit_code: String,
}

impl DockerRow for ExitEventRow {
    const FIELDS: &'static [(&'static str, Go)] = &[
        ("action", Go::Path(".Action")),
        ("exit_code", Go::event_attribute(EXIT_CODE_ATTRIBUTE)),
    ];
}

impl ExitHistory {
    /// A line that is not an event row is skipped, like any other action.
    fn parse(stdout: &str) -> Self {
        let mut history = Self::default();
        for event in docker_json::rows::<ExitEventRow>(stdout).filter_map(Result::ok) {
            match event.action.trim() {
                "oom" => history.oom_killed = true,
                "die" => history.exit_code = event.exit_code.trim().parse().ok(),
                _ => {}
            }
        }
        history
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum ProbeOutcome {
    /// The app replied with this status. The first reply to `/` is all that
    /// matters: the goal is "the app answers", and a redirect is not followed.
    Answered(u16),
    /// Nothing usable came back from the app's port.
    NoAnswer,
    /// The workload's name did not resolve from the router.
    Unresolved,
    /// The probe ended in a way this code does not recognise.
    Inconclusive,
    /// The router container cannot run the probe at all.
    RouterUnavailable(&'static str),
}

impl ProbeOutcome {
    /// A status line on stdout is an answer, whatever the exit code: the reply
    /// may have been cut off at its size limit or its time limit after the
    /// status arrived. Otherwise the exit code of the request script decides.
    /// The app wrote stdout, so nothing from it may reach a message.
    pub(super) fn classify(output: &ProcessOutput) -> Self {
        if let Some(status) = http_request::status(&output.stdout) {
            return Self::Answered(status);
        }
        match output.code {
            // Connected, but no HTTP status line came back.
            Some(EXIT_DONE | EXIT_NO_CONNECTION) => Self::NoAnswer,
            Some(EXIT_UNRESOLVED) => Self::Unresolved,
            Some(EXIT_TOOL_MISSING | EXIT_NOT_EXECUTABLE) => {
                Self::RouterUnavailable("nc, getent, or timeout is missing from its image")
            }
            // The script never exits with 1, so only `docker exec` itself can.
            // Its stderr tells a missing router from other Docker failures.
            Some(EXIT_DOCKER_EXEC_FAILED)
                if output
                    .stderr
                    .lines()
                    .any(|line| line.starts_with("Error response from daemon")) =>
            {
                Self::RouterUnavailable("the container is missing or not running")
            }
            _ => Self::Inconclusive,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exited(code: i32, stdout: &str) -> ProcessOutput {
        ProcessOutput {
            success: code == 0,
            code: Some(code),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    // Characterization of the probe against real servers, run on 2026-11-30
    // from caddy:2.11.9-alpine and caddy:2.11.3-alpine (BusyBox v1.37.0) with
    // the request script, next to the `wget` probe it replaced. Each case gives
    // the exit code and stdout of the script, and the outcome `wget` produced
    // for the same server.
    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nServer: Caddy\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const REDIRECT: &str = "HTTP/1.1 302 Found\r\nLocation: http://outside.invalid/\r\nServer: Caddy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain; charset=utf-8\r\nServer: Caddy\r\nContent-Length: 49\r\nConnection: close\r\n\r\nBlocked request. This host (\"x\") is not allowed.";
    const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain; charset=utf-8\r\nServer: Caddy\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope";
    const SERVER_ERROR: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nServer: Caddy\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom";
    /// A body past the size limit: `head` stops reading, `nc` dies of SIGPIPE,
    /// and the script exits 4 after the status line arrived.
    const CUT_OFF: &str = "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: 20001\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nxxxxxxxx";

    #[test]
    fn an_app_that_replies_is_an_answer_with_its_status() {
        for (code, stdout, status) in [
            (0, OK, 200),
            (
                0,
                "HTTP/1.1 204 No Content\r\nServer: Caddy\r\nConnection: close\r\n\r\n",
                204,
            ),
            // Not followed, as `wget` in proxy mode reported the first one.
            (0, REDIRECT, 302),
            (0, FORBIDDEN, 403),
            (0, NOT_FOUND, 404),
            (0, SERVER_ERROR, 500),
            (
                0,
                "HTTP/1.1 503 Service Unavailable\r\nX-Spoof: HTTP/1.1 200 OK\r\n\r\n",
                503,
            ),
            (4, CUT_OFF, 200),
            // Headers sent, then the connection held open until `timeout`.
            (4, "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n", 200),
        ] {
            assert_eq!(
                ProbeOutcome::classify(&exited(code, stdout)),
                ProbeOutcome::Answered(status),
                "{stdout:?}"
            );
        }
    }

    #[test]
    fn no_reply_from_the_port_is_no_answer() {
        for (code, stdout) in [
            // Connection refused (`wget: can't connect to remote host`).
            (4, ""),
            // Accepted, then silent until `timeout` (`wget: download timed out`).
            (4, ""),
            // Unreachable address (`wget: download timed out`).
            (4, ""),
            // Accepted and closed without a reply (`wget: error getting response`).
            (0, ""),
            // Not HTTP (`wget: error getting response`).
            (0, "garbage\n"),
        ] {
            assert_eq!(
                ProbeOutcome::classify(&exited(code, stdout)),
                ProbeOutcome::NoAnswer,
                "{code} {stdout:?}"
            );
        }
    }

    #[test]
    fn an_unresolvable_name_is_not_blamed_on_the_app() {
        assert_eq!(
            ProbeOutcome::classify(&exited(EXIT_UNRESOLVED, "")),
            ProbeOutcome::Unresolved
        );
    }

    #[test]
    fn a_broken_router_is_not_blamed_on_the_app() {
        for code in [EXIT_TOOL_MISSING, EXIT_NOT_EXECUTABLE] {
            assert!(matches!(
                ProbeOutcome::classify(&exited(code, "")),
                ProbeOutcome::RouterUnavailable(_)
            ));
        }

        // `docker exec` against a missing or stopped router, exit code 1.
        for stderr in [
            "Error response from daemon: No such container: router\n",
            "Error response from daemon: container a9b65f is not running\n",
        ] {
            let output = ProcessOutput {
                success: false,
                code: Some(EXIT_DOCKER_EXEC_FAILED),
                stdout: String::new(),
                stderr: stderr.to_owned(),
            };
            assert_eq!(
                ProbeOutcome::classify(&output),
                ProbeOutcome::RouterUnavailable("the container is missing or not running")
            );
        }
    }

    #[test]
    fn an_app_cannot_impersonate_a_docker_error() {
        let output = exited(0, "Error response from daemon\n");

        assert_eq!(ProbeOutcome::classify(&output), ProbeOutcome::NoAnswer);
    }

    #[test]
    fn unknown_probe_output_stays_inconclusive() {
        for output in [
            ProcessOutput {
                success: false,
                code: Some(EXIT_DOCKER_EXEC_FAILED),
                stdout: String::new(),
                stderr: "Cannot connect to the Docker daemon\n".to_owned(),
            },
            exited(2, ""),
            ProcessOutput {
                success: false,
                code: None,
                stdout: String::new(),
                stderr: String::new(),
            },
        ] {
            assert_eq!(ProbeOutcome::classify(&output), ProbeOutcome::Inconclusive);
        }
    }

    #[test]
    fn parses_the_state_docker_prints_for_a_crash_loop() {
        let state = ContainerState::parse(
            r#"{"status":"restarting","restart_count":3,"exit_code":137,"oom_killed":true,"health":null,"memory":16777216}"#,
        )
        .expect("state");

        assert!(state.has_exited());
        assert_eq!(state.exit_code, 137);
        assert!(state.oom_killed);
        assert_eq!(state.memory_limit_mb(), Some(16));
    }

    #[test]
    fn a_container_without_a_memory_limit_has_none_to_report() {
        let state = ContainerState::parse(
            r#"{"status":"running","restart_count":0,"exit_code":0,"oom_killed":false,"health":null,"memory":0}"#,
        )
        .expect("state");

        assert!(!state.has_exited());
        assert_eq!(state.memory_limit_mb(), None);
    }

    #[test]
    fn unknown_state_output_is_rejected() {
        assert_eq!(ContainerState::parse("running\n"), None);
        assert_eq!(ContainerState::parse(r#"{"status":"running"}"#), None);
    }

    #[test]
    fn exit_history_keeps_the_last_exit_and_any_oom() {
        assert_eq!(
            ExitHistory::parse(
                "{\"action\":\"oom\",\"exit_code\":\"\"}\n\
                 {\"action\":\"die\",\"exit_code\":\"137\"}\n\
                 {\"action\":\"die\",\"exit_code\":\"3\"}\n"
            ),
            ExitHistory {
                exit_code: Some(3),
                oom_killed: true,
            }
        );
    }

    /// Captured from Docker 29.10.0 on 2026-11-30 with the template
    /// `StateRow::template()` builds: a container without a HEALTHCHECK and a
    /// 64 MiB limit, one with a passing HEALTHCHECK, and one the OOM killer
    /// ended.
    const CAPTURED_STATES: [&str; 3] = [
        r#"{"status":"running","restart_count":0,"exit_code":0,"oom_killed":false,"health":null,"memory":67108864}"#,
        r#"{"status":"running","restart_count":0,"exit_code":0,"oom_killed":false,"health":{"Status":"healthy","FailingStreak":0,"Log":[{"Start":"2026-11-30T19:27:55.805090636+07:00","End":"2026-11-30T19:27:55.880308441+07:00","ExitCode":0,"Output":""},{"Start":"2026-11-30T19:27:56.881563262+07:00","End":"2026-11-30T19:27:56.957678921+07:00","ExitCode":0,"Output":""},{"Start":"2026-11-30T19:27:57.958218723+07:00","End":"2026-11-30T19:27:58.04817398+07:00","ExitCode":0,"Output":""},{"Start":"2026-11-30T19:27:59.049204993+07:00","End":"2026-11-30T19:27:59.132232473+07:00","ExitCode":0,"Output":""},{"Start":"2026-11-30T19:28:00.132851386+07:00","End":"2026-11-30T19:28:00.217407993+07:00","ExitCode":0,"Output":""}]},"memory":0}"#,
        r#"{"status":"exited","restart_count":0,"exit_code":137,"oom_killed":true,"health":null,"memory":8388608}"#,
    ];

    #[test]
    fn every_template_prints_the_keys_its_row_reads() {
        docker_json::assert_template_keys::<StateRow>();
        docker_json::assert_template_keys::<ExitEventRow>();
    }

    #[test]
    fn reads_the_states_docker_prints() {
        let [plain, healthy, oom] = CAPTURED_STATES.map(ContainerState::parse);

        assert_eq!(
            plain,
            Some(ContainerState {
                status: "running".to_owned(),
                restart_count: 0,
                exit_code: 0,
                oom_killed: false,
                health: NO_HEALTHCHECK.to_owned(),
                memory_bytes: 67_108_864,
            })
        );
        assert_eq!(healthy.expect("healthy").health, "healthy");
        let oom = oom.expect("oom");
        assert!(oom.has_exited() && oom.oom_killed);
        assert_eq!((oom.exit_code, oom.memory_limit_mb()), (137, Some(8)));
    }

    /// Captured from Docker 29.10.0 on 2026-11-30 with the template
    /// `ExitEventRow::template()` builds: a container that exited with 3, then
    /// one the OOM killer ended. An `oom` event has no exit code.
    const CAPTURED_EVENTS: &str = "{\"action\":\"die\",\"exit_code\":\"3\"}\n\
        {\"action\":\"oom\",\"exit_code\":\"\"}\n\
        {\"action\":\"die\",\"exit_code\":\"137\"}\n";

    #[test]
    fn reads_the_exit_events_docker_prints() {
        assert_eq!(
            ExitHistory::parse(CAPTURED_EVENTS),
            ExitHistory {
                exit_code: Some(137),
                oom_killed: true,
            }
        );
    }
}
