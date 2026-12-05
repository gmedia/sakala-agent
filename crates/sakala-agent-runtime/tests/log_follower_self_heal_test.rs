//! The health worker's log follower pass (`RuntimeExecutor::ensure_log_followers`)
//! against a scripted Docker CLI: which running containers get a follower
//! again, under which command, and from where they read. Each scripted
//! follower prints one line led by a Docker timestamp the test chooses, as
//! `docker logs --timestamps` does.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::{
    logs::redactor::ValueRedactor,
    ports::{
        ReconcileWorkloadRequest, RuntimeExecutionError, RuntimeExecutor, RuntimeReporter,
        RuntimeReporterFactory,
    },
};
use sakala_agent_protocol::{
    DeploymentEvent, DeploymentLog, DesiredWorkloadState, LogBounds, ReconcileWorkloadAction,
};
use sakala_agent_runtime::{
    CommandSpec, DockerRuntimeConfig, DockerRuntimeExecutor, ProcessOutput, ProcessOutputSink,
    ProcessRunner, ProcessStream, RuntimeError,
};
use serde_json::json;
use tempfile::TempDir;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Docker's timestamp on the line the next follower prints. `None` prints
/// nothing.
type NextLineAt = Mutex<Option<OffsetDateTime>>;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PROJECT: &str = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
const DEPLOYMENT: &str = "4f1f21ef-730d-42d5-a46d-d965353cb993";
const DEPLOY_COMMAND: &str = "b3c8cb55-3bc8-4725-a004-e69d9917d40b";
const CONTAINER_ID: &str = "efd2714c7811";
const CONTAINER_NAME: &str = "sakala-fixture-web";
const WORKER_ID: &str = "0a1b2c3d4e5f";
const WORKER_NAME: &str = "sakala-fixture-queue";
/// The daily guard the container's label carries, in bytes.
const DAILY_GUARD: u64 = 4_194_304;
/// Fails a test that would otherwise hang.
const WAIT: Duration = Duration::from_secs(5);
/// Lets a follower's task end after its scripted command returned.
const SETTLE: Duration = Duration::from_millis(20);

/// One container as `docker ps` describes it.
#[derive(Clone)]
struct Container {
    id: &'static str,
    name: &'static str,
    status: &'static str,
    command_id: Option<&'static str>,
    process: Option<&'static str>,
    role: Option<&'static str>,
}

impl Container {
    fn web() -> Self {
        Self {
            id: CONTAINER_ID,
            name: CONTAINER_NAME,
            status: "Up 3 seconds",
            command_id: Some(DEPLOY_COMMAND),
            process: None,
            role: None,
        }
    }

    fn listing_row(&self) -> String {
        let mut row = json!({
            "id": self.id,
            "status": self.status,
            "names": self.name,
            "project_id": PROJECT,
            "deployment_id": DEPLOYMENT,
            "domain": "portfolio.run.sakala.localhost",
            "port": "3000",
            "command_id": self.command_id.unwrap_or_default(),
            "log_max_line_length": "4096",
            "log_max_batch_lines": "500",
            "log_max_total_bytes": "10485760",
            "log_runtime_max_bytes_per_day": DAILY_GUARD.to_string(),
        });
        if let Some(process) = self.process {
            row["workload_kind"] = json!("worker");
            row["process"] = json!(process);
        }
        if let Some(role) = self.role {
            row["role"] = json!(role);
        }
        row.to_string()
    }
}

/// A Docker CLI whose containers a test changes as it goes. Each follower
/// prints the line of `next_line_at` and then runs until the test stops the
/// container.
struct ScriptedDocker {
    containers: Mutex<Vec<Container>>,
    /// Makes `docker inspect` of the environment fail, as when it times out.
    env_unreadable: std::sync::atomic::AtomicBool,
    next_line_at: NextLineAt,
    commands: Mutex<Vec<Vec<String>>>,
    /// Bumped to end every running follower, as a stopped container does.
    stops: watch::Sender<u64>,
    /// Holds the workload lookup of a command of the project until notified.
    lookup_gate: Option<(Arc<Notify>, Arc<Notify>)>,
}

impl ScriptedDocker {
    fn new(containers: Vec<Container>) -> Self {
        Self {
            env_unreadable: std::sync::atomic::AtomicBool::new(false),
            containers: Mutex::new(containers),
            next_line_at: Mutex::new(None),
            commands: Mutex::new(Vec::new()),
            stops: watch::Sender::new(0),
            lookup_gate: None,
        }
    }

    fn set_containers(&self, containers: Vec<Container>) {
        *self.containers.lock().expect("containers") = containers;
    }

    fn print_next_line_at(&self, at: Option<OffsetDateTime>) {
        *self.next_line_at.lock().expect("next line") = at;
    }

    /// Ends every follower, as stopping their containers does, and waits
    /// until the executor sees them ended.
    async fn end_followers(&self) {
        self.stops.send_modify(|stops| *stops += 1);
        tokio::time::sleep(SETTLE).await;
    }

    fn followers(&self) -> Vec<Vec<String>> {
        self.commands
            .lock()
            .expect("commands")
            .iter()
            .filter(|args| args.iter().any(|argument| argument == "--follow"))
            .cloned()
            .collect()
    }

    async fn wait_for_followers(&self, expected: usize) {
        tokio::time::timeout(WAIT, async {
            while self.followers().len() < expected {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("followers start");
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
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let args = spec
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        self.commands.lock().expect("commands").push(args.clone());
        let containers = self.containers.lock().expect("containers").clone();
        let has = |needle: &str| args.iter().any(|argument| argument.contains(needle));

        if args.first().is_some_and(|verb| verb == "logs") && has("--follow") {
            let mut stops = self.stops.subscribe();
            let line_at = *self.next_line_at.lock().expect("next line");
            if let Some(at) = line_at {
                let stamp = at.format(&Rfc3339).expect("RFC 3339");
                sink.line(ProcessStream::Stdout, &format!("{stamp} app line"))
                    .await?;
            }
            let _ = stops.changed().await;
            return Ok(ok(String::new()));
        }
        if args.first().is_some_and(|verb| verb == "ps") {
            if has("dev.sakala.project-id=")
                && let Some((entered, release)) = &self.lookup_gate
            {
                entered.notify_one();
                release.notified().await;
            }
            let rows = containers
                .iter()
                .map(Container::listing_row)
                .collect::<Vec<_>>();
            return Ok(ok(rows.join("\n")));
        }
        if args.first().is_some_and(|verb| verb == "inspect")
            && has(".Config.Env")
            && self
                .env_unreadable
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated inspect failure".to_owned(),
            });
        }
        if args.first().is_some_and(|verb| verb == "inspect") && has(".Config.Env") {
            return Ok(ok("[\"SECRET_TOKEN=kL9-unusual-value\"]".to_owned()));
        }
        Ok(ok(String::new()))
    }
}

#[derive(Default)]
struct RecordingReporter {
    logs: Mutex<Vec<DeploymentLog>>,
}

#[async_trait]
impl RuntimeReporter for RecordingReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        self.logs.lock().expect("logs").push(log);
        Ok(())
    }
}

#[derive(Default)]
struct RecordingFactory {
    reporters: Mutex<Vec<(Uuid, LogBounds, Arc<RecordingReporter>)>>,
}

impl RuntimeReporterFactory for RecordingFactory {
    fn reporter(
        &self,
        command_id: Uuid,
        log_bounds: LogBounds,
        _redactor: ValueRedactor,
    ) -> Arc<dyn RuntimeReporter> {
        let reporter = Arc::new(RecordingReporter::default());
        self.reporters.lock().expect("reporters").push((
            command_id,
            log_bounds,
            Arc::clone(&reporter),
        ));
        reporter
    }
}

fn runtime_config(temp: &TempDir) -> DockerRuntimeConfig {
    DockerRuntimeConfig {
        workspace_root: temp.path().join("builds"),
        caddy_sites_dir: temp.path().join("sites"),
        ..DockerRuntimeConfig::default()
    }
}

fn executor(
    temp: &TempDir,
    docker: &Arc<ScriptedDocker>,
    factory: &Arc<RecordingFactory>,
) -> DockerRuntimeExecutor {
    DockerRuntimeExecutor::with_runner(runtime_config(temp), Arc::clone(docker) as _)
        .with_reporter_factory(Arc::clone(factory) as _)
}

/// The `--since` value of a follower, as an instant.
fn since(follower: &[String]) -> OffsetDateTime {
    let position = follower
        .iter()
        .position(|argument| argument == "--since")
        .expect("follower reads from an instant");
    let (seconds, nanos) = follower[position + 1]
        .split_once('.')
        .expect("seconds with a fraction");
    OffsetDateTime::from_unix_timestamp(seconds.parse().expect("seconds"))
        .expect("instant")
        .replace_nanosecond(nanos.parse().expect("nanoseconds"))
        .expect("nanoseconds")
}

/// A container this Agent never followed, such as one a wake started after
/// the Agent restarted, is followed from when this Agent started, under the
/// command that deployed it, and its lines reach the reporter without
/// Docker's timestamp.
#[tokio::test]
async fn a_running_container_without_a_follower_is_followed_under_its_deploy_command() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    docker.print_next_line_at(Some(OffsetDateTime::now_utc()));
    let factory = Arc::new(RecordingFactory::default());
    let before = OffsetDateTime::now_utc();
    let executor = executor(&temp, &docker, &factory);
    let after = OffsetDateTime::now_utc();

    let started = executor
        .ensure_log_followers()
        .await
        .expect("follower pass");
    docker.wait_for_followers(1).await;

    assert_eq!(started, 1);
    let followers = docker.followers();
    assert!(
        followers[0]
            .iter()
            .any(|argument| argument == "--timestamps")
    );
    assert_eq!(
        followers[0].last().map(String::as_str),
        Some(CONTAINER_NAME)
    );
    let since = since(&followers[0]);
    assert!(
        before <= since && since <= after,
        "from when this Agent started"
    );
    let (command_id, bounds, reporter) = factory.reporters.lock().expect("reporters")[0].clone();
    assert_eq!(command_id.to_string(), DEPLOY_COMMAND);
    assert_eq!(bounds.runtime_max_bytes_per_day, Some(DAILY_GUARD));
    assert_eq!(bounds.max_total_bytes, Some(10_485_760));
    tokio::time::timeout(WAIT, async {
        while reporter.logs.lock().expect("logs").is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the follower reports");
    assert_eq!(
        reporter.logs.lock().expect("logs")[0].message,
        "[runtime] app line"
    );
    executor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_container_with_a_live_follower_never_gets_a_second_one() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    let factory = Arc::new(RecordingFactory::default());
    let executor = executor(&temp, &docker, &factory);

    let first = executor.ensure_log_followers().await.expect("first pass");
    docker.wait_for_followers(1).await;
    let second = executor.ensure_log_followers().await.expect("second pass");

    assert_eq!((first, second), (1, 0));
    assert_eq!(docker.followers().len(), 1);
    assert_eq!(factory.reporters.lock().expect("reporters").len(), 1);
    executor.shutdown().await.expect("shutdown");
}

/// A Docker restart, a wake, a crash Docker recovered, or a follower lost
/// while its container ran on: the new follower reads from right after the
/// last line the previous one sent, by Docker's timestamp on that line, so it
/// repeats none and skips none.
#[tokio::test]
async fn a_new_follower_reads_right_after_the_last_line_the_previous_one_sent() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    let factory = Arc::new(RecordingFactory::default());
    let executor = executor(&temp, &docker, &factory);
    let last_line_at = OffsetDateTime::now_utc() + time::Duration::nanoseconds(123);
    docker.print_next_line_at(Some(last_line_at));
    executor.ensure_log_followers().await.expect("first pass");
    docker.wait_for_followers(1).await;
    tokio::time::sleep(SETTLE).await;

    docker.end_followers().await;
    let started = executor.ensure_log_followers().await.expect("second pass");
    docker.wait_for_followers(2).await;

    assert_eq!(started, 1);
    assert_eq!(
        since(&docker.followers()[1]),
        last_line_at + time::Duration::NANOSECOND
    );
    executor.shutdown().await.expect("shutdown");
}

/// A follower that sent nothing before it ended is read again from where it
/// started reading.
#[tokio::test]
async fn a_follower_that_sent_nothing_is_read_again_from_where_it_started() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    let factory = Arc::new(RecordingFactory::default());
    let executor = executor(&temp, &docker, &factory);
    executor.ensure_log_followers().await.expect("first pass");
    docker.wait_for_followers(1).await;
    let first = since(&docker.followers()[0]);

    docker.end_followers().await;
    executor.ensure_log_followers().await.expect("second pass");
    docker.wait_for_followers(2).await;

    assert_eq!(since(&docker.followers()[1]), first);
    executor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn workers_are_followed_under_their_process_and_one_offs_never() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(Vec::new()));
    docker.print_next_line_at(Some(OffsetDateTime::now_utc()));
    let factory = Arc::new(RecordingFactory::default());
    let executor = executor(&temp, &docker, &factory);
    docker.set_containers(vec![
        Container {
            id: WORKER_ID,
            name: WORKER_NAME,
            process: Some("queue"),
            ..Container::web()
        },
        Container {
            id: "1f2e3d4c5b6a",
            name: "sakala-release-ff66ed4a",
            role: Some("release"),
            ..Container::web()
        },
        Container {
            id: "6a5b4c3d2e1f",
            name: "sakala-legacy-web",
            command_id: None,
            ..Container::web()
        },
        Container {
            id: "7a6b5c4d3e2f",
            name: "sakala-asleep-web",
            status: "Exited (0) 2 minutes ago",
            ..Container::web()
        },
    ]);

    let started = executor
        .ensure_log_followers()
        .await
        .expect("follower pass");
    docker.wait_for_followers(1).await;

    assert_eq!(
        started, 1,
        "only the worker: no one-off, legacy, or stopped container"
    );
    assert_eq!(
        docker.followers()[0].last().map(String::as_str),
        Some(WORKER_NAME)
    );
    let reporter = Arc::clone(&factory.reporters.lock().expect("reporters")[0].2);
    tokio::time::timeout(WAIT, async {
        while reporter.logs.lock().expect("logs").is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the worker follower reports");
    assert_eq!(
        reporter.logs.lock().expect("logs")[0].process.as_deref(),
        Some("queue")
    );
    executor.shutdown().await.expect("shutdown");
}

/// A command of the project starts and stops its containers and attaches the
/// deployment's followers itself, so the pass leaves the project alone.
#[tokio::test]
async fn a_project_whose_command_runs_is_left_to_the_command() {
    let temp = TempDir::new().expect("temp directory");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut docker = ScriptedDocker::new(Vec::new());
    docker.lookup_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let docker = Arc::new(docker);
    let factory = Arc::new(RecordingFactory::default());
    let executor = Arc::new(executor(&temp, &docker, &factory));
    docker.set_containers(vec![Container::web()]);

    let command = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            executor
                .reconcile_workload(
                    ReconcileWorkloadRequest {
                        project_id: Uuid::parse_str(PROJECT).expect("project"),
                        deployment_id: Uuid::parse_str(DEPLOYMENT).expect("deployment"),
                        desired_state: DesiredWorkloadState::Running,
                        actions: Vec::<ReconcileWorkloadAction>::new(),
                        cancellation: CancellationToken::new(),
                        reporter_factory: None,
                    },
                    Arc::new(RecordingReporter::default()),
                )
                .await
        }
    });
    tokio::time::timeout(WAIT, entered.notified())
        .await
        .expect("the command holds the project");

    let during = executor.ensure_log_followers().await.expect("pass");
    release.notify_one();
    command.await.expect("command task").expect("command");
    let after = executor.ensure_log_followers().await.expect("pass");

    assert_eq!((during, after), (0, 1));
    executor.shutdown().await.expect("shutdown");
}

/// Without the workload's environment values a follower could not hide
/// them, so the pass attaches nothing and the next pass tries again from the
/// same point.
#[tokio::test]
async fn no_follower_is_attached_while_the_environment_cannot_be_read() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    docker
        .env_unreadable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let factory = Arc::new(RecordingFactory::default());
    let executor = executor(&temp, &docker, &factory);

    let refused = executor.ensure_log_followers().await.expect("pass");
    assert_eq!(refused, 0);
    assert!(docker.followers().is_empty());
    assert!(factory.reporters.lock().expect("reporters").is_empty());

    docker
        .env_unreadable
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let attached = executor.ensure_log_followers().await.expect("pass");
    docker.wait_for_followers(1).await;
    assert_eq!(attached, 1);
    executor.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn without_a_control_plane_nothing_is_attached() {
    let temp = TempDir::new().expect("temp directory");
    let docker = Arc::new(ScriptedDocker::new(vec![Container::web()]));
    let executor =
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::clone(&docker) as _);

    assert_eq!(executor.ensure_log_followers().await.expect("pass"), 0);
    assert!(docker.commands.lock().expect("commands").is_empty());
}
