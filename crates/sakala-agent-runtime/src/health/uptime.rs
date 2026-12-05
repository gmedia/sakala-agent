//! The uptime probe: the readiness request, sent once to a running web
//! replica, and how the replicas' answers make one result per deployment.
//!
//! It is the same `GET /` from the router container as the readiness probe
//! (see [`http_request`]), with `Host: container:port`, a 5 second read
//! timeout, and the same rule: a status below 500 means the app answers. Only
//! the User-Agent differs, `sakala-uptime`, so the request can be told apart
//! in the app's own logs. Because it goes from inside the router container
//! straight to the replica's port, it never passes through the router's HTTP
//! server and is never counted as a visit for idle sleep.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use sakala_agent_protocol::{
    MAX_HTTP_STATUS, MIN_HTTP_STATUS, WorkloadProbe, WorkloadProbeFailure, WorkloadProbeOutcome,
};
use time::OffsetDateTime;
use tokio::time::{Instant, timeout};
use tracing::debug;
use uuid::Uuid;

use super::{
    docker::{
        FIRST_SERVER_ERROR, MAX_PROBE_READ_SECONDS, PROBE_ACCEPT, PROBE_PROCESS_GRACE, ProbeOutcome,
    },
    http_request::{self, RequestHeaders, UPTIME_USER_AGENT},
};
use crate::{NullOutputSink, ProcessRunner};

/// How long one uptime probe may run at most: its read timeout, then the
/// grace that lets the request's own `timeout` end it before it is killed.
pub const UPTIME_PROBE_MAX_DURATION: Duration =
    Duration::from_secs(MAX_PROBE_READ_SECONDS).saturating_add(PROBE_PROCESS_GRACE);

/// What one probe of one replica found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UptimeCheck {
    /// The app answered with this status.
    Answered(u16),
    /// The app did not answer.
    Failed(WorkloadProbeFailure),
    /// The probe could not say anything about the app: `docker exec` failed,
    /// a tool is missing from the router, or the router is missing.
    Inconclusive,
}

/// One probe of one replica.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UptimeProbe {
    pub check: UptimeCheck,
    pub checked_at: OffsetDateTime,
    pub duration: Duration,
}

/// Sends uptime probes from the router container.
pub struct UptimeProber {
    runner: Arc<dyn ProcessRunner>,
    router_container: String,
}

impl UptimeProber {
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>, router_container: String) -> Self {
        Self {
            runner,
            router_container,
        }
    }

    /// Probes one replica once, by its container name and port.
    pub async fn probe_once(&self, container: &str, port: u16) -> UptimeProbe {
        let checked_at = OffsetDateTime::now_utc();
        let started = Instant::now();
        let command = http_request::command(
            &self.router_container,
            container,
            port,
            &RequestHeaders {
                host: &format!("{container}:{port}"),
                accept: PROBE_ACCEPT,
                user_agent: UPTIME_USER_AGENT,
            },
            MAX_PROBE_READ_SECONDS,
        )
        .timeout(UPTIME_PROBE_MAX_DURATION);
        let output = timeout(
            UPTIME_PROBE_MAX_DURATION,
            self.runner.run(&command, &NullOutputSink),
        )
        .await;
        let duration = started.elapsed();
        let check = match output {
            Ok(Ok(output)) => classify(ProbeOutcome::classify(&output), duration),
            Ok(Err(error)) => {
                debug!(%error, container, "uptime probe process did not finish");
                UptimeCheck::Inconclusive
            }
            Err(_) => {
                debug!(container, "uptime probe process did not finish in time");
                UptimeCheck::Inconclusive
            }
        };
        UptimeProbe {
            check,
            checked_at,
            duration,
        }
    }
}

/// The readiness outcome as an uptime check. No answer within the read
/// timeout is a timeout; an earlier one is a connection that failed.
///
/// A status line whose code is not an HTTP status (`httparse` takes any
/// three digits, so `000`, `042`, or `999`) is no HTTP answer at all. It is
/// judged like a reply without a status line, which readiness calls "no
/// answer": `down` with `no_connection` and no status. Dropping it instead
/// would let an app that only ever answers that way stay unmonitored.
fn classify(outcome: ProbeOutcome, duration: Duration) -> UptimeCheck {
    match outcome {
        ProbeOutcome::Answered(status) if (MIN_HTTP_STATUS..=MAX_HTTP_STATUS).contains(&status) => {
            UptimeCheck::Answered(status)
        }
        ProbeOutcome::Answered(_) => UptimeCheck::Failed(WorkloadProbeFailure::NoConnection),
        ProbeOutcome::NoAnswer if duration >= Duration::from_secs(MAX_PROBE_READ_SECONDS) => {
            UptimeCheck::Failed(WorkloadProbeFailure::Timeout)
        }
        ProbeOutcome::NoAnswer => UptimeCheck::Failed(WorkloadProbeFailure::NoConnection),
        ProbeOutcome::Unresolved => UptimeCheck::Failed(WorkloadProbeFailure::Unresolved),
        ProbeOutcome::Inconclusive | ProbeOutcome::RouterUnavailable(_) => {
            UptimeCheck::Inconclusive
        }
    }
}

/// One probe of one replica, with the deployment it belongs to.
#[derive(Clone, Copy, Debug)]
pub struct ReplicaProbe {
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    pub probe: UptimeProbe,
}

/// One result per deployment: `up` when any replica answered below 500,
/// otherwise `down` from the first replica that failed. A deployment whose
/// every probe was inconclusive is left out.
#[must_use]
pub fn deployment_probes(replicas: &[ReplicaProbe]) -> Vec<WorkloadProbe> {
    let mut per_deployment = BTreeMap::<(Uuid, Uuid), Vec<UptimeProbe>>::new();
    for replica in replicas {
        per_deployment
            .entry((replica.project_id, replica.deployment_id))
            .or_default()
            .push(replica.probe);
    }
    per_deployment
        .into_iter()
        .filter_map(|((project_id, deployment_id), probes)| {
            let decided = probes
                .iter()
                .find(|probe| {
                    matches!(probe.check, UptimeCheck::Answered(status) if status < FIRST_SERVER_ERROR)
                })
                .or_else(|| {
                    probes
                        .iter()
                        .find(|probe| probe.check != UptimeCheck::Inconclusive)
                })?;
            let (outcome, status_code, failure) = match decided.check {
                UptimeCheck::Answered(status) if status < FIRST_SERVER_ERROR => {
                    (WorkloadProbeOutcome::Up, Some(status), None)
                }
                UptimeCheck::Answered(status) => (
                    WorkloadProbeOutcome::Down,
                    Some(status),
                    Some(WorkloadProbeFailure::Http5xx),
                ),
                UptimeCheck::Failed(failure) => (WorkloadProbeOutcome::Down, None, Some(failure)),
                UptimeCheck::Inconclusive => return None,
            };
            Some(WorkloadProbe {
                project_id,
                deployment_id,
                checked_at: decided.checked_at,
                outcome,
                status_code,
                failure,
                duration_ms: u64::try_from(decided.duration.as_millis()).unwrap_or(u64::MAX),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::{CommandSpec, ProcessOutput, ProcessOutputSink, RuntimeError};

    use super::*;

    fn probe(check: UptimeCheck) -> UptimeProbe {
        UptimeProbe {
            check,
            checked_at: OffsetDateTime::UNIX_EPOCH,
            duration: Duration::from_millis(12),
        }
    }

    fn replica(deployment: Uuid, check: UptimeCheck) -> ReplicaProbe {
        ReplicaProbe {
            project_id: Uuid::nil(),
            deployment_id: deployment,
            probe: probe(check),
        }
    }

    #[test]
    fn a_deployment_is_up_when_any_replica_answers_below_500() {
        let deployment = Uuid::new_v4();
        let probes = deployment_probes(&[
            replica(deployment, UptimeCheck::Answered(502)),
            replica(deployment, UptimeCheck::Answered(404)),
            replica(
                deployment,
                UptimeCheck::Failed(WorkloadProbeFailure::Timeout),
            ),
        ]);

        assert_eq!(probes.len(), 1, "one item per deployment");
        assert_eq!(probes[0].outcome, WorkloadProbeOutcome::Up);
        assert_eq!(probes[0].status_code, Some(404));
        assert_eq!(probes[0].failure, None);
        assert_eq!(probes[0].duration_ms, 12);
        assert!(probes[0].is_consistent());
    }

    #[test]
    fn a_deployment_is_down_with_the_first_failure_of_its_replicas() {
        let server_error = Uuid::new_v4();
        let unreachable = Uuid::new_v4();
        let probes = deployment_probes(&[
            replica(server_error, UptimeCheck::Inconclusive),
            replica(server_error, UptimeCheck::Answered(503)),
            replica(
                unreachable,
                UptimeCheck::Failed(WorkloadProbeFailure::NoConnection),
            ),
        ]);

        let by_deployment = |deployment| {
            probes
                .iter()
                .find(|probe| probe.deployment_id == deployment)
                .expect("listed")
        };
        let server_error = by_deployment(server_error);
        assert_eq!(server_error.outcome, WorkloadProbeOutcome::Down);
        assert_eq!(server_error.status_code, Some(503));
        assert_eq!(server_error.failure, Some(WorkloadProbeFailure::Http5xx));
        let unreachable = by_deployment(unreachable);
        assert_eq!(unreachable.status_code, None);
        assert_eq!(
            unreachable.failure,
            Some(WorkloadProbeFailure::NoConnection)
        );
        assert!(probes.iter().all(WorkloadProbe::is_consistent));
    }

    #[test]
    fn an_inconclusive_deployment_is_left_out() {
        assert!(
            deployment_probes(&[replica(Uuid::new_v4(), UptimeCheck::Inconclusive)]).is_empty()
        );
    }

    #[test]
    fn no_answer_within_the_read_timeout_is_a_timeout() {
        let read_timeout = Duration::from_secs(MAX_PROBE_READ_SECONDS);
        assert_eq!(
            classify(ProbeOutcome::NoAnswer, read_timeout),
            UptimeCheck::Failed(WorkloadProbeFailure::Timeout)
        );
        assert_eq!(
            classify(ProbeOutcome::NoAnswer, Duration::from_millis(30)),
            UptimeCheck::Failed(WorkloadProbeFailure::NoConnection)
        );
        assert_eq!(
            classify(ProbeOutcome::Unresolved, Duration::ZERO),
            UptimeCheck::Failed(WorkloadProbeFailure::Unresolved)
        );
        for outcome in [
            ProbeOutcome::Inconclusive,
            ProbeOutcome::RouterUnavailable("nc, getent, or timeout is missing from its image"),
        ] {
            assert_eq!(classify(outcome, Duration::ZERO), UptimeCheck::Inconclusive);
        }
    }

    /// Answers every command with one scripted output and keeps the commands.
    struct Scripted {
        output: ProcessOutput,
        commands: std::sync::Mutex<Vec<CommandSpec>>,
    }

    #[async_trait::async_trait]
    impl ProcessRunner for Scripted {
        async fn run(
            &self,
            spec: &CommandSpec,
            _sink: &dyn ProcessOutputSink,
        ) -> Result<ProcessOutput, RuntimeError> {
            self.commands.lock().expect("commands").push(spec.clone());
            Ok(self.output.clone())
        }
    }

    fn scripted(code: i32, stdout: &str, stderr: &str) -> Arc<Scripted> {
        Arc::new(Scripted {
            output: ProcessOutput {
                success: code == 0,
                code: Some(code),
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
            },
            commands: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// The request goes from the router straight to the replica's port with
    /// `Host: container:port` and the `sakala-uptime` User-Agent: never to the
    /// router's own listener, so it cannot move the counters idle sleep reads.
    #[tokio::test]
    async fn the_probe_is_the_readiness_request_with_its_own_user_agent() {
        let runner = scripted(0, "HTTP/1.1 200 OK\r\n\r\n", "");
        let prober = UptimeProber::new(runner.clone(), "sakala-caddy".to_owned());

        let probe = prober.probe_once("sakala-app-ff66ed4a-r0", 3000).await;

        assert_eq!(probe.check, UptimeCheck::Answered(200));
        let commands = runner.commands.lock().expect("commands");
        let arguments = commands[0]
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(arguments[..2], ["exec", "sakala-caddy"]);
        assert_eq!(
            arguments[5..],
            [
                "sh",
                "sakala-app-ff66ed4a-r0:3000",
                "*/*",
                "sakala-app-ff66ed4a-r0",
                "3000",
                "5",
                "4096",
                "sakala-uptime"
            ]
        );
        assert_eq!(commands[0].timeout, Some(UPTIME_PROBE_MAX_DURATION));
    }

    /// `httparse` reads any three digits as a status; one outside 100 to 599
    /// is no HTTP answer and never reaches the heartbeat as a status.
    #[tokio::test]
    async fn a_status_that_is_not_http_is_no_answer() {
        for reply in [
            "HTTP/1.1 999 Whatever\r\n\r\n",
            "HTTP/1.1 042 Answer\r\n\r\n",
            "HTTP/1.1 000 Zero\r\n\r\n",
        ] {
            let prober = UptimeProber::new(scripted(0, reply, ""), "sakala-caddy".to_owned());
            let probe = prober.probe_once("sakala-app", 3000).await;
            assert_eq!(
                probe.check,
                UptimeCheck::Failed(WorkloadProbeFailure::NoConnection),
                "{reply:?}"
            );
            let items = deployment_probes(&[ReplicaProbe {
                project_id: Uuid::nil(),
                deployment_id: Uuid::nil(),
                probe,
            }]);
            assert_eq!(items[0].outcome, WorkloadProbeOutcome::Down);
            assert_eq!(items[0].status_code, None);
            assert!(items[0].is_consistent());
        }
        for edge in ["HTTP/1.1 100 Continue\r\n\r\n", "HTTP/1.1 599 Edge\r\n\r\n"] {
            let prober = UptimeProber::new(scripted(0, edge, ""), "sakala-caddy".to_owned());
            assert!(matches!(
                prober.probe_once("sakala-app", 3000).await.check,
                UptimeCheck::Answered(_)
            ));
        }
    }

    #[tokio::test]
    async fn a_router_that_cannot_run_the_probe_is_inconclusive() {
        for runner in [
            scripted(127, "", ""),
            scripted(
                1,
                "",
                "Error response from daemon: No such container: sakala-caddy",
            ),
        ] {
            let prober = UptimeProber::new(runner, "sakala-caddy".to_owned());
            assert_eq!(
                prober.probe_once("sakala-app", 3000).await.check,
                UptimeCheck::Inconclusive
            );
        }
    }

    #[tokio::test]
    async fn a_server_error_and_a_refused_port_are_failures() {
        let prober = UptimeProber::new(
            scripted(0, "HTTP/1.1 500 Internal Server Error\r\n\r\n", ""),
            "sakala-caddy".to_owned(),
        );
        assert_eq!(
            prober.probe_once("sakala-app", 3000).await.check,
            UptimeCheck::Answered(500)
        );
        let prober = UptimeProber::new(scripted(4, "", ""), "sakala-caddy".to_owned());
        assert_eq!(
            prober.probe_once("sakala-app", 3000).await.check,
            UptimeCheck::Failed(WorkloadProbeFailure::NoConnection)
        );
    }
}
