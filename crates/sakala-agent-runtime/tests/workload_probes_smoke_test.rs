//! Proves the uptime probe against a real router Caddy and real HTTP apps:
//! a deployment answering 200 is `up`, one answering 500 is `down` with
//! `http_5xx`, the app sees the `sakala-uptime` User-Agent, and the probes do
//! not move the per-host request counters idle sleep reads, so a probed app
//! can still go to sleep.
//!
//! Opt-in, because it needs a daemon and `caddy:2.11.3-alpine` locally, and
//! because a replica is probed only once it has run for 30 seconds:
//!
//! ```bash
//! cargo test -p sakala-agent-runtime --test workload_probes_smoke_test -- --ignored --nocapture
//! ```
//!
//! Every container and network it creates starts with `sakala-smprobe-`, and
//! it removes only those.

use std::{process::Command, sync::Arc, time::Duration};

use async_trait::async_trait;
use sakala_agent_core::ports::{RuntimeExecutionError, RuntimeExecutor, RuntimeReporter};
use sakala_agent_protocol::{
    DeploymentEvent, DeploymentLog, WorkloadProbeFailure, WorkloadProbeOutcome,
};
use sakala_agent_runtime::{
    DockerRuntimeConfig, DockerRuntimeExecutor, TokioProcessRunner,
    routing::{CaddyFileRouteManager, DockerExecCaddyReloader, RouteManager, RouteSpec},
};
use tempfile::TempDir;
use uuid::Uuid;

const PREFIX: &str = "sakala-smprobe-";
const NETWORK: &str = "sakala-smprobe-net";
const ROUTER: &str = "sakala-smprobe-caddy";
const UP_APP: &str = "sakala-smprobe-up";
const DOWN_APP: &str = "sakala-smprobe-down";
const IMAGE: &str = "caddy:2.11.3-alpine";
const UP_DOMAIN: &str = "up.run.sakala.localhost";
const DOWN_DOMAIN: &str = "down.run.sakala.localhost";
const APP_PORT: u16 = 3000;
/// A replica is probed once it has run this long (`MIN_PROBE_UPTIME`), plus
/// room for Docker's clock.
const PROBE_UPTIME_WAIT: Duration = Duration::from_secs(32);
const ROUND_DEADLINE: Duration = Duration::from_secs(60);
/// Lets a counter that the probe moved show a later time.
const COUNTER_TICK: Duration = Duration::from_millis(1100);

/// The runtime Caddyfile of a node with idle sleep enabled.
const ROUTER_CADDYFILE: &str = "{
\tadmin localhost:2019
\tauto_https off
\tmetrics {
\t\tper_host
\t}
}

import /etc/caddy/sites/*.Caddyfile

:80 {
\trespond \"Not found\" 404
}
";

fn docker(args: &[&str]) -> (bool, String) {
    let output = Command::new("timeout")
        .arg("30")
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

fn must(args: &[&str]) -> String {
    let (ok, text) = docker(args);
    assert!(ok, "docker {args:?} failed: {text}");
    text
}

/// A visitor's request, through the router's own listener.
fn visit(host: &str) -> String {
    must(&[
        "exec",
        ROUTER,
        "sh",
        "-c",
        &format!("printf 'GET / HTTP/1.0\\r\\nHost: {host}\\r\\n\\r\\n' | nc 127.0.0.1 80"),
    ])
}

fn remove_everything() {
    let (_, containers) = docker(&[
        "ps",
        "-a",
        "--filter",
        &format!("name=^/{PREFIX}"),
        "--format",
        "{{.Names}}",
    ]);
    for name in containers.lines().filter(|name| !name.is_empty()) {
        assert!(name.starts_with(PREFIX), "refusing to remove {name}");
        docker(&["rm", "-f", "-v", name]);
    }
    docker(&["network", "rm", NETWORK]);
}

struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        remove_everything();
    }
}

struct NoopReporter;

#[async_trait]
impl RuntimeReporter for NoopReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }
}

/// One web replica of its own project, answering every request with `status`
/// and logging each request with its headers.
fn run_app(name: &str, project_id: Uuid, deployment_id: Uuid, domain: &str, status: u16) {
    must(&[
        "run",
        "-d",
        "--name",
        name,
        "--network",
        NETWORK,
        "--pull=never",
        "--label",
        "dev.sakala.managed=true",
        "--label",
        "dev.sakala.workload-kind=web",
        "--label",
        &format!("dev.sakala.project-id={project_id}"),
        "--label",
        &format!("dev.sakala.deployment-id={deployment_id}"),
        "--label",
        &format!("dev.sakala.domain={domain}"),
        "--label",
        &format!("dev.sakala.port={APP_PORT}"),
        IMAGE,
        "caddy",
        "respond",
        "--access-log",
        "--listen",
        &format!(":{APP_PORT}"),
        "--status",
        &status.to_string(),
        "app",
    ]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a local Docker daemon and caddy:2.11.3-alpine"]
async fn real_probes_judge_like_readiness_and_never_count_as_visits() {
    remove_everything();
    let _cleanup = Cleanup;
    let temp = TempDir::new().expect("temp directory");
    let sites = temp.path().join("sites");
    std::fs::create_dir_all(&sites).expect("sites directory");
    let caddyfile = temp.path().join("Caddyfile");
    std::fs::write(&caddyfile, ROUTER_CADDYFILE).expect("router Caddyfile");
    must(&["network", "create", NETWORK]);
    must(&[
        "run",
        "-d",
        "--name",
        ROUTER,
        "--network",
        NETWORK,
        "--pull=never",
        "-v",
        &format!("{}:/etc/caddy/Caddyfile:ro", caddyfile.display()),
        "-v",
        &format!("{}:/etc/caddy/sites:ro", sites.display()),
        IMAGE,
    ]);
    let (up_project, up_deployment) = (Uuid::new_v4(), Uuid::new_v4());
    let (down_project, down_deployment) = (Uuid::new_v4(), Uuid::new_v4());
    run_app(UP_APP, up_project, up_deployment, UP_DOMAIN, 200);
    run_app(DOWN_APP, down_project, down_deployment, DOWN_DOMAIN, 500);

    let runner = Arc::new(TokioProcessRunner::new(Duration::from_secs(30)));
    let routes = CaddyFileRouteManager::new(
        sites.clone(),
        Arc::new(DockerExecCaddyReloader::new(
            runner.clone(),
            ROUTER.to_owned(),
        )),
    );
    for (project_id, deployment_id, domain, app) in [
        (up_project, up_deployment, UP_DOMAIN, UP_APP),
        (down_project, down_deployment, DOWN_DOMAIN, DOWN_APP),
    ] {
        routes
            .activate(
                &RouteSpec {
                    custom_domains: Vec::new(),
                    search_hidden: None,
                    project_id,
                    deployment_id,
                    domain: domain.to_owned(),
                    upstreams: vec![app.to_owned()],
                    port: APP_PORT,
                },
                &NoopReporter,
            )
            .await
            .expect("Caddy accepts the serving route");
    }
    let executor = DockerRuntimeExecutor::with_runner(
        DockerRuntimeConfig {
            caddy_container: ROUTER.to_owned(),
            caddy_sites_dir: sites.clone(),
            ..DockerRuntimeConfig::default()
        },
        runner.clone(),
    );
    let last_visit = |project_id: Uuid| {
        let executor = &executor;
        async move {
            executor
                .workload_traffic()
                .await
                .expect("per-host counters are readable")
                .into_iter()
                .find(|item| item.project_id == project_id)
                .map(|item| item.last_request_at)
        }
    };

    // Too young: a replica that just started is never probed.
    assert!(
        executor
            .probe_workloads(ROUND_DEADLINE)
            .await
            .expect("probe round")
            .iter()
            .all(|probe| probe.project_id != up_project && probe.project_id != down_project)
    );

    // One visitor to the healthy app, counted per host by the router.
    assert!(visit(UP_DOMAIN).starts_with("HTTP/1.0 200"));
    let visited = last_visit(up_project).await.expect("the visit is counted");
    tokio::time::sleep(PROBE_UPTIME_WAIT).await;

    let probes = executor
        .probe_workloads(ROUND_DEADLINE)
        .await
        .expect("probe round");
    for probe in &probes {
        println!("{}", serde_json::to_string(probe).expect("serializes"));
    }
    let up = probes
        .iter()
        .find(|probe| probe.project_id == up_project)
        .expect("the healthy app is probed");
    assert_eq!(up.deployment_id, up_deployment);
    assert_eq!(up.outcome, WorkloadProbeOutcome::Up);
    assert_eq!(up.status_code, Some(200));
    assert_eq!(up.failure, None);
    let down = probes
        .iter()
        .find(|probe| probe.project_id == down_project)
        .expect("the failing app is probed");
    assert_eq!(down.outcome, WorkloadProbeOutcome::Down);
    assert_eq!(down.status_code, Some(500));
    assert_eq!(down.failure, Some(WorkloadProbeFailure::Http5xx));
    assert!(probes.iter().all(|probe| probe.is_consistent()));

    // The app saw the probe, named as such.
    let app_log = must(&["logs", UP_APP]);
    assert!(app_log.contains("sakala-uptime"), "{app_log}");

    // The router counted neither probe: idle sleep still sees one visit, and
    // none for the app nobody visited.
    tokio::time::sleep(COUNTER_TICK).await;
    assert_eq!(last_visit(up_project).await, Some(visited));
    assert_eq!(last_visit(down_project).await, None);
}
