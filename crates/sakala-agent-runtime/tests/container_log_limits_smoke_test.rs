//! Proves against a real Docker that bounding a container's log loses nothing
//! the Agent reports: a container that prints steadily across rotations is
//! reported line by line, also over a restart, and one that floods and then
//! crashes still has its crash output reported.
//!
//! Opt-in, because it needs a daemon and `busybox:1.37` locally:
//!
//! ```bash
//! cargo test -p sakala-agent-runtime --test container_log_limits_smoke_test -- --ignored --nocapture
//! ```
//!
//! Every container it creates starts with `sakala-smlim-`, and it removes only
//! those and the networks of its own projects.

use std::{
    collections::BTreeMap,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use sakala_agent_core::ports::{RuntimeExecutionError, RuntimeReporter};
use sakala_agent_protocol::{AppliedRuntimeResources, DeploymentEvent, DeploymentLog, LogBounds};
use sakala_agent_runtime::{
    ContainerLogLimits, ResourceSafetyConfig, TokioProcessRunner,
    containers::{
        ContainerEngine, DockerContainerEngine, FollowFrom, OneOffContainerRequest, OneOffRole,
        ReplicaSlot, RunContainerRequest, WorkloadIsolation,
    },
};
use tempfile::TempDir;
use uuid::Uuid;

const PREFIX: &str = "sakala-smlim-";
const IMAGE: &str = "busybox:1.37";
/// The smallest bound a node may set, so the tests rotate soon.
const MAX_SIZE_MB: u32 = 10;
const MAX_FILES: u32 = 2;
const MAX_BYTES: usize = (MAX_SIZE_MB * MAX_FILES) as usize * 1_000_000;
/// What sakala-api takes of one follower's output a day.
const DAILY_BUDGET: usize = 4 * 1_024 * 1_024;
/// Characters of padding on each printed line.
const PADDING: usize = 1_000;
/// Lines of the steady container, some 27 MB: at least two rotations.
const STEADY_LINES: usize = 25_000;
/// Printed at once by the steady container before it pauses.
const STEADY_BURST: usize = 1_000;
/// Lines of the flooding containers, some 160 MB as fast as they print.
const FLOOD_LINES: usize = 150_000;
const LAST_WORDS: &str = "FATAL: cannot reach the database";
const FLOOD_EXIT_CODE: i32 = 3;
const DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(200);
/// A wall clock that moved this much more or less than the monotonic clock
/// was stepped, as WSL 2 does; `--since` then tests the host's clock.
const CLOCK_STEP_TOLERANCE: Duration = Duration::from_millis(50);
const MAX_ATTEMPTS: usize = 5;

fn docker(args: &[&str]) -> (bool, String) {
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

fn inspect(container: &str, format: &str) -> String {
    let (ok, text) = docker(&["inspect", "--format", format, container]);
    assert!(ok, "docker inspect failed: {text}");
    text.trim().to_owned()
}

/// Removes the container, and with `network` the project's network, when the
/// test ends, also when it fails.
struct Cleanup {
    container: String,
    network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        docker(&["rm", "--force", &self.container]);
        docker(&["network", "rm", &self.network]);
    }
}

#[derive(Default)]
struct Recording {
    messages: Mutex<Vec<String>>,
}

impl Recording {
    fn messages(&self) -> Vec<String> {
        self.messages.lock().expect("messages").clone()
    }

    fn contains(&self, wanted: &str) -> bool {
        self.messages
            .lock()
            .expect("messages")
            .iter()
            .any(|message| message.ends_with(wanted))
    }
}

#[async_trait]
impl RuntimeReporter for Recording {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        self.messages.lock().expect("messages").push(log.message);
        Ok(())
    }
}

struct Smoke {
    engine: DockerContainerEngine,
    project: Uuid,
    temp: TempDir,
    name: String,
    _cleanup: Cleanup,
}

impl Smoke {
    fn new(kind: &str) -> Self {
        let project = Uuid::new_v4();
        let name = format!("{PREFIX}{kind}-{}", project.simple());
        let engine = DockerContainerEngine::new(
            Arc::new(TokioProcessRunner::new(Duration::from_secs(60))),
            format!("{PREFIX}no-router"),
            ResourceSafetyConfig::default(),
            20,
            format!("{PREFIX}agent"),
            Duration::from_secs(300),
            WorkloadIsolation {
                log_limits: ContainerLogLimits::new(MAX_SIZE_MB, MAX_FILES).expect("limits"),
                ..WorkloadIsolation::default()
            },
        );
        Self {
            engine,
            project,
            temp: TempDir::new().expect("temp directory"),
            _cleanup: Cleanup {
                container: name.clone(),
                network: sakala_agent_runtime::containers::project_network_name(project),
            },
            name,
        }
    }

    fn resources() -> AppliedRuntimeResources {
        AppliedRuntimeResources {
            memory_mb: 128,
            cpu_millis: 1_000,
            pids_limit: 64,
        }
    }

    async fn start(&self, script: String) {
        self.engine
            .start(
                &RunContainerRequest {
                    command_id: Uuid::new_v4(),
                    project_id: self.project,
                    deployment_id: Uuid::new_v4(),
                    name: self.name.clone(),
                    replica: ReplicaSlot::SINGLE,
                    image: IMAGE.to_owned(),
                    workspace: self.temp.path().to_owned(),
                    environment: BTreeMap::new(),
                    resources: Self::resources(),
                    domain: "smoke.run.sakala.localhost".to_owned(),
                    port: 3000,
                    log_bounds: LogBounds::default(),
                    start_command: Some(script),
                    process: None,
                    valkey_network: None,
                },
                &Recording::default(),
            )
            .await
            .expect("workload starts");
        self.assert_bounded();
    }

    fn assert_bounded(&self) {
        assert_eq!(
            inspect(&self.name, "{{json .HostConfig.LogConfig}}"),
            format!(
                r#"{{"Type":"json-file","Config":{{"max-file":"{MAX_FILES}","max-size":"{MAX_SIZE_MB}m"}}}}"#
            )
        );
    }

    /// The bytes `docker logs` still has. Each line takes more on disk, so
    /// this only shows that Docker dropped the rest.
    fn kept_bytes(&self) -> usize {
        docker(&["logs", &self.name]).1.len()
    }
}

/// `awk` that prints `line <i> <padding>` for `count` lines, and pauses for a
/// second after each `burst` when it is not zero.
fn print_lines(count: usize, burst: usize) -> String {
    let pause = if burst == 0 {
        String::new()
    } else {
        format!(r#"if (i % {burst} == 0) {{ fflush(); system("sleep 0.5") }}"#)
    };
    format!(
        r#"awk 'BEGIN {{ p = sprintf("%{PADDING}s", ""); gsub(/ /, "x", p); for (i = 1; i <= {count}; i++) {{ print "line", i, p; {pause} }} }}'"#
    )
}

/// The numbers of the `line <i>` messages, in the order they were reported.
fn numbers(messages: &[String]) -> Vec<usize> {
    messages
        .iter()
        .filter_map(|message| {
            let rest = &message[message.find("line ")? + "line ".len()..];
            rest.split(' ').next()?.parse().ok()
        })
        .collect()
}

async fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(POLL).await;
    }
}

#[tokio::test]
#[ignore = "needs a local Docker daemon and busybox:1.37"]
async fn a_steady_container_is_reported_line_by_line_across_rotations_and_a_restart() {
    for attempt in 1..=MAX_ATTEMPTS {
        let wall = SystemTime::now();
        let monotonic = Instant::now();
        let messages = follow_across_a_restart().await;
        let wall = wall.elapsed().map_or(-1.0, |elapsed| elapsed.as_secs_f64());
        if (wall - monotonic.elapsed().as_secs_f64()).abs() > CLOCK_STEP_TOLERANCE.as_secs_f64() {
            println!("attempt {attempt}: the wall clock was stepped, trying again");
            continue;
        }
        let expected = (1..=STEADY_LINES)
            .chain(1..=STEADY_LINES)
            .collect::<Vec<_>>();
        let reported = numbers(&messages);
        assert_eq!(reported.len(), expected.len(), "lines of both runs");
        assert!(reported == expected, "every line once and in order");
        return;
    }
    panic!("the wall clock was stepped during every attempt");
}

/// Runs the steady container twice with a follower for each run, and returns
/// what both reported. The second one starts where the first ended, in a log
/// whose earlier files are gone.
async fn follow_across_a_restart() -> Vec<String> {
    let smoke = Smoke::new("steady");
    let reporter = Arc::new(Recording::default());
    // Waits for the follower first, and stays up after the last line.
    let script = format!(
        "sleep 2; {}; echo end of run; sleep 600",
        print_lines(STEADY_LINES, STEADY_BURST)
    );
    smoke.start(script).await;
    assert!(smoke.engine.start_log_follower(
        &smoke.name,
        Arc::clone(&reporter) as _,
        FollowFrom::Now
    ));
    wait_for("the first run", || reporter.contains("end of run")).await;
    let first = reporter.messages();
    assert!(
        smoke.kept_bytes() < first.iter().map(String::len).sum(),
        "Docker rotated lines away that were reported"
    );

    let (ok, output) = docker(&["restart", "--time", "0", &smoke.name]);
    assert!(ok, "docker restart failed: {output}");
    let mut unfollowed = Vec::new();
    let deadline = Instant::now() + DEADLINE;
    while unfollowed.is_empty() {
        assert!(Instant::now() < deadline, "the follower never ended");
        unfollowed = smoke
            .engine
            .unfollowed_workloads()
            .await
            .expect("listing")
            .into_iter()
            .filter(|unfollowed| unfollowed.workload.name == smoke.name)
            .collect();
        tokio::time::sleep(POLL).await;
    }
    let second = Arc::new(Recording::default());
    assert!(smoke.engine.start_log_follower(
        &smoke.name,
        Arc::clone(&second) as _,
        FollowFrom::Since(unfollowed[0].since),
    ));
    wait_for("the second run", || second.contains("end of run")).await;
    smoke.engine.shutdown().await;
    [first, second.messages()].concat()
}

#[tokio::test]
#[ignore = "needs a local Docker daemon and busybox:1.37"]
async fn a_flood_keeps_the_first_lines_and_the_crash_output_and_bounds_the_log() {
    let smoke = Smoke::new("flood");
    let reporter = Arc::new(Recording::default());
    // Docker starts it again after the crash, and then it stays up.
    let script = format!(
        "if [ -e /tmp/crashed ]; then echo second run; sleep 600; fi; touch /tmp/crashed; sleep 2; {}; echo '{LAST_WORDS}' >&2; exit {FLOOD_EXIT_CODE}",
        print_lines(FLOOD_LINES, 0)
    );
    smoke.start(script).await;
    assert!(smoke.engine.start_log_follower(
        &smoke.name,
        Arc::clone(&reporter) as _,
        FollowFrom::Now
    ));
    wait_for("the last words", || reporter.contains(LAST_WORDS)).await;

    let messages = reporter.messages();
    let reported = numbers(&messages);
    let contiguous = reported
        .iter()
        .zip(1..)
        .take_while(|(reported, expected)| **reported == *expected)
        .count();
    let contiguous_bytes = messages[..contiguous]
        .iter()
        .map(String::len)
        .sum::<usize>();
    println!(
        "reported {} of {FLOOD_LINES} lines; the first {contiguous} ({contiguous_bytes} bytes) without a gap",
        reported.len()
    );
    assert!(
        contiguous_bytes > DAILY_BUDGET,
        "the lines a day's budget takes come without a gap"
    );
    assert!(
        reported.windows(2).all(|pair| pair[0] < pair[1]),
        "no line twice or out of order"
    );

    wait_for("the second run", || {
        docker(&["logs", "--tail", "1", &smoke.name])
            .1
            .contains("second run")
    })
    .await;
    let kept = smoke.kept_bytes();
    println!("docker logs keeps {kept} bytes");
    assert!(kept <= MAX_BYTES, "{kept} bytes kept");

    // What a failed deployment reports of its candidate.
    let failure = Recording::default();
    let output = smoke
        .engine
        .report_failure_logs(&smoke.name, LogBounds::default(), &failure)
        .await
        .expect("failure logs");
    assert!(output.had_output);
    assert!(failure.contains(LAST_WORDS), "the crash output is there");
    smoke.engine.shutdown().await;
}

#[tokio::test]
#[ignore = "needs a local Docker daemon and busybox:1.37"]
async fn a_job_that_floods_and_fails_reports_its_last_words_and_exit_code() {
    let smoke = Smoke::new("job");
    let reporter = Recording::default();
    smoke
        .engine
        .start_one_off(
            &OneOffContainerRequest {
                role: OneOffRole::Job,
                command_id: Uuid::new_v4(),
                project_id: smoke.project,
                deployment_id: Uuid::new_v4(),
                name: smoke.name.clone(),
                image: IMAGE.to_owned(),
                workspace: smoke.temp.path().to_owned(),
                environment: BTreeMap::new(),
                resources: Smoke::resources(),
                port: 3000,
                command: format!(
                    "{}; echo '{LAST_WORDS}' >&2; exit {FLOOD_EXIT_CODE}",
                    print_lines(FLOOD_LINES, 0)
                ),
                valkey_network: None,
            },
            &reporter,
        )
        .await
        .expect("job starts");
    smoke.assert_bounded();

    let exit = smoke
        .engine
        .wait_one_off(&smoke.name, OneOffRole::Job, &reporter)
        .await
        .expect("job ends");

    assert_eq!(exit.exit_code, FLOOD_EXIT_CODE);
    assert!(reporter.contains(LAST_WORDS));
    let kept = smoke.kept_bytes();
    assert!(kept <= MAX_BYTES, "{kept} bytes kept");
}
