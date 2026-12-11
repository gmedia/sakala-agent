//! One round of uptime probes (`RuntimeExecutor::probe_workloads`) against a
//! scripted Docker CLI: which replicas are probed, how their answers become
//! one result per deployment, and how the round keeps to its bounds.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::ports::{
    ReconcileWorkloadRequest, RuntimeExecutionError, RuntimeExecutor, RuntimeReporter,
};
use sakala_agent_protocol::{
    DeploymentEvent, DeploymentLog, DesiredWorkloadState, WorkloadProbe, WorkloadProbeFailure,
    WorkloadProbeOutcome,
};
use sakala_agent_runtime::{
    CommandSpec, DockerRuntimeConfig, DockerRuntimeExecutor, ProcessOutput, ProcessOutputSink,
    ProcessRunner, RuntimeError,
};
use serde_json::json;
use tempfile::TempDir;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ROUTER: &str = "sakala-caddy";
const APP_PORT: &str = "3000";
/// Position of the container name among the arguments of the probe's
/// `docker exec`, after `exec <router> sh -c <script> sh <host> <accept>`.
const EXEC_CONTAINER_ARGUMENT: usize = 8;
const EXEC_HOST_ARGUMENT: usize = 6;
const EXEC_USER_AGENT_ARGUMENT: usize = 12;
/// Old enough to be probed.
const RUNNING_FOR: time::Duration = time::Duration::minutes(5);
const ROUND_DEADLINE: Duration = Duration::from_secs(60);
const WAIT: Duration = Duration::from_secs(5);
/// Length of the container IDs `docker ps` prints.
const SHORT_ID_LENGTH: usize = 12;

/// One running container as `docker ps` and `docker inspect` describe it.
#[derive(Clone)]
struct Container {
    id: String,
    name: String,
    project_id: Uuid,
    deployment_id: Uuid,
    started_at: OffsetDateTime,
    process: Option<&'static str>,
    role: Option<&'static str>,
    /// Docker is restarting it after a crash; it still says `running`.
    restarting: bool,
}

impl Container {
    fn web(name: &str, project_id: Uuid, deployment_id: Uuid) -> Self {
        Self {
            id: Uuid::new_v4().simple().to_string()[..SHORT_ID_LENGTH].to_owned(),
            name: name.to_owned(),
            project_id,
            deployment_id,
            started_at: OffsetDateTime::now_utc() - RUNNING_FOR,
            process: None,
            role: None,
            restarting: false,
        }
    }
}

/// What the probe of one container answers.
#[derive(Clone)]
struct Reply {
    code: i32,
    stdout: &'static str,
    stderr: &'static str,
    delay: Duration,
}

const OK: Reply = Reply {
    code: 0,
    stdout: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
    stderr: "",
    delay: Duration::ZERO,
};
const SERVER_ERROR: Reply = Reply {
    code: 0,
    stdout: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
    stderr: "",
    delay: Duration::ZERO,
};
const REFUSED: Reply = Reply {
    code: 4,
    stdout: "",
    stderr: "",
    delay: Duration::ZERO,
};
const UNRESOLVED: Reply = Reply {
    code: 3,
    stdout: "",
    stderr: "",
    delay: Duration::ZERO,
};
const ROUTER_MISSING: Reply = Reply {
    code: 1,
    stdout: "",
    stderr: "Error response from daemon: No such container: sakala-caddy",
    delay: Duration::ZERO,
};

struct ScriptedDocker {
    containers: Vec<Container>,
    replies: HashMap<String, Reply>,
    execs: Mutex<Vec<Vec<String>>>,
    running: AtomicUsize,
    most_running: AtomicUsize,
    /// Holds the workload lookup of a command of the project until notified.
    lookup_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl ScriptedDocker {
    fn new(containers: Vec<Container>, replies: &[(&str, Reply)]) -> Self {
        Self {
            containers,
            replies: replies
                .iter()
                .map(|(name, reply)| ((*name).to_owned(), reply.clone()))
                .collect(),
            execs: Mutex::new(Vec::new()),
            running: AtomicUsize::new(0),
            most_running: AtomicUsize::new(0),
            lookup_gate: None,
        }
    }

    fn probed(&self) -> Vec<String> {
        let mut probed = self
            .execs
            .lock()
            .expect("execs")
            .iter()
            .map(|args| args[EXEC_CONTAINER_ARGUMENT].clone())
            .collect::<Vec<_>>();
        probed.sort();
        probed
    }
}

fn ok(stdout: String) -> ProcessOutput {
    ProcessOutput {
        success: true,
        code: Some(0),
        stdout,
        stderr: String::new(),
    }
}

#[async_trait]
impl ProcessRunner for ScriptedDocker {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let args = spec
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let has = |needle: &str| args.iter().any(|argument| argument.contains(needle));
        match args.first().map(String::as_str) {
            Some("exec") => {
                self.execs.lock().expect("execs").push(args.clone());
                let reply = self
                    .replies
                    .get(&args[EXEC_CONTAINER_ARGUMENT])
                    .cloned()
                    .unwrap_or(OK);
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_running.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(reply.delay).await;
                self.running.fetch_sub(1, Ordering::SeqCst);
                Ok(ProcessOutput {
                    success: reply.code == 0,
                    code: Some(reply.code),
                    stdout: reply.stdout.to_owned(),
                    stderr: reply.stderr.to_owned(),
                })
            }
            Some("ps") => {
                if has("dev.sakala.project-id=")
                    && let Some((entered, release)) = &self.lookup_gate
                {
                    entered.notify_one();
                    release.notified().await;
                }
                let rows = self
                    .containers
                    .iter()
                    .map(|container| {
                        let mut row = json!({
                            "id": container.id,
                            "status": "Up 5 minutes",
                            "names": container.name,
                            "port": APP_PORT,
                            "domain": "portfolio.run.sakala.localhost",
                            "project_id": container.project_id.to_string(),
                            "deployment_id": container.deployment_id.to_string(),
                        });
                        if let Some(process) = container.process {
                            row["workload_kind"] = json!("worker");
                            row["process"] = json!(process);
                        }
                        if let Some(role) = container.role {
                            row["role"] = json!(role);
                        }
                        row.to_string()
                    })
                    .collect::<Vec<_>>();
                Ok(ok(rows.join("\n")))
            }
            Some("inspect") if has(".State.StartedAt") => {
                let rows = self
                    .containers
                    .iter()
                    .filter(|container| args.contains(&container.id))
                    .map(|container| {
                        json!({
                            "id": format!("{}{}", container.id, "f".repeat(52)),
                            "running": true,
                            "restarting": container.restarting,
                            "started_at": container.started_at.format(&Rfc3339).expect("RFC 3339"),
                        })
                        .to_string()
                    })
                    .collect::<Vec<_>>();
                Ok(ok(rows.join("\n")))
            }
            _ => Ok(ok(String::new())),
        }
    }
}

fn executor(temp: &TempDir, docker: &Arc<ScriptedDocker>) -> DockerRuntimeExecutor {
    DockerRuntimeExecutor::with_runner(
        DockerRuntimeConfig {
            caddy_container: ROUTER.to_owned(),
            workspace_root: temp.path().join("builds"),
            caddy_sites_dir: temp.path().join("sites"),
            ..DockerRuntimeConfig::default()
        },
        Arc::clone(docker) as _,
    )
}

fn result_of(probes: &[WorkloadProbe], deployment_id: Uuid) -> Option<&WorkloadProbe> {
    probes
        .iter()
        .find(|probe| probe.deployment_id == deployment_id)
}

#[tokio::test]
async fn one_result_per_web_deployment_judged_like_readiness() {
    let temp = TempDir::new().expect("temp directory");
    let replicated = (Uuid::new_v4(), Uuid::new_v4());
    let refused = (Uuid::new_v4(), Uuid::new_v4());
    let gone = (Uuid::new_v4(), Uuid::new_v4());
    let no_router = (Uuid::new_v4(), Uuid::new_v4());
    let booting = (Uuid::new_v4(), Uuid::new_v4());
    let crash_looping = (Uuid::new_v4(), Uuid::new_v4());
    let docker = Arc::new(ScriptedDocker::new(
        vec![
            Container::web("replicated-r0", replicated.0, replicated.1),
            Container::web("replicated-r1", replicated.0, replicated.1),
            Container {
                process: Some("queue"),
                ..Container::web("replicated-queue", replicated.0, replicated.1)
            },
            Container {
                role: Some("job"),
                ..Container::web("replicated-job", replicated.0, replicated.1)
            },
            Container::web("refused", refused.0, refused.1),
            Container::web("gone", gone.0, gone.1),
            Container::web("no-router", no_router.0, no_router.1),
            Container {
                started_at: OffsetDateTime::now_utc() - time::Duration::seconds(5),
                ..Container::web("booting", booting.0, booting.1)
            },
            Container {
                restarting: true,
                ..Container::web("crash-looping", crash_looping.0, crash_looping.1)
            },
        ],
        &[
            ("replicated-r0", SERVER_ERROR),
            ("replicated-r1", OK),
            ("refused", REFUSED),
            ("gone", UNRESOLVED),
            ("no-router", ROUTER_MISSING),
        ],
    ));
    let executor = executor(&temp, &docker);

    let probes = executor
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");

    assert_eq!(
        docker.probed(),
        [
            "gone",
            "no-router",
            "refused",
            "replicated-r0",
            "replicated-r1"
        ],
        "no worker, no one-off, no replica younger than 30 seconds, none Docker is restarting"
    );
    assert_eq!(probes.len(), 3, "{probes:?}");
    let up = result_of(&probes, replicated.1).expect("one item for both replicas");
    assert_eq!(up.outcome, WorkloadProbeOutcome::Up);
    assert_eq!(up.status_code, Some(200));
    assert_eq!(up.failure, None);
    let refused = result_of(&probes, refused.1).expect("listed");
    assert_eq!(refused.outcome, WorkloadProbeOutcome::Down);
    assert_eq!(refused.failure, Some(WorkloadProbeFailure::NoConnection));
    assert_eq!(refused.status_code, None);
    let gone = result_of(&probes, gone.1).expect("listed");
    assert_eq!(gone.failure, Some(WorkloadProbeFailure::Unresolved));
    assert!(result_of(&probes, no_router.1).is_none(), "inconclusive");
    assert!(result_of(&probes, booting.1).is_none(), "too young");
    assert!(
        result_of(&probes, crash_looping.1).is_none(),
        "a crash loop is a crash, not a probe result"
    );
    assert!(probes.iter().all(WorkloadProbe::is_consistent));

    let execs = docker.execs.lock().expect("execs");
    for exec in execs.iter() {
        assert_eq!(exec[1], ROUTER);
        assert_eq!(
            exec[EXEC_HOST_ARGUMENT],
            format!("{}:{APP_PORT}", exec[EXEC_CONTAINER_ARGUMENT])
        );
        assert_eq!(exec[EXEC_USER_AGENT_ARGUMENT], "sakala-uptime");
    }
}

#[tokio::test]
async fn a_failing_replica_alone_makes_its_deployment_down_with_the_status() {
    let temp = TempDir::new().expect("temp directory");
    let failing = (Uuid::new_v4(), Uuid::new_v4());
    let docker = Arc::new(ScriptedDocker::new(
        vec![
            Container::web("failing-r0", failing.0, failing.1),
            Container::web("failing-r1", failing.0, failing.1),
        ],
        &[("failing-r0", SERVER_ERROR), ("failing-r1", REFUSED)],
    ));

    let probes = executor(&temp, &docker)
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");

    let down = result_of(&probes, failing.1).expect("listed");
    assert_eq!(down.outcome, WorkloadProbeOutcome::Down);
    assert_eq!(down.status_code, Some(500));
    assert_eq!(down.failure, Some(WorkloadProbeFailure::Http5xx));
}

#[tokio::test]
async fn at_most_four_probes_run_at_once() {
    const DEPLOYMENTS: usize = 10;
    const MAX_PARALLEL_PROBES: usize = 4;
    let temp = TempDir::new().expect("temp directory");
    let containers = (0..DEPLOYMENTS)
        .map(|index| Container::web(&format!("app-{index}"), Uuid::new_v4(), Uuid::new_v4()))
        .collect::<Vec<_>>();
    let slow = Reply {
        delay: Duration::from_millis(30),
        ..OK
    };
    let names = containers
        .iter()
        .map(|container| container.name.clone())
        .collect::<Vec<_>>();
    let replies = names
        .iter()
        .map(|name| (name.as_str(), slow.clone()))
        .collect::<Vec<_>>();
    let docker = Arc::new(ScriptedDocker::new(containers, &replies));

    let probes = executor(&temp, &docker)
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");

    assert_eq!(probes.len(), DEPLOYMENTS);
    assert_eq!(
        docker.most_running.load(Ordering::SeqCst),
        MAX_PARALLEL_PROBES
    );
}

/// No probe starts once it could not finish before the round's deadline, so a
/// round never runs into the next one.
#[tokio::test(start_paused = true)]
async fn a_round_ends_within_its_deadline() {
    const DEPLOYMENTS: usize = 8;
    let temp = TempDir::new().expect("temp directory");
    let containers = (0..DEPLOYMENTS)
        .map(|index| Container::web(&format!("app-{index}"), Uuid::new_v4(), Uuid::new_v4()))
        .collect::<Vec<_>>();
    let slow = Reply {
        delay: Duration::from_secs(6),
        ..OK
    };
    let names = containers
        .iter()
        .map(|container| container.name.clone())
        .collect::<Vec<_>>();
    let replies = names
        .iter()
        .map(|name| (name.as_str(), slow.clone()))
        .collect::<Vec<_>>();
    let docker = Arc::new(ScriptedDocker::new(containers, &replies));
    let deadline = Duration::from_secs(10);
    let started = tokio::time::Instant::now();

    let probes = executor(&temp, &docker)
        .probe_workloads(deadline)
        .await
        .expect("probe round");

    assert!(started.elapsed() <= deadline, "{:?}", started.elapsed());
    assert_eq!(probes.len(), 4, "one wave fits, the second would not");
}

/// A command of the project starts, stops, or replaces its containers, so the
/// round leaves the project out.
#[tokio::test]
async fn a_project_whose_command_runs_is_left_out() {
    let temp = TempDir::new().expect("temp directory");
    let busy = (Uuid::new_v4(), Uuid::new_v4());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut docker = ScriptedDocker::new(vec![Container::web("busy", busy.0, busy.1)], &[]);
    docker.lookup_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let docker = Arc::new(docker);
    let executor = Arc::new(executor(&temp, &docker));

    let command = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            executor
                .reconcile_workload(
                    ReconcileWorkloadRequest {
                        project_id: busy.0,
                        deployment_id: busy.1,
                        desired_state: DesiredWorkloadState::Running,
                        actions: Vec::new(),
                        cancellation: CancellationToken::new(),
                        reporter_factory: None,
                    },
                    Arc::new(SilentReporter),
                )
                .await
        }
    });
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .expect("the command holds the project");

    let during = executor
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");
    release.notify_one();
    command.await.expect("command task").expect("command");
    let after = executor
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");

    assert!(during.is_empty());
    assert_eq!(after.len(), 1);
}

struct SilentReporter;

#[async_trait]
impl RuntimeReporter for SilentReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }
}
