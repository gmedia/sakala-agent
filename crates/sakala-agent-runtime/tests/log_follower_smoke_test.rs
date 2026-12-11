//! Proves the follower self-heal against a real Docker: a workload container
//! is followed, restarted with `docker restart`, and followed again, and the
//! lines of both runs arrive once each, with none missing.
//!
//! Opt-in, because it needs a daemon and `busybox:1.37` locally:
//!
//! ```bash
//! cargo test -p sakala-agent-runtime --test log_follower_smoke_test -- --ignored --nocapture
//! ```
//!
//! Every container it creates starts with `sakala-smlog-`, and it removes only
//! those.
//!
//! Docker filters `--since` by its timestamps, which follow the host's wall
//! clock. When that clock steps back during an attempt, as WSL 2 does every
//! few seconds, lines can be stamped before ones already sent; the attempt is
//! then repeated, since it would test the host's clock, not the Agent.

use std::{
    collections::BTreeMap,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::{
    logs::redactor::ValueRedactor,
    ports::{RuntimeExecutionError, RuntimeExecutor, RuntimeReporter, RuntimeReporterFactory},
};
use sakala_agent_protocol::{DeploymentEvent, DeploymentLog, LogBounds};
use sakala_agent_runtime::{DockerRuntimeConfig, DockerRuntimeExecutor};
use tempfile::TempDir;
use uuid::Uuid;

const PREFIX: &str = "sakala-smlog-";
const IMAGE: &str = "busybox:1.37";
/// Prints one numbered line every 100 ms, under a number for each run.
const COUNTER: &str =
    r#"run=$RANDOM$RANDOM; i=0; while :; do i=$((i+1)); echo "run $run line $i"; sleep 0.1; done"#;
/// Lets the container write lines before it is restarted or sampled.
const WRITE_FOR: Duration = Duration::from_secs(1);
/// How long the second follower may take to start after the restart.
const REATTACH_DEADLINE: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(100);
/// A wall clock that moved this much more or less than the monotonic clock
/// during an attempt was stepped.
const CLOCK_STEP_TOLERANCE: Duration = Duration::from_millis(50);
const MAX_ATTEMPTS: usize = 5;

/// Measures whether the wall clock was stepped while an attempt ran.
struct ClockWatch {
    wall: std::time::SystemTime,
    monotonic: std::time::Instant,
}

impl ClockWatch {
    fn start() -> Self {
        Self {
            wall: std::time::SystemTime::now(),
            monotonic: std::time::Instant::now(),
        }
    }

    fn stepped(&self) -> bool {
        let monotonic = self.monotonic.elapsed().as_secs_f64();
        let wall = std::time::SystemTime::now()
            .duration_since(self.wall)
            .map_or(-1.0, |elapsed| elapsed.as_secs_f64());
        (wall - monotonic).abs() > CLOCK_STEP_TOLERANCE.as_secs_f64()
    }
}

fn docker(args: &[String]) -> (bool, String) {
    let output = Command::new("timeout")
        .arg("60")
        .arg("docker")
        .args(args)
        .output()
        .expect("docker should be installed");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

fn remove_smoke_containers() {
    let (_, ids) = docker(&[
        "ps".into(),
        "--all".into(),
        "--quiet".into(),
        "--filter".into(),
        format!("name={PREFIX}"),
    ]);
    for id in ids.split_whitespace() {
        docker(&["rm".into(), "--force".into(), id.into()]);
    }
}

#[derive(Default)]
struct Recording {
    logs: Mutex<Vec<DeploymentLog>>,
}

#[async_trait]
impl RuntimeReporter for Recording {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        self.logs.lock().expect("logs").push(log);
        Ok(())
    }
}

/// Keeps the reporters of one deploy command only: other managed containers
/// on the host may be followed too.
struct Factory {
    command_id: Uuid,
    reporters: Mutex<Vec<Arc<Recording>>>,
}

impl RuntimeReporterFactory for Factory {
    fn reporter(
        &self,
        command_id: Uuid,
        _log_bounds: LogBounds,
        _redactor: ValueRedactor,
    ) -> Arc<dyn RuntimeReporter> {
        let reporter = Arc::new(Recording::default());
        if command_id == self.command_id {
            self.reporters
                .lock()
                .expect("reporters")
                .push(Arc::clone(&reporter));
        }
        reporter
    }
}

impl Factory {
    fn count(&self) -> usize {
        self.reporters.lock().expect("reporters").len()
    }

    fn messages(&self) -> Vec<String> {
        self.reporters
            .lock()
            .expect("reporters")
            .iter()
            .flat_map(|reporter| {
                reporter
                    .logs
                    .lock()
                    .expect("logs")
                    .iter()
                    .map(|log| log.message.clone())
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

#[tokio::test]
#[ignore = "needs a local Docker daemon and busybox:1.37"]
async fn real_docker_follower_comes_back_after_a_restart_without_repeating_lines() {
    for attempt in 1..=MAX_ATTEMPTS {
        let clock = ClockWatch::start();
        let messages = restart_once().await;
        if clock.stepped() {
            println!("attempt {attempt}: the wall clock was stepped, trying again");
            continue;
        }
        assert_every_line_once(&messages);
        return;
    }
    panic!("the wall clock was stepped during every attempt");
}

/// Follows a container, restarts it, follows it again, and returns every line
/// both followers sent.
async fn restart_once() -> Vec<String> {
    remove_smoke_containers();
    let project = Uuid::new_v4();
    let deployment = Uuid::new_v4();
    let command = Uuid::new_v4();
    // The Agent runs before the container starts, as for a wake or a
    // replica restore, so every line of the container is new to it.
    let factory = Arc::new(Factory {
        command_id: command,
        reporters: Mutex::new(Vec::new()),
    });
    let temp = TempDir::new().expect("temp directory");
    let executor = DockerRuntimeExecutor::new(DockerRuntimeConfig {
        workspace_root: temp.path().join("builds"),
        caddy_sites_dir: temp.path().join("sites"),
        ..DockerRuntimeConfig::default()
    })
    .with_reporter_factory(Arc::clone(&factory) as _);

    let name = format!("{PREFIX}web");
    let mut args = vec![
        "run".to_owned(),
        "--detach".to_owned(),
        "--name".to_owned(),
        name.clone(),
    ];
    for label in [
        "dev.sakala.managed=true".to_owned(),
        "dev.sakala.workload-kind=web".to_owned(),
        format!("dev.sakala.project-id={project}"),
        format!("dev.sakala.deployment-id={deployment}"),
        "dev.sakala.domain=smoke.run.sakala.localhost".to_owned(),
        "dev.sakala.port=3000".to_owned(),
        format!("dev.sakala.command-id={command}"),
        "dev.sakala.log-runtime-max-bytes-per-day=4194304".to_owned(),
    ] {
        args.extend(["--label".to_owned(), label]);
    }
    args.extend([
        IMAGE.to_owned(),
        "sh".to_owned(),
        "-c".to_owned(),
        COUNTER.to_owned(),
    ]);
    let (started, output) = docker(&args);
    assert!(started, "docker run failed: {output}");

    // Started without a follower, so the first pass reads from the run's start.
    tokio::time::sleep(WRITE_FOR).await;
    executor.ensure_log_followers().await.expect("first pass");
    assert_eq!(factory.count(), 1, "one follower for the container");
    executor.ensure_log_followers().await.expect("second pass");
    assert_eq!(factory.count(), 1, "never a second follower while it runs");
    tokio::time::sleep(WRITE_FOR).await;

    let (restarted, output) =
        docker(&["restart".into(), "--time".into(), "0".into(), name.clone()]);
    assert!(restarted, "docker restart failed: {output}");
    tokio::time::timeout(REATTACH_DEADLINE, async {
        while factory.count() < 2 {
            executor.ensure_log_followers().await.expect("pass");
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("the follower comes back after the restart");
    tokio::time::sleep(WRITE_FOR).await;
    executor.shutdown().await.expect("shutdown");
    remove_smoke_containers();
    factory.messages()
}

fn assert_every_line_once(messages: &[String]) {
    let mut runs = BTreeMap::<String, Vec<u64>>::new();
    for message in messages {
        let line = message
            .strip_prefix("[runtime] run ")
            .unwrap_or_else(|| panic!("an unexpected line: {message}"));
        let (run, number) = line.split_once(" line ").expect("numbered line");
        runs.entry(run.to_owned())
            .or_default()
            .push(number.parse().expect("line number"));
    }
    println!(
        "{} lines over {} runs: {:?}",
        messages.len(),
        runs.len(),
        runs.iter()
            .map(|(run, lines)| (run, lines.len()))
            .collect::<Vec<_>>()
    );
    assert_eq!(runs.len(), 2, "both runs were followed");
    for (run, lines) in &runs {
        let expected = (1..=lines.len() as u64).collect::<Vec<_>>();
        assert_eq!(
            lines, &expected,
            "run {run}: every line once, in order, from its first"
        );
    }
}
