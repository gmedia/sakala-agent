use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use base64::{Engine, prelude::BASE64_STANDARD};
use sakala_agent_core::{
    commands::CommandDispatcher,
    logs::redactor::ValueRedactor,
    ports::{
        CleanupRuntimeRequest, CommandOutput, DeployProjectRequest, InspectProjectRequest,
        ReconcileWorkloadRequest, RepositoryCredential, RuntimeExecutionError, RuntimeExecutor,
        RuntimeReporter, RuntimeReporterFactory, SecretString, WorkloadLifecycleRequest,
    },
};
use sakala_agent_protocol::{
    AgentCommand, CommandStatus, CommandType, CrashedWorkloadDetail, DeploymentEvent,
    DeploymentEventLevel, DeploymentLog, DesiredWorkloadState, LogBounds, LogStream,
    ReconcileWorkloadAction, RuntimeCleanupTarget, SleepingPage,
};
use sakala_agent_runtime::{
    CommandSpec, ContainerLogLimits, DockerRuntimeConfig, DockerRuntimeExecutor, ProcessOutput,
    ProcessOutputSink, ProcessRunner, ProcessStream, ProjectDomainSuffixes, RuntimeError,
    health::HostCheck,
};
use serde_json::json;
use tempfile::TempDir;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[tokio::test]
async fn auto_builder_deploys_a_root_dockerfile_and_writes_a_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    let output = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("Dockerfile deployment should complete");

    assert_eq!(
        output.result["requested_resources"]["memory_mb"],
        json!(null)
    );
    assert_eq!(output.result["applied_resources"]["memory_mb"], 256);
    assert_eq!(output.result["applied_resources"]["cpu_millis"], 500);
    assert!(
        output.result.get("finalization_deferred").is_none(),
        "normal completion must not request control-plane repair"
    );

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command.args.iter().any(|argument| argument == "buildx")
            && command.args.iter().any(|argument| argument == "--load")
    }));
    assert!(!commands.iter().any(|command| command.program == "railpack"));
    let run = commands
        .iter()
        .find(|command| {
            command.program == "docker" && command.args.first().is_some_and(|arg| arg == "run")
        })
        .expect("docker run should execute");
    assert!(run.args.iter().any(|argument| argument == "256m"));
    assert!(run.args.iter().any(|argument| argument == "0.5"));
    assert!(run.args.iter().any(|argument| argument == "128"));
    assert!(
        run.args
            .iter()
            .any(|argument| argument == "dev.sakala.workload-kind=web")
    );
    assert!(
        run.args
            .iter()
            .any(|argument| argument == "dev.sakala.agent-id=local-agent-01")
    );
    assert!(
        run.args
            .iter()
            .any(|argument| argument == "dev.sakala.domain=portfolio.run.sakala.localhost")
    );
    assert!(
        run.args
            .iter()
            .any(|argument| argument == "dev.sakala.port=3000")
    );
    let build = commands
        .iter()
        .find(|command| {
            command.program == "docker" && command.args.iter().any(|argument| argument == "buildx")
        })
        .expect("docker build should execute");
    assert!(
        build.args.iter().any(
            |argument| argument == "dev.sakala.project-id=ff66ed4a-6303-4be6-8ef4-63c28b112680"
        )
    );
    assert!(build.args.iter().any(
        |argument| argument == "dev.sakala.deployment-id=4f1f21ef-730d-42d5-a46d-d965353cb993"
    ));
    assert!(
        config
            .caddy_sites_dir
            .join("ff66ed4a-6303-4be6-8ef4-63c28b112680.Caddyfile")
            .exists()
    );
    assert!(
        reporter
            .events
            .lock()
            .expect("event lock")
            .iter()
            .any(|event| event.event_type == "deployment.runtime.ready")
    );
}

#[tokio::test]
async fn docker_preflight_checks_required_runtime_dependencies() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = RuntimeExecutor::preflight(&executor)
        .await
        .expect("fake runtime dependencies should be checked");

    assert!(!report.has_fatal_failure());
    assert_eq!(report.checks.len(), 12);
    let domains = report
        .checks
        .iter()
        .find(|check| check.name == "project-domains")
        .expect("configured project domains are reported");
    assert!(domains.ready && !domains.fatal);
    assert!(
        domains
            .detail
            .contains(&ProjectDomainSuffixes::default().to_string()),
        "{}",
        domains.detail
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "project-networks" && !check.fatal && check.ready)
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "railpack-sandbox" && check.fatal && check.ready)
    );
    assert!(!report.checks.iter().any(|check| check.name == "railpack"));
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "caddy-http-probe" && !check.fatal)
    );
    assert!(report.checks.iter().any(|check| check.name == "git"));
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "caddy-routing")
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "runtime-network")
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "workspace-disk")
    );
}

#[tokio::test]
async fn runtime_owns_bounded_host_telemetry_and_caches_dependency_versions() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let config = runtime_config(&temp);
    fs::create_dir_all(&config.workspace_root).expect("workspace should be available");
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let first = RuntimeExecutor::node_telemetry(&executor)
        .await
        .expect("telemetry snapshot should be available");
    assert_eq!(first.runtime_operational, Some(true));
    assert!(
        first.runtime_dependencies["docker"].is_null(),
        "cached version metadata must not define live readiness"
    );
    runner.live_caddy.store(false, Ordering::SeqCst);
    let second = RuntimeExecutor::node_telemetry(&executor)
        .await
        .expect("second telemetry snapshot should be available");

    assert!(first.disk_total_bytes.is_some());
    assert_eq!(second.runtime_operational, Some(false));
    let commands = runner.commands.lock().expect("command lock");
    assert_eq!(
        commands
            .iter()
            .filter(|command| command.program == "git"
                && command.args.iter().any(|arg| arg == "--version"))
            .count(),
        1
    );
    assert_eq!(
        commands
            .iter()
            .filter(|command| command.program == "docker"
                && command.args.first().is_some_and(|arg| arg == "info"))
            .count(),
        2,
        "live Docker readiness must not be cached"
    );
    assert!(
        commands
            .iter()
            .filter(|command| matches!(
                command.program.as_str(),
                "git" | "docker" | "railpack" | "df" | "du"
            ))
            .all(|command| command.timeout == Some(Duration::from_secs(2)))
    );
}

#[tokio::test]
async fn preflight_reports_each_missing_runtime_dependency_as_fatal() {
    for (program, required_argument, expected_check) in [
        ("git", None, "git"),
        ("docker", Some("version"), "docker"),
        ("docker", Some("buildx"), "docker-buildx"),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(UnavailableDependencyRunner {
            program,
            required_argument,
        });
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);
        let report = RuntimeExecutor::preflight(&executor)
            .await
            .expect("preflight should return a report even when a dependency is absent");
        assert!(report.has_fatal_failure());
        assert!(
            report
                .checks
                .iter()
                .any(|check| check.name == expected_check && !check.ready && check.fatal)
        );
    }
}

#[tokio::test]
async fn preflight_rejects_a_workspace_path_that_cannot_be_created() {
    let temp = TempDir::new().expect("temp directory should be available");
    let workspace_file = temp.path().join("not-a-directory");
    fs::write(&workspace_file, "occupied").expect("workspace fixture should be written");
    let mut config = runtime_config(&temp);
    config.workspace_root = workspace_file;
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    let report = RuntimeExecutor::preflight(&executor)
        .await
        .expect("preflight should return a report");

    assert!(report.has_fatal_failure());
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.name == "workspace" && !check.ready && check.fatal)
    );
}

#[tokio::test]
async fn private_checkout_uses_ephemeral_askpass_without_credential_url_or_arguments() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("auto");
    command.payload["repository_access"] = json!("temporary_credential");
    let payload = command
        .deploy_payload()
        .expect("deployment payload should be valid");

    RuntimeExecutor::deploy_project(
        &executor,
        DeployProjectRequest {
            command_id: command.id,
            project_id: command.project_id.expect("project id"),
            deployment_id: command.deployment_id.expect("deployment id"),
            payload,
            repository_credential: Some(RepositoryCredential {
                username: "x-access-token".to_owned(),
                token: SecretString::new("ghs_installation_token"),
            }),
            cancellation: CancellationToken::new(),
        },
        reporter,
    )
    .await
    .expect("temporary credential should authorize checkout");

    let commands = runner.commands.lock().expect("command lock");
    let remote = commands
        .iter()
        .find(|command| command.program == "git" && command.args.iter().any(|arg| arg == "remote"))
        .expect("git remote should be configured");
    assert!(
        remote
            .args
            .iter()
            .any(|argument| argument == "https://github.com/gmedia/example-app.git")
    );
    assert!(!format!("{commands:?}").contains("ghs_installation_token"));
}

#[tokio::test]
async fn private_inspection_uses_the_same_ephemeral_credential_path() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let command = inspect_command();

    let output = RuntimeExecutor::inspect_project(
        &executor,
        InspectProjectRequest {
            command_id: command.id,
            payload: command
                .inspect_payload()
                .expect("inspection payload should be valid"),
            repository_credential: Some(RepositoryCredential {
                username: "x-access-token".to_owned(),
                token: SecretString::new("ghs_inspection_token"),
            }),
            cancellation: CancellationToken::new(),
        },
        reporter,
    )
    .await
    .expect("temporary credential should authorize inspection");

    assert_eq!(output.result["package_manager"], "pnpm");
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        is_sandbox(command) && command.args.iter().any(|argument| argument == "info")
    }));
    assert!(!format!("{commands:?}").contains("ghs_inspection_token"));
}

#[tokio::test]
async fn control_plane_resource_request_is_applied_and_reported() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("auto");
    command.payload["resources"] = json!({
        "memory_mb": 384,
        "cpu_millis": 750,
        "pids_limit": 200
    });

    let output = dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect("resource request within node ceilings should complete");

    assert_eq!(output.result["requested_resources"]["memory_mb"], 384);
    assert_eq!(output.result["applied_resources"]["memory_mb"], 384);
    let commands = runner.commands.lock().expect("command lock");
    let run = commands
        .iter()
        .find(|command| {
            command.program == "docker" && command.args.first().is_some_and(|arg| arg == "run")
        })
        .expect("docker run should execute");
    assert!(run.args.iter().any(|argument| argument == "384m"));
    assert!(run.args.iter().any(|argument| argument == "0.75"));
    assert!(run.args.iter().any(|argument| argument == "200"));
}

#[tokio::test]
async fn resource_request_above_node_maximum_fails_before_process_execution() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("auto");
    command.payload["resources"] = json!({ "memory_mb": 1024 });

    let error = dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect_err("resource request above node maximum should fail");

    assert!(error.to_string().contains("exceeds this node's maximum"));
    assert!(runner.commands.lock().expect("command lock").is_empty());
}

#[tokio::test]
async fn build_timeout_reports_a_stable_failure_and_cleans_candidate_artifacts() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_build_delay(Duration::from_secs(60)));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.timeout_safety.max_build_timeout = Duration::from_secs(1);
    let workspace = config.workspace_root.join(
        Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b")
            .expect("command UUID")
            .to_string(),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect_err("slow build must exceed its deadline");

    assert_eq!(error.code(), "runtime_timeout");
    assert!(!workspace.exists());
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
}

#[tokio::test]
async fn agent_restart_during_build_cleans_workspace_and_candidate_artifacts() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_build_delay(Duration::from_secs(60)));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let workspace = config.workspace_root.join(
        Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b")
            .expect("command UUID")
            .to_string(),
    );
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let cancellation = CancellationToken::new();
    let command = deploy_command("auto");
    let task_executor = Arc::clone(&executor);
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        CommandDispatcher::new(task_executor)
            .dispatch(&command, reporter, task_cancellation)
            .await
    });

    tokio::time::sleep(Duration::from_millis(50)).await;
    cancellation.cancel();
    let error = task
        .await
        .expect("deployment task should join")
        .expect_err("cancelled deployment should fail");

    assert_eq!(error.code(), "runtime_cancelled");
    assert!(!workspace.exists());
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
}

#[tokio::test]
async fn agent_restart_during_startup_cleans_unactivated_candidate() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_inspect_delay(Duration::from_secs(60)));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let workspace = config.workspace_root.join(
        Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b")
            .expect("command UUID")
            .to_string(),
    );
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let cancellation = CancellationToken::new();
    let command = deploy_command("auto");
    let task_executor = Arc::clone(&executor);
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        CommandDispatcher::new(task_executor)
            .dispatch(&command, reporter, task_cancellation)
            .await
    });

    for _ in 0..100 {
        let candidate_started =
            runner
                .commands
                .lock()
                .expect("command lock")
                .iter()
                .any(|command| {
                    command.program == "docker"
                        && command
                            .args
                            .first()
                            .is_some_and(|argument| argument == "run")
                });
        if candidate_started {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancellation.cancel();
    let error = task
        .await
        .expect("deployment task should join")
        .expect_err("startup interrupted by restart should fail");

    assert_eq!(error.code(), "runtime_cancelled");
    assert!(!workspace.exists());
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "run")
    }));
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
}

#[tokio::test]
async fn node_limits_concurrent_image_builds() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_build_delay(Duration::from_millis(50)));
    let mut config = runtime_config(&temp);
    config.max_concurrent_builds = 1;
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let first = deploy_command("auto");
    let mut second = deploy_command("auto");
    second.id = Uuid::new_v4();
    second.project_id = Some(Uuid::new_v4());
    second.deployment_id = Some(Uuid::new_v4());
    second.payload["domain"] = json!("second.run.sakala.localhost");

    let first_dispatcher = CommandDispatcher::new(executor.clone());
    let second_dispatcher = CommandDispatcher::new(executor);
    let (first_result, second_result) = tokio::join!(
        first_dispatcher.dispatch(
            &first,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        ),
        second_dispatcher.dispatch(
            &second,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        )
    );

    first_result.expect("first deployment should complete");
    second_result.expect("second deployment should complete");
    assert_eq!(runner.max_concurrent_builds.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_new_projects_cannot_exceed_container_admission_limit() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(AdmissionRunner::new());
    let mut config = runtime_config(&temp);
    config.max_active_containers = 1;
    config.max_concurrent_builds = 2;
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let first = deploy_command("auto");
    let mut second = deploy_command("auto");
    second.id = Uuid::new_v4();
    second.project_id = Some(Uuid::new_v4());
    second.deployment_id = Some(Uuid::new_v4());
    second.payload["domain"] = json!("second.run.sakala.localhost");
    let first_dispatcher = CommandDispatcher::new(executor.clone());
    let second_dispatcher = CommandDispatcher::new(executor);

    let (first_result, second_result) = tokio::join!(
        first_dispatcher.dispatch(
            &first,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        ),
        second_dispatcher.dispatch(
            &second,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        )
    );

    assert_eq!(
        usize::from(first_result.is_ok()) + usize::from(second_result.is_ok()),
        1
    );
    let failure = first_result
        .err()
        .or_else(|| second_result.err())
        .expect("one deployment must fail");
    assert_eq!(failure.code(), "runtime_capacity_exceeded");
    assert_eq!(runner.active.lock().expect("capacity lock").len(), 1);
}

#[tokio::test]
async fn build_permit_is_released_before_container_readiness() {
    let temp = TempDir::new().expect("temp directory should be available");
    // Each readiness check waits until both deployments have started their
    // build. With one build slot, that only completes when the first
    // deployment gave its slot back before waiting for readiness; holding it
    // instead deadlocks both until the gate gives up.
    let runner = Arc::new(ReadinessAfterBuildsRunner::new(2));
    let mut config = runtime_config(&temp);
    config.max_concurrent_builds = 1;
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let first = deploy_command("auto");
    let mut second = deploy_command("auto");
    second.id = Uuid::new_v4();
    second.project_id = Some(Uuid::new_v4());
    second.deployment_id = Some(Uuid::new_v4());
    second.payload["domain"] = json!("second.run.sakala.localhost");
    let first_dispatcher = CommandDispatcher::new(executor.clone());
    let second_dispatcher = CommandDispatcher::new(executor);

    let (first_result, second_result) = tokio::join!(
        first_dispatcher.dispatch(
            &first,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        ),
        second_dispatcher.dispatch(
            &second,
            Arc::new(RecordingReporter::default()),
            CancellationToken::new()
        )
    );

    first_result.expect("first deployment should complete");
    second_result.expect("second deployment should complete");
    assert_eq!(*runner.builds_started.borrow(), 2);
}

#[tokio::test]
async fn requested_build_timeout_is_used_when_shorter_than_node_maximum() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_build_delay(Duration::from_secs(2)));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.timeout_safety.max_build_timeout = Duration::from_secs(10);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let mut command = deploy_command("auto");
    command.payload["timeouts"] = json!({
        "build_timeout_seconds": 1,
        "start_timeout_seconds": 5,
        "command_timeout_seconds": 10
    });

    let error = dispatch(executor, &command, reporter)
        .await
        .expect_err("requested build deadline must be enforced");

    assert_eq!(error.code(), "runtime_timeout");
    assert!(
        error
            .to_string()
            .contains("deployment-build exceeded its 1s timeout")
    );
}

#[tokio::test]
async fn timeout_above_node_maximum_is_rejected_before_runtime_processes_start() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.timeout_safety.max_build_timeout = Duration::from_secs(10);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let mut command = deploy_command("auto");
    command.payload["timeouts"] = json!({
        "build_timeout_seconds": 11,
        "start_timeout_seconds": 5,
        "command_timeout_seconds": 20
    });

    let error = dispatch(executor, &command, reporter)
        .await
        .expect_err("timeout above node maximum must be rejected");

    assert_eq!(error.code(), "invalid_runtime_command");
    assert!(
        error
            .to_string()
            .contains("build_timeout_seconds (11s) exceeds")
    );
    assert!(runner.commands.lock().expect("command lock").is_empty());
}

#[tokio::test]
async fn requested_start_timeout_covers_health_readiness() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_inspect_delay(Duration::from_secs(2)));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.timeout_safety.max_start_timeout = Duration::from_secs(10);
    let executor = DockerRuntimeExecutor::with_runner(config, runner);
    let mut command = deploy_command("auto");
    command.payload["timeouts"] = json!({
        "build_timeout_seconds": 5,
        "start_timeout_seconds": 1,
        "command_timeout_seconds": 10
    });

    let error = dispatch(executor, &command, reporter)
        .await
        .expect_err("requested start deadline must cover health readiness");

    assert_eq!(error.code(), "runtime_timeout");
    assert!(
        error
            .to_string()
            .contains("deployment-start exceeded its 1s timeout")
    );
}

#[tokio::test]
async fn auto_builder_falls_back_to_railpack_when_dockerfile_is_absent() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("Railpack fallback should complete");

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        is_sandbox(command) && command.args.iter().any(|argument| argument == "prepare")
    }));
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().starts_with("BUILDKIT_SYNTAX="))
    }));
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command.args.iter().any(|argument| {
                argument == "dev.sakala.deployment-id=4f1f21ef-730d-42d5-a46d-d965353cb993"
            })
    }));
}

#[tokio::test]
async fn project_preview_uses_railpack_info_without_preparing_or_building() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = dispatch(executor, &inspect_command(), Arc::clone(&reporter))
        .await
        .expect("project inspection should complete");

    assert_eq!(output.result["package_manager"], "pnpm");
    assert_eq!(output.result["env_example_found"], true);
    assert_eq!(
        output.result["env_example"],
        json!({
            "file": ".env.example",
            "entries": [{ "key": "APP_URL", "example_value": null }],
            "truncated": false
        })
    );
    assert_eq!(
        output.result["database_hint"],
        json!({
            "likely": false,
            "engine": "unknown",
            "signals": [],
            "suggested_release_command": null
        })
    );
    assert_eq!(output.result["frameworks"], json!([]));
    assert_eq!(output.result["railpack"]["provider"], "node");

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        is_sandbox(command)
            && command.args.iter().any(|argument| argument == "info")
            && command.args.iter().any(|argument| argument == "json")
    }));
    assert!(!commands.iter().any(|command| {
        is_sandbox(command) && command.args.iter().any(|argument| argument == "prepare")
    }));
    assert!(!commands.iter().any(|command| {
        command.program == "docker" && command.args.iter().any(|argument| argument == "buildx")
    }));
}

#[tokio::test]
async fn executor_rejects_non_github_repository_before_starting_a_process() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("auto");
    command.payload["repository_url"] = json!("https://git.example.internal/project.git");

    let error = dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect_err("unsupported repository host must be rejected");

    assert!(
        error
            .to_string()
            .contains("credential-free https://github.com")
    );
    assert!(runner.commands.lock().expect("command lock").is_empty());
}

#[tokio::test]
async fn git_checkout_failure_uses_a_specific_repository_error_code() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FailingGitRunner);
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let error = dispatch(executor, &deploy_command("auto"), reporter)
        .await
        .expect_err("failed fetch should stop deployment");

    assert_eq!(error.code(), "repository_checkout_failed");
}

#[tokio::test]
async fn activated_route_is_not_cleaned_up_when_ready_reporting_fails() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(FailingReadyReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("ready event failure after cutover must not fail deployment");

    assert_eq!(output.result["applied_resources"]["memory_mb"], 256);
    let commands = runner.commands.lock().expect("command lock");
    assert!(!commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
            && command
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().starts_with("sakala-app-"))
    }));
}

#[tokio::test]
async fn cancellation_after_route_cutover_finishes_committed_deployment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let cancellation = CancellationToken::new();
    let reporter = Arc::new(CutoverCancellingReporter {
        cancellation: cancellation.clone(),
    });
    let command = deploy_command("auto");

    let output = CommandDispatcher::new(executor)
        .dispatch(&command, reporter, cancellation)
        .await
        .expect("post-cutover cancellation must finish as committed");

    assert_eq!(output.result["applied_resources"]["memory_mb"], 256);
    let commands = runner.commands.lock().expect("command lock");
    assert!(!commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
            && command.args.iter().any(|argument| {
                argument
                    .to_string_lossy()
                    .starts_with("sakala-app-ff66ed4a")
            })
    }));
}

#[tokio::test]
async fn node_capacity_rejects_a_new_project_but_allows_replacement() {
    let temp = TempDir::new().expect("temp directory should be available");
    let existing_project = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(running_projects([
        existing_project,
        "11111111-1111-4111-8111-111111111111",
    ])));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.max_active_containers = 2;
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("redeploying an existing project must retain a replacement slot");

    let mut new_project = deploy_command("auto");
    new_project.project_id =
        Some(Uuid::parse_str("22222222-2222-4222-8222-222222222222").expect("project UUID"));
    let executor = DockerRuntimeExecutor::with_runner(config, runner);
    let error = dispatch(executor, &new_project, Arc::clone(&reporter))
        .await
        .expect_err("new project must respect node capacity");

    assert_eq!(error.code(), "runtime_capacity_exceeded");
}

#[tokio::test]
async fn successful_redeploy_removes_only_stopped_previous_containers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("previous-container\n")
            .with_previous_container_inspection(previous_container(
                false,
                "old-deployment",
                "",
                "",
            )),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(executor, &deploy_command("auto"), reporter)
        .await
        .expect("redeployment should complete");

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
            && command
                .args
                .iter()
                .any(|argument| argument == "previous-container")
            && !command.args.iter().any(|argument| argument == "--force")
    }));
}

#[tokio::test]
async fn successful_redeploy_stops_and_removes_a_running_previous_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("previous-container\n")
            .with_previous_container_inspection(previous_container(true, "old-deployment", "", "")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(executor, &deploy_command("auto"), reporter)
        .await
        .expect("redeployment should complete");

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "stop")
            && command
                .args
                .iter()
                .any(|argument| argument == "previous-container")
            && command.args.iter().any(|argument| argument == "--time")
    }));
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
            && command
                .args
                .iter()
                .any(|argument| argument == "previous-container")
    }));
}

#[tokio::test]
async fn failed_previous_cleanup_becomes_a_post_commit_finalization_error() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::new_v4();
    let deployment_id = Uuid::new_v4();
    let mut command = deploy_command("auto");
    command.project_id = Some(project_id);
    command.deployment_id = Some(deployment_id);
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("previous-container\n")
            .with_previous_container_inspection(previous_container(true, "old-deployment", "", ""))
            .with_failed_previous_stop(),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = config
        .caddy_sites_dir
        .join(format!("{project_id}.Caddyfile"));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect_err("failed cleanup must enter post-commit repair machinery");
    runner.wait_for_followers(1).await;

    assert_eq!(error.code(), "runtime_container_failed");
    assert!(reporter.deployment_committed());
    assert_eq!(
        reporter
            .committed_output()
            .expect("cutover result must be retained")
            .result["applied_resources"]["memory_mb"],
        256
    );
    assert!(route.exists(), "the committed route must stay active");
    assert!(
        reporter
            .events
            .lock()
            .expect("event lock")
            .iter()
            .any(|event| event.event_type == "deployment.runtime.ready"),
        "ready reporting must still be attempted before propagating cleanup failure"
    );
    assert!(
        reporter
            .logs
            .lock()
            .expect("log lock")
            .iter()
            .any(|log| log.message.contains("previous container cleanup warning"))
    );
    assert!(
        runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|process| process.program == "docker"
                && process
                    .args
                    .first()
                    .is_some_and(|argument| argument == "logs")
                && process.args.iter().any(|argument| argument == "--follow")),
        "log follower must be started before cleanup failure is propagated"
    );
}

#[tokio::test]
async fn deployment_refuses_build_when_workspace_disk_is_below_local_floor() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_df(
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 10000 9900 100 99% /\n",
    ));
    let reporter = Arc::new(RecordingReporter::default());
    let mut config = runtime_config(&temp);
    config.min_workspace_free_bytes = 200 * 1_024;
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(executor, &deploy_command("auto"), reporter)
        .await
        .expect_err("deployment must not begin with critically low workspace disk");

    assert_eq!(error.code(), "runtime_disk_pressure");
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|command| {
                command.program == "git" && command.args.iter().any(|argument| argument == "init")
            })
    );
}

#[tokio::test]
async fn reconciliation_detects_stopped_or_incompletely_labeled_containers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        identity_row("deadbeef", "Exited (1) 2 minutes ago", PROJECT, DEPLOYMENT),
        identity_row(
            "candidate",
            "Created",
            UNROUTED_PROJECT,
            UNROUTED_DEPLOYMENT,
        ),
        identity_row("missing", "Up 10 minutes", "", ""),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = sakala_agent_core::ports::RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation scan should complete");

    assert_eq!(report.inspected_containers, 3);
    assert_eq!(report.orphans.len(), 3);
    assert!(
        report
            .orphans
            .iter()
            .any(|orphan| orphan.reason == "stale stopped deployment container")
    );
    assert!(
        report
            .orphans
            .iter()
            .any(|orphan| orphan.reason == "dangling candidate container was never started")
    );
}

const OLDER_DEPLOYMENT: &str = "0e4a2b6c-1d3f-4a5b-8c7d-9e0f1a2b3c4d";
const UNROUTED_PROJECT: &str = "11111111-1111-4111-8111-111111111111";
const UNROUTED_DEPLOYMENT: &str = "22222222-2222-4222-8222-222222222222";

/// A sleeping project's container is stopped on purpose and kept for the wake;
/// only a stopped container no sleeping route points at is an orphan: an older
/// deployment of the same project, or one with no route at all.
#[tokio::test]
async fn reconciliation_reports_sleeping_containers_as_sleeping_not_orphans() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        identity_row("asleep", "Exited (143) 3 days ago", PROJECT, DEPLOYMENT),
        identity_row("asleep2", "Exited (137) 3 days ago", PROJECT, DEPLOYMENT),
        identity_row(
            "older",
            "Exited (143) 5 days ago",
            PROJECT,
            OLDER_DEPLOYMENT,
        ),
        identity_row(
            "unrouted",
            "Exited (0) 1 day ago",
            UNROUTED_PROJECT,
            UNROUTED_DEPLOYMENT,
        ),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation scan should complete");

    assert_eq!(report.inspected_containers, 4);
    assert!(report.workloads.is_empty());
    let sleeping = report
        .sleeping_workloads
        .iter()
        .map(|workload| workload.container_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(sleeping, ["asleep", "asleep2"]);
    assert_eq!(
        report.sleeping_workloads[0].status,
        "Exited (143) 3 days ago"
    );
    let orphans = report
        .orphans
        .iter()
        .map(|orphan| (orphan.container_id.as_str(), orphan.reason.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        orphans,
        [
            ("older", "stale stopped deployment container"),
            ("unrouted", "stale stopped deployment container"),
        ]
    );
    // The sleeping route stays known, so a route cleanup would not delete it.
    assert!(report.stale_routes.is_empty());

    let capacity = RuntimeExecutor::capacity(&executor)
        .await
        .expect("capacity should be readable");
    assert_eq!(capacity.active_workloads, Some(0));
    assert_eq!(capacity.stopped_workloads, Some(4));
}

#[tokio::test]
async fn reconciliation_discovers_valid_managed_workloads() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(json_lines([identity_row(
            "running",
            "Up 10 minutes",
            PROJECT,
            DEPLOYMENT,
        )])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation scan should complete");

    assert!(report.orphans.is_empty());
    assert_eq!(report.workloads.len(), 1);
    assert_eq!(report.workloads[0].container_id, "running");
    assert_eq!(report.workloads[0].status, "Up 10 minutes");
}

#[tokio::test]
async fn agent_restart_recovers_healthy_workload_and_orphan_visibility() {
    let temp = TempDir::new().expect("temp directory should be available");
    let asleep_project = "55555555-5555-4555-8555-555555555555";
    let asleep_deployment = "66666666-6666-4666-8666-666666666666";
    let config = runtime_config(&temp);
    // A project idle sleep stopped before the restart keeps its sleeping route.
    write_route(
        &config,
        asleep_project,
        &sleeping_route(asleep_project, asleep_deployment),
    );
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        identity_row("healthy", "Up 10 minutes (healthy)", PROJECT, DEPLOYMENT),
        identity_row(
            "candidate",
            "Created",
            UNROUTED_PROJECT,
            UNROUTED_DEPLOYMENT,
        ),
        identity_row(
            "asleep",
            "Exited (143) 2 hours ago",
            asleep_project,
            asleep_deployment,
        ),
    ])));

    let recovered = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let report = RuntimeExecutor::reconcile(&recovered)
        .await
        .expect("new agent process should reconcile existing runtime state");
    let health = RuntimeExecutor::health_snapshot(&recovered)
        .await
        .expect("new agent process should recheck recovered workload health");

    assert_eq!(report.workloads.len(), 1);
    assert_eq!(
        report
            .orphans
            .iter()
            .map(|orphan| orphan.container_id.as_str())
            .collect::<Vec<_>>(),
        ["candidate"]
    );
    assert_eq!(
        report
            .sleeping_workloads
            .iter()
            .map(|workload| workload.container_id.as_str())
            .collect::<Vec<_>>(),
        ["asleep"]
    );
    assert!(report.stale_routes.is_empty());
    // The fake runner answers every `docker ps` with the same listing.
    assert_eq!(health.len(), 3);
    assert!(
        health
            .iter()
            .any(|snapshot| snapshot.workload.container_id == "healthy" && snapshot.ready)
    );
    assert!(!runner.commands.lock().expect("command lock").iter().any(|command| {
        command.program == "docker"
            && matches!(command.args.first().map(|value| value.to_string_lossy()), Some(ref action) if action == "run" || action == "rm" || action == "start")
    }));
}

#[tokio::test]
async fn agent_restart_restores_bounded_log_follower_without_duplicates() {
    let temp = TempDir::new().expect("temp directory should be available");
    let command_id = Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b")
        .expect("command UUID should be valid");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(json_lines([identity_row(
                "healthy",
                "Up 10 minutes (healthy)",
                PROJECT,
                DEPLOYMENT,
            )]))
            .with_workload_lookup(bounded_lookup_line(
                "healthy",
                "Up 10 minutes (healthy)",
                command_id,
            ))
            .with_follow_delay(Duration::from_secs(60)),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let factory = Arc::new(RecordingReporterFactory::default());

    let first = RuntimeExecutor::recover(&executor, Some(factory.clone()))
        .await
        .expect("restart recovery should reattach the log follower");
    let second = RuntimeExecutor::recover(&executor, Some(factory.clone()))
        .await
        .expect("repeated recovery should remain idempotent");

    assert_eq!(first.recovered_execution_records, 1);
    assert_eq!(first.reattached_log_followers, 1);
    assert_eq!(second.recovered_execution_records, 1);
    assert_eq!(second.reattached_log_followers, 0);
    assert_eq!(factory.created.load(Ordering::SeqCst), 2);
    runner.wait_for_followers(1).await;
    assert_eq!(runner.count_commands(is_log_follower), 1);
    RuntimeExecutor::shutdown(&executor)
        .await
        .expect("recovered follower should stop during shutdown");
}

#[tokio::test]
async fn legacy_container_metadata_is_reported_without_aborting_recovery() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(json_lines([identity_row(
                "legacy",
                "Up 10 minutes",
                PROJECT,
                DEPLOYMENT,
            )]))
            .with_workload_lookup(json_lines([json!({
                "id": "legacy",
                "status": "Up 10 minutes",
                "domain": "",
                "port": "",
                "command_id": "",
            })])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = RuntimeExecutor::recover(
        &executor,
        Some(Arc::new(RecordingReporterFactory::default())),
    )
    .await
    .expect("legacy metadata must not fail global recovery");

    assert_eq!(report.workloads.len(), 1);
    assert_eq!(report.compatibility_issues.len(), 1);
    assert!(
        report.compatibility_issues[0]
            .reason
            .contains("redeploy is required")
    );
    assert_eq!(report.reattached_log_followers, 0);
}

#[tokio::test]
async fn exited_workload_does_not_keep_a_route_alive() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680")
        .expect("project UUID should be valid");
    let config = runtime_config(&temp);
    fs::create_dir_all(&config.caddy_sites_dir).expect("route directory should be created");
    fs::write(
        config
            .caddy_sites_dir
            .join(format!("{project_id}.Caddyfile")),
        format!("# Managed by sakala-agent for project {project_id}.\nexample.test:80 {{}}\n"),
    )
    .expect("managed route should be written");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(json_lines([identity_row(
            "deadbeef",
            "Exited (1) 2 minutes ago",
            PROJECT,
            DEPLOYMENT,
        )])),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation should complete");

    assert_eq!(report.stale_routes.len(), 1);
    assert_eq!(report.stale_routes[0].project_id, project_id);
}

fn image_removals(runner: &FakeRunner) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| {
            command.program == "docker"
                && command
                    .args
                    .first()
                    .is_some_and(|argument| argument == "image")
                && command.args.get(1).is_some_and(|argument| argument == "rm")
        })
        .map(|command| string_arguments(command)[2..].to_vec())
        .collect()
}

async fn clean_images(executor: &DockerRuntimeExecutor) -> CommandOutput {
    RuntimeExecutor::cleanup_runtime(
        executor,
        CleanupRuntimeRequest {
            command_id: Uuid::new_v4(),
            approved: true,
            targets: vec![RuntimeCleanupTarget::StaleImages],
            cancellation: CancellationToken::new(),
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("approved cleanup should complete")
}

/// Railpack images of earlier Agents have no labels at all. Image GC finds
/// them by their names, and applies the same rules: the active and the
/// previous image stay, and an image with a name outside the project's
/// repository is never touched.
#[tokio::test]
async fn approved_image_cleanup_also_collects_unlabelled_images_by_their_names() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project = Uuid::new_v4();
    let deleted = Uuid::new_v4();
    let own = |tag: &str| format!("sakala/project-{project}:{tag}");
    let (old, previous, shared) = (own("old"), own("previous-one"), own("shared"));
    let gone = format!("sakala/project-{deleted}:gone");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("active-container\n")
            .with_images(&[("sha256:active", project, "2020-01-03T00:00:00Z", 3_000)])
            .with_unlabelled_images(&[
                ("sha256:old", &[old.as_str()], "2020-01-01T00:00:00Z", 1_000),
                (
                    "sha256:previous",
                    &[previous.as_str()],
                    "2020-01-02T00:00:00Z",
                    2_000,
                ),
                (
                    "sha256:shared",
                    &[shared.as_str(), "nginx:latest"],
                    "2020-01-01T00:00:00Z",
                    4_000,
                ),
                (
                    "sha256:gone",
                    &[gone.as_str()],
                    "2020-01-01T00:00:00Z",
                    5_000,
                ),
                (
                    "sha256:caddy",
                    &["caddy:2.11.3-alpine"],
                    "2020-01-01T00:00:00Z",
                    6_000,
                ),
            ])
            .with_image_users(json_lines([image_user("sha256:active", project)])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = clean_images(&executor).await;

    let mut removals = image_removals(&runner);
    removals.sort();
    let mut expected = vec![vec![gone], vec![old]];
    expected.sort();
    assert_eq!(removals, expected);
    assert_eq!(output.result["removed_images"], 2);
    assert_eq!(output.result["reclaimed_image_bytes"], 6_000);
    let commands = runner.commands.lock().expect("command lock");
    let inspected = commands
        .iter()
        .filter(|command| {
            command
                .args
                .first()
                .is_some_and(|argument| argument == "image")
                && command
                    .args
                    .get(1)
                    .is_some_and(|argument| argument == "inspect")
        })
        .flat_map(string_arguments)
        .collect::<Vec<_>>();
    assert!(
        !inspected.contains(&"sha256:caddy".to_owned()),
        "an image outside every project repository is not even inspected"
    );
}

/// Every deployment image keeps its own tag, so none is ever dangling and
/// `docker image prune` without `-a` removed nothing at all.
#[tokio::test]
async fn approved_image_cleanup_removes_old_project_images_but_keeps_active_and_previous() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project = Uuid::new_v4();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("active-container\n")
            .with_images(&[
                ("sha256:oldest", project, "2020-01-01T00:00:00Z", 1_000),
                ("sha256:previous", project, "2020-01-02T00:00:00Z", 2_000),
                ("sha256:active", project, "2020-01-03T00:00:00Z", 3_000),
            ])
            .with_image_users(json_lines([json!({"image": "sha256:active"})])),
    );
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = clean_images(&executor).await;

    assert_eq!(output.result["removed_images"], 1);
    assert_eq!(output.result["reclaimed_image_bytes"], 1_000);
    assert_eq!(
        image_removals(&runner),
        [[format!("sakala/project-{project}:sha256:oldest-tag")]]
    );
    let commands = runner.commands.lock().expect("command lock");
    let listing = commands
        .iter()
        .find(|command| {
            command.program == "docker" && command.args.iter().any(|argument| argument == "ls")
        })
        .expect("image listing");
    let listing = string_arguments(listing);
    assert!(listing.contains(&"label=dev.sakala.managed=true".to_owned()));
    assert!(!listing.iter().any(|argument| argument.contains(".Label")));
    assert!(!commands.iter().any(|command| {
        command
            .args
            .iter()
            .any(|argument| argument == "prune" || argument == "--force")
    }));
}

#[tokio::test]
async fn reconciliation_reports_the_images_cleanup_would_remove_without_removing_them() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::new_v4();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_images(&[
                ("sha256:stale", project_id, "2020-01-01T00:00:00Z", 1_024),
                ("sha256:newest", project_id, "2020-01-02T00:00:00Z", 1_024),
            ])
            .with_project_container(project_id),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation should inventory images before cleanup");

    assert_eq!(report.stale_images.len(), 1);
    assert_eq!(report.stale_images[0].image_id, "sha256:stale");
    assert_eq!(report.stale_images[0].project_id, Some(project_id));
    assert_eq!(report.reclaimed_image_bytes, 0);
    assert!(image_removals(&runner).is_empty());
}

#[tokio::test]
async fn reconciliation_does_not_report_a_recent_image_as_stale() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::new_v4();
    let created = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("current time should format");
    let runner = Arc::new(FakeRunner::new(true).with_images(&[
        ("sha256:recent", project_id, &created, 1),
        ("sha256:newest", project_id, &created, 1),
    ]));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation should inspect recent image age");

    assert!(report.stale_images.is_empty());
}

#[tokio::test]
async fn approved_cleanup_runs_only_requested_sakala_targets() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project = Uuid::new_v4();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_images(&[
                ("sha256:old", project, "2020-01-01T00:00:00Z", 2_048),
                ("sha256:new", project, "2020-01-02T00:00:00Z", 2_048),
            ])
            .with_project_container(project),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = clean_images(&executor).await;

    assert_eq!(output.result["reclaimed_image_bytes"], 2_048);
    assert_eq!(output.result["cleaned_routes"], 0);
    assert_eq!(output.result["cleaned_workspaces"], 0);
    let commands = runner.commands.lock().expect("command lock");
    assert!(!commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
}

#[tokio::test]
async fn reconciliation_applies_only_explicit_safe_workload_actions() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID");
    let deployment_id =
        Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").expect("deployment UUID");
    let runner =
        Arc::new(FakeRunner::new(true).with_docker_ps(route_lookup_line("candidate", "Created")));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id,
            deployment_id,
            desired_state: DesiredWorkloadState::Missing,
            actions: vec![ReconcileWorkloadAction::CleanupFailedCandidate],
            cancellation: CancellationToken::new(),
            reporter_factory: None,
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("explicit failed candidate cleanup should succeed");

    assert_eq!(
        output.result["actions_applied"][0]["action"],
        "cleanup_failed_candidate"
    );
    assert!(
        runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|command| {
                command.program == "docker"
                    && command
                        .args
                        .first()
                        .is_some_and(|argument| argument == "rm")
                    && command.args.iter().any(|argument| argument == "candidate")
                    && !command.args.iter().any(|argument| argument == "--force")
            })
    );
}

#[tokio::test]
async fn restarted_log_follower_reports_under_the_original_deploy_command() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID");
    let deployment_id =
        Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").expect("deployment UUID");
    let deploy_command_id =
        Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b").expect("deploy command UUID");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(json_lines([identity_row(
                "healthy",
                "Up 10 minutes (healthy)",
                PROJECT,
                DEPLOYMENT,
            )]))
            .with_workload_lookup(bounded_lookup_line(
                "healthy",
                "Up 10 minutes (healthy)",
                deploy_command_id,
            ))
            .with_follow_lines(&["app listening on :3000"])
            .with_follow_delay(Duration::from_secs(60)),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);
    let factory = Arc::new(RecordingReporterFactory::default());
    let reconcile_reporter = Arc::new(RecordingReporter::default());

    let output = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id,
            deployment_id,
            desired_state: DesiredWorkloadState::Running,
            actions: vec![ReconcileWorkloadAction::RestartLogFollower],
            cancellation: CancellationToken::new(),
            reporter_factory: Some(factory.clone()),
        },
        reconcile_reporter.clone(),
    )
    .await
    .expect("explicit follower restart should succeed");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        output.result["actions_applied"][0],
        json!({
            "action": "restart_log_follower",
            "started": true,
            "command_id": deploy_command_id,
        })
    );
    let reporters = factory.reporters.lock().expect("factory lock").clone();
    assert_eq!(
        reporters.len(),
        1,
        "one reporter bound to the deploy command"
    );
    let (command_id, log_bounds, follower_reporter) = &reporters[0];
    assert_eq!(*command_id, deploy_command_id);
    assert_eq!(
        *log_bounds,
        LogBounds {
            max_line_length: Some(1024),
            max_batch_lines: Some(20),
            max_total_bytes: Some(65536),
            runtime_max_bytes_per_day: None,
        }
    );
    let follower_logs = follower_reporter.logs.lock().expect("log lock").clone();
    assert_eq!(follower_logs.len(), 1);
    assert_eq!(follower_logs[0].message, "[runtime] app listening on :3000");
    assert!(
        reconcile_reporter.logs.lock().expect("log lock").is_empty(),
        "the reconcile command reporter must never carry follower output"
    );
    RuntimeExecutor::shutdown(&executor)
        .await
        .expect("follower should stop during shutdown");
}

#[tokio::test]
async fn restart_log_follower_is_refused_without_a_deploy_command_identity() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID");
    let deployment_id =
        Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").expect("deployment UUID");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(json_lines([identity_row(
                "legacy",
                "Up 10 minutes (healthy)",
                PROJECT,
                DEPLOYMENT,
            )]))
            .with_workload_lookup(json_lines([extend(
                route_lookup_row("legacy", "Up 10 minutes (healthy)"),
                json!({"command_id": ""}),
            )])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id,
            deployment_id,
            desired_state: DesiredWorkloadState::Running,
            actions: vec![ReconcileWorkloadAction::RestartLogFollower],
            cancellation: CancellationToken::new(),
            reporter_factory: Some(Arc::new(RecordingReporterFactory::default())),
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("legacy workload cannot restart a follower under an unknown command");

    assert_eq!(error.code(), "invalid_runtime_command");
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|command| { command.args.iter().any(|argument| argument == "--follow") })
    );
}

#[tokio::test]
async fn reconciliation_restores_known_route_only_when_explicitly_instructed() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project_id = Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID");
    let deployment_id =
        Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").expect("deployment UUID");
    let config = runtime_config(&temp);
    let route_path = config
        .caddy_sites_dir
        .join(format!("{project_id}.Caddyfile"));
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("running", "Up 10 minutes (healthy)")),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let output = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id,
            deployment_id,
            desired_state: DesiredWorkloadState::Running,
            actions: vec![ReconcileWorkloadAction::RestoreRoute],
            cancellation: CancellationToken::new(),
            reporter_factory: None,
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("explicit route restoration should succeed");

    assert_eq!(
        output.result["actions_applied"][0]["action"],
        "restore_route"
    );
    assert!(route_path.exists());
    assert!(
        fs::read_to_string(route_path)
            .expect("route should be readable")
            .starts_with(&format!(
                "# Managed by sakala-agent for project {project_id} deployment {deployment_id}."
            ))
    );
}

#[tokio::test]
async fn reconciliation_reports_drift_without_mutating_the_workload() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("workload", "Up 1 minute")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id: "ff66ed4a-6303-4be6-8ef4-63c28b112680"
                .parse()
                .expect("project id"),
            deployment_id: "4f1f21ef-730d-42d5-a46d-d965353cb993"
                .parse()
                .expect("deployment id"),
            desired_state: DesiredWorkloadState::Stopped,
            actions: Vec::new(),
            cancellation: CancellationToken::new(),
            reporter_factory: None,
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("reconciliation should report drift");

    assert_eq!(output.result["desired_state"], "stopped");
    assert_eq!(output.result["actual_state"], "running");
    assert_eq!(output.result["in_sync"], false);
    assert!(runner.commands.lock().expect("command lock").iter().all(|command| {
        !(command.program == "docker"
            && matches!(command.args.first().map(|value| value.to_string_lossy()), Some(ref action) if action == "start" || action == "stop" || action == "rm"))
    }));
}

#[tokio::test]
async fn reconciliation_reports_missing_workload_without_creating_one() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id: "ff66ed4a-6303-4be6-8ef4-63c28b112680"
                .parse()
                .expect("project id"),
            deployment_id: "4f1f21ef-730d-42d5-a46d-d965353cb993"
                .parse()
                .expect("deployment id"),
            desired_state: DesiredWorkloadState::Running,
            actions: Vec::new(),
            cancellation: CancellationToken::new(),
            reporter_factory: None,
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("missing workload should be reported");

    assert_eq!(output.result["actual_state"], "missing");
    assert_eq!(output.result["in_sync"], false);
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|command| {
                command.program == "docker"
                    && command
                        .args
                        .first()
                        .is_some_and(|argument| argument == "run")
            })
    );
}

#[tokio::test]
async fn runtime_health_snapshot_only_checks_active_workloads_and_marks_unhealthy_state() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        identity_row("healthy", "Up 10 minutes (healthy)", PROJECT, DEPLOYMENT),
        identity_row(
            "unhealthy",
            "Up 1 minute (unhealthy)",
            UNROUTED_PROJECT,
            UNROUTED_DEPLOYMENT,
        ),
        identity_row("invalid", "Up 1 minute", "", ""),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let snapshots = RuntimeExecutor::health_snapshot(&executor)
        .await
        .expect("health snapshot should complete");

    assert_eq!(snapshots.len(), 2);
    assert!(snapshots.iter().any(|snapshot| {
        snapshot.workload.container_id == "healthy" && snapshot.ready && snapshot.reason.is_none()
    }));
    assert!(snapshots.iter().any(|snapshot| {
        snapshot.workload.container_id == "unhealthy"
            && !snapshot.ready
            && snapshot
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("unhealthy"))
    }));
}

#[tokio::test]
async fn sleep_stops_managed_workload_without_removing_the_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("sleeping", "Up 1 minute")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::sleep_project(&executor, lifecycle_request(), reporter)
        .await
        .expect("sleep should stop an existing workload");

    assert_eq!(output.result["status"], "sleeping");
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "stop")
    }));
    assert!(!commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
}

#[tokio::test]
async fn stop_removes_workload_container_but_not_its_image() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("stopping", "Up 1 minute")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::stop_project(&executor, lifecycle_request(), reporter)
        .await
        .expect("stop should remove an existing workload");

    assert_eq!(output.result["status"], "stopped");
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "rm")
    }));
    assert!(!commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "image")
            && command.args.get(1).is_some_and(|argument| argument == "rm")
    }));
}

fn position(runner: &FakeRunner, matches: impl Fn(&[String]) -> bool) -> Option<usize> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(|command| command.program == "docker" && matches(&string_arguments(command)))
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .expect("current time should format")
}

/// The control plane sets `remove_images` when the project was deleted. Without
/// it the active and previous images stayed on the node forever.
#[tokio::test]
async fn stopping_a_deleted_project_removes_all_its_images_after_the_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut request = lifecycle_request();
    request.remove_images = true;
    let project = request.project_id;
    let other = Uuid::new_v4();
    let fresh = now_rfc3339();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(route_lookup_line("stopping", "Up 1 minute"))
            .with_images(&[
                ("sha256:active", project, "2020-01-02T00:00:00Z", 3_000),
                ("sha256:fresh", project, &fresh, 2_000),
                ("sha256:other", other, "2020-01-01T00:00:00Z", 1),
            ]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::stop_project(&executor, request, reporter)
        .await
        .expect("stop should remove the workload and the images");

    assert_eq!(output.result["status"], "stopped");
    assert_eq!(output.result["removed_images"], 2);
    assert_eq!(output.result["reclaimed_image_bytes"], 5_000);
    assert_eq!(
        image_removals(&runner),
        [
            [format!("sakala/project-{project}:sha256:active-tag")],
            [format!("sakala/project-{project}:sha256:fresh-tag")],
        ]
    );
    let container_removed = position(&runner, |args| {
        args.first().is_some_and(|argument| argument == "rm")
    })
    .expect("container removal");
    let first_image_removed = position(&runner, |args| {
        args.first().is_some_and(|argument| argument == "image")
            && args.get(1).is_some_and(|argument| argument == "rm")
    })
    .expect("image removal");
    assert!(container_removed < first_image_removed);
    assert!(
        position(&runner, |args| {
            args.get(1).is_some_and(|argument| argument == "ls")
                && args.contains(&format!("label=dev.sakala.project-id={project}"))
        })
        .is_some(),
        "the listing is narrowed to the deleted project"
    );
}

#[tokio::test]
async fn a_repeated_delete_stop_still_removes_images_left_behind() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut request = lifecycle_request();
    request.remove_images = true;
    let project = request.project_id;
    let runner = Arc::new(FakeRunner::new(true).with_images(&[(
        "sha256:left",
        project,
        "2020-01-01T00:00:00Z",
        7,
    )]));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output =
        RuntimeExecutor::stop_project(&executor, request, Arc::new(RecordingReporter::default()))
            .await
            .expect("stop should be idempotent when the workload is absent");

    assert_eq!(output.result["status"], "already_stopped");
    assert_eq!(output.result["removed_images"], 1);
    assert_eq!(
        image_removals(&runner),
        [[format!("sakala/project-{project}:sha256:left-tag")]]
    );
}

#[tokio::test]
async fn image_gc_removes_every_image_of_a_project_without_containers_past_the_grace() {
    let temp = TempDir::new().expect("temp directory should be available");
    let orphan = Uuid::new_v4();
    let kept = Uuid::new_v4();
    let fresh = now_rfc3339();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_images(&[
                ("sha256:gone-old", orphan, "2020-01-01T00:00:00Z", 10),
                ("sha256:gone-newest", orphan, "2020-01-02T00:00:00Z", 20),
                ("sha256:too-fresh", orphan, &fresh, 30),
                ("sha256:kept-previous", kept, "2020-01-01T00:00:00Z", 40),
            ])
            .with_project_container(kept),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let cleanup = RuntimeExecutor::collect_stale_images(&executor)
        .await
        .expect("image GC should run");

    assert_eq!(cleanup.removed_images, 2);
    assert_eq!(cleanup.reclaimed_bytes, 30);
    assert_eq!(
        image_removals(&runner),
        [
            [format!("sakala/project-{orphan}:sha256:gone-newest-tag")],
            [format!("sakala/project-{orphan}:sha256:gone-old-tag")],
        ]
    );
}

#[tokio::test]
async fn stop_missing_workload_removes_stale_owned_route_idempotently() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let request = lifecycle_request();
    fs::create_dir_all(&config.caddy_sites_dir).expect("route directory should be created");
    let route = config
        .caddy_sites_dir
        .join(format!("{}.Caddyfile", request.project_id));
    fs::write(
        &route,
        format!(
            "# Managed by sakala-agent for project {} deployment {}.\nexample.test:80 {{}}\n",
            request.project_id, request.deployment_id
        ),
    )
    .expect("managed route should be written");
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    let output =
        RuntimeExecutor::stop_project(&executor, request, Arc::new(RecordingReporter::default()))
            .await
            .expect("stop should be idempotent when the workload is absent");

    assert_eq!(output.result["status"], "already_stopped");
    assert!(!route.exists());
}

#[tokio::test]
async fn stale_stop_command_cannot_remove_a_newer_deployment_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let stale_request = lifecycle_request();
    let current_deployment = Uuid::new_v4();
    fs::create_dir_all(&config.caddy_sites_dir).expect("route directory should be created");
    let route = config
        .caddy_sites_dir
        .join(format!("{}.Caddyfile", stale_request.project_id));
    let current_route = format!(
        "# Managed by sakala-agent for project {} deployment {current_deployment}.\nexample.test:80 {{}}\n",
        stale_request.project_id
    );
    fs::write(&route, &current_route).expect("current route should be written");
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    let output = RuntimeExecutor::stop_project(
        &executor,
        stale_request,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stale stop should remain idempotent");

    assert_eq!(output.result["status"], "already_stopped");
    assert_eq!(
        fs::read_to_string(route).expect("current route must remain"),
        current_route
    );
}

#[tokio::test]
async fn sleep_missing_workload_reports_drift_instead_of_success() {
    let temp = TempDir::new().expect("temp directory should be available");
    let executor =
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::new(FakeRunner::new(true)));

    let error = RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("sleep cannot retain an absent container");

    assert_eq!(error.code(), "runtime_workload_not_found");
}

#[tokio::test]
async fn wake_starts_stopped_workload_and_restores_its_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("sleeping", "Exited (0) 1 minute ago")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route_path = config
        .caddy_sites_dir
        .join("ff66ed4a-6303-4be6-8ef4-63c28b112680.Caddyfile");
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::wake_project(&executor, lifecycle_request(), reporter)
        .await
        .expect("wake should restore a sleeping workload");

    assert_eq!(output.result["status"], "ready");
    assert!(route_path.exists());
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "start")
    }));
}

const PROJECT: &str = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
const DEPLOYMENT: &str = "4f1f21ef-730d-42d5-a46d-d965353cb993";
const EXITED_WORKLOAD: &str = "{\"id\":\"sleeping\",\"status\":\"Exited (0) 1 minute ago\",\"domain\":\"portfolio.run.sakala.localhost\",\"port\":\"3000\"}\n";

fn route_path(config: &DockerRuntimeConfig, project: &str) -> std::path::PathBuf {
    config.caddy_sites_dir.join(format!("{project}.Caddyfile"))
}

fn sleeping_route(project: &str, deployment: &str) -> String {
    format!(
        "# Managed by sakala-agent for project {project} deployment {deployment} (sleeping).\nportfolio.run.sakala.localhost:80 {{\n\trespond \"asleep\" 503\n}}\n"
    )
}

fn write_route(config: &DockerRuntimeConfig, project: &str, content: &str) -> std::path::PathBuf {
    fs::create_dir_all(&config.caddy_sites_dir).expect("route directory should be created");
    let path = route_path(config, project);
    fs::write(&path, content).expect("route should be written");
    path
}

fn command_position(runner: &FakeRunner, matches: impl Fn(&[String]) -> bool) -> Option<usize> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(|command| command.program == "docker" && matches(&string_arguments(command)))
}

#[tokio::test]
async fn sleep_puts_the_sleeping_page_on_the_project_domain() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("sleeping", "Up 1 minute")),
    );
    let mut config = runtime_config(&temp);
    config.public_api_url = "https://api.staging.sakala.dev/".to_owned();
    let route = write_route(
        &config,
        PROJECT,
        &format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy app:3000\n}}\n"
        ),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep should succeed");

    assert_eq!(output.result["status"], "sleeping");
    let content = fs::read_to_string(&route).expect("the sleeping route replaces the route");
    assert!(
        content.starts_with(&format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT} (sleeping).\nportfolio.run.sakala.localhost:80 {{\n"
        )),
        "{content}"
    );
    assert!(!content.contains("reverse_proxy"), "{content}");
    assert!(
        content.contains("\t\tSAKALA_SLEEPING_PAGE 503\n"),
        "{content}"
    );
    assert!(content.contains(
        "const wakeUrl=\"https://api.staging.sakala.dev/api/v1/public/projects/portfolio/wake\";"
    ));
    // The page goes up once the container is stopped, through the same
    // validate-and-reload as any route.
    let stopped = command_position(&runner, |args| args.first().is_some_and(|a| a == "stop"))
        .expect("docker stop");
    let validated = command_position(&runner, |args| args.iter().any(|a| a == "validate"))
        .expect("caddy validate");
    let reloaded =
        command_position(&runner, |args| args.iter().any(|a| a == "reload")).expect("caddy reload");
    assert!(stopped < validated && validated < reloaded);
}

#[tokio::test]
async fn sleep_removes_the_route_when_the_sleeping_page_cannot_be_built() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("sleeping", "Up 1 minute")),
    );
    let mut config = runtime_config(&temp);
    config.public_api_url = "not a URL".to_owned();
    let route = write_route(
        &config,
        PROJECT,
        &format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{}}\n"
        ),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let output = RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep still succeeds as it did before sleeping pages");

    assert_eq!(output.result["status"], "sleeping");
    assert!(!route.exists(), "the route is removed instead");
}

#[tokio::test]
async fn wake_replaces_the_sleeping_page_with_the_serving_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD));
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake should restore the serving route");

    let content = fs::read_to_string(&route).expect("route");
    assert!(
        content.starts_with(&format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy sakala-app-"
        )),
        "{content}"
    );
    assert!(!content.contains("(sleeping)"), "{content}");
    // Capacity is checked before the container starts, as for a deployment.
    let capacity = command_position(&runner, |args| {
        args.first().is_some_and(|a| a == "ps")
            && !args.iter().any(|a| a == "--all")
            && args.iter().any(|a| {
                a.starts_with("{\"project_id\":{{json (.Label \"dev.sakala.project-id\")}}")
            })
    })
    .expect("capacity probe");
    let started = command_position(&runner, |args| args.first().is_some_and(|a| a == "start"))
        .expect("docker start");
    assert!(capacity < started);
    // The serving route goes back with `caddy reload` alone: Caddy's reload
    // refuses an invalid route and keeps the sleeping page, so a separate
    // `caddy validate` would only add a `docker exec` while a visitor waits.
    let reloaded =
        command_position(&runner, |args| args.iter().any(|a| a == "reload")).expect("caddy reload");
    assert!(started < reloaded);
    assert_eq!(
        command_position(&runner, |args| args.iter().any(|a| a == "validate")),
        None
    );
}

/// Refuses every `caddy reload`, as Caddy does for a route it cannot load;
/// everything else goes to `FakeRunner`.
struct ReloadRefusingRunner(FakeRunner);

#[async_trait]
impl ProcessRunner for ReloadRefusingRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if spec.program == "docker" && spec.args.iter().any(|a| a == "reload") {
            self.0
                .commands
                .lock()
                .expect("command lock")
                .push(spec.clone());
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "Error: loading new config: simulated".to_owned(),
            });
        }
        self.0.run(spec, sink).await
    }
}

#[tokio::test]
async fn a_wake_whose_route_the_router_refuses_keeps_the_sleeping_page() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(ReloadRefusingRunner(
        FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD),
    ));
    let config = runtime_config(&temp);
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a route the router refuses cannot wake the project");

    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
    assert_eq!(stops_of(&runner.0), [["stop", "--time", "10", "sleeping"]]);
    assert_eq!(
        command_position(&runner.0, |args| args.iter().any(|a| a == "validate")),
        None
    );
}

#[tokio::test]
async fn a_deploy_still_validates_the_route_before_reloading() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD));
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    RuntimeExecutor::restart_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("restart writes the serving route");

    let validated = command_position(&runner, |args| args.iter().any(|a| a == "validate"))
        .expect("caddy validate");
    let reloaded =
        command_position(&runner, |args| args.iter().any(|a| a == "reload")).expect("caddy reload");
    assert!(validated < reloaded);
}

fn sleep_request(page: SleepingPage) -> WorkloadLifecycleRequest {
    WorkloadLifecycleRequest {
        sleeping_page: page,
        ..lifecycle_request()
    }
}

const RUNNING_WORKLOAD: &str = "{\"id\":\"sleeping\",\"status\":\"Up 1 minute\",\"domain\":\"portfolio.run.sakala.localhost\",\"port\":\"3000\"}\n";

/// Puts the project to sleep with `page` through the executor, as a
/// `SleepProject` would, and returns the route file it wrote.
async fn sleep_with_page(config: &DockerRuntimeConfig, page: SleepingPage) -> std::path::PathBuf {
    let route = write_route(
        config,
        PROJECT,
        &format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy app:3000\n}}\n"
        ),
    );
    let executor = DockerRuntimeExecutor::with_runner(
        config.clone(),
        Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD)),
    );
    let output = RuntimeExecutor::sleep_project(
        &executor,
        sleep_request(page),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep should succeed");
    assert_eq!(output.result["status"], "sleeping");
    route
}

#[tokio::test]
async fn sleep_can_put_the_unavailable_page_on_the_project_domain() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    // The unavailable page asks nobody to wake the project, so it needs no
    // wake URL and goes up even where a waking page could not be built.
    config.public_api_url = "not a URL".to_owned();

    let route = sleep_with_page(&config, SleepingPage::Unavailable).await;

    let content = fs::read_to_string(&route).expect("the unavailable page replaces the route");
    assert!(
        content.starts_with(&format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT} (sleeping).\nportfolio.run.sakala.localhost:80 {{\n"
        )),
        "{content}"
    );
    assert!(
        content.contains("\t\t<h1>Aplikasi ini sedang tidak tersedia</h1>\n"),
        "{content}"
    );
    assert!(
        content.contains("\t\tCache-Control \"no-store\"\n"),
        "{content}"
    );
    assert!(
        content.contains("\t\tX-Robots-Tag \"noindex\"\n"),
        "{content}"
    );
    assert!(
        content.ends_with("\t\tSAKALA_SLEEPING_PAGE 503\n}\n"),
        "{content}"
    );
    for active in ["Retry-After", "<script", "fetch", "reload", "reverse_proxy"] {
        assert!(!content.contains(active), "{active} in {content}");
    }
}

#[tokio::test]
async fn sleep_without_a_page_still_shows_the_waking_page() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    config.public_console_url = Some("https://app.staging.sakala.dev".to_owned());

    let route = sleep_with_page(&config, SleepingPage::default()).await;

    let content = fs::read_to_string(&route).expect("route");
    assert!(
        content.contains("\t\t<title>Aplikasi ini sedang dinyalakan</title>\n"),
        "{content}"
    );
    assert!(content.contains("\t\tRetry-After \"5\"\n"), "{content}");
    // The owner is linked to the Console the agent was configured with.
    assert!(
        content.contains("<a href=\"https://app.staging.sakala.dev/\">Console Sakala</a>"),
        "{content}"
    );
}

#[tokio::test]
async fn a_console_url_that_fails_its_check_leaves_the_console_unlinked() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    config.public_console_url = Some("https://app.sakala.dev/it's".to_owned());

    let route = sleep_with_page(&config, SleepingPage::default()).await;

    let content = fs::read_to_string(&route).expect("the page is still written");
    assert!(content.contains("\t\tRetry-After \"5\"\n"), "{content}");
    assert!(!content.contains("<a "), "{content}");
    assert!(content.contains("di Console Sakala.</p>"), "{content}");
}

#[tokio::test]
async fn wake_replaces_the_unavailable_page_with_the_serving_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = sleep_with_page(&config, SleepingPage::Unavailable).await;
    let executor = DockerRuntimeExecutor::with_runner(
        config,
        Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD)),
    );

    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("the control plane decided the project may wake");

    let content = fs::read_to_string(&route).expect("route");
    assert!(
        content.starts_with(&format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy sakala-app-"
        )),
        "{content}"
    );
    assert!(
        !content.contains("Aplikasi ini sedang tidak tersedia"),
        "{content}"
    );
}

#[tokio::test]
async fn both_sleeping_pages_stay_while_their_container_exists_and_are_cleaned_after() {
    for page in [SleepingPage::Waking, SleepingPage::Unavailable] {
        let temp = TempDir::new().expect("temp directory should be available");
        let config = runtime_config(&temp);
        let route = sleep_with_page(&config, page).await;

        let stopped = DockerRuntimeExecutor::with_runner(
            config.clone(),
            Arc::new(
                FakeRunner::new(true).with_docker_ps(json_lines([identity_row(
                    "deadbeef",
                    "Exited (0) 2 minutes ago",
                    PROJECT,
                    DEPLOYMENT,
                )])),
            ),
        );
        let report = RuntimeExecutor::reconcile(&stopped)
            .await
            .expect("reconciliation should complete");
        assert!(report.stale_routes.is_empty(), "{page:?}");

        let gone = DockerRuntimeExecutor::with_runner(
            config,
            Arc::new(
                FakeRunner::new(true).with_docker_ps(json_lines([identity_row(
                    "feedface",
                    "Exited (0) 1 minute ago",
                    "55555555-5555-4555-8555-555555555555",
                    "66666666-6666-4666-8666-666666666666",
                )])),
            ),
        );
        let report = RuntimeExecutor::reconcile(&gone)
            .await
            .expect("reconciliation should complete");
        assert_eq!(report.stale_routes.len(), 1, "{page:?}");
        assert_eq!(
            report.stale_routes[0]
                .deployment_id
                .map(|id| id.to_string()),
            Some(DEPLOYMENT.to_owned())
        );
        assert!(route.exists(), "discovery never deletes");
        let output = RuntimeExecutor::cleanup_runtime(
            &gone,
            CleanupRuntimeRequest {
                command_id: Uuid::new_v4(),
                approved: true,
                targets: vec![RuntimeCleanupTarget::StaleRoutes],
                cancellation: CancellationToken::new(),
            },
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("route cleanup should complete");
        assert_eq!(output.result["cleaned_routes"], 1, "{page:?}");
        assert!(!route.exists(), "{page:?}");
    }
}

#[tokio::test]
async fn wake_on_a_full_node_fails_and_keeps_the_sleeping_page() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(EXITED_WORKLOAD)
            .with_docker_ps(running_projects([
                "11111111-1111-4111-8111-111111111111",
                "22222222-2222-4222-8222-222222222222",
            ])),
    );
    let mut config = runtime_config(&temp);
    config.max_active_containers = 2;
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a full node cannot wake another project");

    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
    assert_eq!(
        command_position(&runner, |args| args.first().is_some_and(|a| a == "start")),
        None,
        "the container stays stopped"
    );
}

const CRASHING_STATE: &str = "{\"status\":\"restarting\",\"restart_count\":2,\"exit_code\":3,\"oom_killed\":false,\"health\":null,\"memory\":268435456}\n";

fn stops_of(runner: &FakeRunner) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .map(string_arguments)
        .filter(|args| args.first().is_some_and(|a| a == "stop"))
        .collect()
}

#[tokio::test]
async fn a_wake_that_never_becomes_ready_stops_the_container_and_keeps_the_page() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(EXITED_WORKLOAD)
            .with_inspect_states(&[CRASHING_STATE]),
    );
    let config = runtime_config(&temp);
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an app that crashes on start cannot wake");

    assert_eq!(error.code(), "runtime_app_crashed", "{error}");
    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
    let started = command_position(&runner, |args| args.first().is_some_and(|a| a == "start"))
        .expect("docker start");
    let stopped = command_position(&runner, |args| args.first().is_some_and(|a| a == "stop"))
        .expect("the container is stopped again");
    assert!(started < stopped);
    assert_eq!(stops_of(&runner), [["stop", "--time", "10", "sleeping"]]);
    // It stays for the next wake.
    assert_eq!(
        command_position(&runner, |args| args.first().is_some_and(|a| a == "rm")),
        None
    );
    assert_eq!(
        command_position(&runner, |args| {
            args.first().is_some_and(|a| a == "network") && args.get(1).is_some_and(|a| a == "rm")
        }),
        None
    );
}

/// Fails every `docker stop`; everything else goes to `FakeRunner`.
struct StopFailingRunner(FakeRunner);

#[async_trait]
impl ProcessRunner for StopFailingRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if spec.program == "docker" && spec.args.first().is_some_and(|a| a == "stop") {
            self.0
                .commands
                .lock()
                .expect("command lock")
                .push(spec.clone());
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "Error response from daemon: cannot stop container".to_owned(),
            });
        }
        self.0.run(spec, sink).await
    }
}

#[tokio::test]
async fn a_failed_stop_after_a_failed_wake_still_reports_the_wake_failure() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(StopFailingRunner(
        FakeRunner::new(true)
            .with_docker_ps(EXITED_WORKLOAD)
            .with_inspect_states(&[CRASHING_STATE]),
    ));
    let config = runtime_config(&temp);
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an app that crashes on start cannot wake");

    assert_eq!(error.code(), "runtime_app_crashed", "{error}");
    assert_eq!(stops_of(&runner.0).len(), 1, "the stop was attempted");
    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
}

#[tokio::test]
async fn reconciliation_keeps_sleeping_routes_only_while_their_container_exists() {
    let temp = TempDir::new().expect("temp directory should be available");
    let gone_project = "33333333-3333-4333-8333-333333333333";
    let gone_deployment = "44444444-4444-4444-8444-444444444444";
    let stopped_project = "55555555-5555-4555-8555-555555555555";
    let stopped_deployment = "66666666-6666-4666-8666-666666666666";
    let config = runtime_config(&temp);
    let kept = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    write_route(
        &config,
        gone_project,
        &sleeping_route(gone_project, gone_deployment),
    );
    // A serving route still needs a running container.
    write_route(
        &config,
        stopped_project,
        &format!(
            "# Managed by sakala-agent for project {stopped_project} deployment {stopped_deployment}.\nx.run.sakala.localhost:80 {{}}\n"
        ),
    );
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        identity_row("deadbeef", "Exited (0) 2 minutes ago", PROJECT, DEPLOYMENT),
        identity_row(
            "feedface",
            "Exited (0) 1 minute ago",
            stopped_project,
            stopped_deployment,
        ),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation should complete");

    let mut stale = report
        .stale_routes
        .iter()
        .map(|route| {
            (
                route.project_id.to_string(),
                route.deployment_id.map(|id| id.to_string()),
            )
        })
        .collect::<Vec<_>>();
    stale.sort();
    assert_eq!(
        stale,
        [
            (gone_project.to_owned(), Some(gone_deployment.to_owned())),
            (
                stopped_project.to_owned(),
                Some(stopped_deployment.to_owned())
            ),
        ]
    );
    assert!(kept.exists(), "discovery never deletes");
}

#[tokio::test]
async fn approved_route_cleanup_removes_a_sleeping_route_without_its_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let gone_project = "33333333-3333-4333-8333-333333333333";
    let config = runtime_config(&temp);
    let kept = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let removed = write_route(
        &config,
        gone_project,
        &sleeping_route(gone_project, "44444444-4444-4444-8444-444444444444"),
    );
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(json_lines([identity_row(
            "deadbeef",
            "Exited (0) 2 minutes ago",
            PROJECT,
            DEPLOYMENT,
        )])),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let output = RuntimeExecutor::cleanup_runtime(
        &executor,
        CleanupRuntimeRequest {
            command_id: Uuid::new_v4(),
            approved: true,
            targets: vec![RuntimeCleanupTarget::StaleRoutes],
            cancellation: CancellationToken::new(),
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("route cleanup should complete");

    assert_eq!(output.result["cleaned_routes"], 1);
    assert!(kept.exists());
    assert!(!removed.exists());
}

#[tokio::test]
async fn stop_removes_the_sleeping_route_with_the_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD));
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop should remove a sleeping workload");

    assert_eq!(output.result["status"], "stopped");
    assert!(!route.exists());
    assert!(command_position(&runner, |args| args.first().is_some_and(|a| a == "rm")).is_some());
}

#[tokio::test]
async fn a_stale_stop_cannot_remove_a_newer_sleeping_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let newer = sleeping_route(PROJECT, "77777777-7777-4777-8777-777777777777");
    let route = write_route(&config, PROJECT, &newer);
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    let output = RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stale stop stays idempotent");

    assert_eq!(output.result["status"], "already_stopped");
    assert_eq!(fs::read_to_string(route).expect("route"), newer);
}

#[tokio::test]
async fn redeploy_replaces_a_sleeping_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(
        &config,
        PROJECT,
        &sleeping_route(PROJECT, "77777777-7777-4777-8777-777777777777"),
    );
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("redeployment should complete");

    let content = fs::read_to_string(route).expect("route");
    assert!(
        content.starts_with(&format!(
            "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\n"
        )),
        "{content}"
    );
    assert!(content.contains("reverse_proxy"), "{content}");
}

/// Answers the router's request counter read; everything else goes to `FakeRunner`.
struct CounterRunner {
    inner: FakeRunner,
    counters: Mutex<Option<String>>,
}

impl CounterRunner {
    fn new(inner: FakeRunner, counters: Option<&str>) -> Self {
        Self {
            inner,
            counters: Mutex::new(counters.map(str::to_owned)),
        }
    }

    fn set(&self, counters: Option<&str>) {
        *self.counters.lock().expect("counter lock") = counters.map(str::to_owned);
    }
}

#[async_trait]
impl ProcessRunner for CounterRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let args = string_arguments(spec);
        if spec.program == "docker"
            && args.first().is_some_and(|a| a == "exec")
            && args.get(1).is_some_and(|a| a == "sakala-caddy")
            && args.iter().any(|a| a.contains("127.0.0.1:2019/metrics"))
        {
            self.inner
                .commands
                .lock()
                .expect("command lock")
                .push(spec.clone());
            return Ok(match &*self.counters.lock().expect("counter lock") {
                Some(counters) => ProcessOutput {
                    success: true,
                    code: Some(0),
                    stdout: counters.clone(),
                    stderr: String::new(),
                },
                None => ProcessOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: "wget: can't connect to remote host (127.0.0.1): Connection refused"
                        .to_owned(),
                },
            });
        }
        self.inner.run(spec, sink).await
    }
}

const ROUTED_WORKLOADS: &str = "{\"id\":\"c1\",\"status\":\"Up 3 minutes\",\"project_id\":\"ff66ed4a-6303-4be6-8ef4-63c28b112680\",\"deployment_id\":\"4f1f21ef-730d-42d5-a46d-d965353cb993\",\"domain\":\"portfolio.run.sakala.localhost\"}\n\
    {\"id\":\"c2\",\"status\":\"Up 1 minute\",\"project_id\":\"11111111-1111-4111-8111-111111111111\",\"deployment_id\":\"22222222-2222-4222-8222-222222222222\",\"domain\":\"quiet.run.sakala.localhost\"}\n";

#[tokio::test]
async fn traffic_maps_router_counters_to_running_workloads() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(CounterRunner::new(
        FakeRunner::new(true).with_docker_ps(ROUTED_WORKLOADS),
        Some(concat!(
            "caddy_http_requests_total{handler=\"subroute\",host=\"portfolio.run.sakala.localhost\",server=\"srv0\"} 3\n",
            "caddy_http_requests_total{handler=\"subroute\",host=\"_other\",server=\"srv0\"} 9\n",
            "caddy_http_requests_total{handler=\"subroute\",host=\"deleted.run.sakala.localhost\",server=\"srv0\"} 4\n",
        )),
    ));
    let before_start = OffsetDateTime::now_utc();
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let after_start = OffsetDateTime::now_utc();

    let traffic = RuntimeExecutor::workload_traffic(&executor)
        .await
        .expect("counters are readable");

    // `quiet` has no request counted, and `deleted` has no running workload.
    assert_eq!(traffic.len(), 1);
    assert_eq!(traffic[0].project_id.to_string(), PROJECT);
    assert_eq!(traffic[0].deployment_id.to_string(), DEPLOYMENT);
    let first = traffic[0].last_request_at;
    assert!(
        before_start <= first && first <= after_start,
        "the first read dates hosts at agent start, not never"
    );

    let unchanged = RuntimeExecutor::workload_traffic(&executor)
        .await
        .expect("counters are readable");
    assert_eq!(unchanged[0].last_request_at, first);

    runner.set(Some(concat!(
        "caddy_http_requests_total{handler=\"subroute\",host=\"portfolio.run.sakala.localhost\",server=\"srv0\"} 4\n",
        "caddy_http_requests_total{handler=\"subroute\",host=\"quiet.run.sakala.localhost\",server=\"srv0\"} 1\n",
    )));
    let visited = RuntimeExecutor::workload_traffic(&executor)
        .await
        .expect("counters are readable");
    assert_eq!(visited.len(), 2);
    assert!(visited.iter().all(|item| item.last_request_at > first));
}

#[tokio::test]
async fn traffic_is_unknown_when_the_router_counters_say_nothing() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(CounterRunner::new(
        FakeRunner::new(true).with_docker_ps(ROUTED_WORKLOADS),
        None,
    ));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    assert_eq!(RuntimeExecutor::workload_traffic(&executor).await, None);

    // Readable, but without `metrics { per_host }`.
    runner.set(Some(
        "caddy_http_requests_total{handler=\"subroute\",server=\"srv0\"} 12\n",
    ));
    assert_eq!(RuntimeExecutor::workload_traffic(&executor).await, None);

    // Readable, with per-host counters, but no request yet.
    runner.set(Some(""));
    assert_eq!(RuntimeExecutor::workload_traffic(&executor).await, None);

    let read = runner
        .inner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .find(|command| {
            string_arguments(command)
                .iter()
                .any(|a| a.contains("2019/metrics"))
        })
        .map(string_arguments)
        .expect("counter read");
    assert_eq!(read[..4], ["exec", "sakala-caddy", "sh", "-c"]);
}

#[tokio::test]
async fn restart_rechecks_readiness_and_revalidates_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("running", "Up 1 minute (healthy)")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route_path = config
        .caddy_sites_dir
        .join("ff66ed4a-6303-4be6-8ef4-63c28b112680.Caddyfile");
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::restart_project(&executor, lifecycle_request(), reporter)
        .await
        .expect("restart should revalidate the workload route");

    assert_eq!(output.result["status"], "ready");
    assert!(route_path.exists());
    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "restart")
    }));
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "inspect")
    }));
}

#[tokio::test]
async fn explicit_health_check_returns_structured_unready_state_for_stopped_workload() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("stopped", "Exited (0) 1 minute ago")),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let output = RuntimeExecutor::health_check(&executor, lifecycle_request(), reporter)
        .await
        .expect("health check should report a stopped workload without failing the command");

    assert_eq!(output.result["running"], false);
    assert_eq!(output.result["ready"], false);
    assert_eq!(output.result["docker_status"], "Exited (0) 1 minute ago");
    assert!(
        output.result["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("not running"))
    );
}

/// `log_bounds.runtime_max_bytes_per_day` of the daily guard tests, in bytes.
const RUNTIME_DAILY_GUARD: u64 = 4_194_304;

async fn deploy_with_log_bounds(
    log_bounds: serde_json::Value,
) -> (
    Arc<FakeRunner>,
    Arc<RecordingReporterFactory>,
    Arc<RecordingReporter>,
    DockerRuntimeExecutor,
    TempDir,
) {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_follow_lines(&["app listening on :3000"])
            .with_follow_delay(Duration::from_secs(60)),
    );
    let factory = Arc::new(RecordingReporterFactory::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone())
        .with_reporter_factory(factory.clone());
    let mut command = deploy_command("auto");
    command.payload["log_bounds"] = log_bounds;
    let reporter = Arc::new(RecordingReporter::default());
    RuntimeExecutor::deploy_project(
        &executor,
        DeployProjectRequest {
            command_id: command.id,
            project_id: command.project_id.expect("project id"),
            deployment_id: command.deployment_id.expect("deployment id"),
            payload: command.deploy_payload().expect("deployment payload"),
            repository_credential: None,
            cancellation: CancellationToken::new(),
        },
        reporter.clone(),
    )
    .await
    .expect("deployment succeeds");
    runner.wait_for_followers(1).await;
    (runner, factory, reporter, executor, temp)
}

fn has_message(logs: &Mutex<Vec<DeploymentLog>>, message: &str) -> bool {
    logs.lock()
        .expect("log lock")
        .iter()
        .any(|log| log.message == message)
}

/// With a daily guard the follower reports through a reporter of its own
/// under the same command, so its lines never use up the budget the build
/// and release lines need, and the guard survives on the container's labels.
#[tokio::test]
async fn with_a_daily_guard_the_follower_reports_through_a_reporter_of_its_own() {
    let (runner, factory, reporter, executor, _temp) = deploy_with_log_bounds(json!({
        "max_total_bytes": 10_485_760,
        "runtime_max_bytes_per_day": RUNTIME_DAILY_GUARD,
    }))
    .await;
    tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
        loop {
            let reporters = factory.reporters.lock().expect("factory lock").clone();
            if reporters.first().is_some_and(|(_, _, follower)| {
                has_message(&follower.logs, "[runtime] app listening on :3000")
            }) {
                break;
            }
            drop(reporters);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the follower reports through its own reporter");

    let reporters = factory.reporters.lock().expect("factory lock").clone();
    assert_eq!(reporters.len(), 1, "one reporter per follower");
    let (command_id, bounds, _) = &reporters[0];
    assert_eq!(
        command_id.to_string(),
        "b3c8cb55-3bc8-4725-a004-e69d9917d40b"
    );
    assert_eq!(bounds.runtime_max_bytes_per_day, Some(RUNTIME_DAILY_GUARD));
    assert!(
        !has_message(&reporter.logs, "[runtime] app listening on :3000"),
        "the deployment's reporter carries no follower line"
    );
    let label = format!("dev.sakala.log-runtime-max-bytes-per-day={RUNTIME_DAILY_GUARD}");
    assert!(
        workload_runs(&runner)
            .iter()
            .all(|run| run.contains(&label)),
        "the guard is kept for followers attached later"
    );
    RuntimeExecutor::shutdown(&executor)
        .await
        .expect("follower stops");
}

/// From an API that keeps no runtime logs per day the follower shares the
/// deployment's reporter and its lifetime budget, as before.
#[tokio::test]
async fn without_a_daily_guard_the_follower_shares_the_deployment_reporter() {
    let (runner, factory, reporter, executor, _temp) =
        deploy_with_log_bounds(json!({ "max_total_bytes": 10_485_760 })).await;
    tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
        while !has_message(&reporter.logs, "[runtime] app listening on :3000") {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the follower reports through the deployment's reporter");

    assert_eq!(factory.created.load(Ordering::SeqCst), 0);
    assert!(
        workload_runs(&runner).iter().all(|run| !run
            .iter()
            .any(|argument| argument.starts_with("dev.sakala.log-runtime-max-bytes-per-day"))),
        "no guard label without the field"
    );
    RuntimeExecutor::shutdown(&executor)
        .await
        .expect("follower stops");
}

#[tokio::test]
async fn ready_deployment_starts_log_follower_that_runtime_shutdown_can_stop() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let runtime: Arc<dyn RuntimeExecutor> = executor.clone();

    CommandDispatcher::new(runtime)
        .dispatch(&deploy_command("auto"), reporter, CancellationToken::new())
        .await
        .expect("deployment should start a log follower");
    runner.wait_for_followers(1).await;
    executor
        .shutdown()
        .await
        .expect("runtime shutdown should stop log followers");

    let commands = runner.commands.lock().expect("command lock");
    assert!(commands.iter().any(|command| {
        command.program == "docker"
            && command
                .args
                .first()
                .is_some_and(|argument| argument == "logs")
            && command.args.iter().any(|argument| argument == "--follow")
            && command.timeout_disabled
    }));
}

#[tokio::test]
async fn repeated_redeploy_soak_keeps_runtime_artifacts_bounded() {
    const ITERATIONS: usize = 100;
    const MEMORY_GROWTH_LIMIT_BYTES: u64 = 64 * 1_024 * 1_024;

    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let workspace_root = config.workspace_root.clone();
    let sites_dir = config.caddy_sites_dir.clone();
    let soak_project = Uuid::new_v4();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps("previous-container\n")
            .with_previous_container_inspection(previous_container(false, "previous", "", ""))
            .with_images(&[
                ("sha256:stale", soak_project, "2020-01-01T00:00:00Z", 1_024),
                ("sha256:newest", soak_project, "2020-01-02T00:00:00Z", 1_024),
            ])
            .with_image_users(json_lines([image_user("sha256:running", soak_project)])),
    );
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let memory_before = resident_memory_bytes();

    for iteration in 0..ITERATIONS {
        let mut command = deploy_command("auto");
        command.id = Uuid::new_v4();
        command.deployment_id = Some(Uuid::new_v4());
        command.payload["domain"] = json!(format!("soak-{iteration}.run.sakala.localhost"));
        CommandDispatcher::new(executor.clone())
            .dispatch(
                &command,
                Arc::new(RecordingReporter::default()),
                CancellationToken::new(),
            )
            .await
            .expect("soak deployment should complete");
    }
    runner.wait_for_followers(ITERATIONS).await;
    let reconciliation = RuntimeExecutor::reconcile(executor.as_ref())
        .await
        .expect("soak reconciliation should complete");
    let cleanup = RuntimeExecutor::cleanup_runtime(
        executor.as_ref(),
        CleanupRuntimeRequest {
            command_id: Uuid::new_v4(),
            approved: true,
            targets: vec![RuntimeCleanupTarget::StaleImages],
            cancellation: CancellationToken::new(),
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("soak image cleanup should complete");
    RuntimeExecutor::shutdown(executor.as_ref())
        .await
        .expect("soak runtime should shut down cleanly");

    let commands = runner.commands.lock().expect("command lock");
    let runs = commands
        .iter()
        .filter(|command| {
            command.program == "docker"
                && command
                    .args
                    .first()
                    .is_some_and(|argument| argument == "run")
        })
        .count();
    let followers = commands
        .iter()
        .filter(|command| {
            command.program == "docker"
                && command.args.iter().any(|argument| argument == "--follow")
        })
        .count();
    let retired_containers = commands
        .iter()
        .filter(|command| {
            command.program == "docker"
                && command
                    .args
                    .first()
                    .is_some_and(|argument| argument == "rm")
                && command
                    .args
                    .iter()
                    .any(|argument| argument == "previous-container")
        })
        .count();
    drop(commands);

    assert_eq!(runs, ITERATIONS);
    assert_eq!(
        followers, ITERATIONS,
        "one follower is allowed per deployment"
    );
    assert_eq!(retired_containers, ITERATIONS);
    assert_eq!(reconciliation.stale_images.len(), 1);
    assert_eq!(cleanup.result["reclaimed_image_bytes"], 1_024);
    assert_eq!(directory_entry_count(&workspace_root), 0);
    assert_eq!(regular_file_count(&sites_dir), 1);
    if let (Some(before), Some(after)) = (memory_before, resident_memory_bytes()) {
        assert!(
            after.saturating_sub(before) <= MEMORY_GROWTH_LIMIT_BYTES,
            "resident memory grew from {before} to {after} bytes"
        );
    }
}

#[tokio::test]
async fn app_listening_on_the_wrong_port_fails_as_not_listening() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[REFUSED_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(executor, &deploy_with_start_timeout(1), reporter)
        .await
        .expect_err("an app that never answers must not become live");

    assert_eq!(error.code(), "runtime_app_not_listening");
    let message = error.to_string();
    assert!(message.contains("port 3000"), "{message}");
    assert!(message.contains("waiting 1 seconds"), "{message}");
    assert!(message.contains("0.0.0.0:$PORT"), "{message}");
    assert!(!route.exists(), "a route must not point at the failed app");
}

#[tokio::test]
async fn app_that_starts_listening_late_passes_within_the_deadline() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[
        REFUSED_PROBE,
        REFUSED_PROBE,
        OK_PROBE,
    ]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(executor, &deploy_with_start_timeout(5), reporter)
        .await
        .expect("a slow boot within the deadline is healthy");

    assert_eq!(runner.count_commands(is_probe), 3);
    assert!(route.exists());
}

#[tokio::test]
async fn root_returning_404_passes_because_the_app_answers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[NOT_FOUND_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(executor, &deploy_with_start_timeout(1), reporter)
        .await
        .expect("any status below 500 means the app answers");

    assert_eq!(runner.count_commands(is_probe), 1);
    assert!(route.exists());
}

#[tokio::test]
async fn a_vite_host_block_fails_the_deployment_instead_of_serving_403() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_probe_results(&[FORBIDDEN_PROBE])
            .with_host_check_reply(VITE_PREVIEW_HOST_BLOCK),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let deploy = deploy_with_start_timeout(1);
    let domain = deploy.payload["domain"]
        .as_str()
        .expect("domain")
        .to_owned();

    let error = dispatch(executor, &deploy, reporter)
        .await
        .expect_err("visitors would only get 403");

    assert_eq!(error.code(), "runtime_app_host_blocked");
    let message = error.to_string();
    assert!(message.contains(&domain), "{message}");
    assert!(message.contains("preview.allowedHosts"), "{message}");
    assert!(!route.exists());
    let check = string_arguments(&find_command(&runner, is_host_check));
    assert!(check.contains(&domain), "{check:?}");
    assert_eq!(runner.count_commands(is_host_check), 1);
}

#[tokio::test]
async fn a_403_that_is_not_a_host_block_still_counts_as_an_answer() {
    for reply in [
        "HTTP/1.1 403 Forbidden\r\n\r\nPlease sign in",
        "sh: nc: not found\n",
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(
            FakeRunner::new(true)
                .with_probe_results(&[FORBIDDEN_PROBE])
                .with_host_check_reply(reply),
        );
        let config = runtime_config(&temp);
        let route = route_file(&config);
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

        dispatch(
            executor,
            &deploy_with_start_timeout(1),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("a login wall is a working app");

        assert!(route.exists(), "{reply:?}");
        assert_eq!(runner.count_commands(is_host_check), 1, "{reply:?}");
    }
}

#[tokio::test]
async fn statuses_no_host_check_uses_skip_the_second_request() {
    for result in [OK_PROBE, NOT_FOUND_PROBE] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(
            FakeRunner::new(true)
                .with_probe_results(&[result])
                .with_host_check_reply(VITE_PREVIEW_HOST_BLOCK),
        );
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

        dispatch(
            executor,
            &deploy_with_start_timeout(1),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("deployment completes");

        assert_eq!(runner.count_commands(is_host_check), 0, "{result:?}");
    }
}

#[tokio::test]
async fn root_returning_500_fails_as_unhealthy_with_the_last_status() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[SERVER_ERROR_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(executor, &deploy_with_start_timeout(1), reporter)
        .await
        .expect_err("an app answering only 5xx must not become live");

    assert_eq!(error.code(), "runtime_app_unhealthy");
    let message = error.to_string();
    assert!(message.contains("port 3000"), "{message}");
    assert!(message.contains("HTTP 500"), "{message}");
    assert!(!route.exists());
    assert!(
        runner.count_commands(is_probe) > 1,
        "a 5xx during boot must be retried until the deadline"
    );
}

#[tokio::test]
async fn redirect_is_judged_by_the_first_response_and_stays_on_the_app() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[REDIRECT_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(executor, &deploy_with_start_timeout(1), reporter)
        .await
        .expect("a redirect is an answer");

    let commands = runner.commands.lock().expect("command lock");
    let probe = commands
        .iter()
        .find(|command| is_probe(command))
        .expect("probe");
    let host = "sakala-app-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993:3000";
    // One raw request to the app: `nc` sends it and never follows the
    // `Location`, so the router fetches nothing the app chose.
    assert_eq!(
        http_request_target(probe),
        (host.to_owned(), host.to_owned())
    );
    assert!(
        !string_arguments(probe)
            .iter()
            .any(|argument| argument == "wget")
    );
    assert!(
        string_arguments(probe)
            .iter()
            .any(|argument| argument == "sakala-caddy")
    );
}

#[tokio::test]
async fn exit_during_start_reports_logs_before_cleanup_and_names_the_exit_code() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("restarting", 2, 3, false, None, 268435456)])
            .with_app_output(&["booting"], &["Error: cannot find module"]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let started = std::time::Instant::now();
    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("a crashing app must not become live");

    assert_eq!(error.code(), "runtime_app_crashed");
    assert!(error.to_string().contains("exit code 3"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "a crash must stop the wait early"
    );
    assert_eq!(runner.count_commands(is_probe), 0);
    assert!(!route.exists());

    let logs = reporter.logs.lock().expect("log lock");
    let line = |text: &str| {
        logs.iter()
            .find(|log| log.message == format!("[runtime] {text}"))
            .unwrap_or_else(|| panic!("{text} should be reported"))
    };
    assert_eq!(line("booting").stream, LogStream::Stdout);
    assert_eq!(line("Error: cannot find module").stream, LogStream::Stderr);
    let captured = runner.command_position(is_app_logs).expect("logs read");
    let removed = runner
        .command_position(is_candidate_removal)
        .expect("candidate removed");
    assert!(captured < removed, "logs must be read before cleanup");
}

/// What a Railpack Laravel app printed when FrankenPHP, a binary marked
/// `cap_net_bind_service=ep`, could not be executed. Its old message pointed at
/// the app, and the API's hint at missing environment variables.
#[tokio::test]
async fn a_program_the_kernel_refuses_to_run_is_named_as_such() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("restarting", 1, 126, false, None, 268435456)])
            .with_app_output(
                &["Starting Laravel server ..."],
                &["/usr/local/bin/docker-php-entrypoint: 9: exec: frankenphp: Operation not permitted"],
            ),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a program that cannot run must not become live");

    assert_eq!(error.code(), "runtime_app_exec_denied");
    let message = error.to_string();
    assert!(message.contains("exit code 126"), "{message}");
    assert!(message.contains("setcap -r"), "{message}");
}

#[tokio::test]
async fn crash_seen_between_restarts_reads_the_exit_code_from_history() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            // Docker resets the exit code as soon as the restart succeeds.
            .with_inspect_states(&[&container_state("running", 1, 0, false, None, 268435456)])
            .with_events(json_lines([
                health_event("die", "7"),
                health_event("die", "3"),
            ])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a restart during start is a crash");

    assert_eq!(error.code(), "runtime_app_crashed");
    assert!(error.to_string().contains("exit code 3"), "{error}");
}

#[tokio::test]
async fn crash_without_any_exit_history_still_says_it_crashed() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("running", 1, 0, false, None, 268435456)]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a restart during start is a crash");

    assert_eq!(error.code(), "runtime_app_crashed");
    assert!(error.to_string().contains("no longer reports"), "{error}");
}

#[tokio::test]
async fn oom_flag_fails_with_the_applied_memory_limit() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state(
                "restarting",
                1,
                137,
                true,
                None,
                268435456,
            )])
            .with_app_output(&["allocating"], &[]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("an OOM-killed app must not become live");

    assert_eq!(error.code(), "runtime_app_out_of_memory");
    assert!(error.to_string().contains("256 MB"), "{error}");
    assert!(
        reported_messages(&reporter)
            .iter()
            .any(|message| message == "[runtime] allocating")
    );
}

#[tokio::test]
async fn oom_between_restarts_is_read_from_history() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            // Docker was seen reporting exit 137 before the OOM flag was set.
            .with_inspect_states(&[&container_state(
                "restarting",
                1,
                137,
                false,
                None,
                268435456,
            )])
            .with_events(json_lines([
                health_event("oom", ""),
                health_event("die", "137"),
            ])),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an OOM-killed app must not become live");

    assert_eq!(error.code(), "runtime_app_out_of_memory");
}

#[tokio::test]
async fn app_surviving_a_worker_oom_stays_healthy_while_it_answers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("running", 0, 0, true, None, 268435456)]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_with_start_timeout(1),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("the app answers, so it is healthy");
}

#[tokio::test]
async fn running_app_killed_by_oom_that_never_answers_reports_out_of_memory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("running", 0, 0, true, None, 268435456)])
            .with_probe_results(&[REFUSED_PROBE]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(1),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the app never answered");

    assert_eq!(error.code(), "runtime_app_out_of_memory");
}

#[tokio::test]
async fn declared_healthcheck_is_honoured_before_probing() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_inspect_states(&[
        &container_state("running", 0, 0, false, Some("starting"), 268435456),
        &container_state("running", 0, 0, false, Some("healthy"), 268435456),
    ]));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("starting keeps waiting and healthy goes on to the probe");

    assert_eq!(runner.count_commands(is_probe), 1);

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_inspect_states(&[&container_state(
            "running",
            0,
            0,
            false,
            Some("unhealthy"),
            268435456,
        )]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an unhealthy HEALTHCHECK fails");

    assert_eq!(error.code(), "runtime_health_check_failed");
    assert!(error.to_string().contains("HEALTHCHECK"), "{error}");
    assert_eq!(runner.count_commands(is_probe), 0);
}

#[tokio::test]
async fn a_router_that_cannot_probe_is_not_blamed_on_the_app() {
    let temp = TempDir::new().expect("temp directory should be available");
    // The script exits 127 when nc, getent, or timeout is missing.
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[(127, "")]));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("readiness cannot be proven without the probe");

    assert_eq!(error.code(), "runtime_dependency_failed");
    assert!(
        error.to_string().contains("nc, getent, or timeout"),
        "{error}"
    );
    assert_eq!(
        runner.count_commands(is_probe),
        1,
        "this cannot heal itself"
    );

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[BAD_ADDRESS_PROBE]));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(1),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an unresolvable workload cannot be probed");

    assert_eq!(error.code(), "runtime_dependency_failed");
    assert!(error.to_string().contains("runtime network"), "{error}");
}

#[tokio::test]
async fn failed_routing_still_reports_the_candidate_output_before_cleanup() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_failed_caddy_validate()
            .with_app_output(&["listening on 3000"], &[]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect_err("an invalid route must fail the deployment");

    assert_eq!(error.code(), "runtime_routing_failed");
    assert!(
        reported_messages(&reporter)
            .iter()
            .any(|message| message == "[runtime] listening on 3000")
    );
    let captured = runner.command_position(is_app_logs).expect("logs read");
    let removed = runner
        .command_position(is_candidate_removal)
        .expect("candidate removed");
    assert!(captured < removed);
}

#[tokio::test]
async fn failed_build_has_no_container_to_read_logs_from() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(BuildFailingRunner {
        inner: FakeRunner::new(true),
    });
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect_err("the build fails");

    assert_eq!(error.code(), "runtime_build_failed");
    assert_eq!(runner.inner.count_commands(is_app_logs), 0);
    assert!(
        !reported_messages(&reporter)
            .iter()
            .any(|message| message.contains("Last application output")),
    );
}

#[tokio::test]
async fn cancelled_start_skips_log_capture_and_still_cleans_up() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_inspect_delay(Duration::from_secs(60)));
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let cancellation = CancellationToken::new();
    let command = deploy_command("auto");
    let task = tokio::spawn({
        let cancellation = cancellation.clone();
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &command,
                    Arc::new(RecordingReporter::default()),
                    cancellation,
                )
                .await
        }
    });
    for _ in 0..200 {
        let inspecting = runner.count_commands(|spec| {
            spec.args
                .first()
                .is_some_and(|argument| argument == "inspect")
        }) > 0;
        if inspecting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancellation.cancel();

    let error = task
        .await
        .expect("task should join")
        .expect_err("cancelled start fails");

    assert_eq!(error.code(), "runtime_cancelled");
    assert_eq!(runner.count_commands(is_app_logs), 0);
    assert!(runner.command_position(is_candidate_removal).is_some());
}

#[tokio::test]
async fn log_capture_failure_does_not_mask_the_original_error() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_inspect_states(&[&container_state(
            "restarting",
            2,
            3,
            false,
            None,
            268435456,
        )]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_start_timeout(5),
        Arc::new(RejectingLogReporter),
    )
    .await
    .expect_err("the deployment failed");

    assert_eq!(error.code(), "runtime_app_crashed");
    assert!(runner.command_position(is_candidate_removal).is_some());
}

#[tokio::test]
async fn log_capture_respects_the_batch_bound_and_says_when_there_is_no_output() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_inspect_states(&[&container_state("restarting", 2, 3, false, None, 268435456)])
            .with_app_output(&[], &[]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_with_start_timeout(5);
    command.payload["log_bounds"] = json!({ "max_batch_lines": 7 });

    dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect_err("the deployment failed");

    let commands = runner.commands.lock().expect("command lock");
    let logs = commands
        .iter()
        .find(|command| is_app_logs(command))
        .expect("logs read");
    assert!(logs.args.windows(2).any(|pair| pair == ["--tail", "7"]));
    assert!(
        reported_messages(&reporter)
            .iter()
            .any(|message| message.contains("no output"))
    );
}

#[tokio::test]
async fn explicit_health_check_shares_the_http_readiness_semantics() {
    let temp = TempDir::new().expect("temp directory should be available");
    let workload = route_lookup_line("running", "Up 1 minute");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(workload.clone())
            .with_probe_results(&[SERVER_ERROR_PROBE]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::health_check(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("health check reports without failing the command");

    assert_eq!(output.result["running"], true);
    assert_eq!(output.result["ready"], false);
    assert_eq!(output.result["error_code"], "runtime_app_unhealthy");
    assert!(
        output.result["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("HTTP 500"))
    );

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(workload)
            .with_probe_results(&[NOT_FOUND_PROBE]),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::health_check(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("health check completes");

    assert_eq!(output.result["ready"], true);
    assert!(output.result["reason"].is_null());
    assert!(output.result["error_code"].is_null());
    let commands = runner.commands.lock().expect("command lock");
    let probe = commands
        .iter()
        .find(|command| is_probe(command))
        .expect("probe");
    assert_eq!(
        http_request_target(probe).1,
        "sakala-app-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993:3000",
        "the probe must use the name the route uses, not the container id"
    );
}

const CRASHED_PROJECT: &str = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
const CRASHED_DEPLOYMENT: &str = "4f1f21ef-730d-42d5-a46d-d965353cb993";

fn listed(id: &str, status: &str) -> String {
    listed_in(id, status, CRASHED_DEPLOYMENT, 1)
}

/// A `docker ps` row of the health snapshot for one replica of `deployment`,
/// a deployment of `replicas` replicas.
fn listed_in(id: &str, status: &str, deployment: &str, replicas: u32) -> String {
    json_lines([extend(
        identity_row(id, status, CRASHED_PROJECT, deployment),
        json!({"replica": "0", "replicas": replicas.to_string()}),
    )])
}

fn seconds_ago(seconds: i64) -> String {
    (OffsetDateTime::now_utc() - time::Duration::seconds(seconds))
        .format(&Rfc3339)
        .expect("timestamp formats")
}

/// One `docker inspect` row of the crash report.
fn crash_state(
    id: &str,
    status: &str,
    restarts: u32,
    exit_code: i32,
    oom: bool,
    up_seconds: i64,
) -> String {
    json_lines([json!({
        "id": format!("{id}aaaaaaaa"),
        "status": status,
        "restart_count": restarts,
        "exit_code": exit_code,
        "oom_killed": oom,
        "started_at": seconds_ago(up_seconds),
        "finished_at": seconds_ago(up_seconds + 1),
    })])
}

async fn crashes_reported(runner: Arc<FakeRunner>, temp: &TempDir) -> Vec<CrashedWorkloadDetail> {
    crashes_with_config(runner, runtime_config(temp)).await
}

async fn crashes_with_config(
    runner: Arc<FakeRunner>,
    config: DockerRuntimeConfig,
) -> Vec<CrashedWorkloadDetail> {
    let executor = DockerRuntimeExecutor::with_runner(config, runner);
    let snapshots = RuntimeExecutor::health_snapshot(&executor)
        .await
        .expect("snapshot");
    RuntimeExecutor::crashed_workloads(&executor, &snapshots)
        .await
        .expect("crash details")
}

fn is_crash_inspect(spec: &CommandSpec) -> bool {
    spec.args
        .iter()
        .any(|argument| argument.to_string_lossy().contains(".Id}}"))
}

fn is_events(spec: &CommandSpec) -> bool {
    spec.args
        .first()
        .is_some_and(|argument| argument == "events")
}

#[tokio::test]
async fn restarting_workload_is_crashed_with_the_state_docker_still_holds() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("oomed123", "Restarting (137) 5 seconds ago"))
            .with_crash_inspect(json_lines([json!({
                "id": "oomed123aaaaaaaa",
                "status": "restarting",
                "restart_count": 3,
                "exit_code": 137,
                "oom_killed": true,
                "started_at": "2026-11-05T14:28:30.5Z",
                "finished_at": "2026-11-05T14:28:41.612483825Z",
            })])),
    );

    let crashed = crashes_reported(runner.clone(), &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].project_id.to_string(), CRASHED_PROJECT);
    assert_eq!(crashed[0].deployment_id.to_string(), CRASHED_DEPLOYMENT);
    assert_eq!(crashed[0].exit_code, Some(137));
    assert!(crashed[0].oom_killed);
    assert_eq!(
        serde_json::to_value(&crashed[0]).expect("detail")["finished_at"],
        "2026-11-05T14:28:41Z",
        "whole seconds in RFC 3339"
    );
    assert_eq!(runner.count_commands(is_events), 0, "nothing was missing");
}

#[tokio::test]
async fn slow_crash_loop_stays_crashed_between_crashes_with_its_last_exit() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("slowloop", "Up 3 seconds"))
            // Docker reports exit 0 for a running container whatever the last exit was.
            .with_crash_inspect(crash_state("slowloop", "running", 4, 0, false, 3))
            .with_events(json_lines([
                exit_event("slowloopaaaaaaaa", "die", "7"),
                exit_event("slowloopaaaaaaaa", "die", "3"),
            ])),
    );

    let crashed = crashes_reported(runner.clone(), &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].exit_code, Some(3), "the last exit wins");
    assert!(!crashed[0].oom_killed);
    assert!(crashed[0].finished_at.is_some(), "Docker keeps FinishedAt");
}

#[tokio::test]
async fn running_workload_without_exit_history_never_claims_exit_zero() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("slowloop", "Up 3 seconds"))
            .with_crash_inspect(crash_state("slowloop", "running", 3, 0, false, 3)),
    );

    let crashed = crashes_reported(runner, &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].exit_code, None);
    assert!(!crashed[0].oom_killed);
}

#[tokio::test]
async fn oom_describes_the_last_exit_and_not_the_current_run() {
    // Killed for memory on its last exit: Docker has already cleared the flag.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("oomed123", "Up 3 seconds"))
            .with_crash_inspect(crash_state("oomed123", "running", 3, 0, false, 3))
            .with_events(json_lines([
                exit_event("oomed123aaaaaaaa", "oom", ""),
                exit_event("oomed123aaaaaaaa", "die", "137"),
            ])),
    );
    let crashed = crashes_reported(runner, &temp).await;
    assert_eq!(crashed[0].exit_code, Some(137));
    assert!(crashed[0].oom_killed);

    // An earlier OOM, then a plain exit, then a worker killed in this run.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("mixed123", "Up 3 seconds"))
            .with_crash_inspect(crash_state("mixed123", "running", 3, 0, true, 3))
            .with_events(json_lines([
                exit_event("mixed123aaaaaaaa", "oom", ""),
                exit_event("mixed123aaaaaaaa", "die", "137"),
                exit_event("mixed123aaaaaaaa", "die", "1"),
                exit_event("mixed123aaaaaaaa", "oom", ""),
            ])),
    );
    let crashed = crashes_reported(runner, &temp).await;
    assert_eq!(crashed[0].exit_code, Some(1));
    assert!(!crashed[0].oom_killed);

    // Docker was seen reporting exit 137 before setting the flag.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("racing12", "Restarting (137) 1 second ago"))
            .with_crash_inspect(crash_state("racing12", "restarting", 1, 137, false, 3))
            .with_events(json_lines([
                exit_event("racing12aaaaaaaa", "oom", ""),
                exit_event("racing12aaaaaaaa", "die", "137"),
            ])),
    );
    let crashed = crashes_reported(runner, &temp).await;
    assert_eq!(crashed[0].exit_code, Some(137));
    assert!(crashed[0].oom_killed);
}

#[tokio::test]
async fn crash_loop_clears_after_the_stable_window() {
    let temp = TempDir::new().expect("temp directory should be available");
    let row = listed("oneoff12", "Up 20 seconds");
    let state = crash_state("oneoff12", "running", 3, 0, false, 20);

    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(row.clone())
            .with_crash_inspect(state.clone()),
    );
    let inside = crashes_reported(runner, &temp).await;
    assert_eq!(inside.len(), 1, "inside the default window");

    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(row)
            .with_crash_inspect(state),
    );
    let mut config = runtime_config(&temp);
    config.crash_stable_window = Duration::from_secs(10);
    let outside = crashes_with_config(runner.clone(), config).await;
    assert!(outside.is_empty(), "{outside:?}");
    assert_eq!(runner.count_commands(is_events), 0);
}

#[tokio::test]
async fn an_app_that_recovered_from_one_or_two_crashes_is_not_reported() {
    for restarts in [1, 2] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(
            FakeRunner::new(true)
                .with_docker_ps(listed("killed12", "Up 2 seconds"))
                .with_crash_inspect(crash_state("killed12", "running", restarts, 0, false, 2)),
        );

        let crashed = crashes_reported(runner.clone(), &temp).await;

        assert!(crashed.is_empty(), "{restarts} restarts: {crashed:?}");
        assert_eq!(runner.count_commands(is_events), 0);
    }
}

#[tokio::test]
async fn a_crash_loop_is_reported_from_its_third_restart_with_its_restart_count() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("looping1", "Up 2 seconds"))
            .with_crash_inspect(crash_state("looping1", "running", 3, 0, false, 2)),
    );

    let crashed = crashes_reported(runner, &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].restart_count, 3);
    assert!(crashed[0].running, "a process is up between two crashes");
}

#[tokio::test]
async fn a_first_crash_is_reported_while_docker_shows_it_is_not_running() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("first123", "Restarting (1) 1 second ago"))
            .with_crash_inspect(crash_state("first123", "restarting", 1, 1, false, 1)),
    );

    let crashed = crashes_reported(runner, &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].exit_code, Some(1));
    assert_eq!(crashed[0].restart_count, 1);
    assert!(!crashed[0].running);
}

#[tokio::test]
async fn a_docker_failure_reaches_the_user_as_an_exit_code() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(UnavailableDependencyRunner {
        program: "docker",
        required_argument: Some("ps"),
    });
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let error = dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("Docker fails");

    let message = error.to_string();
    assert!(message.contains("exit code 127"), "{message}");
    assert!(!message.contains("Some("), "{message}");
}

#[tokio::test]
async fn default_stable_window_is_five_minutes() {
    assert_eq!(
        DockerRuntimeConfig::default().crash_stable_window,
        Duration::from_secs(300)
    );

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("stable12", "Up 6 minutes"))
            .with_crash_inspect(crash_state("stable12", "running", 9, 0, false, 360)),
    );
    let crashed = crashes_reported(runner, &temp).await;
    assert!(crashed.is_empty(), "{crashed:?}");
}

#[tokio::test]
async fn restarted_or_woken_workload_is_not_a_crash() {
    // Real Docker resets RestartCount to 0 on `docker restart` and `docker start`,
    // and StartedAt is recent in both cases.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("woken123", "Up 1 second"))
            .with_crash_inspect(crash_state("woken123", "running", 0, 0, false, 1)),
    );

    let crashed = crashes_reported(runner.clone(), &temp).await;

    assert!(crashed.is_empty(), "{crashed:?}");
    assert_eq!(runner.count_commands(is_events), 0);
}

#[tokio::test]
async fn stopped_workload_is_not_a_crash_even_after_earlier_restarts() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("slept789", "Up 1 second"))
            // The listing raced a sleep, so inspect already shows it stopped.
            .with_crash_inspect(crash_state("slept789", "exited", 3, 137, false, 1)),
    );

    let crashed = crashes_reported(runner, &temp).await;

    assert!(crashed.is_empty(), "{crashed:?}");
}

#[tokio::test]
async fn crash_report_uses_one_batched_inspect_and_one_batched_history_query() {
    let temp = TempDir::new().expect("temp directory should be available");
    // Three single-replica deployments, in the order the report sorts them.
    let rows = format!(
        "{}{}{}",
        listed_in(
            "first123",
            "Up 3 seconds",
            "00000000-0000-4000-8000-000000000001",
            1
        ),
        listed_in(
            "second45",
            "Up 2 minutes",
            "00000000-0000-4000-8000-000000000002",
            1
        ),
        listed_in(
            "third678",
            "Up 2 seconds",
            "00000000-0000-4000-8000-000000000003",
            1
        ),
    );
    let states = format!(
        "{}{}{}",
        crash_state("first123", "running", 3, 0, false, 3),
        crash_state("second45", "running", 0, 0, false, 120),
        crash_state("third678", "running", 4, 0, false, 2),
    );
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(rows)
            .with_crash_inspect(states)
            .with_events(json_lines([
                exit_event("first123aaaaaaaa", "die", "1"),
                exit_event("third678aaaaaaaa", "die", "2"),
            ])),
    );

    let crashed = crashes_reported(runner.clone(), &temp).await;

    assert_eq!(
        crashed
            .iter()
            .map(|detail| detail.exit_code)
            .collect::<Vec<_>>(),
        [Some(1), Some(2)]
    );
    assert_eq!(runner.count_commands(is_crash_inspect), 1);
    assert_eq!(runner.count_commands(is_events), 1);
    let commands = runner.commands.lock().expect("command lock");
    let inspect = commands
        .iter()
        .find(|spec| is_crash_inspect(spec))
        .expect("inspect");
    for id in ["first123", "second45", "third678"] {
        assert!(inspect.args.iter().any(|argument| argument == id), "{id}");
    }
    let events = commands
        .iter()
        .find(|spec| is_events(spec))
        .expect("events");
    let filters = events
        .args
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(filters.contains(&"container=first123aaaaaaaa".to_owned()));
    assert!(filters.contains(&"container=third678aaaaaaaa".to_owned()));
    assert!(
        !filters.contains(&"container=second45aaaaaaaa".to_owned()),
        "a stable workload needs no history: {filters:?}"
    );
}

#[tokio::test]
async fn a_healthy_node_runs_no_history_query_and_an_empty_node_runs_no_query() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed("fresh456", "Up 2 minutes"))
            .with_crash_inspect(crash_state("fresh456", "running", 0, 0, false, 120)),
    );
    let crashed = crashes_reported(runner.clone(), &temp).await;
    assert!(crashed.is_empty(), "{crashed:?}");
    assert_eq!(runner.count_commands(is_crash_inspect), 1);
    assert_eq!(runner.count_commands(is_events), 0);

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let crashed = crashes_reported(runner.clone(), &temp).await;
    assert!(crashed.is_empty(), "{crashed:?}");
    assert_eq!(runner.count_commands(is_crash_inspect), 0);
}

fn event_types(reporter: &RecordingReporter) -> Vec<String> {
    reporter
        .events
        .lock()
        .expect("event lock")
        .iter()
        .map(|event| event.event_type.clone())
        .filter(|event_type| event_type.starts_with("deployment."))
        .filter(|event_type| !event_type.ends_with(".resolved"))
        .collect()
}

#[tokio::test]
async fn dockerfile_deployment_reports_its_stages_in_the_order_they_happen() {
    let temp = TempDir::new().expect("temp directory should be available");
    let reporter = Arc::new(RecordingReporter::default());
    let executor =
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::new(FakeRunner::new(true)));

    dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    assert_eq!(
        event_types(&reporter),
        [
            "deployment.checkout.started",
            "deployment.build.started",
            "deployment.container.started",
            "deployment.health.started",
            "deployment.route.started",
            "deployment.runtime.ready",
        ],
        "a Dockerfile deployment has no analysis step"
    );
}

#[tokio::test]
async fn railpack_deployment_reports_analysis_before_the_build() {
    let temp = TempDir::new().expect("temp directory should be available");
    let reporter = Arc::new(RecordingReporter::default());
    let executor =
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::new(FakeRunner::new(false)));

    dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    assert_eq!(
        event_types(&reporter),
        [
            "deployment.checkout.started",
            "deployment.analysis.started",
            "deployment.build.started",
            "deployment.container.started",
            "deployment.health.started",
            "deployment.route.started",
            "deployment.runtime.ready",
        ]
    );
}

#[tokio::test]
async fn a_failed_readiness_never_reports_that_routing_started() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[REFUSED_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    dispatch(
        executor,
        &deploy_with_start_timeout(1),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("the app never answers");

    let stages = event_types(&reporter);
    assert_eq!(
        stages.last().map(String::as_str),
        Some("deployment.health.started")
    );
}

const BUILD_SECRET: &str = "kL9-unusual-build-value";

fn deploy_with_build_environment(builder: &str) -> AgentCommand {
    let mut command = deploy_command(builder);
    command.payload["environment"] = json!({
        "EMPTY_VALUE": "",
        "LD_PRELOAD": BUILD_SECRET,
        "PORT": "3000",
        "RAILPACK_NODE_VERSION": "22",
        "VITE_API_URL": BUILD_SECRET,
    });
    command
}

fn string_arguments(spec: &CommandSpec) -> Vec<String> {
    spec.args
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

fn find_command(runner: &FakeRunner, matches: impl Fn(&CommandSpec) -> bool) -> CommandSpec {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .find(|spec| matches(spec))
        .cloned()
        .expect("command should run")
}

fn is_buildx_build(spec: &CommandSpec) -> bool {
    spec.args.iter().any(|argument| argument == "buildx")
        && spec.args.iter().any(|argument| argument == "build")
}

#[tokio::test]
async fn dockerfile_build_receives_project_variables_only_as_buildkit_secrets() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_with_build_environment("dockerfile"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let build = find_command(&runner, is_buildx_build);
    let arguments = string_arguments(&build);
    for secret in [
        "id=LD_PRELOAD,env=SAKALA_BUILD_SECRET_0",
        "id=RAILPACK_NODE_VERSION,env=SAKALA_BUILD_SECRET_1",
        "id=VITE_API_URL,env=SAKALA_BUILD_SECRET_2",
    ] {
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--secret", secret]),
            "{arguments:?}"
        );
    }
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.contains(BUILD_SECRET))
    );
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.starts_with("id=PORT")
                || argument.starts_with("id=EMPTY_VALUE")),
        "{arguments:?}"
    );
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.starts_with("VITE_API_URL=")
                || argument.starts_with("LD_PRELOAD=")),
        "a build argument stays in the image history: {arguments:?}"
    );
    let names = build.secret_environment_names().collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "SAKALA_BUILD_SECRET_0",
            "SAKALA_BUILD_SECRET_1",
            "SAKALA_BUILD_SECRET_2"
        ],
        "a project variable name must never reach a host process's environment"
    );
    assert!(
        !format!("{build:?}").contains(BUILD_SECRET),
        "debug output hides values"
    );
}

#[tokio::test]
async fn railpack_learns_names_without_values_and_gets_values_through_buildkit() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_with_build_environment("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let prepare = find_command(&runner, is_sandbox);
    let arguments = string_arguments(&prepare);
    assert!(arguments.windows(2).any(|pair| {
        pair[0] == "--env" && pair[1] == "VITE_API_URL=provided-by-buildkit-secret"
    }));
    assert!(
        arguments.windows(2).any(|pair| {
            pair[0] == "--env" && pair[1] == "LD_PRELOAD=provided-by-buildkit-secret"
        })
    );
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--env", "RAILPACK_NODE_VERSION"]),
        "Railpack's own settings need their real value: {arguments:?}"
    );
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.contains(BUILD_SECRET))
    );
    assert_eq!(
        prepare.secret_environment_names().collect::<Vec<_>>(),
        ["RAILPACK_NODE_VERSION"],
        "only Railpack's own settings reach its environment under their own name"
    );

    let build = find_command(&runner, is_buildx_build);
    let arguments = string_arguments(&build);
    assert!(arguments.windows(2).any(|pair| {
        pair[0] == "--secret" && pair[1] == "id=VITE_API_URL,env=SAKALA_BUILD_SECRET_2"
    }));
    assert!(
        arguments
            .iter()
            .any(|argument| argument.starts_with("secrets-hash=")),
        "a changed value must invalidate cached steps: {arguments:?}"
    );
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.contains(BUILD_SECRET))
    );
}

#[tokio::test]
async fn secrets_fingerprint_follows_the_values_and_hides_them() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let deploy = |value: &'static str| {
        let executor = Arc::clone(&executor);
        async move {
            let mut command = deploy_command("railpack");
            command.payload["environment"] = json!({ "VITE_API_URL": value });
            CommandDispatcher::new(executor)
                .dispatch(
                    &command,
                    Arc::new(RecordingReporter::default()),
                    CancellationToken::new(),
                )
                .await
                .expect("deployment completes");
        }
    };

    deploy("first-long-value").await;
    deploy("first-long-value").await;
    deploy("second-long-value").await;

    let fingerprints = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|spec| is_buildx_build(spec))
        .flat_map(string_arguments)
        .filter(|argument| argument.starts_with("secrets-hash="))
        .collect::<Vec<_>>();
    assert_eq!(fingerprints.len(), 3);
    assert_eq!(
        fingerprints[0], fingerprints[1],
        "same values keep the cache"
    );
    assert_ne!(
        fingerprints[1], fingerprints[2],
        "changed values invalidate it"
    );
}

#[tokio::test]
async fn a_deployment_without_variables_adds_no_build_flags() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("railpack");
    command.payload["environment"] = json!({});

    dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("deployment completes");

    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(!build.iter().any(|argument| argument == "--secret"));
    assert!(
        !build
            .iter()
            .any(|argument| argument.starts_with("secrets-hash="))
    );
    let prepare = find_command(&runner, is_sandbox);
    let arguments = string_arguments(&prepare);
    let railpack = arguments
        .iter()
        .position(|argument| argument == "railpack")
        .expect("railpack");
    assert!(
        !arguments[railpack..]
            .iter()
            .any(|argument| argument == "--env")
    );
    assert_eq!(prepare.secret_environment_names().count(), 0);
}

fn managed_workload_row() -> String {
    json_lines([extend(
        route_lookup_row("running", "Up 1 minute"),
        json!({"command_id": "b3c8cb55-3bc8-4725-a004-e69d9917d40b"}),
    )])
}

#[tokio::test]
async fn a_recovered_log_follower_keeps_redacting_the_workload_environment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(
                json_lines([identity_row("running", "Up 1 minute", PROJECT, DEPLOYMENT)]),
            )
            .with_workload_lookup(managed_workload_row())
            .with_container_env(format!(
                "[\"PATH=/usr/local/sbin:/usr/bin\",\"PORT=3000\",\"VITE_API_URL={BUILD_SECRET}\"]\n"
            )),
    );
    let factory = Arc::new(RecordingReporterFactory::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    RuntimeExecutor::recover(&executor, Some(factory.clone()))
        .await
        .expect("recovery completes");

    let redactors = factory.redactors.lock().expect("factory lock");
    assert_eq!(redactors.len(), 1);
    assert_eq!(
        redactors[0].redact(&format!("using {BUILD_SECRET}")),
        "using [REDACTED]"
    );
    assert_eq!(
        redactors[0].redact("PATH=/usr/local/sbin:/usr/bin"),
        "PATH=/usr/local/sbin:/usr/bin",
        "the image's own PATH is not a secret"
    );
}

#[tokio::test]
async fn a_follower_still_starts_when_the_environment_cannot_be_read() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(json_lines([identity_row(
                "running",
                "Up 1 minute",
                PROJECT,
                DEPLOYMENT,
            )]))
            .with_workload_lookup(managed_workload_row())
            .with_failed_env_inspect(),
    );
    let factory = Arc::new(RecordingReporterFactory::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let report = RuntimeExecutor::recover(&executor, Some(factory.clone()))
        .await
        .expect("recovery completes");

    assert_eq!(report.reattached_log_followers, 1);
    assert_eq!(
        factory.redactors.lock().expect("factory lock")[0].redact("TOKEN=abc"),
        "TOKEN=[REDACTED]",
        "key-name redaction still applies"
    );
}

fn deploy_with_config(builder: &str, config: serde_json::Value) -> AgentCommand {
    let mut command = deploy_command(builder);
    for (key, value) in config.as_object().expect("config object") {
        command.payload[key] = value.clone();
    }
    command
}

async fn deploy_outcome(
    runner: Arc<FakeRunner>,
    temp: &TempDir,
    command: &AgentCommand,
    reporter: Arc<RecordingReporter>,
) -> Result<CommandOutput, RuntimeExecutionError> {
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(temp), runner);
    dispatch(executor, command, reporter).await
}

/// The positional context comes right after the tag, or after the labels
/// when the build writes any. Secrets follow it.
fn build_context(arguments: &[String]) -> &str {
    let last_option = arguments
        .iter()
        .rposition(|argument| argument == "--label" || argument == "--tag")
        .expect("image tag");
    &arguments[last_option + 2]
}

fn is_docker_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && !is_sandbox(spec)
}

#[tokio::test]
async fn payload_without_build_config_builds_the_repository_root_as_before() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("an old payload still deploys");

    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(build_context(&build).ends_with("/source"), "{build:?}");
    let built = runner.built_dockerfiles.lock().expect("dockerfile lock");
    assert!(built[0].contains("FROM scratch"), "{built:?}");
    assert!(!built[0].contains("apps-web"), "{built:?}");
    let run = string_arguments(&find_command(&runner, is_docker_run));
    assert!(
        !run.iter().any(|argument| argument == "--entrypoint"),
        "{run:?}"
    );
    assert!(
        run.last().expect("image").starts_with("sakala/project-"),
        "{run:?}"
    );
}

#[tokio::test]
async fn dockerfile_build_uses_the_root_directory_as_its_context() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/web/" }));

    deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        build_context(&build).ends_with("/source/apps/web"),
        "{build:?}"
    );
    let built = runner.built_dockerfiles.lock().expect("dockerfile lock");
    assert!(built[0].contains("# apps-web"), "{built:?}");
    assert!(
        built[0].starts_with("# Sakala fixed the build frontend"),
        "a repository must not choose its frontend: {built:?}"
    );
}

#[tokio::test]
async fn railpack_build_uses_the_root_directory_for_both_steps() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/web" }));

    deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let prepare = find_command(&runner, is_sandbox);
    assert!(sandbox_mount(&prepare, "/app").ends_with("/source/apps/web"));
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        build_context(&build).ends_with("/source/apps/web"),
        "{build:?}"
    );
}

fn workspace_event(reporter: &RecordingReporter) -> Option<serde_json::Value> {
    reporter
        .events
        .lock()
        .expect("event lock")
        .iter()
        .find(|event| event.event_type == "deployment.workspace.detected")
        .map(|event| event.metadata.clone())
}

#[tokio::test]
async fn a_package_of_a_pnpm_workspace_builds_from_the_workspace_root() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_js_workspace());
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/web" }));

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let prepare = find_command(&runner, is_sandbox);
    assert!(
        sandbox_mount(&prepare, "/app").ends_with("/source"),
        "the lockfile and pnpm-workspace.yaml must be in the build"
    );
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(build_context(&build).ends_with("/source"), "{build:?}");
    let settings = prepare.secret_environment_names().collect::<Vec<_>>();
    assert_eq!(
        settings,
        ["RAILPACK_BUILD_CMD", "RAILPACK_SPA_OUTPUT_DIR"],
        "the package's own build, served as a static site"
    );
    assert_eq!(
        workspace_event(&reporter).expect("workspace event"),
        json!({
            "manager": "pnpm",
            "root_directory": ".",
            "package_directory": "apps/web",
            "package_name": "@demo/web",
            "build_command": "pnpm --filter '@demo/web...' run build",
            "start_command": null,
            "static_output_directory": "apps/web/dist"
        })
    );
}

#[tokio::test]
async fn a_workspace_package_runs_the_projects_commands_in_its_directory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_js_workspace());
    let reporter = Arc::new(RecordingReporter::default());
    let mut command = deploy_with_config(
        "auto",
        json!({
            "root_directory": "apps/web",
            "build_command": "pnpm run build",
            "start_command": "pnpm run preview",
        }),
    );
    command.payload["release_command"] = json!("pnpm run migrate");

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let event = workspace_event(&reporter).expect("workspace event");
    assert_eq!(event["build_command"], "cd 'apps/web' && pnpm run build");
    assert_eq!(event["start_command"], "cd 'apps/web' && pnpm run preview");
    assert_eq!(event["static_output_directory"], serde_json::Value::Null);
    let release = string_arguments(&find_command(&runner, is_release_run));
    assert_eq!(
        release.last().map(String::as_str),
        Some("cd 'apps/web' && pnpm run migrate"),
        "{release:?}"
    );
}

#[tokio::test]
async fn a_dockerfile_in_a_workspace_package_keeps_the_package_as_its_context() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_js_workspace());
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/web" }));

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        build_context(&build).ends_with("/source/apps/web"),
        "{build:?}"
    );
    assert_eq!(workspace_event(&reporter), None);
}

#[tokio::test]
async fn a_repository_without_a_workspace_builds_exactly_as_before() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config(
        "auto",
        json!({ "root_directory": "apps/web", "start_command": "node server.js" }),
    );

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let prepare = find_command(&runner, is_sandbox);
    assert!(sandbox_mount(&prepare, "/app").ends_with("/source/apps/web"));
    assert_eq!(
        prepare.secret_environment_names().collect::<Vec<_>>(),
        ["RAILPACK_START_CMD"]
    );
    assert_eq!(workspace_event(&reporter), None);
}

#[tokio::test]
async fn a_symlink_that_stays_in_the_repository_is_a_valid_root_directory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let command = deploy_with_config("auto", json!({ "root_directory": "link-in" }));

    deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        build_context(&build).ends_with("/source/apps/web"),
        "the resolved path is what gets used: {build:?}"
    );
}

#[tokio::test]
async fn malicious_root_directory_is_refused_before_any_process_runs() {
    for root_directory in [
        "../outside",
        "apps/../../outside",
        "..",
        "/etc",
        "//etc",
        "apps\\web",
        "apps\u{0}web",
        "apps\nweb",
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let command = deploy_with_config("auto", json!({ "root_directory": root_directory }));

        let error = deploy_outcome(
            runner.clone(),
            &temp,
            &command,
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("must be refused");

        assert_eq!(
            error.code(),
            "runtime_root_directory_invalid",
            "{root_directory:?}"
        );
        assert!(
            runner.commands.lock().expect("command lock").is_empty(),
            "{root_directory:?}"
        );
    }
    let too_long = "a/".repeat(200);
    let temp = TempDir::new().expect("temp directory should be available");
    let error = deploy_outcome(
        Arc::new(FakeRunner::new(true)),
        &temp,
        &deploy_with_config("auto", json!({ "root_directory": too_long })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("must be refused");
    assert_eq!(error.code(), "runtime_root_directory_invalid");
}

#[tokio::test]
async fn root_directory_escaping_through_a_symlink_never_reaches_a_build() {
    for (root_directory, reason) in [
        ("link-out", "outside the repository"),
        ("link-out/ssl", "outside the repository"),
        ("does/not/exist", "does not exist"),
        ("a-file", "not a directory"),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let config = runtime_config(&temp);
        let workspace = config
            .workspace_root
            .join("b3c8cb55-3bc8-4725-a004-e69d9917d40b");
        let runner = Arc::new(FakeRunner::new(true));
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
        let command = deploy_with_config("auto", json!({ "root_directory": root_directory }));

        let error = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
            .await
            .expect_err("must be refused");

        assert_eq!(
            error.code(),
            "runtime_root_directory_invalid",
            "{root_directory}"
        );
        assert!(error.to_string().contains(reason), "{error}");
        assert!(!error.to_string().contains("/etc"), "{error}");
        assert_eq!(
            runner.count_commands(is_buildx_build),
            0,
            "{root_directory}"
        );
        assert!(!workspace.exists(), "the checkout must be cleaned up");
    }
}

#[tokio::test]
async fn a_dockerfile_symlink_to_a_host_file_is_not_built() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/evil" }));

    let error = deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("must be refused");

    assert_eq!(error.code(), "runtime_build_failed");
    assert!(
        error.to_string().contains("outside the repository"),
        "{error}"
    );
    assert_eq!(runner.count_commands(is_buildx_build), 0);
}

#[tokio::test]
async fn railpack_receives_commands_through_its_settings_and_never_in_arguments() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let command = deploy_with_config(
        "railpack",
        json!({ "build_command": "pnpm build:web", "start_command": "node server.js" }),
    );

    deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let prepare = find_command(&runner, is_sandbox);
    let arguments = string_arguments(&prepare);
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--env", "RAILPACK_BUILD_CMD"])
    );
    assert!(
        arguments
            .windows(2)
            .any(|pair| pair == ["--env", "RAILPACK_START_CMD"])
    );
    assert!(
        prepare
            .secret_environment_names()
            .any(|name| name == "RAILPACK_BUILD_CMD"),
        "the value reaches Railpack through its environment"
    );
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        build
            .iter()
            .any(|argument| argument.starts_with("id=RAILPACK_BUILD_CMD,env="))
    );
    for argument in arguments.iter().chain(&build) {
        assert!(!argument.contains("pnpm build:web"), "{argument}");
        assert!(!argument.contains("node server.js"), "{argument}");
    }
    let run = string_arguments(&find_command(&runner, is_docker_run));
    assert!(
        !run.iter().any(|argument| argument == "--entrypoint"),
        "a Railpack image already starts with the command: {run:?}"
    );
}

#[tokio::test]
async fn dockerfile_start_command_runs_in_the_container_and_build_command_is_reported_unused() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config(
        "auto",
        json!({ "build_command": "make web", "start_command": "node server.js --port $PORT" }),
    );

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let run = find_command(&runner, is_docker_run);
    assert_eq!(run.program, "docker", "never a shell on the host");
    let arguments = string_arguments(&run);
    let image = arguments
        .iter()
        .position(|argument| argument.starts_with("sakala/project-"))
        .expect("image");
    assert_eq!(
        &arguments[image + 1..],
        ["-c", "node server.js --port $PORT"]
    );
    assert!(
        arguments[..image]
            .windows(2)
            .any(|pair| pair == ["--entrypoint", "sh"]),
        "the image's entrypoint must not wrap the command: {arguments:?}"
    );
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        !build.iter().any(|argument| argument.contains("make web")),
        "{build:?}"
    );
    assert!(
        reported_messages(&reporter)
            .iter()
            .any(|message| message.contains("build_command was not used")),
    );
}

#[tokio::test]
async fn an_empty_command_or_root_directory_means_not_set() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config(
        "auto",
        json!({ "build_command": "  ", "start_command": "", "root_directory": "." }),
    );

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let run = string_arguments(&find_command(&runner, is_docker_run));
    assert!(
        !run.iter().any(|argument| argument == "--entrypoint"),
        "{run:?}"
    );
    assert!(
        !reported_messages(&reporter)
            .iter()
            .any(|message| message.contains("build_command")),
    );
}

#[tokio::test]
async fn multi_line_commands_are_refused() {
    for field in ["build_command", "start_command"] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let command = deploy_with_config("auto", json!({ field: "ok\nrm -rf /" }));

        let error = deploy_outcome(
            runner.clone(),
            &temp,
            &command,
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("must be refused");

        assert_eq!(error.code(), "invalid_runtime_command");
        assert!(error.to_string().contains(field), "{error}");
        assert!(runner.commands.lock().expect("command lock").is_empty());
    }
}

#[tokio::test]
async fn inspection_looks_at_the_requested_root_directory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = inspect_command();
    command.payload["root_directory"] = json!("apps/web");

    let output = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("inspection completes");

    let info = find_command(&runner, is_sandbox);
    assert!(sandbox_mount(&info, "/app").ends_with("/source/apps/web"));
    let manifests = output.result["manifests"].as_array().expect("manifests");
    assert!(manifests.iter().any(|manifest| manifest == "package.json"));
    assert!(
        !manifests
            .iter()
            .any(|manifest| manifest == "pnpm-lock.yaml"),
        "the lockfile is at the repository root: {manifests:?}"
    );
    assert_eq!(output.result["dockerfile_found"], true);
}

#[tokio::test]
async fn inspection_of_a_workspace_package_analyses_the_workspace_root() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_js_workspace());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = inspect_command();
    command.payload["root_directory"] = json!("apps/web");

    let output = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("inspection completes");

    let info = find_command(&runner, is_sandbox);
    assert!(sandbox_mount(&info, "/app").ends_with("/source"));
    assert_eq!(
        info.secret_environment_names().collect::<Vec<_>>(),
        ["RAILPACK_BUILD_CMD", "RAILPACK_SPA_OUTPUT_DIR"]
    );
    assert_eq!(output.result["package_manager"], "pnpm");
    assert_eq!(output.result["workspace"]["manager"], "pnpm");
    assert_eq!(output.result["workspace"]["package_name"], "@demo/web");
    assert_eq!(
        output.result["workspace"]["static_output_directory"],
        "apps/web/dist"
    );
    // The package's own `package.json`, not the workspace root's `gatsby`.
    assert_eq!(output.result["frameworks"], json!(["astro"]));
}

#[tokio::test]
async fn inspection_without_a_workspace_sends_null() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = inspect_command();
    command.payload["root_directory"] = json!("apps/web");

    let output = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("inspection completes");

    assert_eq!(output.result["workspace"], serde_json::Value::Null);
    assert_eq!(
        find_command(&runner, is_sandbox)
            .secret_environment_names()
            .count(),
        0
    );
}

#[tokio::test]
async fn inspection_reports_the_ports_the_dockerfile_exposes() {
    for (root_directory, expected) in [
        (None, json!([8080])),
        (Some("apps/web"), json!([80])),
        // The Dockerfile there is a symlink to a host file, which is never read.
        (Some("apps/evil"), json!([])),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
        let mut command = inspect_command();
        if let Some(root_directory) = root_directory {
            command.payload["root_directory"] = json!(root_directory);
        }

        let output = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
            .await
            .expect("inspection completes");

        assert_eq!(
            output.result["exposed_ports"], expected,
            "{root_directory:?}"
        );
    }
}

/// Railpack exits 1 for a repository with only a Dockerfile, but a Dockerfile build
/// never asks Railpack, so the preview still succeeds. Without a Dockerfile the
/// failure stands, because then Railpack is what would build the app.
#[tokio::test]
async fn a_railpack_failure_only_fails_the_inspection_without_a_dockerfile() {
    for dockerfile in [true, false] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(dockerfile).with_failed_sandbox_info());
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

        let result = dispatch(
            executor,
            &inspect_command(),
            Arc::new(RecordingReporter::default()),
        )
        .await;

        if dockerfile {
            let output = result.expect("inspection completes");
            assert_eq!(output.result["exposed_ports"], json!([8080]));
            assert_eq!(output.result["railpack"], serde_json::Value::Null);
        } else {
            let error = result.expect_err("inspection fails");
            assert_eq!(error.code(), "runtime_build_failed");
        }
    }
}

#[tokio::test]
async fn inspection_without_a_dockerfile_reports_no_ports() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = dispatch(
        executor,
        &inspect_command(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("inspection completes");

    assert_eq!(output.result["dockerfile_found"], false);
    assert_eq!(output.result["exposed_ports"], json!([]));
}

#[tokio::test]
async fn inspection_refuses_a_root_directory_outside_the_repository() {
    for (root_directory, processes_run) in [("../outside", false), ("link-out", true)] {
        let temp = TempDir::new().expect("temp directory should be available");
        let config = runtime_config(&temp);
        let workspace = config
            .workspace_root
            .join("b3c8cb55-3bc8-4725-a004-e69d9917d40b");
        let runner = Arc::new(FakeRunner::new(true));
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
        let mut command = inspect_command();
        command.payload["root_directory"] = json!(root_directory);

        let error = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
            .await
            .expect_err("must be refused");

        assert_eq!(error.code(), "runtime_root_directory_invalid");
        assert_eq!(
            !runner.commands.lock().expect("command lock").is_empty(),
            processes_run
        );
        assert_eq!(runner.count_commands(is_sandbox), 0);
        assert!(!workspace.exists());
    }
}

#[tokio::test]
async fn cancel_during_route_activation_lets_it_finish_instead_of_breaking_the_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_validate_delay(Duration::from_millis(300)));
    let config = runtime_config(&temp);
    let route = route_file(&config);
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(config, runner.clone()));
    let cancellation = CancellationToken::new();
    let task = tokio::spawn({
        let executor = Arc::clone(&executor);
        let cancellation = cancellation.clone();
        async move {
            let command = deploy_command("auto");
            CommandDispatcher::new(executor)
                .dispatch(
                    &command,
                    Arc::new(RecordingReporter::default()),
                    cancellation,
                )
                .await
        }
    });
    for _ in 0..400 {
        if runner.count_commands(|spec| spec.args.iter().any(|argument| argument == "validate")) > 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancellation.cancel();

    task.await
        .expect("task should join")
        .expect("an activation in progress finishes");

    assert!(route.exists());
    assert_eq!(
        runner.count_commands(is_candidate_removal),
        0,
        "the candidate now serves the route"
    );
}

/// Runs `df` for real, because the failure is what `df` does with a missing path.
struct RealDfRunner {
    inner: FakeRunner,
}

#[async_trait]
impl ProcessRunner for RealDfRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if spec.program == "df" {
            return sakala_agent_runtime::TokioProcessRunner::default()
                .run(spec, sink)
                .await;
        }
        self.inner.run(spec, sink).await
    }
}

#[tokio::test]
async fn preflight_passes_on_a_fresh_node_without_a_workspace_directory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = DockerRuntimeConfig {
        workspace_root: temp.path().join("not/created/yet/builds"),
        ..runtime_config(&temp)
    };
    let workspace_root = config.workspace_root.clone();
    let executor = DockerRuntimeExecutor::with_runner(
        config,
        Arc::new(RealDfRunner {
            inner: FakeRunner::new(true),
        }),
    );

    let report = RuntimeExecutor::preflight(&executor)
        .await
        .expect("preflight should return a report");

    let disk = report
        .checks
        .iter()
        .find(|check| check.name == "workspace-disk")
        .expect("disk check");
    assert!(disk.ready, "{}", disk.detail);
    assert!(!report.has_fatal_failure(), "{:?}", report.checks);
    assert!(workspace_root.is_dir());
}

#[tokio::test]
async fn railpack_only_ever_runs_in_the_locked_down_sandbox() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut command = deploy_command("railpack");
    command.payload["environment"] = json!({ "API_SECRET_VALUE": BUILD_SECRET });

    dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("deployment completes");

    assert_eq!(
        runner.count_commands(|spec| spec.program == "railpack"),
        0,
        "Railpack must never run on the host"
    );
    let sandbox = find_command(&runner, is_sandbox);
    let arguments = string_arguments(&sandbox);
    for pair in [
        ["--cap-drop", "ALL"],
        ["--security-opt", "no-new-privileges:true"],
        ["--user", "65534:65534"],
        ["--memory", "512m"],
        ["--memory-swap", "512m"],
        ["--pids-limit", "256"],
        ["--network", "sakala-railpack"],
        ["--log-driver", "none"],
    ] {
        assert!(
            arguments.windows(2).any(|found| found == pair),
            "{pair:?}: {arguments:?}"
        );
    }
    assert!(arguments.iter().any(|argument| argument == "--read-only"));
    assert!(arguments.iter().any(|argument| argument == "--rm"));
    assert!(
        arguments
            .iter()
            .any(|argument| argument.ends_with(",dst=/app,readonly")),
        "{arguments:?}"
    );
    assert_eq!(
        arguments
            .iter()
            .filter(|argument| *argument == "--mount")
            .count(),
        1,
        "the read-only source is the only host path: {arguments:?}"
    );
    assert!(
        !arguments
            .iter()
            .any(|argument| argument.contains("docker.sock")
                || argument.contains("SAKALA_AGENT")
                || argument.contains(BUILD_SECRET)),
        "{arguments:?}"
    );
    assert_eq!(
        sandbox.secret_environment_names().count(),
        0,
        "no project value enters unless it is one of Railpack's own settings"
    );
}

#[tokio::test]
async fn inspection_runs_railpack_in_the_sandbox_too() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = dispatch(
        executor,
        &inspect_command(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("inspection completes");

    assert_eq!(runner.count_commands(|spec| spec.program == "railpack"), 0);
    assert_eq!(runner.count_commands(is_sandbox), 1);
    assert_eq!(output.result["railpack"]["provider"], "node");
}

/// Every container that runs a project's code gets a bounded log: Docker's
/// own default keeps every line, and one loop could fill the node's disk.
#[tokio::test]
async fn every_container_of_a_project_has_the_nodes_log_limits() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = DockerRuntimeConfig {
        container_log_limits: ContainerLogLimits::new(30, 4).expect("limits"),
        ..runtime_config(&temp)
    };
    let deploy_runner = Arc::new(FakeRunner::new(true));
    let mut deploy = deploy_with_workers(queue_worker());
    deploy.payload["release_command"] = json!("php artisan migrate --force");
    dispatch(
        DockerRuntimeExecutor::with_runner(config.clone(), deploy_runner.clone()),
        &deploy,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");
    let job_runner = Arc::new(FakeRunner::new(true).with_reuse_image_labels(live_image_labels()));
    run_job(
        job_runner.clone(),
        config,
        &job_command(json!({})),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("job");

    for (kind, run) in [
        ("web", find_command(&deploy_runner, is_web_run)),
        ("worker", find_command(&deploy_runner, is_worker_run)),
        ("release", find_command(&deploy_runner, is_release_run)),
        ("job", find_command(&job_runner, is_job_run)),
    ] {
        let arguments = string_arguments(&run);
        let expected = [
            "--log-driver",
            "json-file",
            "--log-opt",
            "max-size=30m",
            "--log-opt",
            "max-file=4",
        ];
        assert!(
            arguments
                .windows(expected.len())
                .any(|found| found == expected),
            "{kind}: {arguments:?}"
        );
    }
}

/// Images that start as root and then drop to an unprivileged user need
/// CHOWN, SETUID, SETGID, and the file capabilities around them: the official
/// nginx image exited 1 with `chown("/var/cache/nginx/client_temp", 101) failed
/// (1: Operation not permitted)` when only NET_BIND_SERVICE was kept. That one
/// stays because the kernel refuses to exec FrankenPHP, a binary marked
/// `cap_net_bind_service=ep`, when it is outside the bounding set. Everything
/// else, NET_RAW above all, stays dropped.
#[tokio::test]
async fn a_workload_keeps_only_the_capabilities_of_the_allowlist() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let workload = string_arguments(&find_command(&runner, is_workload_run));
    let values_of = |flag: &str| {
        workload
            .windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(values_of("--cap-drop"), ["ALL"], "{workload:?}");
    let expected = [
        "--cap-drop",
        "ALL",
        "--cap-add",
        "CHOWN",
        "--cap-add",
        "DAC_OVERRIDE",
        "--cap-add",
        "FOWNER",
        "--cap-add",
        "FSETID",
        "--cap-add",
        "KILL",
        "--cap-add",
        "SETGID",
        "--cap-add",
        "SETUID",
        "--cap-add",
        "NET_BIND_SERVICE",
    ];
    assert!(
        workload
            .windows(expected.len())
            .any(|found| found == expected),
        "the drop comes first and the allowlist follows it: {workload:?}"
    );
    assert_eq!(
        values_of("--cap-add"),
        [
            "CHOWN",
            "DAC_OVERRIDE",
            "FOWNER",
            "FSETID",
            "KILL",
            "SETGID",
            "SETUID",
            "NET_BIND_SERVICE",
        ],
        "{workload:?}"
    );
    assert_eq!(
        values_of("--security-opt"),
        ["no-new-privileges:true"],
        "{workload:?}"
    );
    assert!(!workload.iter().any(|argument| argument == "--privileged"));
}

#[tokio::test]
async fn a_configured_runtime_reaches_only_the_workload_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let workload = string_arguments(&find_command(&runner, is_workload_run));
    assert!(
        workload
            .windows(2)
            .any(|pair| pair == ["--runtime", "runsc"]),
        "{workload:?}"
    );
    for pair in [
        ["--cap-drop", "ALL"],
        ["--security-opt", "no-new-privileges:true"],
    ] {
        assert!(
            workload.windows(2).any(|found| found == pair),
            "{workload:?}"
        );
    }
    assert!(workload.iter().any(|argument| argument == "--memory"));
    assert!(workload.iter().any(|argument| argument == "--pids-limit"));
    assert!(workload.iter().any(|argument| argument == "--cpus"));
    for other in [
        find_command(&runner, is_sandbox),
        find_command(&runner, is_buildx_build),
    ] {
        assert!(
            !string_arguments(&other)
                .iter()
                .any(|argument| argument == "--runtime"),
            "{other:?}"
        );
    }
}

#[tokio::test]
async fn without_a_configured_runtime_docker_chooses() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let workload = string_arguments(&find_command(&runner, is_workload_run));
    assert!(!workload.iter().any(|argument| argument == "--runtime"));
    let report = RuntimeExecutor::preflight(&DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner,
    ))
    .await
    .expect("report");
    assert!(
        !report
            .checks
            .iter()
            .any(|check| check.name == "container-runtime")
    );
}

#[tokio::test]
async fn a_workload_the_runtime_refuses_fails_without_trying_another_runtime() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_failed_workload_run());
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the deployment must fail");

    let attempts = runner.count_commands(is_workload_run);
    assert_eq!(attempts, 1, "there is exactly one attempt");
    let workload = string_arguments(&find_command(&runner, is_workload_run));
    assert!(
        workload
            .windows(2)
            .any(|pair| pair == ["--runtime", "runsc"])
    );
}

#[tokio::test]
async fn preflight_is_fatal_when_the_configured_runtime_is_not_registered() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let report = RuntimeExecutor::preflight(&executor).await.expect("report");

    let check = report
        .checks
        .iter()
        .find(|check| check.name == "container-runtime")
        .expect("the check runs when a runtime is configured");
    assert!(check.fatal && !check.ready);
    assert!(check.detail.contains("runsc"), "{}", check.detail);
    assert!(check.detail.contains("runc"), "{}", check.detail);
    assert!(check.detail.contains("daemon.json"), "{}", check.detail);
    assert!(report.has_fatal_failure());
}

#[tokio::test]
async fn preflight_passes_and_telemetry_reports_a_registered_runtime() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_registered_runtime("runsc"));
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    fs::create_dir_all(&config.workspace_root).expect("workspace should be available");
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let report = RuntimeExecutor::preflight(&executor).await.expect("report");
    assert!(!report.has_fatal_failure(), "{:?}", report.checks);

    let telemetry = RuntimeExecutor::node_telemetry(&executor)
        .await
        .expect("telemetry");
    assert_eq!(telemetry.runtime_dependencies["container_runtime"], "runsc");
    assert_eq!(telemetry.runtime_operational, Some(true));
}

#[tokio::test]
async fn a_runtime_that_ignores_cgroups_is_reported_but_does_not_stop_the_node() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_registered_runtime("runsc --ignore-cgroups"));
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    fs::create_dir_all(&config.workspace_root).expect("workspace should be available");
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let report = RuntimeExecutor::preflight(&executor).await.expect("report");
    assert!(!report.has_fatal_failure(), "{:?}", report.checks);
    let limits = report
        .checks
        .iter()
        .find(|check| check.name == "container-runtime-limits")
        .expect("limits check");
    assert!(!limits.ready && !limits.fatal);
    assert!(limits.detail.contains("not enforced"), "{}", limits.detail);
    let dns = report
        .checks
        .iter()
        .find(|check| check.name == "container-dns")
        .expect("dns check");
    assert!(!dns.ready && !dns.fatal);

    let telemetry = RuntimeExecutor::node_telemetry(&executor)
        .await
        .expect("telemetry");
    assert_eq!(
        telemetry.runtime_dependencies["container_runtime_limits_enforced"],
        false
    );
}

#[tokio::test]
async fn configured_name_servers_reach_the_workload_through_a_read_only_file() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));
    let config = DockerRuntimeConfig {
        container_dns: vec!["1.1.1.1".parse().expect("address")],
        ..runtime_config(&temp)
    };
    let root = config.workspace_root.clone();
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let file = root.join(".sakala-resolv.conf");
    assert_eq!(
        fs::read_to_string(&file).expect("resolv.conf"),
        "nameserver 1.1.1.1\n"
    );
    let workload = string_arguments(&find_command(&runner, is_workload_run));
    let mount = format!(
        "type=bind,src={},dst=/etc/resolv.conf,readonly",
        file.display()
    );
    assert!(workload.contains(&mount), "{workload:?}");
    for other in [
        find_command(&runner, is_sandbox),
        find_command(&runner, is_buildx_build),
    ] {
        assert!(
            !string_arguments(&other)
                .iter()
                .any(|argument| argument.contains("resolv.conf")),
            "{other:?}"
        );
    }
}

#[tokio::test]
async fn heartbeat_turns_not_operational_when_the_runtime_disappears() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        ..runtime_config(&temp)
    };
    fs::create_dir_all(&config.workspace_root).expect("workspace should be available");
    let executor = DockerRuntimeExecutor::with_runner(config, runner);

    let telemetry = RuntimeExecutor::node_telemetry(&executor)
        .await
        .expect("telemetry");

    assert_eq!(telemetry.runtime_operational, Some(false));
}

#[tokio::test]
async fn an_unreadable_result_from_the_sandbox_is_refused() {
    for stdout in ["root:x:0:0:root\n", "bm90IGpzb24=\n"] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(false).with_sandbox_stdout(stdout));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

        let error = dispatch(
            executor,
            &inspect_command(),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("an unreadable report must be refused");

        assert!(error.to_string().contains("unreadable"), "{error}");
        assert!(!error.to_string().contains("root:x"), "{error}");
    }
}

#[tokio::test]
async fn an_unpinned_or_missing_sandbox_image_is_refused() {
    for image in ["", "sakala-railpack:latest"] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(false));
        let config = DockerRuntimeConfig {
            railpack_image: image.to_owned(),
            ..runtime_config(&temp)
        };
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

        let report = RuntimeExecutor::preflight(&executor).await.expect("report");
        assert!(report.has_fatal_failure(), "{image:?}");

        let error = dispatch(
            executor,
            &inspect_command(),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("must be refused");
        assert_eq!(error.code(), "runtime_dependency_failed", "{image:?}");
        assert_eq!(
            runner.count_commands(|spec| {
                spec.args.first().is_some_and(|argument| argument == "run")
            }),
            0
        );
    }
}

#[tokio::test]
async fn a_plan_naming_another_projects_image_is_refused() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_sandbox_plan(
        r#"{"steps":[{"inputs":[{"image":"\u0073akala/project-11111111:abc"}]}]}"#,
    ));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("must be refused");

    assert_eq!(error.code(), "runtime_build_failed");
    assert_eq!(runner.count_commands(is_buildx_build), 0);
}

#[tokio::test]
async fn builds_never_reuse_anything_from_another_project() {
    for (builder, dockerfile) in [("dockerfile", true), ("railpack", false)] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(dockerfile));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

        dispatch(
            executor,
            &deploy_command(builder),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("deployment completes");

        let build = string_arguments(&find_command(&runner, is_buildx_build));
        assert!(
            build.iter().any(|argument| argument == "--no-cache"),
            "{build:?}"
        );
        assert!(
            build.iter().any(|argument| argument == "--pull"),
            "{build:?}"
        );
        let namespace = if dockerfile {
            "BUILDKIT_CACHE_MOUNT_NS=ff66ed4a-6303-4be6-8ef4-63c28b112680"
        } else {
            "cache-key=ff66ed4a-6303-4be6-8ef4-63c28b112680"
        };
        assert!(
            build.iter().any(|argument| argument == namespace),
            "{build:?}"
        );
    }
}

#[test]
fn failure_fixture_documents_the_exact_messages_the_runtime_sends() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../examples/failures/deploy-failures.json"
    ))
    .expect("failure fixture should be JSON");
    let errors = [
        RuntimeError::AppNotListening {
            port: 3000,
            waited_seconds: 120,
        },
        RuntimeError::AppUnhealthy {
            port: 3000,
            status: 500,
            waited_seconds: 120,
        },
        RuntimeError::AppCrashed { exit_code: Some(3) },
        RuntimeError::AppCrashed { exit_code: None },
        RuntimeError::AppExecDenied { exit_code: 126 },
        RuntimeError::AppOutOfMemory {
            memory_limit_mb: Some(256),
        },
        RuntimeError::PortConflict {
            environment_port: Some(8080),
            container_port: 3000,
        },
        RuntimeError::PortConflict {
            environment_port: None,
            container_port: 3000,
        },
        RuntimeError::ReleaseCommandFailed {
            exit_code: 3,
            out_of_memory_limit_mb: None,
        },
        RuntimeError::ReleaseCommandFailed {
            exit_code: 137,
            out_of_memory_limit_mb: Some(256),
        },
        RuntimeError::ReleaseCommandTimeout { seconds: 600 },
        RuntimeError::AppHostBlocked {
            host: "portfolio.sakala.app".to_owned(),
            check: HostCheck::VitePreview,
        },
        RuntimeError::AppHostBlocked {
            host: "portfolio.sakala.app".to_owned(),
            check: HostCheck::ViteDevServer,
        },
        RuntimeError::AppHostBlocked {
            host: "portfolio.sakala.app".to_owned(),
            check: HostCheck::Django,
        },
        RuntimeError::WorkerStartFailed {
            process: "queue".to_owned(),
            exit_code: Some(1),
            out_of_memory_limit_mb: None,
        },
        RuntimeError::WorkerStartFailed {
            process: "queue".to_owned(),
            exit_code: Some(137),
            out_of_memory_limit_mb: Some(192),
        },
    ];
    let expected = fixture.as_array().expect("fixture is a list");
    assert_eq!(expected.len(), errors.len());
    for (error, expected) in errors.iter().zip(expected) {
        assert_eq!(expected["error_code"], error.code());
        assert_eq!(expected["error_message"], error.to_string());
        assert!(
            error.to_string().chars().count() <= 1_000,
            "fits the fail body"
        );
    }
}

#[test]
fn job_failure_fixture_documents_the_exact_messages_the_runtime_sends() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/failures/job-failures.json"))
            .expect("failure fixture should be JSON");
    let errors = [
        RuntimeError::JobFailed {
            exit_code: 3,
            out_of_memory_limit_mb: None,
        },
        RuntimeError::JobFailed {
            exit_code: 137,
            out_of_memory_limit_mb: Some(256),
        },
        RuntimeError::JobTimeout { seconds: 300 },
        RuntimeError::JobImageMissing {
            reason: "this node has no image of the live deployment",
        },
        RuntimeError::JobImageMissing {
            reason: "the image under the live deployment's name is not the project's",
        },
    ];
    let expected = fixture.as_array().expect("fixture is a list");
    assert_eq!(expected.len(), errors.len());
    for (error, expected) in errors.iter().zip(expected) {
        assert_eq!(expected["error_code"], error.code());
        assert_eq!(expected["error_message"], error.to_string());
    }
}

const PROJECT_NETWORK: &str = "sakala-project-ff66ed4a-6303-4be6-8ef4-63c28b112680";

fn command_index(runner: &FakeRunner, matches: impl Fn(&[String]) -> bool) -> Option<usize> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(|command| command.program == "docker" && matches(&string_arguments(command)))
}

fn is_network(args: &[String], action: &str) -> bool {
    args.first().is_some_and(|arg| arg == "network") && args.get(1).is_some_and(|a| a == action)
}

fn network_removed(runner: &FakeRunner) -> bool {
    command_index(runner, |args| args == ["network", "rm", PROJECT_NETWORK]).is_some()
}

#[tokio::test]
async fn a_workload_joins_only_its_own_project_network_after_the_router_does() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment should complete");

    let run = string_arguments(&find_command(&runner, is_workload_run));
    let network = run
        .iter()
        .position(|arg| arg == "--network")
        .map(|index| run[index + 1].clone());
    assert_eq!(network.as_deref(), Some(PROJECT_NETWORK));
    assert!(!run.iter().any(|arg| arg == "sakala-runtime"), "{run:?}");

    let create = command_index(&runner, |args| is_network(args, "create")).expect("create");
    let created = string_arguments(&runner.commands.lock().expect("command lock")[create]);
    for label in [
        "dev.sakala.managed=true",
        "dev.sakala.network-kind=project",
        "dev.sakala.project-id=ff66ed4a-6303-4be6-8ef4-63c28b112680",
        "dev.sakala.agent-id=local-agent-01",
    ] {
        assert!(created.iter().any(|arg| arg == label), "{label}");
    }
    assert_eq!(created.last().map(String::as_str), Some(PROJECT_NETWORK));
    let connect = command_index(&runner, |args| {
        args == ["network", "connect", PROJECT_NETWORK, "sakala-caddy"]
    })
    .expect("the router joins the project network");
    let started = command_index(&runner, |args| args.first().is_some_and(|a| a == "run"))
        .expect("workload run");
    let probed = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(is_probe)
        .expect("probe");
    assert!(create < connect && connect < started && started < probed);
    assert!(
        !network_removed(&runner),
        "a live deployment keeps its network"
    );
}

#[tokio::test]
async fn stop_removes_the_project_network_once_only_the_router_uses_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("stopping", "Up 1 minute"))
            .with_network_users(PROJECT_NETWORK, "sakala-caddy\n"),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop should succeed");

    let removed_container =
        command_index(&runner, |args| args == ["rm", "stopping"]).expect("container removal");
    let disconnect = command_index(&runner, |args| {
        args == ["network", "disconnect", PROJECT_NETWORK, "sakala-caddy"]
    })
    .expect("the router leaves the network");
    let removed_network = command_index(&runner, |args| args == ["network", "rm", PROJECT_NETWORK])
        .expect("network removal");
    assert!(removed_container < disconnect && disconnect < removed_network);
}

#[tokio::test]
async fn stop_keeps_the_network_while_another_container_still_uses_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("stopping", "Up 1 minute"))
            .with_network_users(
                PROJECT_NETWORK,
                "sakala-caddy\nsakala-app-ff66ed4a-sleeping\n",
            ),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop should succeed");

    assert!(!network_removed(&runner));
    assert!(command_index(&runner, |args| is_network(args, "disconnect")).is_none());
}

#[tokio::test]
async fn stopping_an_absent_workload_still_removes_its_leftover_network() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop is idempotent");

    assert_eq!(output.result["status"], "already_stopped");
    assert!(network_removed(&runner));
}

#[tokio::test]
async fn sleep_keeps_the_network_the_stopped_container_needs_to_wake() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("sleeping", "Up 1 minute")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep should succeed");

    assert!(command_index(&runner, |args| args.first().is_some_and(|a| a == "network")).is_none());
}

#[tokio::test]
async fn a_failed_first_deployment_leaves_no_project_network() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_failed_workload_run());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the deployment must fail");

    let candidate_removed = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(is_candidate_removal)
        .expect("candidate removal");
    let removed = command_index(&runner, |args| args == ["network", "rm", PROJECT_NETWORK])
        .expect("network removal");
    assert!(candidate_removed < removed);
}

#[tokio::test]
async fn waking_a_workload_reconnects_the_router_before_probing_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("sleeping", "Exited (0) 1 minute ago")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake should succeed");

    let connect = command_index(&runner, |args| {
        args == ["network", "connect", PROJECT_NETWORK, "sakala-caddy"]
    })
    .expect("router reconnect");
    let probed = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .position(is_probe)
        .expect("probe");
    assert!(connect < probed);
    assert!(command_index(&runner, |args| is_network(args, "create")).is_none());
}

#[tokio::test]
async fn startup_recovery_removes_unused_project_networks_and_reconnects_the_router() {
    let temp = TempDir::new().expect("temp directory should be available");
    let used = "sakala-project-11111111-1111-4111-8111-111111111111";
    let attached = "sakala-project-22222222-2222-4222-8222-222222222222";
    let empty = "sakala-project-33333333-3333-4333-8333-333333333333";
    let mut runner = FakeRunner::new(true)
        .with_network_users(used, "sakala-app-11111111-a\n")
        .with_network_users(attached, "sakala-caddy\nsakala-app-22222222-b\n");
    runner.project_networks_stdout = format!("{used}\n{attached}\n{empty}\nsakala-project-x\n");
    runner.router_networks_stdout = format!("sakala-runtime\n{attached}\n{empty}\n");
    // The router itself does not keep a network in use.
    runner.container_networks_stdout = json_lines([
        network_user("sakala-app-11111111-a", used),
        network_user("sakala-app-22222222-b", attached),
        network_user(
            "sakala-caddy",
            &format!("sakala-runtime,{attached},{empty}"),
        ),
    ]);
    let runner = Arc::new(runner);
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::recover(&executor, None)
        .await
        .expect("recovery should succeed");

    let listing = find_command(&runner, |spec| {
        string_arguments(spec).starts_with(&["network".to_owned(), "ls".to_owned()])
    });
    assert!(
        string_arguments(&listing)
            .iter()
            .any(|arg| arg == "label=dev.sakala.agent-id=local-agent-01"),
        "only this Agent's networks are touched"
    );
    let removed = |name: &str| command_index(&runner, |args| args == ["network", "rm", name]);
    let connected = |name: &str| {
        command_index(&runner, |args| {
            args == ["network", "connect", name, "sakala-caddy"]
        })
    };
    assert!(removed(empty).is_some());
    assert!(removed(used).is_none() && removed(attached).is_none());
    assert!(connected(used).is_some());
    assert!(connected(attached).is_none() && connected(empty).is_none());
    assert!(removed("sakala-project-x").is_none());
}

fn docker_calls(runner: &FakeRunner) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| command.program == "docker")
        .map(string_arguments)
        .collect()
}

#[tokio::test]
async fn periodic_reconcile_reattaches_a_recreated_router_without_removing_while_busy() {
    let temp = TempDir::new().expect("temp directory should be available");
    let a = "sakala-project-11111111-1111-4111-8111-111111111111";
    let b = "sakala-project-22222222-2222-4222-8222-222222222222";
    let empty = "sakala-project-33333333-3333-4333-8333-333333333333";
    let mut runner = FakeRunner::new(true);
    runner.project_networks_stdout = format!("{a}\n{b}\n{empty}\n");
    // Compose recreated the router: it is back on the shared network only.
    runner.router_networks_stdout = "sakala-runtime\n".to_owned();
    let runner = Arc::new(runner);
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let result = RuntimeExecutor::reconcile_networks(&executor, false)
        .await
        .expect("reconcile");

    assert_eq!(result.router_attached, 3);
    assert_eq!(result.removed, 0);
    for name in [a, b, empty] {
        assert!(
            command_index(&runner, |args| args
                == ["network", "connect", name, "sakala-caddy"])
            .is_some(),
            "{name}"
        );
    }
    // Only the sweep of ended one-off containers lists containers, and it
    // found none to remove.
    let calls = docker_calls(&runner);
    assert!(
        !calls
            .iter()
            .any(|args| (args.first().is_some_and(|arg| arg == "ps")
                && !args.iter().any(|arg| is_one_off_filter(arg)))
                || args.first().is_some_and(|arg| arg == "rm")
                || is_network(args, "rm")
                || is_network(args, "disconnect")),
        "nothing is removed while a command runs: {calls:?}"
    );
}

#[tokio::test]
async fn periodic_reconcile_is_cheap_when_nothing_changed() {
    let temp = TempDir::new().expect("temp directory should be available");
    let a = "sakala-project-11111111-1111-4111-8111-111111111111";
    let mut runner = FakeRunner::new(true);
    runner.project_networks_stdout = format!("{a}\n");
    runner.router_networks_stdout = format!("sakala-runtime\n{a}\n");
    runner.container_networks_stdout = json_lines([network_user("sakala-app-11111111-a", a)]);
    let runner = Arc::new(runner);
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let result = RuntimeExecutor::reconcile_networks(&executor, true)
        .await
        .expect("reconcile");

    assert_eq!(result.removed + result.router_attached, 0);
    let calls = docker_calls(&runner);
    assert_eq!(
        calls.len(),
        5,
        "one one-off listing per role, network ls, docker ps, router inspect: {calls:?}"
    );
}

#[tokio::test]
async fn idle_periodic_reconcile_removes_a_network_no_container_uses() {
    let temp = TempDir::new().expect("temp directory should be available");
    let a = "sakala-project-11111111-1111-4111-8111-111111111111";
    let empty = "sakala-project-33333333-3333-4333-8333-333333333333";
    let mut runner = FakeRunner::new(true);
    runner.project_networks_stdout = format!("{a}\n{empty}\n");
    runner.router_networks_stdout = format!("sakala-runtime\n{a}\n{empty}\n");
    runner.container_networks_stdout = json_lines([
        network_user("sakala-app-11111111-a", a),
        network_user("sakala-caddy", &format!("sakala-runtime,{a},{empty}")),
    ]);
    let runner = Arc::new(runner);
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let result = RuntimeExecutor::reconcile_networks(&executor, true)
        .await
        .expect("reconcile");

    assert_eq!(result.removed, 1);
    assert!(command_index(&runner, |args| args == ["network", "rm", empty]).is_some());
    assert!(command_index(&runner, |args| args == ["network", "rm", a]).is_none());
}

#[tokio::test]
async fn preflight_warns_without_stopping_the_node_when_address_pools_run_short() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut runner = FakeRunner::new(true);
    runner.address_pools_stdout = "null\n".to_owned();
    let config = DockerRuntimeConfig {
        max_active_containers: 40,
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(runner));

    let report = RuntimeExecutor::preflight(&executor)
        .await
        .expect("preflight");

    assert!(!report.has_fatal_failure());
    let check = report
        .checks
        .iter()
        .find(|check| check.name == "project-networks")
        .expect("check");
    assert!(!check.ready && !check.fatal);
    assert!(check.detail.contains("about 31 more"), "{}", check.detail);
    assert!(
        check.detail.contains("default-address-pools"),
        "{}",
        check.detail
    );
}

#[tokio::test]
async fn preflight_warns_when_docker_cannot_create_a_network() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut runner = FakeRunner::new(true);
    runner.network_create_stderr = Some(
        "Error response from daemon: all predefined address pools have been fully subnetted"
            .to_owned(),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::new(runner));

    let report = RuntimeExecutor::preflight(&executor)
        .await
        .expect("preflight");

    assert!(!report.has_fatal_failure());
    let check = report
        .checks
        .iter()
        .find(|check| check.name == "project-networks")
        .expect("check");
    assert!(!check.ready);
    assert!(check.detail.contains("fully subnetted"), "{}", check.detail);
}

#[tokio::test]
async fn a_deployment_without_a_free_address_range_fails_as_node_capacity() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut runner = FakeRunner::new(true);
    runner.network_create_stderr = Some(
        "Error response from daemon: could not find an available, non-overlapping IPv4 address pool among the defaults to assign to the network".to_owned(),
    );
    let runner = Arc::new(runner);
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the deployment must fail");

    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert!(!error.to_string().contains("daemon"), "{error}");
    assert_eq!(runner.count_commands(is_workload_run), 0);
}

/// The deployment that built the image a reuse asks for.
const REUSE_SOURCE: &str = "0b5c3f9e-1d2a-4e8b-9c7d-6a5f4e3d2c1b";
/// Where the Agent looks for that image: the requesting project's repository,
/// the payload's commit, and the source deployment.
const REUSED_IMAGE: &str =
    "sakala/project-ff66ed4a-6303-4be6-8ef4-63c28b112680:0123456789ab-0b5c3f9e";
/// The image the deployment of `deploy_command` builds itself.
const BUILT_IMAGE: &str =
    "sakala/project-ff66ed4a-6303-4be6-8ef4-63c28b112680:0123456789ab-4f1f21ef";
fn reuse_command(extra: serde_json::Value) -> AgentCommand {
    let mut command = deploy_with_config("auto", extra);
    if command
        .payload
        .get("reuse_image_from_deployment_id")
        .is_none()
    {
        command.payload["reuse_image_from_deployment_id"] = json!(REUSE_SOURCE);
    }
    command
}

/// The labels a build of `REUSE_SOURCE` in `PROJECT` writes.
fn source_labels(builder: &str, package_directory: Option<&str>) -> serde_json::Value {
    let mut labels = json!({
        "dev.sakala.managed": "true",
        "dev.sakala.project-id": PROJECT,
        "dev.sakala.deployment-id": REUSE_SOURCE,
        "dev.sakala.builder": builder,
    });
    if let Some(directory) = package_directory {
        labels["dev.sakala.package-directory"] = json!(directory);
    }
    labels
}

fn is_image_labels_inspect(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec
            .args
            .first()
            .is_some_and(|argument| argument == "image")
        && spec.args.iter().any(|argument| argument == "inspect")
        && spec
            .args
            .iter()
            .any(|argument| argument == "{{json .Config.Labels}}")
}

/// Every event type in order, the `.resolved` ones included.
fn all_event_types(reporter: &RecordingReporter) -> Vec<String> {
    reporter
        .events
        .lock()
        .expect("event lock")
        .iter()
        .map(|event| event.event_type.clone())
        .collect()
}

fn event_of(reporter: &RecordingReporter, event_type: &str) -> DeploymentEvent {
    reporter
        .events
        .lock()
        .expect("event lock")
        .iter()
        .find(|event| event.event_type == event_type)
        .cloned()
        .unwrap_or_else(|| panic!("{event_type} should be reported"))
}

const BUILD_PATH_EVENTS: [&str; 4] = [
    "deployment.checkout.started",
    "deployment.analysis.started",
    "deployment.workspace.detected",
    "deployment.build.started",
];

#[tokio::test]
async fn a_reused_image_starts_with_the_new_environment_without_checkout_or_build() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_reuse_image_labels(source_labels("dockerfile", None)));
    let reporter = Arc::new(RecordingReporter::default());
    let command = reuse_command(json!({
        "environment": { "APP_ENV": "staging" },
        "start_command": "node server.js",
    }));

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("the reused deployment completes");

    let types = all_event_types(&reporter);
    assert_eq!(
        types[..3],
        [
            "deployment.resources.resolved",
            "deployment.timeouts.resolved",
            "deployment.image.reused",
        ],
        "{types:?}"
    );
    for event in BUILD_PATH_EVENTS {
        assert!(
            !types.iter().any(|seen| seen == event),
            "{event}: {types:?}"
        );
    }
    assert!(types.iter().any(|seen| seen == "deployment.runtime.ready"));
    let reused = event_of(&reporter, "deployment.image.reused");
    assert_eq!(reused.level, DeploymentEventLevel::Info);
    assert_eq!(
        reused.metadata,
        json!({
            "image": REUSED_IMAGE,
            "source_deployment_id": REUSE_SOURCE,
            "builder": "dockerfile",
        })
    );
    let ready = event_of(&reporter, "deployment.runtime.ready");
    assert_eq!(ready.metadata["image"], REUSED_IMAGE);
    assert_eq!(ready.metadata["builder"], "dockerfile");

    let inspect = string_arguments(&find_command(&runner, is_image_labels_inspect));
    assert_eq!(inspect.last().map(String::as_str), Some(REUSED_IMAGE));
    assert_eq!(runner.count_commands(|spec| spec.program == "git"), 0);
    assert_eq!(runner.count_commands(is_buildx_build), 0);
    assert_eq!(runner.count_commands(is_sandbox), 0);
    assert_eq!(
        runner.count_commands(|spec| spec.program == "df"),
        0,
        "a reused image needs no build space"
    );

    let run = string_arguments(&find_command(&runner, is_workload_run));
    let image = run
        .iter()
        .position(|argument| argument == REUSED_IMAGE)
        .expect("the replica runs the reused image");
    assert_eq!(
        run[image - 2..],
        [
            "--entrypoint".to_owned(),
            "sh".to_owned(),
            REUSED_IMAGE.to_owned(),
            "-c".to_owned(),
            "node server.js".to_owned(),
        ],
        "a Dockerfile image takes the start command at run time"
    );
    let env_file = run
        .iter()
        .position(|argument| argument == "--env-file")
        .map(|position| std::path::PathBuf::from(&run[position + 1]))
        .expect("the new environment reaches the replica");
    assert!(env_file.starts_with(temp.path().join("builds")));
    assert!(
        !temp
            .path()
            .join("builds")
            .join(command.id.to_string())
            .exists(),
        "the empty workspace is cleaned up like a checkout"
    );
}

#[tokio::test]
async fn a_reused_railpack_image_keeps_its_baked_start_command_and_runs_release_in_its_package() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(false).with_reuse_image_labels(source_labels("railpack", Some("apps/web"))),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let command = reuse_command(json!({
        "root_directory": "apps/web",
        "start_command": "pnpm run preview",
        "release_command": "pnpm run migrate",
    }));

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("the reused deployment completes");

    let release = string_arguments(&find_command(&runner, is_release_run));
    assert!(release.iter().any(|argument| argument == REUSED_IMAGE));
    assert_eq!(
        release.last().map(String::as_str),
        Some("cd 'apps/web' && pnpm run migrate"),
        "the release command runs where it ran for the build: {release:?}"
    );
    let types = all_event_types(&reporter);
    let position = |event: &str| {
        types
            .iter()
            .position(|seen| seen == event)
            .unwrap_or_else(|| panic!("{event}: {types:?}"))
    };
    assert!(position("deployment.image.reused") < position("deployment.release.started"));
    assert!(position("deployment.release.completed") < position("deployment.container.started"));

    let run = string_arguments(&find_command(&runner, is_workload_run));
    assert_eq!(run.last().map(String::as_str), Some(REUSED_IMAGE));
    assert!(
        !run.iter().any(|argument| argument == "--entrypoint"),
        "a Railpack image already starts with its command: {run:?}"
    );
    assert_eq!(
        event_of(&reporter, "deployment.runtime.ready").metadata["builder"],
        "railpack"
    );
}

#[tokio::test]
async fn a_failed_reused_deployment_never_removes_the_image_it_reused() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(source_labels("dockerfile", None))
            .with_failed_workload_run(),
    );
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &reuse_command(json!({})),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("the replica cannot start");

    assert!(
        runner.count_commands(is_candidate_removal) > 0,
        "the candidate's container is still removed"
    );
    assert_eq!(
        image_removals(&runner),
        Vec::<Vec<String>>::new(),
        "the reused image belongs to the deployment still serving"
    );
}

#[tokio::test]
async fn a_failed_build_still_removes_the_image_it_built() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_failed_workload_run());
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("auto"),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("the replica cannot start");

    assert_eq!(
        image_removals(&runner),
        [vec!["--force".to_owned(), BUILT_IMAGE.to_owned()]]
    );
}

/// The reason in `deployment.image.reuse_skipped`, which must come before the
/// checkout of the build it falls back to.
fn fallback_reason(reporter: &RecordingReporter) -> serde_json::Value {
    let types = all_event_types(reporter);
    let skipped = types
        .iter()
        .position(|seen| seen == "deployment.image.reuse_skipped")
        .unwrap_or_else(|| panic!("reuse_skipped should be reported: {types:?}"));
    let checkout = types
        .iter()
        .position(|seen| seen == "deployment.checkout.started")
        .expect("the fallback checks out");
    assert!(skipped < checkout, "{types:?}");
    assert!(!types.iter().any(|seen| seen == "deployment.image.reused"));
    let event = event_of(reporter, "deployment.image.reuse_skipped");
    assert_eq!(event.level, DeploymentEventLevel::Warning);
    event.metadata
}

#[tokio::test]
async fn a_missing_image_falls_back_to_a_build_that_labels_its_image() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &reuse_command(json!({ "start_command": "node server.js" })),
        Arc::clone(&reporter),
    )
    .await
    .expect("the fallback build deploys");

    assert_eq!(
        fallback_reason(&reporter),
        json!({ "source_deployment_id": REUSE_SOURCE, "reason": "image_missing" })
    );
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    let tag = build
        .iter()
        .position(|argument| argument == "--tag")
        .expect("tag");
    assert_eq!(build[tag + 1], BUILT_IMAGE);
    assert!(
        build
            .iter()
            .any(|argument| argument == "dev.sakala.builder=dockerfile")
    );
    assert!(
        !build
            .iter()
            .any(|argument| argument.starts_with("dev.sakala.package-directory=")),
        "only a workspace build has a package directory: {build:?}"
    );
    let run = string_arguments(&find_command(&runner, is_workload_run));
    assert!(run.iter().any(|argument| argument == BUILT_IMAGE));
    assert!(run.iter().any(|argument| argument == "--entrypoint"));
}

#[tokio::test]
async fn an_image_labelled_for_another_project_is_never_reused() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut labels = source_labels("dockerfile", None);
    labels["dev.sakala.project-id"] = json!("11111111-1111-4111-8111-111111111111");
    let runner = Arc::new(FakeRunner::new(true).with_reuse_image_labels(labels));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &reuse_command(json!({})),
        Arc::clone(&reporter),
    )
    .await
    .expect("the project builds its own image");

    assert_eq!(fallback_reason(&reporter)["reason"], "image_not_owned");
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .filter(|spec| is_workload_run(spec) || is_release_run(spec))
            .any(|spec| string_arguments(spec)
                .iter()
                .any(|argument| argument == REUSED_IMAGE)),
        "nothing ever runs the foreign image"
    );
}

#[tokio::test]
async fn an_image_without_a_builder_label_is_rebuilt() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut labels = source_labels("dockerfile", None);
    labels
        .as_object_mut()
        .expect("labels")
        .remove("dev.sakala.builder");
    let runner = Arc::new(FakeRunner::new(true).with_reuse_image_labels(labels));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &reuse_command(json!({})),
        Arc::clone(&reporter),
    )
    .await
    .expect("the deployment builds instead");

    assert_eq!(
        fallback_reason(&reporter)["reason"],
        "image_metadata_missing"
    );
    assert_eq!(runner.count_commands(is_buildx_build), 1);
}

#[tokio::test]
async fn a_reuse_reference_that_is_not_a_uuid_builds_without_looking_for_an_image() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &reuse_command(json!({ "reuse_image_from_deployment_id": "../../other-project" })),
        Arc::clone(&reporter),
    )
    .await
    .expect("the deployment builds instead");

    assert_eq!(
        fallback_reason(&reporter),
        json!({ "source_deployment_id": null, "reason": "invalid_reference" })
    );
    assert_eq!(runner.count_commands(is_image_labels_inspect), 0);
    assert_eq!(runner.count_commands(is_buildx_build), 1);
}

#[tokio::test]
async fn a_deployment_without_reuse_never_looks_for_an_image() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("auto"),
        Arc::clone(&reporter),
    )
    .await
    .expect("deployment completes");

    assert_eq!(runner.count_commands(is_image_labels_inspect), 0);
    let types = all_event_types(&reporter);
    assert!(
        !types
            .iter()
            .any(|seen| seen.starts_with("deployment.image.")),
        "{types:?}"
    );
}

#[tokio::test]
async fn a_workspace_build_labels_its_builder_and_package_directory() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_js_workspace());
    let reporter = Arc::new(RecordingReporter::default());
    let command = deploy_with_config("auto", json!({ "root_directory": "apps/web" }));

    deploy_outcome(runner.clone(), &temp, &command, Arc::clone(&reporter))
        .await
        .expect("deployment completes");

    let commit = string_arguments(&find_command(&runner, is_image_commit));
    for label in [
        "LABEL dev.sakala.managed=\"true\"",
        "LABEL dev.sakala.project-id=\"ff66ed4a-6303-4be6-8ef4-63c28b112680\"",
        "LABEL dev.sakala.deployment-id=\"4f1f21ef-730d-42d5-a46d-d965353cb993\"",
        "LABEL dev.sakala.builder=\"railpack\"",
        "LABEL dev.sakala.package-directory=\"apps/web\"",
    ] {
        let position = commit
            .iter()
            .position(|argument| argument == label)
            .unwrap_or_else(|| panic!("{label} missing from {commit:?}"));
        assert_eq!(commit[position - 1], "--change");
    }
    assert_eq!(commit.last().map(String::as_str), Some(BUILT_IMAGE));
}

fn is_image_commit(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec
            .args
            .first()
            .is_some_and(|argument| argument == "container")
        && spec
            .args
            .get(1)
            .is_some_and(|argument| argument == "commit")
}

fn is_label_container(spec: &CommandSpec, action: &str) -> bool {
    spec.program == "docker"
        && spec
            .args
            .first()
            .is_some_and(|argument| argument == "container")
        && spec.args.get(1).is_some_and(|argument| argument == action)
        && spec
            .args
            .iter()
            .any(|argument| argument.to_string_lossy().starts_with("sakala-label-"))
}

/// Railpack's frontend ignores `--label`, so a Railpack build lands under a
/// name of its own and gets its labels from a commit that names the image
/// the deployment runs.
#[tokio::test]
async fn a_railpack_image_gets_its_labels_from_a_commit_after_the_build() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false));

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment completes");

    let unlabelled = format!("{BUILT_IMAGE}-unlabelled");
    let build = string_arguments(&find_command(&runner, is_buildx_build));
    assert!(
        !build.iter().any(|argument| argument == "--label"),
        "{build:?}"
    );
    let tag = build
        .iter()
        .position(|argument| argument == "--tag")
        .expect("tag");
    assert_eq!(build[tag + 1], unlabelled);

    let create = string_arguments(&find_command(&runner, |spec| {
        is_label_container(spec, "create")
    }));
    assert_eq!(create.last(), Some(&unlabelled));
    assert!(
        create.windows(2).any(|pair| pair == ["--pull", "never"]),
        "{create:?}"
    );
    assert!(
        !create.iter().any(|argument| argument == "--label"),
        "the container must not look like a Sakala workload: {create:?}"
    );
    let container = create[create.len() - 2].clone();
    let commit = string_arguments(&find_command(&runner, is_image_commit));
    assert_eq!(
        commit[commit.len() - 2..],
        [container.clone(), BUILT_IMAGE.to_owned()]
    );

    let commands = runner.commands.lock().expect("command lock").clone();
    let index = |matches: &dyn Fn(&CommandSpec) -> bool| {
        commands.iter().position(matches).expect("command ran")
    };
    let built = index(&is_buildx_build);
    let created = index(&|spec| is_label_container(spec, "create"));
    let committed = index(&is_image_commit);
    let removed_container = index(&|spec| is_label_container(spec, "rm"));
    let removed_unlabelled = index(&|spec| {
        string_arguments(spec) == ["image".to_owned(), "rm".to_owned(), unlabelled.clone()]
    });
    let started = index(&is_workload_run);
    assert!(built < created && created < committed, "{commands:?}");
    assert!(committed < removed_container && removed_container < removed_unlabelled);
    assert!(removed_unlabelled < started);
    assert!(string_arguments(&commands[removed_container]).contains(&"--volumes".to_owned()));
}

/// An unlabelled image would never be reused, rolled back to, or collected,
/// so a failed commit fails the build, and nothing of it stays behind.
#[tokio::test]
async fn a_railpack_image_that_cannot_be_labelled_fails_the_build_and_is_cleaned_up() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(false).with_failed_image_label());

    let error = deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("railpack"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("an unlabelled image must not be deployed");

    assert_eq!(error.code(), "runtime_build_failed");
    assert!(
        error.to_string().contains("railpack-label failed"),
        "{error}"
    );
    assert_eq!(runner.count_commands(is_workload_run), 0);
    assert_eq!(
        runner.count_commands(|spec| is_label_container(spec, "rm")),
        1
    );
    let unlabelled = format!("{BUILT_IMAGE}-unlabelled");
    assert!(
        image_removals(&runner)
            .iter()
            .any(|removal| removal.as_slice() == std::slice::from_ref(&unlabelled)),
        "{:?}",
        image_removals(&runner)
    );
}

async fn dispatch<R>(
    executor: DockerRuntimeExecutor,
    command: &AgentCommand,
    reporter: Arc<R>,
) -> Result<CommandOutput, RuntimeExecutionError>
where
    R: RuntimeReporter + 'static,
{
    CommandDispatcher::new(Arc::new(executor))
        .dispatch(command, reporter, CancellationToken::new())
        .await
}

const SANDBOX_IMAGE: &str = "sakala-railpack@sha256:0123456789abcdef";

fn runtime_config(temp: &TempDir) -> DockerRuntimeConfig {
    DockerRuntimeConfig {
        railpack_image: SANDBOX_IMAGE.to_owned(),
        workspace_root: temp.path().join("builds"),
        caddy_sites_dir: temp.path().join("sites"),
        health_attempts: 1,
        health_interval: Duration::ZERO,
        worker_startup_window: Duration::ZERO,
        ..DockerRuntimeConfig::default()
    }
}

fn resident_memory_bytes() -> Option<u64> {
    let pages = fs::read_to_string("/proc/self/statm")
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse::<u64>()
        .ok()?;
    pages.checked_mul(4_096)
}

fn regular_file_count(root: &std::path::Path) -> usize {
    fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .count()
}

fn directory_entry_count(root: &std::path::Path) -> usize {
    fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .count()
}

fn deploy_command(builder: &str) -> AgentCommand {
    AgentCommand {
        id: Uuid::parse_str("b3c8cb55-3bc8-4725-a004-e69d9917d40b").expect("command UUID"),
        command_type: CommandType::DeployProject,
        status: CommandStatus::Pending,
        project_id: Some(
            Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID"),
        ),
        deployment_id: Some(
            Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993").expect("deployment UUID"),
        ),
        payload: json!({
            "repository_url": "https://github.com/gmedia/example-app.git",
            "commit_sha": "0123456789abcdef0123456789abcdef01234567",
            "domain": "portfolio.run.sakala.localhost",
            "container_port": 3000,
            "builder": builder,
            "environment": { "APP_ENV": "production" }
        }),
    }
}

fn inspect_command() -> AgentCommand {
    AgentCommand {
        id: Uuid::parse_str("4ee40ba8-c613-455c-8d97-376b7a522994").expect("command UUID"),
        command_type: CommandType::InspectProject,
        status: CommandStatus::Pending,
        project_id: None,
        deployment_id: None,
        payload: json!({
            "repository_url": "https://github.com/gmedia/example-app.git",
            "commit_sha": "0123456789abcdef0123456789abcdef01234567"
        }),
    }
}

fn lifecycle_request() -> WorkloadLifecycleRequest {
    WorkloadLifecycleRequest {
        custom_domains: Default::default(),
        search_hidden: None,
        command_id: Uuid::new_v4(),
        project_id: Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project UUID"),
        deployment_id: Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993")
            .expect("deployment UUID"),
        remove_images: false,
        sleeping_page: SleepingPage::Waking,
        cancellation: CancellationToken::new(),
    }
}

// `docker inspect` output: status, restarts, exit code, OOM flag, HEALTHCHECK, memory bytes.
/// Output of a `--format` template the Agent builds: one JSON object per line.
fn json_lines(rows: impl IntoIterator<Item = serde_json::Value>) -> String {
    rows.into_iter().map(|row| format!("{row}\n")).collect()
}

/// `row` with the keys of `extra` added or replaced.
fn extend(mut row: serde_json::Value, extra: serde_json::Value) -> serde_json::Value {
    if let (Some(row), serde_json::Value::Object(extra)) = (row.as_object_mut(), extra) {
        row.extend(extra);
    }
    row
}

/// What the capacity guard's `docker ps` prints for running containers of
/// `projects`, none of them a one-off container.
fn running_projects<'a>(projects: impl IntoIterator<Item = &'a str>) -> String {
    json_lines(
        projects
            .into_iter()
            .map(|project| json!({"project_id": project, "role": ""})),
    )
}

/// A `docker ps` row of a managed container with its deployment identity.
fn identity_row(id: &str, status: &str, project: &str, deployment: &str) -> serde_json::Value {
    json!({"id": id, "status": status, "project_id": project, "deployment_id": deployment})
}

/// A workload lookup row of the tests' route, with its domain and port.
fn route_lookup_row(id: &str, status: &str) -> serde_json::Value {
    json!({
        "id": id,
        "status": status,
        "domain": "portfolio.run.sakala.localhost",
        "port": "3000",
    })
}

fn route_lookup_line(id: &str, status: &str) -> String {
    json_lines([route_lookup_row(id, status)])
}

/// A workload lookup row with the command and log bound labels.
fn bounded_lookup_line(id: &str, status: &str, command_id: impl std::fmt::Display) -> String {
    json_lines([extend(
        route_lookup_row(id, status),
        json!({
            "command_id": command_id.to_string(),
            "log_max_line_length": "1024",
            "log_max_batch_lines": "20",
            "log_max_total_bytes": "65536",
        }),
    )])
}

/// What `docker inspect` prints of a container for the readiness check.
/// `health` is the HEALTHCHECK status, `None` without one.
fn container_state(
    status: &str,
    restarts: u32,
    exit_code: i32,
    oom_killed: bool,
    health: Option<&str>,
    memory: u64,
) -> String {
    json_lines([json!({
        "status": status,
        "restart_count": restarts,
        "exit_code": exit_code,
        "oom_killed": oom_killed,
        "health": health.map(|status| json!({"Status": status})),
        "memory": memory,
    })])
}

/// What `docker inspect` prints of a container a deployment replaces.
fn previous_container(running: bool, name: &str, process: &str, role: &str) -> String {
    json_lines([json!({
        "running": running,
        "name": format!("/{name}"),
        "process": process,
        "role": role,
    })])
}

/// What the fake prints for a previous container nothing else describes.
const DEFAULT_PREVIOUS_CONTAINER: &str =
    "{\"running\":true,\"name\":\"/running\",\"process\":\"\",\"role\":\"\"}\n";

/// A `docker events` row of the crash report, which spans containers.
fn exit_event(id: &str, action: &str, exit_code: &str) -> serde_json::Value {
    json!({"id": id, "action": action, "exit_code": exit_code})
}

/// A `docker events` row of the readiness check, which filters on one container.
fn health_event(action: &str, exit_code: &str) -> serde_json::Value {
    json!({"action": action, "exit_code": exit_code})
}

/// A `docker container inspect` row of the image a container runs.
fn image_user(image: &str, project: impl std::fmt::Display) -> serde_json::Value {
    json!({"image": image, "project_id": project.to_string()})
}

/// A `docker ps` row of a container's names and networks.
fn network_user(names: &str, networks: &str) -> serde_json::Value {
    json!({"names": names, "networks": networks})
}

const RUNNING_STATE: &str = "{\"status\":\"running\",\"restart_count\":0,\"exit_code\":0,\"oom_killed\":false,\"health\":null,\"memory\":268435456}\n";
// Exit code and stdout of the readiness request script, captured with `nc` in
// caddy:2.11.9-alpine (BusyBox v1.37.0) against real servers.
const OK_PROBE: (i32, &str) = (
    0,
    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nok\r\n",
);
const NOT_FOUND_PROBE: (i32, &str) = (
    0,
    "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope",
);
const SERVER_ERROR_PROBE: (i32, &str) = (
    0,
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom",
);
const FORBIDDEN_PROBE: (i32, &str) = (
    0,
    "HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden",
);
const VITE_PREVIEW_HOST_BLOCK: &str = "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nBlocked request. This host (\"portfolio.sakala.app\") is not allowed.\nTo allow this host, add \"portfolio.sakala.app\" to `preview.allowedHosts` in vite.config.js.";
/// Refused, unreachable, or silent: the script exits 4 with nothing on stdout.
const REFUSED_PROBE: (i32, &str) = (4, "");
const REDIRECT_PROBE: (i32, &str) = (
    0,
    "HTTP/1.1 302 Found\r\nLocation: http://outside.invalid/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
);
/// `getent` cannot resolve the workload: exit 3.
const BAD_ADDRESS_PROBE: (i32, &str) = (3, "");

fn is_sandbox(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && spec.args.iter().any(|argument| argument == SANDBOX_IMAGE)
}

/// Host path mounted at `target` in the sandbox.
fn sandbox_mount(spec: &CommandSpec, target: &str) -> String {
    spec.args
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .find_map(|argument| {
            let rest = argument.strip_prefix("type=bind,src=")?;
            let (source, destination) = rest.split_once(",dst=")?;
            destination
                .split(',')
                .next()
                .is_some_and(|value| value == target)
                .then(|| source.to_owned())
        })
        .expect("sandbox mount")
}

/// The `docker run` of a workload, as opposed to the Railpack sandbox.
fn is_workload_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && !is_sandbox(spec)
        && !is_release_run(spec)
}

/// A `docker ps` filter on one-off containers: any role, or one of them.
fn is_one_off_filter(argument: &str) -> bool {
    argument == "label=dev.sakala.role" || argument.starts_with("label=dev.sakala.role=")
}

fn is_release_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && spec
            .args
            .iter()
            .any(|argument| argument == "dev.sakala.role=release")
}

fn is_release_removal(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && string_arguments(spec)
            == [
                "rm",
                "--force",
                "--volumes",
                "sakala-release-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993",
            ]
}

/// The request script of the readiness probe and the host check. Its
/// arguments after the script are `sh`, `Host`, `Accept`, workload, port,
/// seconds, and reply bytes.
fn http_request_accept(spec: &CommandSpec) -> Option<String> {
    let args = string_arguments(spec);
    let script = args
        .iter()
        .position(|argument| argument.contains("| timeout \"$5\" nc"))?;
    (spec.program == "docker" && args.first().is_some_and(|argument| argument == "exec"))
        .then(|| args.get(script + 3).cloned())
        .flatten()
}

/// `Host` header, then `workload:port`, of one request of the script.
fn http_request_target(spec: &CommandSpec) -> (String, String) {
    let args = string_arguments(spec);
    let script = args
        .iter()
        .position(|argument| argument.contains("| timeout \"$5\" nc"))
        .expect("request script");
    (
        args[script + 2].clone(),
        format!("{}:{}", args[script + 4], args[script + 5]),
    )
}

/// The readiness probe sends `Accept: */*`, as `wget` did.
fn is_probe(spec: &CommandSpec) -> bool {
    http_request_accept(spec).is_some_and(|accept| accept == "*/*")
}

/// The host check asks for HTML with the visitors' `Host`.
fn is_host_check(spec: &CommandSpec) -> bool {
    http_request_accept(spec).is_some_and(|accept| accept.starts_with("text/html"))
}

fn is_app_logs(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "logs")
        && !spec.args.iter().any(|argument| argument == "--follow")
}

fn is_candidate_removal(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "rm")
        && spec.args.iter().any(|argument| argument == "--force")
}

fn deploy_with_start_timeout(seconds: u64) -> AgentCommand {
    let mut command = deploy_command("auto");
    command.payload["timeouts"] = json!({
        "build_timeout_seconds": 5,
        "start_timeout_seconds": seconds,
        "command_timeout_seconds": 10
    });
    command
}

fn route_file(config: &DockerRuntimeConfig) -> std::path::PathBuf {
    config
        .caddy_sites_dir
        .join("ff66ed4a-6303-4be6-8ef4-63c28b112680.Caddyfile")
}

fn reported_messages(reporter: &RecordingReporter) -> Vec<String> {
    reporter
        .logs
        .lock()
        .expect("log lock")
        .iter()
        .map(|log| log.message.clone())
        .collect()
}

struct FakeRunner {
    dockerfile: bool,
    /// What the router's second request with the visitors' `Host` prints.
    host_check_reply: Option<String>,
    /// Makes the checkout a pnpm workspace with `apps/web` as a Vite package.
    js_workspace: bool,
    commands: Mutex<Vec<CommandSpec>>,
    docker_ps_stdout: String,
    workload_lookup_stdout: Option<String>,
    df_stdout: String,
    build_delay: Option<Duration>,
    inspect_delay: Option<Duration>,
    previous_container_inspection: Option<String>,
    /// `docker inspect` of a previous container by ID, overriding the one above.
    previous_containers: HashMap<String, String>,
    fail_previous_stop: bool,
    image_list_stdout: String,
    /// Rows only an unfiltered `docker image ls` prints: images without the
    /// managed label.
    unlabelled_image_list_stdout: String,
    image_inspect_stdout: String,
    image_users_stdout: String,
    /// `docker container inspect` of a project's containers after a cutover:
    /// name, image ID, running, created.
    project_containers_stdout: String,
    /// Fails `docker image inspect` of the image inventory, not of reuse.
    fail_image_inventory: bool,
    fail_image_label: bool,
    follow_delay: Option<Duration>,
    follow_lines: Vec<String>,
    live_caddy: AtomicBool,
    active_builds: AtomicUsize,
    max_concurrent_builds: AtomicUsize,
    inspect_states: Mutex<VecDeque<String>>,
    /// The state `docker inspect` reports for one container by name, before
    /// the scripted `inspect_states`.
    container_states: HashMap<String, String>,
    probe_results: Mutex<VecDeque<(i32, String)>>,
    app_stdout: Vec<String>,
    app_stderr: Vec<String>,
    events_stdout: String,
    crash_inspect_stdout: String,
    fail_caddy_validate: bool,
    container_env_stdout: String,
    env_inspect_fails: bool,
    validate_delay: Option<Duration>,
    sandbox_plan: String,
    sandbox_stdout: Option<String>,
    registered_runtimes: String,
    fail_workload_run: bool,
    fail_sandbox_info: bool,
    built_dockerfiles: Mutex<Vec<String>>,
    /// `docker ps --filter network=<name>` output, by network. Missing means unused.
    network_users: Mutex<HashMap<String, String>>,
    project_networks_stdout: String,
    /// `docker ps --all` output of each container's names and networks.
    container_networks_stdout: String,
    router_networks_stdout: String,
    address_pools_stdout: String,
    network_create_stderr: Option<String>,
    /// `docker ps` of one-off containers, for capacity, and of release
    /// containers, for startup cleanup.
    release_ps_stdout: String,
    /// `docker ps` of job containers, for startup cleanup.
    job_ps_stdout: String,
    /// What `docker wait` prints for the release container.
    release_exit_stdout: String,
    release_oom_killed: bool,
    /// Exit code of a `docker run` of the release container that fails.
    release_run_failure: Option<(i32, &'static str)>,
    /// What `docker image inspect` prints for the labels of an image to reuse.
    /// `None` answers as Docker does for a reference without an image.
    reuse_image_labels: Option<String>,
    /// What `docker network inspect` prints for a Valkey store network: kind,
    /// agent, subnet. `None` answers as Docker does for a missing network.
    store_network: Option<String>,
}

/// Fails a test that would otherwise hang: how long a test waits for spawned
/// log followers to issue their command. Only reached when they never do.
const FOLLOWER_START_TIMEOUT: Duration = Duration::from_secs(10);

fn is_log_follower(command: &CommandSpec) -> bool {
    command.program == "docker" && command.args.iter().any(|argument| argument == "--follow")
}

/// Fails a test that would otherwise hang: how long a readiness check waits
/// for the builds it expects. Only reached when the ordering under test breaks.
const READINESS_GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// Holds every readiness check (`docker inspect` with the health state format)
/// until `builds_before_readiness` builds have started, and panics when they
/// do not start within [`READINESS_GATE_TIMEOUT`].
struct ReadinessAfterBuildsRunner {
    inner: FakeRunner,
    builds_before_readiness: usize,
    builds_started: tokio::sync::watch::Sender<usize>,
}

impl ReadinessAfterBuildsRunner {
    fn new(builds_before_readiness: usize) -> Self {
        Self {
            inner: FakeRunner::new(true),
            builds_before_readiness,
            builds_started: tokio::sync::watch::Sender::new(0),
        }
    }
}

#[async_trait]
impl ProcessRunner for ReadinessAfterBuildsRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let is_docker = spec.program == "docker";
        if is_docker && spec.args.iter().any(|argument| argument == "buildx") {
            self.builds_started.send_modify(|started| *started += 1);
        }
        let readiness_check = is_docker
            && spec
                .args
                .first()
                .is_some_and(|argument| argument == "inspect")
            && spec.args.iter().any(|argument| {
                argument
                    .to_string_lossy()
                    .starts_with("{\"status\":{{json .State.Status}}")
            });
        if readiness_check {
            let mut builds = self.builds_started.subscribe();
            tokio::time::timeout(
                READINESS_GATE_TIMEOUT,
                builds.wait_for(|started| *started >= self.builds_before_readiness),
            )
            .await
            .expect("another deployment should build while this one waits for readiness")
            .expect("the build counter lives as long as the runner");
        }
        self.inner.run(spec, sink).await
    }
}

struct AdmissionRunner {
    inner: FakeRunner,
    active: Mutex<HashSet<String>>,
}

impl AdmissionRunner {
    fn new() -> Self {
        Self {
            inner: FakeRunner::new(true).with_build_delay(Duration::from_millis(25)),
            active: Mutex::new(HashSet::new()),
        }
    }
}

#[async_trait]
impl ProcessRunner for AdmissionRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let capacity_probe = spec.program == "docker"
            && spec.args.first().is_some_and(|argument| argument == "ps")
            && !spec.args.iter().any(|argument| argument == "--all")
            && !spec
                .args
                .iter()
                .any(|argument| is_one_off_filter(&argument.to_string_lossy()))
            && spec
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().contains("dev.sakala.project-id"));
        if capacity_probe {
            self.inner
                .commands
                .lock()
                .expect("command lock")
                .push(spec.clone());
            let stdout = running_projects(
                self.active
                    .lock()
                    .expect("capacity lock")
                    .iter()
                    .map(String::as_str),
            );
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout,
                stderr: String::new(),
            });
        }

        let output = self.inner.run(spec, sink).await?;
        if output.success
            && spec.program == "docker"
            && spec.args.first().is_some_and(|argument| argument == "run")
            && let Some(project) = spec.args.iter().find_map(|argument| {
                argument
                    .to_string_lossy()
                    .strip_prefix("dev.sakala.project-id=")
                    .map(str::to_owned)
            })
        {
            self.active.lock().expect("capacity lock").insert(project);
        }
        Ok(output)
    }
}

struct BuildFailingRunner {
    inner: FakeRunner,
}

#[async_trait]
impl ProcessRunner for BuildFailingRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if spec.args.iter().any(|argument| argument == "buildx") {
            self.inner
                .commands
                .lock()
                .expect("command lock")
                .push(spec.clone());
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated build failure".to_owned(),
            });
        }
        self.inner.run(spec, sink).await
    }
}

struct FailingGitRunner;

struct UnavailableDependencyRunner {
    program: &'static str,
    required_argument: Option<&'static str>,
}

#[async_trait]
impl ProcessRunner for UnavailableDependencyRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let unavailable = spec.program == self.program
            && self
                .required_argument
                .is_none_or(|argument| spec.args.iter().any(|value| value == argument));
        Ok(ProcessOutput {
            success: !unavailable,
            code: (!unavailable).then_some(0).or(Some(127)),
            stdout: if spec.program == "df" {
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 10000000 1000 9999000 1% /\n".to_owned()
            } else {
                String::new()
            },
            stderr: String::new(),
        })
    }
}

#[async_trait]
impl ProcessRunner for FailingGitRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        Ok(ProcessOutput {
            success: spec.program != "git",
            code: (spec.program != "git").then_some(0).or(Some(1)),
            stdout: if spec.program == "df" {
                "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 10000000 1000 9999000 1% /\n".to_owned()
            } else {
                String::new()
            },
            stderr: String::new(),
        })
    }
}

impl FakeRunner {
    fn new(dockerfile: bool) -> Self {
        Self {
            dockerfile,
            host_check_reply: None,
            js_workspace: false,
            commands: Mutex::new(Vec::new()),
            docker_ps_stdout: String::new(),
            workload_lookup_stdout: None,
            df_stdout: "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda1 10000000 1000 9999000 1% /\n".to_owned(),
            build_delay: None,
            inspect_delay: None,
            previous_container_inspection: None,
            previous_containers: HashMap::new(),
            fail_previous_stop: false,
            image_list_stdout: String::new(),
            unlabelled_image_list_stdout: String::new(),
            image_inspect_stdout: String::new(),
            image_users_stdout: String::new(),
            project_containers_stdout: String::new(),
            fail_image_inventory: false,
            fail_image_label: false,
            follow_delay: None,
            follow_lines: Vec::new(),
            live_caddy: AtomicBool::new(true),
            active_builds: AtomicUsize::new(0),
            max_concurrent_builds: AtomicUsize::new(0),
            inspect_states: Mutex::new(VecDeque::new()),
            container_states: HashMap::new(),
            probe_results: Mutex::new(VecDeque::new()),
            app_stdout: vec!["application listening".to_owned()],
            app_stderr: Vec::new(),
            events_stdout: String::new(),
            crash_inspect_stdout: String::new(),
            fail_caddy_validate: false,
            container_env_stdout: "[]\n".to_owned(),
            env_inspect_fails: false,
            validate_delay: None,
            sandbox_plan: r#"{"steps":[]}"#.to_owned(),
            sandbox_stdout: None,
            registered_runtimes: "io.containerd.runc.v2\nrunc\n".to_owned(),
            fail_workload_run: false,
            fail_sandbox_info: false,
            built_dockerfiles: Mutex::new(Vec::new()),
            network_users: Mutex::new(HashMap::new()),
            project_networks_stdout: String::new(),
            container_networks_stdout: String::new(),
            router_networks_stdout: String::new(),
            address_pools_stdout: r#"[{"Base":"172.16.0.0/12","Size":24}]"#.to_owned(),
            network_create_stderr: None,
            release_ps_stdout: String::new(),
            job_ps_stdout: String::new(),
            release_exit_stdout: "0\n".to_owned(),
            release_oom_killed: false,
            release_run_failure: None,
            reuse_image_labels: None,
            store_network: None,
        }
    }

    fn with_store_network(mut self, kind: &str, agent: &str, subnet: &str) -> Self {
        self.store_network = Some(format!("{kind}\t{agent}\t{subnet} \n"));
        self
    }

    fn with_reuse_image_labels(mut self, labels: serde_json::Value) -> Self {
        self.reuse_image_labels = Some(labels.to_string());
        self
    }

    fn with_js_workspace(mut self) -> Self {
        self.js_workspace = true;
        self
    }

    fn with_release_exit(mut self, exit_code: i32, oom_killed: bool) -> Self {
        self.release_exit_stdout = format!("{exit_code}\n");
        self.release_oom_killed = oom_killed;
        self
    }

    fn with_release_ps(mut self, stdout: impl Into<String>) -> Self {
        self.release_ps_stdout = stdout.into();
        self
    }

    fn with_release_run_failure(mut self, code: i32, stderr: &'static str) -> Self {
        self.release_run_failure = Some((code, stderr));
        self
    }

    /// Answers the release container commands, which the generic branches
    /// would otherwise mistake for workload commands. Its log follower is left
    /// to the generic `--follow` branch, so follow lines and delays apply.
    fn release_output(&self, spec: &CommandSpec) -> Option<ProcessOutput> {
        if spec.program != "docker" {
            return None;
        }
        let args = string_arguments(spec);
        let output = |success: bool, code: i32, stdout: &str, stderr: &str| ProcessOutput {
            success,
            code: Some(code),
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        };
        match args.first().map(String::as_str) {
            Some("ps") if args.iter().any(|arg| arg == "label=dev.sakala.role=job") => {
                Some(output(true, 0, &self.job_ps_stdout, ""))
            }
            Some("ps") if args.iter().any(|arg| is_one_off_filter(arg)) => {
                Some(output(true, 0, &self.release_ps_stdout, ""))
            }
            Some("wait") => Some(output(true, 0, &self.release_exit_stdout, "")),
            Some("inspect") if args.iter().any(|arg| arg == "{{.State.OOMKilled}}") => {
                Some(output(
                    true,
                    0,
                    if self.release_oom_killed {
                        "true\n"
                    } else {
                        "false\n"
                    },
                    "",
                ))
            }
            Some("run") if is_release_run(spec) => self
                .release_run_failure
                .map(|(code, stderr)| output(false, code, "", stderr)),
            _ => None,
        }
    }

    fn with_network_users(self, network: &str, users: &str) -> Self {
        self.network_users
            .lock()
            .expect("network lock")
            .insert(network.to_owned(), users.to_owned());
        self
    }

    /// Container states `docker inspect` reports, in order. The last one repeats.
    /// The state `docker inspect` reports for `container` every time.
    fn with_container_state(mut self, container: &str, state: &str) -> Self {
        self.container_states
            .insert(container.to_owned(), state.to_owned());
        self
    }

    fn with_job_ps(mut self, stdout: impl Into<String>) -> Self {
        self.job_ps_stdout = stdout.into();
        self
    }

    fn with_inspect_states(self, states: &[&str]) -> Self {
        *self.inspect_states.lock().expect("state lock") =
            states.iter().map(|state| (*state).to_owned()).collect();
        self
    }

    fn with_host_check_reply(mut self, reply: &str) -> Self {
        self.host_check_reply = Some(reply.to_owned());
        self
    }

    /// Probe results, in order, as exit code and stdout. The last one repeats.
    fn with_probe_results(self, results: &[(i32, &str)]) -> Self {
        *self.probe_results.lock().expect("probe lock") = results
            .iter()
            .map(|(code, stdout)| (*code, (*stdout).to_owned()))
            .collect();
        self
    }

    fn with_app_output(mut self, stdout: &[&str], stderr: &[&str]) -> Self {
        self.app_stdout = stdout.iter().map(|line| (*line).to_owned()).collect();
        self.app_stderr = stderr.iter().map(|line| (*line).to_owned()).collect();
        self
    }

    fn with_events(mut self, stdout: impl Into<String>) -> Self {
        self.events_stdout = stdout.into();
        self
    }

    fn with_crash_inspect(mut self, stdout: impl Into<String>) -> Self {
        self.crash_inspect_stdout = stdout.into();
        self
    }

    fn with_sandbox_plan(mut self, plan: &str) -> Self {
        self.sandbox_plan = plan.to_owned();
        self
    }

    fn with_registered_runtime(mut self, name: &str) -> Self {
        self.registered_runtimes.push_str(name);
        self.registered_runtimes.push('\n');
        self
    }

    fn with_failed_workload_run(mut self) -> Self {
        self.fail_workload_run = true;
        self
    }

    /// `railpack info` exits 1, as it does when no provider recognises the repository.
    fn with_failed_sandbox_info(mut self) -> Self {
        self.fail_sandbox_info = true;
        self
    }

    fn with_sandbox_stdout(mut self, stdout: &str) -> Self {
        self.sandbox_stdout = Some(stdout.to_owned());
        self
    }

    fn with_validate_delay(mut self, delay: Duration) -> Self {
        self.validate_delay = Some(delay);
        self
    }

    fn with_container_env(mut self, stdout: impl Into<String>) -> Self {
        self.container_env_stdout = stdout.into();
        self
    }

    fn with_failed_env_inspect(mut self) -> Self {
        self.env_inspect_fails = true;
        self
    }

    fn with_failed_caddy_validate(mut self) -> Self {
        self.fail_caddy_validate = true;
        self
    }

    fn command_position(&self, matches: impl Fn(&CommandSpec) -> bool) -> Option<usize> {
        self.commands
            .lock()
            .expect("command lock")
            .iter()
            .position(matches)
    }

    fn count_commands(&self, matches: impl Fn(&CommandSpec) -> bool) -> usize {
        self.commands
            .lock()
            .expect("command lock")
            .iter()
            .filter(|command| matches(command))
            .count()
    }

    /// Log followers run as spawned tasks, so a command that started them can
    /// return before they issued `docker logs --follow`: nothing guarantees
    /// the runtime polled them in between. Yields to the runtime until at
    /// least `expected` have, and panics after [`FOLLOWER_START_TIMEOUT`].
    async fn wait_for_followers(&self, expected: usize) {
        let started = tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
            while self.count_commands(is_log_follower) < expected {
                tokio::task::yield_now().await;
            }
        })
        .await;
        assert!(
            started.is_ok(),
            "expected {expected} log followers, {} started",
            self.count_commands(is_log_follower)
        );
    }

    fn with_docker_ps(mut self, stdout: impl Into<String>) -> Self {
        self.docker_ps_stdout = stdout.into();
        self
    }

    fn with_workload_lookup(mut self, stdout: impl Into<String>) -> Self {
        self.workload_lookup_stdout = Some(stdout.into());
        self
    }

    fn with_follow_delay(mut self, delay: Duration) -> Self {
        self.follow_delay = Some(delay);
        self
    }

    fn with_follow_lines(mut self, lines: &[&str]) -> Self {
        self.follow_lines = lines.iter().map(|line| (*line).to_owned()).collect();
        self
    }

    fn with_df(mut self, stdout: impl Into<String>) -> Self {
        self.df_stdout = stdout.into();
        self
    }

    fn with_build_delay(mut self, delay: Duration) -> Self {
        self.build_delay = Some(delay);
        self
    }

    fn with_inspect_delay(mut self, delay: Duration) -> Self {
        self.inspect_delay = Some(delay);
        self
    }

    fn with_previous_container_inspection(mut self, stdout: impl Into<String>) -> Self {
        self.previous_container_inspection = Some(stdout.into());
        self
    }

    /// The project's containers as the cleanup after a cutover lists them:
    /// `(id, running, name)`.
    fn with_previous_containers(mut self, containers: &[(&str, bool, &str)]) -> Self {
        self.docker_ps_stdout = containers
            .iter()
            .map(|(id, _, _)| format!("{id}\n"))
            .collect();
        self.previous_containers = containers
            .iter()
            .map(|(id, running, name)| {
                ((*id).to_owned(), previous_container(*running, name, "", ""))
            })
            .collect();
        self
    }

    fn with_failed_previous_stop(mut self) -> Self {
        self.fail_previous_stop = true;
        self
    }

    /// `images` holds `(id, project, created, size)` and is printed the way
    /// `docker image ls` and `docker image inspect` print it.
    fn with_images(mut self, images: &[(&str, Uuid, &str, u64)]) -> Self {
        self.image_list_stdout = images
            .iter()
            .map(|(id, project, _, _)| {
                json_lines([json!({
                    "id": id,
                    "repository": format!("sakala/project-{project}"),
                    "tag": format!("{id}-tag"),
                })])
            })
            .collect();
        self.image_inspect_stdout = images
            .iter()
            .map(|(id, project, created, size)| {
                json_lines([json!({
                    "id": id,
                    "created": created,
                    "size": size,
                    "config": {"Labels": {
                        "dev.sakala.managed": "true",
                        "dev.sakala.project-id": project.to_string(),
                    }},
                })])
            })
            .collect();
        self
    }

    /// Images without any label, as earlier Agents left Railpack images.
    /// `images` holds `(id, names, created, size)`. Only an unfiltered listing
    /// prints them.
    fn with_unlabelled_images(mut self, images: &[(&str, &[&str], &str, u64)]) -> Self {
        for (id, names, created, size) in images {
            for name in *names {
                let (repository, tag) = name.rsplit_once(':').expect("repository:tag");
                self.unlabelled_image_list_stdout.push_str(&json_lines([
                    json!({"id": id, "repository": repository, "tag": tag}),
                ]));
            }
            self.image_inspect_stdout.push_str(&json_lines([json!({
                "id": id,
                "created": created,
                "size": size,
                "config": {"Cmd": ["sh"]},
            })]));
        }
        self
    }

    /// What `docker container inspect` prints for the host's containers: the
    /// image ID each runs and its project label.
    fn with_image_users(mut self, stdout: impl Into<String>) -> Self {
        self.image_users_stdout = stdout.into();
        self
    }

    fn with_project_containers(mut self, stdout: impl Into<String>) -> Self {
        self.project_containers_stdout = stdout.into();
        self
    }

    fn with_failed_image_inventory(mut self) -> Self {
        self.fail_image_inventory = true;
        self
    }

    fn with_failed_image_label(mut self) -> Self {
        self.fail_image_label = true;
        self
    }

    /// One container of `project` on an image outside the listing, so the
    /// project is not orphaned and keeps the active-and-previous rule.
    fn with_project_container(self, project: Uuid) -> Self {
        self.with_docker_ps("project-container\n")
            .with_image_users(json_lines([image_user("sha256:elsewhere", project)]))
    }
}

#[async_trait]
impl ProcessRunner for FakeRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        self.commands
            .lock()
            .expect("command lock")
            .push(spec.clone());

        let live_caddy_probe = spec.program == "docker"
            && spec
                .args
                .first()
                .is_some_and(|argument| argument == "inspect")
            && spec
                .args
                .iter()
                .any(|argument| argument == "{{.State.Running}}");
        if live_caddy_probe && !self.live_caddy.load(Ordering::SeqCst) {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "Caddy is not running".to_owned(),
            });
        }
        if let Some(output) = self.network_output(spec) {
            return Ok(output);
        }
        if let Some(output) = self.release_output(spec) {
            return Ok(output);
        }
        if spec.program == "docker"
            && spec
                .args
                .iter()
                .any(|argument| argument == PROJECT_CONTAINER_FORMAT)
        {
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout: self.project_containers_stdout.clone(),
                stderr: String::new(),
            });
        }
        if self.fail_image_inventory
            && spec.program == "docker"
            && spec
                .args
                .first()
                .is_some_and(|argument| argument == "image")
            && spec.args.iter().any(|argument| argument == "inspect")
            && !is_image_labels_inspect(spec)
        {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated image inspection failure".to_owned(),
            });
        }
        if is_image_labels_inspect(spec) {
            return Ok(match &self.reuse_image_labels {
                Some(labels) => ProcessOutput {
                    success: true,
                    code: Some(0),
                    stdout: format!("{labels}\n"),
                    stderr: String::new(),
                },
                None => ProcessOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: format!(
                        "Error response from daemon: No such image: {}\n",
                        spec.args.last().expect("image").to_string_lossy()
                    ),
                },
            });
        }
        if self.fail_image_label && is_image_commit(spec) {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "Error response from daemon: simulated commit failure".to_owned(),
            });
        }
        let previous_stop = spec.program == "docker"
            && spec.args.first().is_some_and(|argument| argument == "stop")
            && spec
                .args
                .iter()
                .any(|argument| argument == "previous-container");
        if previous_stop && self.fail_previous_stop {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated previous container stop failure".to_owned(),
            });
        }

        if spec.program == "docker"
            && spec.args.iter().any(|argument| argument == "buildx")
            && let Some(delay) = self.build_delay
        {
            let active = self.active_builds.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_concurrent_builds
                .fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            self.active_builds.fetch_sub(1, Ordering::SeqCst);
        }
        if spec.program == "docker"
            && spec.args.iter().any(|argument| argument == "inspect")
            && let Some(delay) = self.inspect_delay
        {
            tokio::time::sleep(delay).await;
        }
        if spec.program == "docker" && spec.args.iter().any(|argument| argument == "--follow") {
            for line in &self.follow_lines {
                sink.line(ProcessStream::Stdout, line).await?;
            }
            if let Some(delay) = self.follow_delay {
                tokio::time::sleep(delay).await;
            }
        }

        if spec.program == "git" && spec.args.iter().any(|argument| argument == "init") {
            let source = spec.args.last().expect("git init target");
            fs::create_dir_all(source).expect("fake repository should be created");
            if self.dockerfile {
                fs::write(
                    std::path::Path::new(source).join("Dockerfile"),
                    "FROM scratch\nEXPOSE 8080\n",
                )
                .expect("fake Dockerfile should be created");
            }
            fs::write(std::path::Path::new(source).join("package.json"), "{}\n")
                .expect("fake package manifest should be created");
            fs::write(
                std::path::Path::new(source).join("pnpm-lock.yaml"),
                "lockfileVersion: 9\n",
            )
            .expect("fake lockfile should be created");
            fs::write(
                std::path::Path::new(source).join(".env.example"),
                "APP_URL=\n",
            )
            .expect("fake env example should be created");

            // A monorepo, with the ways a root directory can go wrong.
            let source = std::path::Path::new(source);
            let app = source.join("apps/web");
            fs::create_dir_all(&app).expect("fake app directory");
            fs::write(app.join("package.json"), "{}\n").expect("fake app manifest");
            if self.dockerfile {
                fs::write(
                    app.join("Dockerfile"),
                    "# syntax=evil/frontend\nFROM scratch\n# apps-web\nEXPOSE 80/tcp\n",
                )
                .expect("fake app Dockerfile");
            }
            if self.js_workspace {
                fs::write(
                    source.join("package.json"),
                    r#"{"name":"demo","packageManager":"pnpm@10.0.0","devDependencies":{"gatsby":"^5.0.0"}}"#,
                )
                .expect("fake workspace manifest");
                fs::write(
                    source.join("pnpm-workspace.yaml"),
                    "packages:\n  - apps/*\n",
                )
                .expect("fake workspace file");
                fs::write(
                    app.join("package.json"),
                    r#"{"name":"@demo/web","scripts":{"build":"vite build"},"devDependencies":{"astro":"^5.0.0","vite":"^8.0.0"}}"#,
                )
                .expect("fake workspace package");
            }
            fs::write(source.join("a-file"), "not a directory\n").expect("fake file");
            std::os::unix::fs::symlink("/etc", source.join("link-out")).expect("escaping symlink");
            std::os::unix::fs::symlink("apps/web", source.join("link-in")).expect("inner symlink");
            let evil = source.join("apps/evil");
            fs::create_dir_all(&evil).expect("fake evil directory");
            std::os::unix::fs::symlink("/etc/hostname", evil.join("Dockerfile"))
                .expect("escaping Dockerfile");
        }

        if is_buildx_build(spec)
            && let Some(position) = spec.args.iter().position(|argument| argument == "--file")
            && let Ok(content) = fs::read_to_string(&spec.args[position + 1])
        {
            self.built_dockerfiles
                .lock()
                .expect("dockerfile lock")
                .push(content);
        }
        if self.fail_sandbox_info
            && is_sandbox(spec)
            && spec.args.iter().any(|argument| argument == "info")
        {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "Railpack could not determine how to build the app.".to_owned(),
            });
        }
        if is_sandbox(spec) {
            let result = if spec.args.iter().any(|argument| argument == "prepare") {
                self.sandbox_plan.as_str()
            } else {
                r#"{"provider":"node","version":"22"}"#
            };
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout: self
                    .sandbox_stdout
                    .clone()
                    .unwrap_or_else(|| BASE64_STANDARD.encode(result)),
                stderr: String::new(),
            });
        }

        if self.fail_workload_run && is_workload_run(spec) {
            return Ok(ProcessOutput {
                success: false,
                code: Some(125),
                stdout: String::new(),
                stderr: "docker: unknown or invalid runtime name: runsc".to_owned(),
            });
        }
        if is_host_check(spec) {
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout: self.host_check_reply.clone().unwrap_or_default(),
                stderr: String::new(),
            });
        }
        if is_probe(spec) {
            let (code, stdout) = {
                let mut results = self.probe_results.lock().expect("probe lock");
                if results.len() > 1 {
                    results.pop_front().expect("probe result")
                } else {
                    results
                        .front()
                        .cloned()
                        .unwrap_or((OK_PROBE.0, OK_PROBE.1.to_owned()))
                }
            };
            return Ok(ProcessOutput {
                success: code == 0,
                code: Some(code),
                stdout,
                stderr: String::new(),
            });
        }
        if let Some(delay) = self.validate_delay
            && spec.args.iter().any(|argument| argument == "validate")
        {
            tokio::time::sleep(delay).await;
        }
        if self.fail_caddy_validate && spec.args.iter().any(|argument| argument == "validate") {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated invalid Caddyfile".to_owned(),
            });
        }
        if is_app_logs(spec) {
            for line in &self.app_stdout {
                sink.line(ProcessStream::Stdout, line).await?;
            }
            for line in &self.app_stderr {
                sink.line(ProcessStream::Stderr, line).await?;
            }
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout: self.app_stdout.join("\n"),
                stderr: self.app_stderr.join("\n"),
            });
        }

        let reads_container_env = spec
            .args
            .iter()
            .any(|argument| argument.to_string_lossy().contains(".Config.Env"));
        if reads_container_env && self.env_inspect_fails {
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "simulated inspect failure".to_owned(),
            });
        }

        let scripted_state;
        let stdout = if spec.program == "docker"
            && spec.args.first().is_some_and(|arg| arg == "info")
            && spec
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().contains(".Runtimes"))
        {
            self.registered_runtimes.as_str()
        } else if spec.program == "docker" && spec.args.first().is_some_and(|arg| arg == "ps") {
            if spec
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().contains("dev.sakala.command-id"))
            {
                self.workload_lookup_stdout
                    .as_deref()
                    .unwrap_or(&self.docker_ps_stdout)
            } else {
                self.docker_ps_stdout.as_str()
            }
        } else if live_caddy_probe {
            "true\n"
        } else if spec.program == "docker"
            && spec.args.iter().any(|argument| {
                argument
                    .to_string_lossy()
                    .starts_with("{\"running\":{{json .State.Running}},\"name\":")
            })
        {
            spec.args
                .last()
                .and_then(|id| self.previous_containers.get(id.to_string_lossy().as_ref()))
                .or(self.previous_container_inspection.as_ref())
                .map_or(DEFAULT_PREVIOUS_CONTAINER, String::as_str)
        } else if spec.program == "docker"
            && spec
                .args
                .first()
                .is_some_and(|argument| argument == "image")
            && spec.args.iter().any(|argument| argument == "inspect")
        {
            &self.image_inspect_stdout
        } else if spec.program == "docker"
            && spec.args.iter().any(|argument| {
                argument
                    .to_string_lossy()
                    .starts_with("{\"image\":{{json .Image}}")
            })
        {
            &self.image_users_stdout
        } else if spec.program == "docker" && spec.args.iter().any(|argument| argument == "inspect")
        {
            if reads_container_env {
                &self.container_env_stdout
            } else if spec
                .args
                .iter()
                .any(|argument| argument.to_string_lossy().contains(".Id}}"))
            {
                &self.crash_inspect_stdout
            } else if let Some(state) = spec.args.last().and_then(|container| {
                self.container_states
                    .get(container.to_string_lossy().as_ref())
            }) {
                state
            } else {
                let mut states = self.inspect_states.lock().expect("state lock");
                scripted_state = if states.len() > 1 {
                    states.pop_front().expect("scripted state")
                } else {
                    states
                        .front()
                        .cloned()
                        .unwrap_or_else(|| RUNNING_STATE.to_owned())
                };
                &scripted_state
            }
        } else if spec.program == "docker" && spec.args.first().is_some_and(|arg| arg == "events") {
            &self.events_stdout
        } else if spec.program == "docker"
            && spec
                .args
                .first()
                .is_some_and(|argument| argument == "image")
            && spec.args.iter().any(|argument| argument == "ls")
        {
            if spec.args.iter().any(|argument| argument == "--filter") {
                &self.image_list_stdout
            } else {
                scripted_state = format!(
                    "{}{}",
                    self.image_list_stdout, self.unlabelled_image_list_stdout
                );
                &scripted_state
            }
        } else if spec.program == "docker" && spec.args.iter().any(|argument| argument == "logs") {
            "application listening\n"
        } else if spec.program == "df" {
            &self.df_stdout
        } else {
            ""
        };
        for line in stdout.lines() {
            sink.line(ProcessStream::Stdout, line).await?;
        }

        Ok(ProcessOutput {
            success: true,
            code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }
}

impl FakeRunner {
    /// Answers the project network commands, which the generic branches would
    /// otherwise mistake for container commands.
    fn network_output(&self, spec: &CommandSpec) -> Option<ProcessOutput> {
        if spec.program != "docker" {
            return None;
        }
        let args = string_arguments(spec);
        let ok = |stdout: &str| ProcessOutput {
            success: true,
            code: Some(0),
            stdout: stdout.to_owned(),
            stderr: String::new(),
        };
        if args.first().is_some_and(|arg| arg == "ps")
            && let Some(network) = args.iter().find_map(|arg| arg.strip_prefix("network="))
        {
            let users = self.network_users.lock().expect("network lock");
            return Some(ok(users.get(network).map_or("", String::as_str)));
        }
        if args.first().is_some_and(|arg| arg == "ps")
            && args.iter().any(|arg| arg.contains("{{json .Networks}}"))
        {
            return Some(ok(&self.container_networks_stdout));
        }
        if args
            .iter()
            .any(|arg| arg.contains(".NetworkSettings.Networks"))
        {
            return Some(ok(&self.router_networks_stdout));
        }
        if args.iter().any(|arg| arg.contains(".DefaultAddressPools")) {
            return Some(ok(&self.address_pools_stdout));
        }
        if args.first().is_some_and(|arg| arg == "network")
            && args.get(1).is_some_and(|arg| arg == "inspect")
            && args
                .last()
                .is_some_and(|name| name.starts_with("sakala-valkey-"))
        {
            return Some(match &self.store_network {
                Some(stdout) => ok(stdout),
                None => ProcessOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: format!(
                        "Error response from daemon: network {} not found",
                        args.last().expect("name")
                    ),
                },
            });
        }
        if args.first().is_some_and(|arg| arg == "network") {
            match args.get(1).map(String::as_str) {
                Some("create") => {
                    if let Some(stderr) = &self.network_create_stderr {
                        return Some(ProcessOutput {
                            success: false,
                            code: Some(1),
                            stdout: String::new(),
                            stderr: stderr.clone(),
                        });
                    }
                }
                Some("ls")
                    if args
                        .iter()
                        .any(|arg| arg == "label=dev.sakala.network-kind=project") =>
                {
                    return Some(ok(&self.project_networks_stdout));
                }
                _ => {}
            }
            return Some(ok(""));
        }
        None
    }
}

#[derive(Default)]
struct RecordingReporter {
    events: Mutex<Vec<DeploymentEvent>>,
    logs: Mutex<Vec<DeploymentLog>>,
    committed_output: Mutex<Option<CommandOutput>>,
}

#[derive(Default)]
struct RecordingReporterFactory {
    created: AtomicUsize,
    reporters: Mutex<Vec<(Uuid, LogBounds, Arc<RecordingReporter>)>>,
    redactors: Mutex<Vec<ValueRedactor>>,
}

impl RuntimeReporterFactory for RecordingReporterFactory {
    fn reporter(
        &self,
        command_id: Uuid,
        log_bounds: LogBounds,
        redactor: ValueRedactor,
    ) -> Arc<dyn RuntimeReporter> {
        self.redactors.lock().expect("factory lock").push(redactor);
        self.created.fetch_add(1, Ordering::SeqCst);
        let reporter = Arc::new(RecordingReporter::default());
        self.reporters.lock().expect("factory lock").push((
            command_id,
            log_bounds,
            Arc::clone(&reporter),
        ));
        reporter
    }
}

#[async_trait]
impl RuntimeReporter for RecordingReporter {
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        self.events.lock().expect("event lock").push(event);
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        self.logs.lock().expect("log lock").push(log);
        Ok(())
    }

    fn mark_deployment_committed(&self, output: CommandOutput) {
        *self.committed_output.lock().expect("commit lock") = Some(output);
    }

    fn deployment_committed(&self) -> bool {
        self.committed_output.lock().expect("commit lock").is_some()
    }

    fn committed_output(&self) -> Option<CommandOutput> {
        self.committed_output.lock().expect("commit lock").clone()
    }
}

struct RejectingLogReporter;

#[async_trait]
impl RuntimeReporter for RejectingLogReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Err(RuntimeExecutionError::reporting(
            "log delivery stopped: control-plane rejected report with HTTP 422",
        ))
    }

    async fn flush(&self) -> Result<(), RuntimeExecutionError> {
        Err(RuntimeExecutionError::reporting(
            "log delivery stopped: control-plane rejected report with HTTP 422",
        ))
    }
}

#[derive(Default)]
struct FailingReadyReporter {
    logs: Mutex<Vec<DeploymentLog>>,
}

struct CutoverCancellingReporter {
    cancellation: CancellationToken,
}

#[async_trait]
impl RuntimeReporter for CutoverCancellingReporter {
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        if event.event_type == "deployment.runtime.ready" {
            self.cancellation.cancel();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }
}

#[async_trait]
impl RuntimeReporter for FailingReadyReporter {
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        if event.event_type == "deployment.runtime.ready" {
            return Err(RuntimeExecutionError::reporting("ready event rejected"));
        }
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        self.logs.lock().expect("log lock").push(log);
        Ok(())
    }
}

// --- Replicas -------------------------------------------------------------

const BASE_NAME: &str = "sakala-app-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993";

fn deploy_with_replicas(replicas: serde_json::Value) -> AgentCommand {
    let mut command = deploy_command("auto");
    command.payload["replicas"] = replicas;
    command
}

fn workload_runs(runner: &FakeRunner) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| is_workload_run(command))
        .map(string_arguments)
        .collect()
}

fn run_name(args: &[String]) -> String {
    let position = args.iter().position(|arg| arg == "--name").expect("--name");
    args[position + 1].clone()
}

fn replica_names(count: u32) -> Vec<String> {
    (0..count)
        .map(|index| format!("{BASE_NAME}-r{index}"))
        .collect()
}

/// A workload lookup row of one replica, with its name and replica labels.
fn replica_row(index: u32, count: u32, status: &str) -> String {
    json_lines([extend(
        route_lookup_row(&format!("replica{index}"), status),
        json!({
            "command_id": "b3c8cb55-3bc8-4725-a004-e69d9917d40b",
            "names": format!("{BASE_NAME}-r{index}"),
            "replica": index.to_string(),
            "replicas": count.to_string(),
        }),
    )])
}

fn replica_rows(count: u32, status: &str) -> String {
    (0..count)
        .map(|index| replica_row(index, count, status))
        .collect()
}

/// The lines every serving route carries: the client address the router
/// resolved, as the only forwarded address, and host-only upstream cookies.
const ROUTE_HEADERS: &str = "\t\theader_up X-Forwarded-For {client_ip}\n\t\theader_up X-Real-IP {client_ip}\n\t\theader_down Set-Cookie \"(?i);\\s*domain\\s*=[^;]*\" \"\"\n\t\theader_down -Sakala-Sleeping\n";
/// What every serving route answers its own errors with, kept out of search engines.
const ROUTER_ERRORS: &str = "\thandle_errors {\n\t\theader X-Robots-Tag noindex\n\t}\n";

fn balanced_route(upstreams: &[String]) -> String {
    let upstreams = upstreams
        .iter()
        .map(|name| format!(" {name}:3000"))
        .collect::<String>();
    format!(
        "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy{upstreams} {{\n\t\tlb_policy least_conn\n\t\tlb_try_duration 5s\n\t\tlb_try_interval 250ms\n\t\tfail_duration 10s\n{ROUTE_HEADERS}\t}}\n{ROUTER_ERRORS}}}\n"
    )
}

fn commands_starting_with(runner: &FakeRunner, verb: &str) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| command.program == "docker")
        .map(string_arguments)
        .filter(|args| args.first().is_some_and(|arg| arg == verb))
        .collect()
}

#[tokio::test]
async fn three_replicas_start_labelled_containers_behind_one_balanced_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    dispatch(
        executor,
        &deploy_with_replicas(json!(3)),
        Arc::clone(&reporter),
    )
    .await
    .expect("three replicas should deploy");
    runner.wait_for_followers(3).await;

    let runs = workload_runs(&runner);
    assert_eq!(
        runs.iter().map(|args| run_name(args)).collect::<Vec<_>>(),
        replica_names(3)
    );
    for (index, args) in runs.iter().enumerate() {
        assert!(
            args.contains(&format!("dev.sakala.replica={index}")),
            "{args:?}"
        );
        assert!(
            args.contains(&"dev.sakala.replicas=3".to_owned()),
            "{args:?}"
        );
        assert!(args.contains(&"dev.sakala.domain=portfolio.run.sakala.localhost".to_owned()));
    }
    // Each replica answered before the route moved to the set.
    let probes = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| is_probe(command))
        .map(|command| http_request_target(command).1)
        .collect::<Vec<_>>();
    for name in replica_names(3) {
        assert!(probes.contains(&format!("{name}:3000")), "{probes:?}");
    }
    assert_eq!(
        fs::read_to_string(route_file(&config)).expect("route"),
        balanced_route(&replica_names(3))
    );
    let events = reporter.events.lock().expect("event lock");
    let ready = events
        .iter()
        .find(|event| event.event_type == "deployment.runtime.ready")
        .expect("ready event");
    assert_eq!(ready.metadata["replicas"], 3);
    assert_eq!(ready.metadata["containers"], json!(replica_names(3)));
    // One log follower per replica, all under the deployment command.
    assert_eq!(runner.count_commands(is_log_follower), 3);
}

#[tokio::test]
async fn one_replica_keeps_the_container_name_of_earlier_agents() {
    for replicas in [None, Some(json!(1))] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let config = runtime_config(&temp);
        let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());
        let command = match &replicas {
            Some(value) => deploy_with_replicas(value.clone()),
            None => deploy_command("auto"),
        };

        dispatch(executor, &command, Arc::new(RecordingReporter::default()))
            .await
            .expect("one replica should deploy");

        let runs = workload_runs(&runner);
        assert_eq!(runs.len(), 1, "{replicas:?}");
        assert_eq!(run_name(&runs[0]), BASE_NAME);
        assert!(runs[0].contains(&"dev.sakala.replica=0".to_owned()));
        assert!(runs[0].contains(&"dev.sakala.replicas=1".to_owned()));
        assert_eq!(
            fs::read_to_string(route_file(&config)).expect("route"),
            format!(
                "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy {BASE_NAME}:3000 {{\n{ROUTE_HEADERS}\t}}\n{ROUTER_ERRORS}}}\n"
            )
        );
    }
}

#[tokio::test]
async fn an_unreadable_replica_count_still_deploys_one_replica() {
    for replicas in [json!("3"), json!(0), json!(-1), json!(2.5), json!(null)] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

        dispatch(
            executor,
            &deploy_with_replicas(replicas.clone()),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .unwrap_or_else(|error| panic!("{replicas} must not refuse the deployment: {error}"));

        let runs = workload_runs(&runner);
        assert_eq!(runs.len(), 1, "{replicas}");
        assert_eq!(run_name(&runs[0]), BASE_NAME, "{replicas}");
    }
}

#[tokio::test]
async fn more_replicas_than_the_node_allows_fail_before_anything_runs() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let mut config = runtime_config(&temp);
    config.max_replicas_per_project = 4;
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_replicas(json!(5)),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("five replicas exceed the node maximum");

    assert_eq!(error.code(), "runtime_replicas_exceeded");
    assert_eq!(
        error.to_string(),
        "the deployment asks for 5 replicas, but this node runs at most 4 replicas per project"
    );
    assert!(workload_runs(&runner).is_empty());
    assert_eq!(runner.count_commands(|command| command.program == "git"), 0);
}

#[tokio::test]
async fn capacity_counts_every_new_replica_but_not_the_ones_they_replace() {
    const OTHER: &str = "11111111-1111-4111-8111-111111111111";
    // Two containers of another project and three of this one are running.
    let listing = running_projects([OTHER, OTHER, PROJECT, PROJECT, PROJECT]);
    for (replicas, maximum, admitted) in [(3, 4, false), (2, 4, true), (3, 5, true)] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true).with_docker_ps(listing.clone()));
        let mut config = runtime_config(&temp);
        config.max_active_containers = maximum;
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

        let result = dispatch(
            executor,
            &deploy_with_replicas(json!(replicas)),
            Arc::new(RecordingReporter::default()),
        )
        .await;

        match (admitted, result) {
            (true, Ok(_)) => assert_eq!(workload_runs(&runner).len(), replicas as usize),
            (false, Err(error)) => {
                assert_eq!(error.code(), "runtime_capacity_exceeded");
                assert!(error.to_string().contains("needs 3"), "{error}");
                assert!(workload_runs(&runner).is_empty());
            }
            (admitted, result) => panic!(
                "{replicas} replicas with maximum {maximum}: expected admitted={admitted}, got {result:?}"
            ),
        }
    }
}

#[tokio::test]
async fn one_replica_failing_readiness_fails_the_deploy_and_keeps_the_old_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    // The first replica answers; the second never does.
    let runner = Arc::new(FakeRunner::new(true).with_probe_results(&[OK_PROBE, REFUSED_PROBE]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let previous = format!(
        "# Managed by sakala-agent for project {PROJECT} deployment 11111111-1111-4111-8111-111111111111.\nportfolio.run.sakala.localhost:80 {{\n\treverse_proxy previous:3000\n}}\n"
    );
    let route = write_route(&config, PROJECT, &previous);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(
        executor,
        &{
            let mut command = deploy_with_start_timeout(1);
            command.payload["replicas"] = json!(3);
            command
        },
        Arc::clone(&reporter),
    )
    .await
    .expect_err("a replica that never answers fails the deployment");

    assert_eq!(error.code(), "runtime_app_not_listening", "{error}");
    assert_eq!(fs::read_to_string(&route).expect("route"), previous);
    // Every new replica and the image go, in one removal.
    let removals = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| is_candidate_removal(command))
        .map(string_arguments)
        .collect::<Vec<_>>();
    assert_eq!(removals.len(), 1, "{removals:?}");
    for name in replica_names(3) {
        assert!(removals[0].contains(&name), "{name} in {removals:?}");
    }
    // The output shown is the failing replica's.
    let logs = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| is_app_logs(command))
        .map(string_arguments)
        .collect::<Vec<_>>();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(logs[0].last(), Some(&replica_names(3)[1]));
    // The old deployment was never touched.
    assert!(commands_starting_with(&runner, "stop").is_empty());
}

#[tokio::test]
async fn redeploying_three_replicas_as_two_leaves_exactly_the_two_new_ones() {
    let temp = TempDir::new().expect("temp directory should be available");
    let old = "sakala-app-ff66ed4a-99999999-9999-4999-8999-999999999999";
    let new = replica_names(2);
    let runner = Arc::new(FakeRunner::new(true).with_previous_containers(&[
        ("old0", true, &format!("{old}-r0")),
        ("old1", true, &format!("{old}-r1")),
        ("old2", false, &format!("{old}-r2")),
        ("new0", true, &new[0]),
        ("new1", true, &new[1]),
    ]));
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    dispatch(
        executor,
        &deploy_with_replicas(json!(2)),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("two replicas should replace three");

    assert_eq!(
        fs::read_to_string(route_file(&config)).expect("route"),
        balanced_route(&new)
    );
    assert_eq!(
        commands_starting_with(&runner, "stop"),
        [["stop", "--time", "10", "old0", "old1"]],
        "only the running old replicas stop, in one call"
    );
    let removed = commands_starting_with(&runner, "rm")
        .into_iter()
        .map(|args| args.last().cloned().expect("container"))
        .collect::<Vec<_>>();
    assert_eq!(removed, ["old0", "old1", "old2"]);
}

#[tokio::test]
async fn sleep_stops_every_replica_and_puts_up_the_sleeping_page() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(replica_rows(3, "Up 1 minute")));
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &balanced_route(&replica_names(3)));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep should succeed");

    assert_eq!(output.result["status"], "sleeping");
    // One call, so the replicas share one grace period.
    assert_eq!(
        stops_of(&runner),
        [["stop", "--time", "10", "replica0", "replica1", "replica2"]]
    );
    assert!(
        commands_starting_with(&runner, "rm").is_empty(),
        "containers stay"
    );
    let content = fs::read_to_string(&route).expect("sleeping route");
    assert!(content.contains("(sleeping)"), "{content}");
    assert!(!content.contains("reverse_proxy"), "{content}");
}

#[tokio::test]
async fn wake_starts_every_replica_and_restores_the_balanced_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_workload_lookup(replica_rows(3, "Exited (0) 1 minute ago")),
    );
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake should restore every replica");

    assert_eq!(output.result["status"], "ready");
    assert_eq!(
        commands_starting_with(&runner, "start")
            .into_iter()
            .map(|args| args.last().cloned().expect("container"))
            .collect::<Vec<_>>(),
        ["replica0", "replica1", "replica2"]
    );
    assert_eq!(
        fs::read_to_string(&route).expect("route"),
        balanced_route(&replica_names(3))
    );
}

#[tokio::test]
async fn a_wake_needs_room_for_every_replica() {
    const OTHER: &str = "11111111-1111-4111-8111-111111111111";
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(replica_rows(3, "Exited (0) 1 minute ago"))
            .with_docker_ps(running_projects([OTHER, OTHER])),
    );
    let mut config = runtime_config(&temp);
    config.max_active_containers = 4;
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("two running and three more exceed four");

    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
    assert!(commands_starting_with(&runner, "start").is_empty());
}

#[tokio::test]
async fn a_wake_where_no_replica_becomes_ready_stops_them_all_again() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(replica_rows(3, "Exited (0) 1 minute ago"))
            .with_inspect_states(&[CRASHING_STATE]),
    );
    let config = runtime_config(&temp);
    let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
    let route = write_route(&config, PROJECT, &sleeping);
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("no replica comes up");

    assert_eq!(error.code(), "runtime_app_crashed", "{error}");
    assert_eq!(fs::read_to_string(&route).expect("route"), sleeping);
    assert_eq!(
        stops_of(&runner),
        [["stop", "--time", "10", "replica0", "replica1", "replica2"]]
    );
}

#[tokio::test]
async fn a_wake_is_served_once_one_replica_answers() {
    let temp = TempDir::new().expect("temp directory should be available");
    // One replica is still crashing; the others answer.
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(replica_rows(3, "Exited (0) 1 minute ago"))
            .with_inspect_states(&[CRASHING_STATE, RUNNING_STATE]),
    );
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("one ready replica is enough to serve");

    assert_eq!(
        fs::read_to_string(&route).expect("route"),
        balanced_route(&replica_names(3)),
        "the route lists every replica; the router skips the one that is not up"
    );
    assert!(stops_of(&runner).is_empty());
}

#[tokio::test]
async fn stop_removes_every_replica_and_the_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(replica_rows(3, "Up 1 minute")));
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &balanced_route(&replica_names(3)));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let output = RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop should succeed");

    assert_eq!(output.result["status"], "stopped");
    assert_eq!(
        stops_of(&runner),
        [["stop", "--time", "10", "replica0", "replica1", "replica2"]]
    );
    assert_eq!(
        commands_starting_with(&runner, "rm")
            .into_iter()
            .map(|args| args.last().cloned().expect("container"))
            .collect::<Vec<_>>(),
        ["replica0", "replica1", "replica2"]
    );
    assert!(!route.exists());
}

#[tokio::test]
async fn health_check_reports_every_replica_and_is_ready_while_one_is() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut rows = replica_row(0, 2, "Up 1 minute");
    rows.push_str(&replica_row(1, 2, "Exited (137) 5 seconds ago"));
    let runner = Arc::new(FakeRunner::new(true).with_workload_lookup(rows));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let output = RuntimeExecutor::health_check(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("health check should report");

    assert_eq!(output.result["ready"], true);
    assert_eq!(output.result["container_id"], "replica0");
    assert_eq!(output.result["desired_replicas"], 2);
    assert_eq!(output.result["ready_replicas"], 1);
    let replicas = output.result["replicas"].as_array().expect("replicas");
    assert_eq!(replicas[1]["ready"], false);
    assert_eq!(replicas[1]["error_code"], "runtime_workload_not_running");
}

#[tokio::test]
async fn a_deployment_is_crashed_only_when_every_replica_is() {
    let temp = TempDir::new().expect("temp directory should be available");
    let rows = format!(
        "{}{}{}",
        listed_in("rep0aaaa", "Up 2 seconds", CRASHED_DEPLOYMENT, 3),
        listed_in("rep1aaaa", "Up 3 seconds", CRASHED_DEPLOYMENT, 3),
        listed_in("rep2aaaa", "Up 9 minutes", CRASHED_DEPLOYMENT, 3),
    );
    let partly = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(rows)
            .with_crash_inspect(format!(
                "{}{}{}",
                crash_state("rep0aaaa", "running", 4, 0, false, 2),
                crash_state("rep1aaaa", "running", 5, 0, false, 3),
                crash_state("rep2aaaa", "running", 0, 0, false, 540),
            )),
    );
    assert!(
        crashes_reported(partly, &temp).await.is_empty(),
        "one replica serves, so the deployment is not crashed"
    );

    let rows = format!(
        "{}{}",
        listed_in(
            "rep0aaaa",
            "Restarting (1) 1 second ago",
            CRASHED_DEPLOYMENT,
            2
        ),
        listed_in("rep1aaaa", "Up 2 seconds", CRASHED_DEPLOYMENT, 2),
    );
    let wholly = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(rows)
            .with_crash_inspect(format!(
                "{}{}",
                crash_state("rep0aaaa", "restarting", 6, 1, false, 30),
                crash_state("rep1aaaa", "running", 4, 0, false, 2),
            ))
            .with_events(json_lines([exit_event("rep1aaaaaaaaaaaa", "die", "1")])),
    );
    let crashed = crashes_reported(wholly, &temp).await;
    assert_eq!(crashed.len(), 1, "one entry per deployment: {crashed:?}");
    assert_eq!(crashed[0].deployment_id.to_string(), CRASHED_DEPLOYMENT);
}

#[tokio::test]
async fn health_snapshot_carries_the_replica_count_of_each_deployment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut rows = format!(
        "{}{}",
        listed_in("rep0aaaa", "Up 2 minutes", CRASHED_DEPLOYMENT, 3),
        listed("legacy12", "Up 2 minutes"),
    );
    // A container of an older Agent has no replica labels at all.
    rows.push_str(&json_lines([identity_row(
        "older123",
        "Up 1 minute",
        CRASHED_PROJECT,
        "00000000-0000-4000-8000-000000000009",
    )]));
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(rows));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let snapshots = RuntimeExecutor::health_snapshot(&executor)
        .await
        .expect("snapshot");

    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.desired_replicas.get())
            .collect::<Vec<_>>(),
        [3, 1, 1]
    );
}

#[tokio::test]
async fn traffic_lists_a_deployment_once_whatever_its_replica_count() {
    let temp = TempDir::new().expect("temp directory should be available");
    let rows = json_lines(["r0", "r1"].map(|id| {
        extend(
            identity_row(id, "Up 3 minutes", PROJECT, DEPLOYMENT),
            json!({"domain": "portfolio.run.sakala.localhost"}),
        )
    }));
    let runner = Arc::new(CounterRunner::new(
        FakeRunner::new(true).with_docker_ps(rows),
        Some(
            "caddy_http_requests_total{handler=\"subroute\",host=\"portfolio.run.sakala.localhost\",server=\"srv0\"} 3\n",
        ),
    ));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);

    let traffic = RuntimeExecutor::workload_traffic(&executor)
        .await
        .expect("counters are readable");

    assert_eq!(traffic.len(), 1, "{traffic:?}");
    assert_eq!(traffic[0].deployment_id.to_string(), DEPLOYMENT);
}

const RESTORE_PROJECT: &str = "ff66ed4a-6303-4be6-8ef4-63c28b112680";
const RESTORE_DEPLOYMENT: &str = "4f1f21ef-730d-42d5-a46d-d965353cb993";

/// A node with one deployment of three replicas, where `docker start` and
/// `docker stop` change what later listings show.
struct ReplicaRestoreRunner {
    commands: Mutex<Vec<CommandSpec>>,
    /// Status per replica index.
    statuses: Mutex<Vec<String>>,
    /// Running containers of other projects, for the capacity probe.
    other_running: usize,
    /// When set, `docker stop` reports that it started and then waits to be released.
    stop_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

impl ReplicaRestoreRunner {
    fn new(statuses: [&str; 3]) -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            statuses: Mutex::new(statuses.iter().map(|status| (*status).to_owned()).collect()),
            other_running: 0,
            stop_gate: None,
        }
    }

    fn container_id(index: usize) -> String {
        format!("replica{index}")
    }

    fn started(&self) -> Vec<String> {
        self.commands
            .lock()
            .expect("command lock")
            .iter()
            .filter(|command| {
                command.program == "docker"
                    && command.args.first().is_some_and(|arg| arg == "start")
            })
            .map(|command| command.args[1].to_string_lossy().into_owned())
            .collect()
    }

    fn status(&self, index: usize) -> String {
        self.statuses.lock().expect("status lock")[index].clone()
    }
}

#[async_trait]
impl ProcessRunner for ReplicaRestoreRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        self.commands
            .lock()
            .expect("command lock")
            .push(spec.clone());
        let args = spec
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let success = |stdout: String| {
            Ok(ProcessOutput {
                success: true,
                code: Some(0),
                stdout,
                stderr: String::new(),
            })
        };
        if spec.program != "docker" {
            return success(String::new());
        }
        let statuses = self.statuses.lock().expect("status lock").clone();
        match args.first().map(String::as_str) {
            // No release or job container runs during a restore.
            Some("ps") if args.iter().any(|arg| is_one_off_filter(arg)) => success(String::new()),
            Some("ps")
                if args
                    .iter()
                    .any(|arg| arg.starts_with("label=dev.sakala.project-id=")) =>
            {
                // The workload lookup of one deployment.
                success(
                    statuses
                        .iter()
                        .enumerate()
                        .map(|(index, status)| {
                            extend(
                                route_lookup_row(&Self::container_id(index), status),
                                json!({
                                    "names": format!(
                                        "sakala-app-ff66ed4a-{RESTORE_DEPLOYMENT}-r{index}"
                                    ),
                                    "replica": index.to_string(),
                                    "replicas": "3",
                                }),
                            )
                            .to_string()
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
            Some("ps") if args.iter().any(|arg| arg == "--all") => success(
                // The node-wide replica listing.
                statuses
                    .iter()
                    .enumerate()
                    .map(|(index, status)| {
                        extend(
                            identity_row(
                                &Self::container_id(index),
                                status,
                                RESTORE_PROJECT,
                                RESTORE_DEPLOYMENT,
                            ),
                            json!({"replica": index.to_string(), "replicas": "3"}),
                        )
                        .to_string()
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Some("ps") => {
                // The capacity probe: project IDs of running containers.
                let mut projects = statuses
                    .iter()
                    .filter(|status| status.starts_with("Up"))
                    .map(|_| RESTORE_PROJECT)
                    .collect::<Vec<_>>();
                projects.extend(
                    (0..self.other_running).map(|_| "0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d001"),
                );
                success(running_projects(projects))
            }
            Some("start") => {
                let index = (0..3)
                    .find(|index| args[1] == Self::container_id(*index))
                    .expect("known container");
                self.statuses.lock().expect("status lock")[index] =
                    "Up Less than a second".to_owned();
                success(args[1].clone())
            }
            Some("stop") => {
                if let Some((entered, release)) = &self.stop_gate {
                    entered.notify_one();
                    release.notified().await;
                }
                let mut statuses = self.statuses.lock().expect("status lock");
                for (index, status) in statuses.iter_mut().enumerate() {
                    if args.contains(&Self::container_id(index)) {
                        *status = "Exited (0) Less than a second ago".to_owned();
                    }
                }
                success(String::new())
            }
            _ => success(String::new()),
        }
    }
}

fn replica_restore_executor(
    temp: &TempDir,
    runner: Arc<ReplicaRestoreRunner>,
    max_active_containers: u32,
) -> DockerRuntimeExecutor {
    DockerRuntimeExecutor::with_runner(
        DockerRuntimeConfig {
            max_active_containers,
            ..runtime_config(temp)
        },
        runner,
    )
}

#[tokio::test]
async fn replica_restore_starts_the_stopped_replica_of_a_serving_deployment_once() {
    let temp = TempDir::new().expect("temp directory");
    let runner = Arc::new(ReplicaRestoreRunner::new([
        "Up 5 minutes",
        "Exited (137) 3 seconds ago",
        "Up 5 minutes",
    ]));
    let executor = replica_restore_executor(&temp, Arc::clone(&runner), 20);

    let first = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((first.restored, first.failed), (1, 0));
    assert_eq!(runner.started(), ["replica1"]);
    assert!(runner.status(1).starts_with("Up"));

    let second = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((second.restored, second.failed), (0, 0));
    assert_eq!(runner.started(), ["replica1"], "nothing left to restore");
    // The route is not rewritten: it already lists every replica.
    assert!(
        !temp
            .path()
            .join("sites")
            .join(format!("{RESTORE_PROJECT}.Caddyfile"))
            .exists()
    );
}

#[tokio::test]
async fn replica_restore_keeps_to_the_node_capacity() {
    let temp = TempDir::new().expect("temp directory");
    let mut runner =
        ReplicaRestoreRunner::new(["Up 5 minutes", "Exited (137) 3 seconds ago", "Up 5 minutes"]);
    // Another project took the slot the stopped replica freed.
    runner.other_running = 2;
    let runner = Arc::new(runner);
    let executor = replica_restore_executor(&temp, Arc::clone(&runner), 4);

    let outcome = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((outcome.restored, outcome.failed), (0, 1));
    assert!(runner.started().is_empty());
    assert!(runner.status(1).starts_with("Exited"));

    // The next attempt waits out its backoff instead of retrying every pass.
    let again = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((again.restored, again.failed), (0, 0));
}

#[tokio::test]
async fn replica_restore_never_wakes_a_sleeping_project() {
    let temp = TempDir::new().expect("temp directory");
    let runner = Arc::new(ReplicaRestoreRunner::new([
        "Exited (0) 1 hour ago",
        "Exited (137) 1 hour ago",
        "Exited (0) 1 hour ago",
    ]));
    let executor = replica_restore_executor(&temp, Arc::clone(&runner), 20);

    let outcome = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((outcome.restored, outcome.failed), (0, 0));
    assert!(runner.started().is_empty());
}

#[tokio::test]
async fn replica_restore_gives_way_to_a_command_of_the_same_project() {
    let temp = TempDir::new().expect("temp directory");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut runner =
        ReplicaRestoreRunner::new(["Up 5 minutes", "Exited (137) 3 seconds ago", "Up 5 minutes"]);
    runner.stop_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
    let runner = Arc::new(runner);
    let executor = Arc::new(replica_restore_executor(&temp, Arc::clone(&runner), 20));

    // A sleep is halfway: it has listed the replicas and is stopping them.
    let sleep = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            executor
                .sleep_project(
                    WorkloadLifecycleRequest {
                        custom_domains: Default::default(),
                        search_hidden: None,
                        command_id: Uuid::new_v4(),
                        project_id: Uuid::parse_str(RESTORE_PROJECT).expect("project UUID"),
                        deployment_id: Uuid::parse_str(RESTORE_DEPLOYMENT)
                            .expect("deployment UUID"),
                        remove_images: false,
                        sleeping_page: SleepingPage::Waking,
                        cancellation: CancellationToken::new(),
                    },
                    Arc::new(RecordingReporter::default()),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("sleep reaches docker stop");

    let during = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((during.restored, during.failed), (0, 0));
    assert!(runner.started().is_empty(), "the sleep owns the project");

    release.notify_one();
    let slept = sleep.await.expect("sleep task").expect("sleep");
    assert_eq!(slept.result["status"], "sleeping");

    // Asleep now: every replica stopped, so there is nothing to restore.
    let after = executor.restore_replicas().await.expect("restore pass");
    assert_eq!((after.restored, after.failed), (0, 0));
    assert!(runner.started().is_empty());
}

// Release command: one container from the new image, before any replica.

const RELEASE_CONTAINER: &str = "sakala-release-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993";

fn deploy_with_release(command: &str) -> AgentCommand {
    let mut deploy = deploy_command("auto");
    deploy.payload["release_command"] = json!(command);
    deploy
}

fn event_position(reporter: &RecordingReporter, event_type: &str) -> Option<usize> {
    reporter
        .events
        .lock()
        .expect("event lock")
        .iter()
        .position(|event| event.event_type == event_type)
}

fn is_release_wait(spec: &CommandSpec) -> bool {
    spec.program == "docker" && string_arguments(spec) == ["wait", RELEASE_CONTAINER]
}

#[tokio::test]
async fn a_release_command_runs_once_from_the_new_image_before_any_replica_starts() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_follow_lines(&["Migrated: 2026_11_18_add_orders"]));
    let reporter = Arc::new(RecordingReporter::default());
    let config = DockerRuntimeConfig {
        container_runtime: Some("runsc".to_owned()),
        container_dns: vec!["1.1.1.1".parse().expect("IP")],
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let mut deploy = deploy_with_release("php artisan migrate --force");
    deploy.payload["replicas"] = json!(2);

    dispatch(executor, &deploy, Arc::clone(&reporter))
        .await
        .expect("the deployment completes after its release command");

    assert_eq!(
        runner.count_commands(is_release_run),
        1,
        "once per deployment, not per replica"
    );
    assert_eq!(runner.count_commands(is_workload_run), 2);
    let release_run = runner
        .command_position(is_release_run)
        .expect("release run");
    let wait = runner
        .command_position(is_release_wait)
        .expect("release wait");
    let removal = runner
        .command_position(is_release_removal)
        .expect("release removal");
    let first_replica = runner
        .command_position(is_workload_run)
        .expect("replica run");
    assert!(release_run < wait && wait < removal && removal < first_replica);

    let release = string_arguments(&find_command(&runner, is_release_run));
    let workload = string_arguments(&find_command(&runner, is_workload_run));
    // The same isolation and limits as a replica.
    for flag in [
        "--network",
        "--runtime",
        "--mount",
        "--security-opt",
        "--memory",
        "--memory-swap",
        "--cpus",
        "--pids-limit",
    ] {
        let value = |args: &[String]| {
            args.windows(2)
                .find(|pair| pair[0] == flag)
                .map(|pair| pair[1].clone())
        };
        assert!(value(&release).is_some(), "{flag} missing: {release:?}");
        assert_eq!(value(&release), value(&workload), "{flag}");
    }
    let capabilities = |args: &[String]| {
        args.windows(2)
            .filter(|pair| pair[0] == "--cap-drop" || pair[0] == "--cap-add")
            .map(|pair| pair[1].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(capabilities(&release), capabilities(&workload));
    assert!(
        release
            .windows(2)
            .any(|pair| pair == ["--runtime", "runsc"])
    );
    assert!(
        release
            .windows(2)
            .any(|pair| pair == ["--name", RELEASE_CONTAINER])
    );
    assert!(release.iter().any(|argument| argument == "--env-file"));
    // Shell form, from the image the build just tagged.
    let image = workload
        .iter()
        .find(|argument| argument.starts_with("sakala/project-"))
        .expect("workload image");
    assert!(
        release.ends_with(&[
            image.clone(),
            "-c".to_owned(),
            "php artisan migrate --force".to_owned()
        ]),
        "{release:?}"
    );
    assert!(
        release
            .windows(2)
            .any(|pair| pair == ["--entrypoint", "sh"])
    );
    // Marked as the release container, and nothing that would route or restart it.
    for label in [
        "dev.sakala.role=release",
        "dev.sakala.project-id=ff66ed4a-6303-4be6-8ef4-63c28b112680",
        "dev.sakala.deployment-id=4f1f21ef-730d-42d5-a46d-d965353cb993",
        "dev.sakala.command-id=b3c8cb55-3bc8-4725-a004-e69d9917d40b",
        "dev.sakala.agent-id=local-agent-01",
    ] {
        assert!(release.iter().any(|argument| argument == label), "{label}");
    }
    for absent in ["--restart", "--publish", "-p", "--network-alias"] {
        assert!(
            !release.iter().any(|argument| argument == absent),
            "{absent}"
        );
    }
    assert!(!release.iter().any(|argument| {
        argument == "dev.sakala.managed=true"
            || argument.starts_with("dev.sakala.domain=")
            || argument.starts_with("dev.sakala.port=")
            || argument.starts_with("dev.sakala.replica")
    }));

    let started = event_position(&reporter, "deployment.release.started").expect("release start");
    let completed =
        event_position(&reporter, "deployment.release.completed").expect("release completed");
    let container =
        event_position(&reporter, "deployment.container.started").expect("container start");
    assert!(started < completed && completed < container);
    let logs = reporter.logs.lock().expect("log lock");
    assert!(
        logs.iter()
            .any(|log| log.message == "[release] Migrated: 2026_11_18_add_orders"),
        "{:?}",
        logs.iter().map(|log| &log.message).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_deployment_without_a_release_command_runs_no_release_container() {
    for release_command in [None, Some(json!(null)), Some(json!("")), Some(json!("   "))] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let reporter = Arc::new(RecordingReporter::default());
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
        let mut deploy = deploy_command("auto");
        if let Some(value) = &release_command {
            deploy.payload["release_command"] = value.clone();
        }

        dispatch(executor, &deploy, Arc::clone(&reporter))
            .await
            .expect("deployment completes");

        assert_eq!(
            runner.count_commands(is_release_run),
            0,
            "{release_command:?}"
        );
        assert_eq!(runner.count_commands(is_release_removal), 0);
        assert!(event_position(&reporter, "deployment.release.started").is_none());
    }
}

#[tokio::test]
async fn a_release_command_that_exits_non_zero_fails_before_anything_of_the_new_version_starts() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_release_exit(3, false));
    let config = runtime_config(&temp);
    let route_path = config
        .caddy_sites_dir
        .join("ff66ed4a-6303-4be6-8ef4-63c28b112680.Caddyfile");
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_release("npm run migrate"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a failed release command fails the deployment");

    assert_eq!(error.code(), "release_command_failed");
    assert!(error.to_string().contains("exit code 3"), "{error}");
    assert_eq!(
        runner.count_commands(is_workload_run),
        0,
        "no replica starts"
    );
    assert_eq!(runner.count_commands(is_release_removal), 1);
    assert!(!route_path.exists(), "the route is never written");
    // The previous deployment is not touched: nothing stops it.
    assert!(
        runner
            .command_position(|spec| {
                spec.program == "docker" && spec.args.first().is_some_and(|arg| arg == "stop")
            })
            .is_none()
    );
    // The image that was built for nothing is removed with the candidate.
    assert!(runner.command_position(is_candidate_removal).is_some());
}

#[tokio::test]
async fn a_release_command_killed_for_memory_says_so() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_release_exit(137, true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let error = dispatch(
        executor,
        &deploy_with_release("npm run migrate"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the release command was killed");

    assert_eq!(error.code(), "release_command_failed");
    let message = error.to_string();
    assert!(
        message.contains("ran out of memory (limit 256 MB)"),
        "{message}"
    );
    assert!(message.contains("exit code 137"), "{message}");
    assert_eq!(runner.count_commands(is_release_removal), 1);
}

#[tokio::test]
async fn a_release_command_past_its_timeout_is_stopped_and_removed() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_follow_delay(Duration::from_secs(30)));
    let config = DockerRuntimeConfig {
        release_command_timeout: Duration::from_millis(100),
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());
    let started = std::time::Instant::now();

    let error = dispatch(
        executor,
        &deploy_with_release("sleep 999"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the release command times out");

    assert_eq!(error.code(), "release_command_timeout");
    assert!(
        error
            .to_string()
            .contains("the release command did not finish within"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(runner.count_commands(is_release_removal), 1);
    assert_eq!(runner.count_commands(is_workload_run), 0);
    assert_eq!(
        runner.count_commands(is_release_wait),
        0,
        "the wait never started"
    );
}

#[tokio::test]
async fn a_release_container_docker_cannot_run_is_still_removed() {
    // 127: the image has no `sh`, which the project can fix.
    // 125: Docker itself failed, which it cannot.
    for (code, stderr, expected) in [
        (
            127,
            "exec: \"sh\": executable file not found in $PATH",
            "release_command_failed",
        ),
        (
            125,
            "docker: unknown or invalid runtime name: runsc",
            "runtime_container_failed",
        ),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true).with_release_run_failure(code, stderr));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

        let error = dispatch(
            executor,
            &deploy_with_release("./migrate"),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("the release container did not run");

        assert_eq!(error.code(), expected, "{error}");
        assert!(
            error.to_string().contains(&format!("exit code {code}")),
            "{error}"
        );
        assert_eq!(runner.count_commands(is_release_removal), 1, "{code}");
        assert_eq!(runner.count_commands(is_workload_run), 0);
    }
}

#[tokio::test]
async fn a_cancelled_deployment_removes_its_running_release_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_follow_delay(Duration::from_secs(30)));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let cancellation = CancellationToken::new();
    let deploy = deploy_with_release("php artisan migrate --force");
    let dispatcher = CommandDispatcher::new(Arc::new(executor));
    let deployment = dispatcher.dispatch(
        &deploy,
        Arc::new(RecordingReporter::default()),
        cancellation.clone(),
    );
    tokio::pin!(deployment);

    let wait_for_release = async {
        while runner.command_position(is_release_run).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        result = &mut deployment => panic!("finished before its release command: {result:?}"),
        () = wait_for_release => {}
    }
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), deployment)
        .await
        .expect("cancellation ends the deployment")
        .expect_err("cancelled");

    assert_eq!(error.code(), "runtime_cancelled");
    assert_eq!(runner.count_commands(is_release_removal), 1);
    assert_eq!(runner.count_commands(is_workload_run), 0);
}

#[tokio::test]
async fn a_deployment_dropped_mid_release_still_removes_the_container() {
    // What happens when shutdown aborts a command after its grace period.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_follow_delay(Duration::from_secs(30)));
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let deploy = deploy_with_release("php artisan migrate --force");
    let task = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &deploy,
                    Arc::new(RecordingReporter::default()),
                    CancellationToken::new(),
                )
                .await
        }
    });
    while runner.command_position(is_release_run).is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    task.abort();
    let _ = task.await;
    for _ in 0..200 {
        if runner.count_commands(is_release_removal) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    assert_eq!(runner.count_commands(is_release_removal), 1);
}

#[tokio::test]
async fn release_containers_of_other_projects_take_a_slot_while_they_run() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(running_projects(["0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d001"]))
            .with_release_ps(running_projects(["0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d002"])),
    );
    let config = DockerRuntimeConfig {
        max_active_containers: 2,
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the other project's release container fills the node");

    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert!(
        error.to_string().contains("2 managed containers"),
        "{error}"
    );
}

#[tokio::test]
async fn the_projects_own_release_container_does_not_take_a_slot_from_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(running_projects(["0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d001"]))
            .with_release_ps(running_projects(["ff66ed4a-6303-4be6-8ef4-63c28b112680"])),
    );
    let config = DockerRuntimeConfig {
        max_active_containers: 2,
        ..runtime_config(&temp)
    };
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    dispatch(
        executor,
        &deploy_with_release("npm run migrate"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("one other container plus this project's one replica fit");
}

#[tokio::test]
async fn startup_removes_release_containers_an_interrupted_agent_left_behind() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_release_ps("1f2e3d4c5b6a\n"));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::recover(&executor, None)
        .await
        .expect("recovery runs");

    let listing = string_arguments(&find_command(&runner, |spec| {
        string_arguments(spec)
            .iter()
            .any(|argument| argument == "label=dev.sakala.role=release")
    }));
    assert!(
        listing.iter().any(|argument| argument == "--all"),
        "{listing:?}"
    );
    assert!(
        listing
            .iter()
            .any(|argument| argument == "label=dev.sakala.agent-id=local-agent-01"),
        "only this Agent's: {listing:?}"
    );
    assert_eq!(
        runner.count_commands(|spec| {
            string_arguments(spec) == ["rm", "--force", "--volumes", "1f2e3d4c5b6a"]
        }),
        1
    );
}

#[tokio::test]
async fn lifecycle_commands_never_run_a_release_command() {
    let temp = TempDir::new().expect("temp directory should be available");
    let sleeping = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("sleeping", "Exited (0) 1 minute ago")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), sleeping.clone());
    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake");

    let running = Arc::new(
        FakeRunner::new(true).with_docker_ps(route_lookup_line("running", "Up 1 minute (healthy)")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), running.clone());
    RuntimeExecutor::restart_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("restart");
    RuntimeExecutor::refresh_route(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("refresh route");
    RuntimeExecutor::reconcile_workload(
        &executor,
        ReconcileWorkloadRequest {
            project_id: Uuid::parse_str(PROJECT).expect("project UUID"),
            deployment_id: Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993")
                .expect("deployment UUID"),
            desired_state: DesiredWorkloadState::Running,
            actions: vec![ReconcileWorkloadAction::RestoreRoute],
            reporter_factory: None,
            cancellation: CancellationToken::new(),
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("reconcile");

    for runner in [&sleeping, &running] {
        assert_eq!(runner.count_commands(is_release_run), 0);
        assert_eq!(runner.count_commands(is_release_wait), 0);
        assert_eq!(
            runner.count_commands(is_workload_run),
            0,
            "nothing is recreated"
        );
    }

    let restore = Arc::new(ReplicaRestoreRunner::new([
        "Up 5 minutes",
        "Exited (137) 3 seconds ago",
        "Up 5 minutes",
    ]));
    let executor = replica_restore_executor(&temp, Arc::clone(&restore), 20);
    let outcome = executor.restore_replicas().await.expect("restore pass");
    assert_eq!(outcome.restored, 1);
    assert!(
        !restore
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|spec| {
                let args = string_arguments(spec);
                args.first()
                    .is_some_and(|arg| arg == "run" || arg == "wait")
            })
    );
}

/// What the agent asks `docker container inspect` for after a cutover.
const PROJECT_CONTAINER_FORMAT: &str = r#"{"name":{{json .Name}},"image":{{json .Image}},"running":{{json .State.Running}},"created":{{json .Created}},"role":{{json (index .Config.Labels "dev.sakala.role")}}}"#;

fn previous_reference() -> String {
    format!("sakala/project-{PROJECT}:previous")
}

fn image_tags(runner: &FakeRunner) -> Vec<Vec<String>> {
    commands_starting_with(runner, "image")
        .into_iter()
        .filter(|args| args.get(1).is_some_and(|argument| argument == "tag"))
        .collect()
}

/// The new replica runs `sha256:new`; the one it replaced ran `replaced`.
fn after_cutover(replaced: &str) -> String {
    json_lines([
        json!({
            "name": format!("/{BASE_NAME}"),
            "image": "sha256:new",
            "running": true,
            "created": "2026-11-23T01:00:00Z",
            "role": "",
        }),
        json!({
            "name": "/old-name",
            "image": replaced,
            "running": true,
            "created": "2026-11-22T01:00:00Z",
            "role": "",
        }),
    ])
}

#[tokio::test]
async fn a_deployment_tags_the_replaced_image_previous_and_prunes_the_rest() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project = Uuid::parse_str(PROJECT).expect("project UUID");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_previous_containers(&[("old", true, "old-name")])
            .with_project_containers(after_cutover("sha256:replaced"))
            .with_images(&[
                ("sha256:oldest", project, "2020-01-01T00:00:00Z", 10),
                ("sha256:stale-previous", project, "2020-01-02T00:00:00Z", 20),
                ("sha256:replaced", project, "2020-01-03T00:00:00Z", 30),
            ])
            .with_image_users(json_lines([image_user("sha256:new", project)])),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("deployment should succeed");

    assert_eq!(
        image_tags(&runner),
        [["image", "tag", "sha256:replaced", &previous_reference()]]
    );
    // Tagged while the replaced container still exists, then removed.
    let tagged =
        command_position(&runner, |args| args.get(1).is_some_and(|a| a == "tag")).expect("tag");
    let removed_old = command_position(&runner, |args| args == ["rm", "old"]).expect("rm old");
    assert!(tagged < removed_old);
    // The fake listing never shows the new tag, so the rule for untagged
    // images keeps `replaced` here; the selection tests cover the tag.
    assert_eq!(
        image_removals(&runner),
        [
            [format!(
                "sakala/project-{project}:sha256:stale-previous-tag"
            )],
            [format!("sakala/project-{project}:sha256:oldest-tag")],
        ]
    );
    assert!(!event_types(&reporter).contains(&"deployment.images.retained".to_owned()));
}

#[tokio::test]
async fn a_redeploy_on_the_live_image_leaves_the_previous_tag_alone() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_previous_containers(&[("old", true, "old-name")])
            .with_project_containers(after_cutover("sha256:new")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deployment should succeed");

    assert!(image_tags(&runner).is_empty());
}

#[tokio::test]
async fn an_image_prune_failure_never_fails_the_deployment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let project = Uuid::parse_str(PROJECT).expect("project UUID");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_previous_containers(&[("old", true, "old-name")])
            .with_project_containers(after_cutover("sha256:replaced"))
            .with_images(&[("sha256:replaced", project, "2020-01-03T00:00:00Z", 30)])
            .with_failed_image_inventory(),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = dispatch(executor, &deploy_command("auto"), Arc::clone(&reporter))
        .await
        .expect("the deployment succeeds without the prune");

    assert!(output.result["applied_resources"].is_object());
    assert!(image_removals(&runner).is_empty());
    let events = reporter.events.lock().expect("event lock");
    let retained = events
        .iter()
        .find(|event| event.event_type == "deployment.images.retained")
        .expect("retained event");
    assert_eq!(retained.level, DeploymentEventLevel::Warning);
    assert_eq!(retained.metadata, json!({ "project_id": project }));
}

#[tokio::test]
async fn a_failed_deployment_never_moves_the_previous_tag() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_previous_containers(&[("old", true, "old-name")])
            .with_project_containers(after_cutover("sha256:replaced"))
            .with_failed_caddy_validate(),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("the router refuses the route");

    assert!(image_tags(&runner).is_empty());
    assert!(
        image_removals(&runner)
            .iter()
            .all(|references| references.iter().all(|r| !r.ends_with(":previous")))
    );
}

#[tokio::test]
async fn restart_starts_a_crashed_workload_again() {
    for status in ["Exited (1) 1 minute ago", "Restarting (1) 5 seconds ago"] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner =
            Arc::new(FakeRunner::new(true).with_docker_ps(route_lookup_line("crashed", status)));
        let config = runtime_config(&temp);
        let route = route_path(&config, PROJECT);
        let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

        let output = RuntimeExecutor::restart_project(
            &executor,
            lifecycle_request(),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .unwrap_or_else(|error| panic!("{status}: restart should start it again: {error}"));

        assert_eq!(output.result["status"], "ready");
        assert!(route.exists());
        assert_eq!(
            commands_starting_with(&runner, "restart"),
            [["restart", "--time", "10", "crashed"]],
            "{status}"
        );
    }
}

#[tokio::test]
async fn restart_refuses_a_sleeping_workload() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(route_lookup_line("asleep", "Exited (143) 2 hours ago")),
    );
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::restart_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a sleeping project stays asleep");

    assert_eq!(error.code(), "runtime_workload_not_running");
    assert!(commands_starting_with(&runner, "restart").is_empty());
    assert_eq!(
        fs::read_to_string(route).expect("route"),
        sleeping_route(PROJECT, DEPLOYMENT)
    );
}

#[tokio::test]
async fn image_gc_leaves_alone_a_project_whose_command_runs() {
    let temp = TempDir::new().expect("temp directory should be available");
    let busy = Uuid::parse_str(PROJECT).expect("project UUID");
    let idle = Uuid::new_v4();
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_build_delay(Duration::from_millis(500))
            .with_images(&[
                ("sha256:busy-old", busy, "2020-01-01T00:00:00Z", 1),
                ("sha256:busy-new", busy, "2020-01-02T00:00:00Z", 1),
                ("sha256:idle-old", idle, "2020-01-01T00:00:00Z", 1),
                ("sha256:idle-new", idle, "2020-01-02T00:00:00Z", 1),
            ])
            .with_docker_ps("container\n")
            .with_image_users(json_lines([
                image_user("sha256:elsewhere", busy),
                image_user("sha256:elsewhere", idle),
            ])),
    );
    let executor = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let deployment = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &deploy_command("auto"),
                    Arc::new(RecordingReporter::default()),
                    CancellationToken::new(),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while command_position(&runner, |args| args.iter().any(|a| a == "buildx")).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the deployment builds");

    let cleanup = RuntimeExecutor::collect_stale_images(executor.as_ref())
        .await
        .expect("image GC should run");

    assert_eq!(cleanup.removed_images, 1);
    assert_eq!(
        image_removals(&runner),
        [[format!("sakala/project-{idle}:sha256:idle-old-tag")]]
    );
    deployment
        .await
        .expect("deployment task")
        .expect("deployment should succeed");
}

// Worker processes and job runs (ADR-022).

const QUEUE_WORKER: &str = "sakala-worker-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993-queue-r0";
const JOB_COMMAND_ID: &str = "8a6c1e57-2f4b-4b3d-9e0a-5c7d1f2e3a4b";
const JOB_CONTAINER: &str = "sakala-job-ff66ed4a-8a6c1e57-2f4b-4b3d-9e0a-5c7d1f2e3a4b";
/// The image the live deployment of `job_command` built.
const LIVE_IMAGE: &str =
    "sakala/project-ff66ed4a-6303-4be6-8ef4-63c28b112680:0123456789ab-4f1f21ef";

fn deploy_with_workers(processes: serde_json::Value) -> AgentCommand {
    deploy_with_config("auto", json!({ "processes": processes }))
}

fn queue_worker() -> serde_json::Value {
    json!([
        { "name": "queue", "command": "php artisan queue:work --tries=3", "replicas": 1,
          "resources": { "memory_mb": 384 } },
        { "name": "mailer", "command": "npm run mailer", "replicas": 0 },
    ])
}

fn is_worker_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && spec
            .args
            .iter()
            .any(|argument| argument == "dev.sakala.workload-kind=worker")
}

fn is_web_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && spec
            .args
            .iter()
            .any(|argument| argument == "dev.sakala.workload-kind=web")
}

fn is_job_run(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && spec.args.first().is_some_and(|argument| argument == "run")
        && spec
            .args
            .iter()
            .any(|argument| argument == "dev.sakala.role=job")
}

fn is_job_removal(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && string_arguments(spec) == ["rm", "--force", "--volumes", JOB_CONTAINER]
}

/// One row of the workload lookup for a container of `DEPLOYMENT`: web when
/// `process` is `None`.
fn lookup_row(id: &str, status: &str, name: &str, process: Option<&str>) -> String {
    let (kind, process) = match process {
        Some(process) => ("worker", process),
        None => ("web", ""),
    };
    json_lines([extend(
        route_lookup_row(id, status),
        json!({
            "command_id": "b3c8cb55-3bc8-4725-a004-e69d9917d40b",
            "names": name,
            "replica": "0",
            "replicas": "1",
            "workload_kind": kind,
            "process": process,
        }),
    )])
}

fn web_and_worker_lookup(status: &str) -> String {
    format!(
        "{}{}",
        lookup_row(
            "webcontainer",
            status,
            "sakala-app-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993",
            None
        ),
        lookup_row("workercontainer", status, QUEUE_WORKER, Some("queue")),
    )
}

fn docker_commands(runner: &FakeRunner, verb: &str) -> Vec<Vec<String>> {
    runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|spec| spec.program == "docker" && spec.args.first().is_some_and(|a| a == verb))
        .map(string_arguments)
        .collect()
}

#[tokio::test]
async fn a_deployment_without_processes_starts_only_its_web_replica_as_before() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("auto"),
        Arc::clone(&reporter),
    )
    .await
    .expect("deploy");

    assert_eq!(runner.count_commands(is_worker_run), 0);
    let web = string_arguments(&find_command(&runner, is_web_run));
    assert!(
        !web.iter()
            .any(|argument| argument.starts_with("dev.sakala.process="))
    );
    assert!(
        event_of(&reporter, "deployment.runtime.ready")
            .metadata
            .get("processes")
            .is_none()
    );
    assert!(
        reporter
            .logs
            .lock()
            .expect("log lock")
            .iter()
            .all(|log| log.process.is_none())
    );
}

#[tokio::test]
async fn each_worker_starts_beside_the_web_replica_from_the_same_image_without_a_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    dispatch(
        executor,
        &deploy_with_workers(queue_worker()),
        Arc::clone(&reporter),
    )
    .await
    .expect("deploy with a worker");

    // `mailer` has zero replicas: its definition is kept, nothing runs.
    assert_eq!(runner.count_commands(is_worker_run), 1);
    let worker = string_arguments(&find_command(&runner, is_worker_run));
    let web = string_arguments(&find_command(&runner, is_web_run));
    for label in [
        "dev.sakala.workload-kind=worker",
        "dev.sakala.process=queue",
    ] {
        assert!(
            worker.iter().any(|argument| argument == label),
            "{worker:?}"
        );
    }
    assert!(
        worker
            .windows(2)
            .any(|pair| pair == ["--name", QUEUE_WORKER])
    );
    assert!(
        worker
            .windows(2)
            .any(|pair| pair == ["--restart", "unless-stopped"])
    );
    assert!(worker.windows(2).any(|pair| pair == ["--memory", "384m"]));
    assert!(worker.windows(2).any(|pair| pair == ["--entrypoint", "sh"]));
    assert_eq!(
        &worker[worker.len() - 3..],
        [BUILT_IMAGE, "-c", "php artisan queue:work --tries=3"]
    );
    // Same isolation as the web replica: everything up to the name, image,
    // limits, and labels that differ on purpose.
    for flag in [
        "--network",
        "--security-opt",
        "--cap-drop",
        "--pids-limit",
        "--env-file",
    ] {
        assert_eq!(
            worker.iter().filter(|argument| *argument == flag).count(),
            web.iter().filter(|argument| *argument == flag).count(),
            "{flag}"
        );
    }

    let route = fs::read_to_string(route_file(&config)).expect("route");
    assert!(route.contains("sakala-app-ff66ed4a"), "{route}");
    assert!(
        !route.contains("sakala-worker"),
        "a worker has no route: {route}"
    );
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .filter(|spec| is_probe(spec))
            .any(|spec| string_arguments(spec)
                .iter()
                .any(|a| a.contains("sakala-worker"))),
        "a worker gets no HTTP check"
    );

    let expected = json!([{ "process": "queue", "container": QUEUE_WORKER }]);
    assert_eq!(
        event_of(&reporter, "deployment.container.started").metadata["processes"],
        expected
    );
    assert_eq!(
        event_of(&reporter, "deployment.runtime.ready").metadata["processes"],
        expected
    );
    assert_eq!(
        event_of(&reporter, "deployment.health.started").metadata["worker_startup_seconds"],
        0
    );

    runner.wait_for_followers(2).await;
    let followed = docker_commands(&runner, "logs")
        .into_iter()
        .filter(|args| args.iter().any(|a| a == "--follow"))
        .filter_map(|args| args.last().cloned())
        .collect::<Vec<_>>();
    assert!(
        followed.iter().any(|name| name == QUEUE_WORKER),
        "{followed:?}"
    );
    let logs = reporter.logs.lock().expect("log lock");
    assert!(
        logs.iter()
            .any(|log| log.process.as_deref() == Some("queue")
                && log.message == "[runtime] application listening"),
        "the worker's startup output is marked with its process"
    );
    assert!(
        logs.iter()
            .filter(|log| log.message == "[runtime] application listening")
            .any(|log| log.process.is_none()),
        "the web replica's output stays unmarked"
    );
}

#[tokio::test]
async fn workers_count_against_the_node_maximum_like_replicas() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    config.max_active_containers = 2;
    let other_project = running_projects(["11111111-1111-4111-8111-111111111111"]);

    // One container of another project, the web replica, and the worker: 3 > 2.
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(other_project.clone()));
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner);
    let error = dispatch(
        executor,
        &deploy_with_workers(queue_worker()),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("no room for the worker");
    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert!(
        error.to_string().contains("this project needs 2"),
        "{error}"
    );

    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(other_project));
    let executor = DockerRuntimeExecutor::with_runner(config, runner);
    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("the web replica alone fits");
}

#[tokio::test]
async fn a_worker_that_ends_before_the_route_switches_fails_the_deployment_and_keeps_the_previous_one()
 {
    for (state, expected) in [
        (
            container_state("restarting", 1, 1, false, None, 268435456),
            "worker queue exited during start with exit code 1",
        ),
        // Code 0 too: a worker that is done before the route switches has not started.
        (
            container_state("running", 1, 0, false, None, 268435456),
            "worker queue exited during start",
        ),
        (
            container_state("restarting", 1, 137, true, None, 402653184),
            "worker queue ran out of memory (limit 384 MB)",
        ),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(
            FakeRunner::new(true)
                .with_previous_containers(&[("previous-container", true, "sakala-app-previous")])
                .with_container_state(QUEUE_WORKER, &state),
        );
        let reporter = Arc::new(RecordingReporter::default());
        let config = runtime_config(&temp);
        let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

        let error = dispatch(
            executor,
            &deploy_with_workers(queue_worker()),
            Arc::clone(&reporter),
        )
        .await
        .expect_err("the worker did not start");

        assert_eq!(error.code(), "worker_start_failed", "{state}");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!route_file(&config).exists(), "the route never switched");
        assert!(
            !docker_commands(&runner, "stop")
                .iter()
                .any(|args| args.iter().any(|a| a == "previous-container")),
            "the previous version keeps running"
        );
        let removal = find_command(&runner, is_candidate_removal);
        let removal = string_arguments(&removal);
        assert!(removal.iter().any(|a| a == QUEUE_WORKER), "{removal:?}");
        assert!(
            removal
                .iter()
                .any(|a| a == "sakala-app-ff66ed4a-4f1f21ef-730d-42d5-a46d-d965353cb993"),
            "{removal:?}"
        );
        assert!(
            reporter.logs.lock().expect("log lock").iter().any(|log| {
                log.process.as_deref() == Some("queue")
                    && log.message == "Last application output before the failed start was removed:"
            }),
            "the failed worker's own output explains the failure"
        );
    }
}

#[tokio::test]
async fn an_unreadable_processes_value_runs_the_web_process_and_says_so() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_with_workers(json!({ "queue": "php artisan queue:work" })),
        Arc::clone(&reporter),
    )
    .await
    .expect("the web process still deploys");

    assert_eq!(runner.count_commands(is_worker_run), 0);
    let ignored = event_of(&reporter, "deployment.processes.ignored");
    assert_eq!(ignored.level, DeploymentEventLevel::Warning);
}

#[tokio::test]
async fn an_invalid_worker_definition_fails_before_checkout() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));

    let error = deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_with_workers(json!([{ "name": "job", "command": "x" }])),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a reserved name");

    assert_eq!(error.code(), "invalid_runtime_command");
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(|spec| spec.program == "git")
    );
}

#[tokio::test]
async fn a_rollback_runs_the_workers_the_target_recorded_on_its_image() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_reuse_image_labels(source_labels("dockerfile", None)));
    let mut command = reuse_command(json!({}));
    command.payload["processes"] = queue_worker();

    deploy_outcome(
        runner.clone(),
        &temp,
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("rollback with a worker");

    let worker = string_arguments(&find_command(&runner, is_worker_run));
    assert_eq!(
        &worker[worker.len() - 3..],
        [REUSED_IMAGE, "-c", "php artisan queue:work --tries=3"]
    );
    assert!(
        !runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .any(is_buildx_build)
    );
}

#[tokio::test]
async fn a_redeploy_stops_the_previous_workers_with_their_own_grace() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_previous_containers(&[
        ("previous-web", true, "sakala-app-previous"),
        ("previous-worker", true, "sakala-worker-previous-queue-r0"),
    ]));
    let mut previous = runner.previous_containers.clone();
    previous.insert(
        "previous-worker".to_owned(),
        previous_container(true, "sakala-worker-previous-queue-r0", "queue", ""),
    );
    let runner = Arc::new(FakeRunner {
        previous_containers: previous,
        ..Arc::into_inner(runner).expect("only reference")
    });

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_with_workers(queue_worker()),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("redeploy");

    let stops = docker_commands(&runner, "stop");
    assert!(
        stops.contains(&vec![
            "stop".into(),
            "--time".into(),
            "10".into(),
            "previous-web".into()
        ]),
        "{stops:?}"
    );
    assert!(
        stops.contains(&vec![
            "stop".into(),
            "--time".into(),
            "30".into(),
            "previous-worker".into()
        ]),
        "{stops:?}"
    );
    let removed = docker_commands(&runner, "rm");
    for container in ["previous-web", "previous-worker"] {
        assert!(
            removed.iter().any(|args| args == &["rm", container]),
            "{removed:?}"
        );
    }
}

#[tokio::test]
async fn restart_restarts_the_workers_and_routes_only_the_web_replica() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(web_and_worker_lookup("Up 2 minutes")));
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());

    RuntimeExecutor::restart_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("restart");

    let restarts = docker_commands(&runner, "restart");
    assert!(
        restarts.contains(&vec![
            "restart".into(),
            "--time".into(),
            "10".into(),
            "webcontainer".into()
        ]),
        "{restarts:?}"
    );
    assert!(
        restarts.contains(&vec![
            "restart".into(),
            "--time".into(),
            "30".into(),
            "workercontainer".into()
        ]),
        "{restarts:?}"
    );
    let route = fs::read_to_string(route_file(&config)).expect("route");
    assert!(route.contains("sakala-app-ff66ed4a"), "{route}");
    assert!(!route.contains("sakala-worker"), "{route}");
}

#[tokio::test]
async fn sleep_stops_web_and_workers_with_their_own_grace_and_wake_starts_both() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);

    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(web_and_worker_lookup("Up 2 minutes")));
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());
    RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep");
    let stops = docker_commands(&runner, "stop");
    assert!(
        stops.contains(&vec![
            "stop".into(),
            "--time".into(),
            "10".into(),
            "webcontainer".into()
        ]),
        "{stops:?}"
    );
    assert!(
        stops.contains(&vec![
            "stop".into(),
            "--time".into(),
            "30".into(),
            "workercontainer".into()
        ]),
        "{stops:?}"
    );
    let sleeping = fs::read_to_string(route_file(&config)).expect("sleeping route");
    assert!(sleeping.contains("(sleeping)"), "{sleeping}");

    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(web_and_worker_lookup("Exited (0) 1 minute ago")),
    );
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());
    RuntimeExecutor::wake_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake");
    let started = docker_commands(&runner, "start");
    for container in ["webcontainer", "workercontainer"] {
        assert!(
            started.iter().any(|args| args == &["start", container]),
            "{started:?}"
        );
    }
    let route = fs::read_to_string(route_file(&config)).expect("route");
    assert!(!route.contains("(sleeping)"), "{route}");
    assert!(!route.contains("sakala-worker"), "{route}");
}

#[tokio::test]
async fn stop_removes_web_and_workers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(web_and_worker_lookup("Up 2 minutes")));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop");

    let removed = docker_commands(&runner, "rm");
    for container in ["webcontainer", "workercontainer"] {
        assert!(
            removed.iter().any(|args| args == &["rm", container]),
            "{removed:?}"
        );
    }
}

#[tokio::test]
async fn health_check_reports_the_web_replica_only() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_workload_lookup(web_and_worker_lookup("Up 2 minutes")));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    let output = RuntimeExecutor::health_check(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("health check");

    assert_eq!(output.result["container_id"], "webcontainer");
    assert!(output.result.get("replicas").is_none(), "{}", output.result);
}

/// A `docker ps` row of the health snapshot for a worker container.
fn listed_worker(id: &str, status: &str, process: &str) -> String {
    json_lines([extend(
        identity_row(id, status, CRASHED_PROJECT, DEPLOYMENT),
        json!({"replica": "0", "replicas": "1", "workload_kind": "worker", "process": process}),
    )])
}

#[tokio::test]
async fn a_worker_ending_with_code_0_is_not_a_crash() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(listed_worker(
                "worker123",
                "Restarting (0) 1 second ago",
                "queue",
            ))
            .with_crash_inspect(crash_state("worker123", "restarting", 4, 0, false, 10)),
    );

    assert!(crashes_reported(runner, &temp).await.is_empty());
}

#[tokio::test]
async fn a_crashing_worker_is_reported_on_its_process_apart_from_the_web_process() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_docker_ps(format!(
                "{}{}",
                listed_in("web123", "Up 2 minutes", DEPLOYMENT, 1),
                listed_worker("worker123", "Restarting (1) 1 second ago", "queue"),
            ))
            .with_crash_inspect(format!(
                "{}{}",
                crash_state("web123", "running", 0, 0, false, 120),
                crash_state("worker123", "restarting", 3, 1, false, 10),
            )),
    );

    let crashed = crashes_reported(runner, &temp).await;

    assert_eq!(crashed.len(), 1, "{crashed:?}");
    assert_eq!(crashed[0].process.as_deref(), Some("queue"));
    assert_eq!(crashed[0].exit_code, Some(1));
    assert_eq!(
        serde_json::to_value(&crashed[0]).expect("serialize")["process"],
        "queue"
    );
}

fn job_command(payload: serde_json::Value) -> AgentCommand {
    let mut base = json!({
        "command": "php artisan report:daily",
        "commit_sha": "0123456789abcdef0123456789abcdef01234567",
        "container_port": 3000,
        "environment": { "APP_ENV": "production" },
        "resources": { "memory_mb": 256 },
    });
    for (key, value) in payload.as_object().expect("payload object") {
        base[key] = value.clone();
    }
    AgentCommand {
        id: Uuid::parse_str(JOB_COMMAND_ID).expect("command UUID"),
        command_type: CommandType::RunJob,
        status: CommandStatus::Pending,
        project_id: Some(Uuid::parse_str(PROJECT).expect("project UUID")),
        deployment_id: Some(Uuid::parse_str(DEPLOYMENT).expect("deployment UUID")),
        payload: base,
    }
}

/// The labels a build of `DEPLOYMENT` in `PROJECT` writes.
fn live_image_labels() -> serde_json::Value {
    json!({
        "dev.sakala.managed": "true",
        "dev.sakala.project-id": PROJECT,
        "dev.sakala.deployment-id": DEPLOYMENT,
        "dev.sakala.builder": "dockerfile",
    })
}

async fn run_job(
    runner: Arc<FakeRunner>,
    config: DockerRuntimeConfig,
    command: &AgentCommand,
    reporter: Arc<RecordingReporter>,
) -> Result<CommandOutput, RuntimeExecutionError> {
    dispatch(
        DockerRuntimeExecutor::with_runner(config, runner),
        command,
        reporter,
    )
    .await
}

#[tokio::test]
async fn a_job_runs_once_in_a_container_of_the_live_image_and_reports_its_exit() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_lines(&["report sent"]),
    );
    let reporter = Arc::new(RecordingReporter::default());
    let config = runtime_config(&temp);

    let output = run_job(
        runner.clone(),
        config.clone(),
        &job_command(json!({})),
        Arc::clone(&reporter),
    )
    .await
    .expect("job");

    assert_eq!(output.result["exit_code"], 0);
    assert_eq!(output.result["oom_killed"], false);
    assert!(output.result["duration_ms"].is_u64(), "{}", output.result);

    let run = string_arguments(&find_command(&runner, is_job_run));
    assert!(
        run.windows(2).any(|pair| pair == ["--name", JOB_CONTAINER]),
        "{run:?}"
    );
    assert!(
        run.windows(2).any(|pair| pair == ["--pull", "never"]),
        "{run:?}"
    );
    assert!(
        !run.iter().any(|argument| argument == "--restart"),
        "a job runs once"
    );
    assert!(
        !run.iter()
            .any(|argument| argument == "dev.sakala.managed=true"),
        "not a workload"
    );
    for label in [
        format!("dev.sakala.project-id={PROJECT}"),
        format!("dev.sakala.deployment-id={DEPLOYMENT}"),
        format!("dev.sakala.command-id={JOB_COMMAND_ID}"),
    ] {
        assert!(run.contains(&label), "{label}: {run:?}");
    }
    for flag in [
        "--security-opt",
        "--cap-drop",
        "--memory",
        "--pids-limit",
        "--network",
        "--env-file",
    ] {
        assert!(
            run.iter().any(|argument| argument == flag),
            "{flag}: {run:?}"
        );
    }
    assert_eq!(
        &run[run.len() - 3..],
        [LIVE_IMAGE, "-c", "php artisan report:daily"]
    );
    assert_eq!(
        runner.count_commands(is_job_removal),
        1,
        "the container is removed"
    );

    // A job never touches the project's web or worker containers or its route.
    for verb in ["stop", "start", "restart"] {
        assert!(docker_commands(&runner, verb).is_empty(), "{verb}");
    }
    assert!(!route_file(&config).exists());

    let logs = reporter.logs.lock().expect("log lock");
    assert!(
        logs.iter()
            .any(|log| log.message == "[job] report sent" && log.process.as_deref() == Some("job"))
    );
    drop(logs);
    let started = event_of(&reporter, "job.started");
    assert_eq!(started.metadata["container"], JOB_CONTAINER);
    assert_eq!(started.metadata["timeout_seconds"], 300);
    let finished = event_of(&reporter, "job.finished");
    assert_eq!(finished.metadata["exit_code"], 0);
    assert_eq!(finished.metadata["timed_out"], false);
}

#[tokio::test]
async fn a_job_that_exits_non_zero_or_out_of_memory_fails_with_its_exit_code() {
    for (exit_code, oom, expected) in [
        (3, false, "the job exited with exit code 3"),
        (137, true, "the job ran out of memory (limit 256 MB)"),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(
            FakeRunner::new(true)
                .with_reuse_image_labels(live_image_labels())
                .with_release_exit(exit_code, oom),
        );
        let reporter = Arc::new(RecordingReporter::default());

        let error = run_job(
            runner.clone(),
            runtime_config(&temp),
            &job_command(json!({})),
            Arc::clone(&reporter),
        )
        .await
        .expect_err("job failed");

        assert_eq!(error.code(), "job_failed");
        assert!(error.to_string().contains(expected), "{error}");
        assert_eq!(runner.count_commands(is_job_removal), 1);
        let finished = event_of(&reporter, "job.finished");
        assert_eq!(finished.metadata["exit_code"], exit_code);
        assert_eq!(finished.metadata["oom_killed"], oom);
    }
}

#[tokio::test]
async fn a_job_past_its_timeout_is_stopped_and_removed() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30)),
    );
    let reporter = Arc::new(RecordingReporter::default());

    let started = std::time::Instant::now();
    let error = run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({ "timeout_seconds": 1 })),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("timeout");

    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(error.code(), "job_timeout");
    assert!(error.to_string().contains("within 1 seconds"), "{error}");
    assert_eq!(runner.count_commands(is_job_removal), 1);
    let finished = event_of(&reporter, "job.finished");
    assert_eq!(finished.metadata["timed_out"], true);
    assert!(finished.metadata["exit_code"].is_null());
}

#[tokio::test]
async fn a_cancelled_job_removes_its_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30)),
    );
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let cancellation = CancellationToken::new();
    let job = tokio::spawn({
        let cancellation = cancellation.clone();
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &job_command(json!({})),
                    Arc::new(RecordingReporter::default()),
                    cancellation,
                )
                .await
        }
    });
    tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
        while runner.count_commands(is_log_follower) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the job is running");

    cancellation.cancel();
    let error = job.await.expect("task").expect_err("cancelled");

    assert_eq!(error.code(), "runtime_cancelled");
    assert_eq!(runner.count_commands(is_job_removal), 1);
}

#[tokio::test]
async fn stopping_a_project_cancels_its_running_jobs() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30))
            .with_workload_lookup(web_and_worker_lookup("Up 2 minutes")),
    );
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let job = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &job_command(json!({})),
                    Arc::new(RecordingReporter::default()),
                    CancellationToken::new(),
                )
                .await
        }
    });
    tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
        while runner.count_commands(is_log_follower) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the job is running");

    executor
        .stop_project(lifecycle_request(), Arc::new(RecordingReporter::default()))
        .await
        .expect("stop");
    let error = tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .expect("the job ends with the stop")
        .expect("task")
        .expect_err("cancelled");

    assert_eq!(error.code(), "runtime_cancelled");
    assert_eq!(runner.count_commands(is_job_removal), 1);
}

#[tokio::test]
async fn a_job_runs_while_a_deploy_of_the_same_project_holds_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_build_delay(Duration::from_secs(5)),
    );
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let deploy = tokio::spawn({
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &deploy_command("auto"),
                    Arc::new(RecordingReporter::default()),
                    CancellationToken::new(),
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while runner.count_commands(is_buildx_build) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the deploy is building");

    let output = tokio::time::timeout(
        Duration::from_secs(4),
        CommandDispatcher::new(Arc::clone(&executor)).dispatch(
            &job_command(json!({})),
            Arc::new(RecordingReporter::default()),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("the job does not wait for the deploy")
    .expect("job");

    assert_eq!(output.result["exit_code"], 0);
    assert!(!deploy.is_finished(), "the deploy was still building");
    deploy.await.expect("task").expect("deploy");
}

#[tokio::test]
async fn a_job_without_its_image_or_with_a_bad_payload_never_starts_a_container() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let error = run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({})),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("no image");
    assert_eq!(error.code(), "job_image_missing");
    assert!(
        error.to_string().contains("deploy the project again"),
        "{error}"
    );

    let foreign = Arc::new(FakeRunner::new(true).with_reuse_image_labels(json!({
        "dev.sakala.project-id": "11111111-1111-4111-8111-111111111111",
        "dev.sakala.deployment-id": DEPLOYMENT,
        "dev.sakala.builder": "dockerfile",
    })));
    let error = run_job(
        foreign.clone(),
        runtime_config(&temp),
        &job_command(json!({})),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("not the project's image");
    assert_eq!(error.code(), "job_image_missing");

    for payload in [
        json!({ "timeout_seconds": 601 }),
        json!({ "timeout_seconds": 0 }),
        json!({ "command": "  " }),
        json!({ "command": "report\nrm -rf /" }),
        json!({ "commit_sha": "0123" }),
        json!({ "environment": { "PORT": "8080" } }),
        json!({ "reuse_image_from_deployment_id": "not-a-uuid" }),
    ] {
        let runner = Arc::new(FakeRunner::new(true).with_reuse_image_labels(live_image_labels()));
        let error = run_job(
            runner.clone(),
            runtime_config(&temp),
            &job_command(payload.clone()),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err(&payload.to_string());
        assert!(
            ["invalid_runtime_command", "runtime_port_conflict"].contains(&error.code()),
            "{payload}: {}",
            error.code()
        );
        assert_eq!(runner.count_commands(is_job_run), 0, "{payload}");
    }
    assert_eq!(runner.count_commands(is_job_run), 0);
    assert_eq!(foreign.count_commands(is_job_run), 0);
}

#[tokio::test]
async fn a_job_reuses_the_image_the_live_deployment_reused() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true).with_reuse_image_labels(source_labels("railpack", Some("apps/web"))),
    );

    run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({ "reuse_image_from_deployment_id": REUSE_SOURCE })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("job");

    let run = string_arguments(&find_command(&runner, is_job_run));
    assert_eq!(run[run.len() - 3], REUSED_IMAGE);
    assert_eq!(
        run.last().map(String::as_str),
        Some("cd 'apps/web' && php artisan report:daily"),
        "in the package, like the release command"
    );
}

#[tokio::test]
async fn a_full_node_refuses_a_job_and_counts_running_jobs_for_deploys() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    config.max_active_containers = 2;
    // Two workloads already run, one of them the job's own project.
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_docker_ps(running_projects([
                PROJECT,
                "11111111-1111-4111-8111-111111111111",
            ])),
    );
    let error = run_job(
        runner.clone(),
        config.clone(),
        &job_command(json!({})),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("full");
    assert_eq!(error.code(), "runtime_capacity_exceeded");
    assert_eq!(runner.count_commands(is_job_run), 0);

    // A job of the same project keeps its slot during that project's deploy.
    let runner = Arc::new(FakeRunner::new(true).with_release_ps(json_lines([
        json!({"project_id": PROJECT, "role": "job"}),
        json!({"project_id": "11111111-1111-4111-8111-111111111111", "role": "job"}),
    ])));
    let error = dispatch(
        DockerRuntimeExecutor::with_runner(config, runner),
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("two jobs and the new replica do not fit in 2");
    assert_eq!(error.code(), "runtime_capacity_exceeded");
}

#[tokio::test]
async fn startup_removes_job_containers_an_interrupted_agent_left() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_job_ps("9a8b7c6d5e4f\n"));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::recover(&executor, None)
        .await
        .expect("recovery runs");

    let listing = string_arguments(&find_command(&runner, |spec| {
        string_arguments(spec)
            .iter()
            .any(|argument| argument == "label=dev.sakala.role=job")
    }));
    assert!(
        listing
            .iter()
            .any(|argument| argument == "label=dev.sakala.agent-id=local-agent-01")
    );
    assert!(
        docker_commands(&runner, "rm")
            .iter()
            .any(|args| args == &["rm", "--force", "--volumes", "9a8b7c6d5e4f"])
    );
}

/// A one-off container as a listing of managed containers prints it: it
/// inherits `dev.sakala.managed=true` from its image, so `docker ps` finds it
/// next to the deployment's workloads, without a domain or port, with its role.
fn one_off_lookup_row(id: &str, status: &str, name: &str, role: &str) -> String {
    json_lines([json!({
        "id": id,
        "status": status,
        "command_id": JOB_COMMAND_ID,
        "names": name,
        "role": role,
    })])
}

#[tokio::test]
async fn stopping_a_project_removes_its_leftover_job_container_instead_of_failing() {
    // Staging, 2026-11-24: a job cancelled while Docker created its container
    // left it in `created`, and deleting the project then failed on it.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_workload_lookup(format!(
                "{}{}",
                web_and_worker_lookup("Up 2 minutes"),
                one_off_lookup_row("jobcontainer", "Created", JOB_CONTAINER, "job"),
            ))
            .with_release_ps(format!("{JOB_CONTAINER}\n")),
    );
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("a leftover job container never blocks the stop");

    let removed = docker_commands(&runner, "rm");
    for container in ["webcontainer", "workercontainer"] {
        assert!(
            removed.iter().any(|args| args == &["rm", container]),
            "{removed:?}"
        );
    }
    assert!(
        removed
            .iter()
            .any(|args| args == &["rm", "--force", "--volumes", JOB_CONTAINER]),
        "{removed:?}"
    );
    for verb in ["stop", "rm"] {
        assert!(
            !docker_commands(&runner, verb)
                .iter()
                .any(|args| args.iter().any(|argument| argument == "jobcontainer")),
            "the job container is never handled as a workload: {verb}"
        );
    }
}

#[tokio::test]
async fn sleeping_a_project_leaves_its_running_job_alone() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_workload_lookup(format!(
        "{}{}",
        web_and_worker_lookup("Up 2 minutes"),
        one_off_lookup_row("jobcontainer", "Up 5 seconds", JOB_CONTAINER, "job"),
    )));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::sleep_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("a running job never blocks a sleep");

    let stops = docker_commands(&runner, "stop");
    assert!(
        stops
            .iter()
            .any(|args| args.iter().any(|argument| argument == "webcontainer")),
        "{stops:?}"
    );
    assert!(
        !stops
            .iter()
            .any(|args| args.iter().any(|argument| argument == "jobcontainer")),
        "{stops:?}"
    );
}

#[tokio::test]
async fn one_off_containers_are_never_listed_as_replicas_or_workloads() {
    let temp = TempDir::new().expect("temp directory should be available");
    // The replica listing.
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        extend(
            identity_row("webcontainer", "Up 2 minutes", PROJECT, DEPLOYMENT),
            json!({"replica": "0", "replicas": "1", "workload_kind": "web", "process": "", "role": ""}),
        ),
        extend(
            identity_row("jobcontainer", "Up 3 seconds", PROJECT, DEPLOYMENT),
            json!({"replica": "", "replicas": "", "workload_kind": "", "process": "", "role": "job"}),
        ),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);
    let snapshots = RuntimeExecutor::health_snapshot(&executor)
        .await
        .expect("health snapshot");
    assert_eq!(snapshots.len(), 1, "{snapshots:?}");
    assert_eq!(snapshots[0].workload.container_id, "webcontainer");

    // The orphan listing.
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(json_lines([
        extend(
            identity_row("webcontainer", "Up 2 minutes", PROJECT, DEPLOYMENT),
            json!({"role": ""}),
        ),
        extend(
            identity_row("jobcontainer", "Up 3 seconds", PROJECT, DEPLOYMENT),
            json!({"role": "job"}),
        ),
        extend(
            identity_row("createdjob", "Created", PROJECT, DEPLOYMENT),
            json!({"role": "job"}),
        ),
    ])));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner);
    let report = RuntimeExecutor::reconcile(&executor)
        .await
        .expect("reconciliation");
    assert_eq!(report.workloads.len(), 1, "{:?}", report.workloads);
    assert_eq!(report.workloads[0].container_id, "webcontainer");
    assert!(report.orphans.is_empty(), "{:?}", report.orphans);
    // A running job still takes a slot on the node, once.
    let capacity = RuntimeExecutor::capacity(&executor)
        .await
        .expect("capacity");
    assert_eq!(capacity.active_workloads, Some(2));
}

#[tokio::test]
async fn a_redeploy_leaves_a_running_job_of_the_project_alone() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_previous_containers(&[
        ("previous-web", true, "sakala-app-previous"),
        ("running-job", true, JOB_CONTAINER),
    ]));
    let mut previous = runner.previous_containers.clone();
    previous.insert(
        "running-job".to_owned(),
        previous_container(true, JOB_CONTAINER, "", "job"),
    );
    let runner = Arc::new(FakeRunner {
        previous_containers: previous,
        ..Arc::into_inner(runner).expect("only reference")
    });

    deploy_outcome(
        runner.clone(),
        &temp,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("redeploy");

    let stops = docker_commands(&runner, "stop");
    assert!(
        stops
            .iter()
            .any(|args| args.iter().any(|argument| argument == "previous-web")),
        "{stops:?}"
    );
    for verb in ["stop", "rm"] {
        assert!(
            !docker_commands(&runner, verb)
                .iter()
                .any(|args| args.iter().any(|argument| argument == "running-job")),
            "a deploy never stops a job: {verb}"
        );
    }
}

/// Holds the `docker run` of one one-off container for `delay`, the way a
/// daemon still creating a gVisor container does, and records for each
/// removal of that container whether its `docker run` had ended by then.
struct SlowOneOffRunner {
    inner: FakeRunner,
    is_run: fn(&CommandSpec) -> bool,
    container: &'static str,
    delay: Duration,
    run_started: AtomicBool,
    run_ended: AtomicBool,
    removals: Mutex<Vec<bool>>,
}

impl SlowOneOffRunner {
    fn new(inner: FakeRunner, is_run: fn(&CommandSpec) -> bool, container: &'static str) -> Self {
        Self {
            inner,
            is_run,
            container,
            delay: Duration::from_millis(500),
            run_started: AtomicBool::new(false),
            run_ended: AtomicBool::new(false),
            removals: Mutex::new(Vec::new()),
        }
    }

    async fn wait_for_run(&self) {
        tokio::time::timeout(FOLLOWER_START_TIMEOUT, async {
            while !self.run_started.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the one-off container is being created");
    }

    fn removals(&self) -> Vec<bool> {
        self.removals.lock().expect("removal lock").clone()
    }
}

#[async_trait]
impl ProcessRunner for SlowOneOffRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if (self.is_run)(spec) {
            self.run_started.store(true, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            let output = self.inner.run(spec, sink).await;
            self.run_ended.store(true, Ordering::SeqCst);
            return output;
        }
        if spec.program == "docker"
            && string_arguments(spec) == ["rm", "--force", "--volumes", self.container]
        {
            self.removals
                .lock()
                .expect("removal lock")
                .push(self.run_ended.load(Ordering::SeqCst));
        }
        self.inner.run(spec, sink).await
    }
}

#[tokio::test]
async fn a_job_cancelled_while_docker_creates_its_container_still_removes_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowOneOffRunner::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30)),
        is_job_run,
        JOB_CONTAINER,
    ));
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let cancellation = CancellationToken::new();
    let job = tokio::spawn({
        let cancellation = cancellation.clone();
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &job_command(json!({})),
                    Arc::new(RecordingReporter::default()),
                    cancellation,
                )
                .await
        }
    });
    runner.wait_for_run().await;

    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(10), job)
        .await
        .expect("the cancellation ends the job")
        .expect("task")
        .expect_err("cancelled");

    assert_eq!(error.code(), "runtime_cancelled");
    let removals = runner.removals();
    assert_eq!(
        removals.last(),
        Some(&true),
        "the removal waits for `docker run`, or the container appears after it: {removals:?}"
    );
}

#[tokio::test]
async fn a_job_dropped_while_docker_creates_its_container_still_removes_it() {
    // What happens when shutdown aborts a command after its grace period.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowOneOffRunner::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30)),
        is_job_run,
        JOB_CONTAINER,
    ));
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let job = tokio::spawn(async move {
        CommandDispatcher::new(executor)
            .dispatch(
                &job_command(json!({})),
                Arc::new(RecordingReporter::default()),
                CancellationToken::new(),
            )
            .await
    });
    runner.wait_for_run().await;

    job.abort();
    let _ = job.await;
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while !runner.removals().contains(&true) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    let removals = runner.removals();
    assert_eq!(removals.last(), Some(&true), "{removals:?}");
}

#[tokio::test]
async fn a_deployment_cancelled_while_docker_creates_its_release_container_still_removes_it() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowOneOffRunner::new(
        FakeRunner::new(true).with_follow_delay(Duration::from_secs(30)),
        is_release_run,
        RELEASE_CONTAINER,
    ));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let cancellation = CancellationToken::new();
    let deploy = deploy_with_release("php artisan migrate --force");
    let dispatcher = CommandDispatcher::new(Arc::new(executor));
    let deployment = dispatcher.dispatch(
        &deploy,
        Arc::new(RecordingReporter::default()),
        cancellation.clone(),
    );
    tokio::pin!(deployment);
    tokio::select! {
        result = &mut deployment => panic!("finished before its release command: {result:?}"),
        () = runner.wait_for_run() => {}
    }

    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(10), deployment)
        .await
        .expect("cancellation ends the deployment")
        .expect_err("cancelled");

    assert_eq!(error.code(), "runtime_cancelled");
    let removals = runner.removals();
    assert_eq!(removals.last(), Some(&true), "{removals:?}");
    assert_eq!(runner.inner.count_commands(is_workload_run), 0);
}

#[tokio::test]
async fn the_periodic_reconcile_removes_one_off_containers_whose_command_ended() {
    let leftover = "sakala-job-ff66ed4a-0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d001";
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_job_ps(format!("{leftover}\n")));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    RuntimeExecutor::reconcile_networks(&executor, false)
        .await
        .expect("reconciliation");

    let listing = string_arguments(&find_command(&runner, |spec| {
        string_arguments(spec)
            .iter()
            .any(|argument| argument == "label=dev.sakala.role=job")
    }));
    assert!(
        listing
            .iter()
            .any(|argument| argument == "label=dev.sakala.agent-id=local-agent-01"),
        "{listing:?}"
    );
    assert!(
        docker_commands(&runner, "rm")
            .iter()
            .any(|args| args == &["rm", "--force", "--volumes", leftover])
    );
}

#[tokio::test]
async fn a_job_start_also_removes_one_off_containers_whose_command_ended() {
    let leftover = "sakala-job-ff66ed4a-0b5b3f43-8a43-4b8e-9a67-8d1ab0e1d001";
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_job_ps(format!("{leftover}\n")),
    );

    run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({})),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("job");

    // Beside the job's own start, not before it, so it may still be busy.
    tokio::time::timeout(Duration::from_secs(5), async {
        while runner
            .command_position(|spec| {
                string_arguments(spec) == ["rm", "--force", "--volumes", leftover]
            })
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the leftover is removed");
}

#[tokio::test]
async fn the_periodic_reconcile_never_removes_the_container_of_a_running_job() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_follow_delay(Duration::from_secs(30))
            .with_job_ps(format!("{JOB_CONTAINER}\n")),
    );
    let executor: Arc<dyn RuntimeExecutor> = Arc::new(DockerRuntimeExecutor::with_runner(
        runtime_config(&temp),
        runner.clone(),
    ));
    let cancellation = CancellationToken::new();
    let job = tokio::spawn({
        let cancellation = cancellation.clone();
        let executor = Arc::clone(&executor);
        async move {
            CommandDispatcher::new(executor)
                .dispatch(
                    &job_command(json!({})),
                    Arc::new(RecordingReporter::default()),
                    cancellation,
                )
                .await
        }
    });
    runner.wait_for_followers(1).await;

    executor
        .reconcile_networks(false)
        .await
        .expect("reconciliation");
    assert_eq!(
        runner.count_commands(is_job_removal),
        0,
        "the job still runs"
    );

    cancellation.cancel();
    let _ = job.await.expect("task");
    assert_eq!(runner.count_commands(is_job_removal), 1);
}

/// A job's Docker the way gVisor on a loaded node behaves: the `docker run`
/// of the job container and its `docker rm --force` can take long, and
/// `docker rm` can answer that another removal is already in progress.
struct SlowJobDocker {
    inner: FakeRunner,
    run_delay: Duration,
    removal_delay: Duration,
    removal_in_progress: bool,
}

impl SlowJobDocker {
    fn new(inner: FakeRunner) -> Self {
        Self {
            inner,
            run_delay: Duration::ZERO,
            removal_delay: Duration::ZERO,
            removal_in_progress: false,
        }
    }

    fn is_container_lookup(spec: &CommandSpec) -> bool {
        spec.program == "docker"
            && string_arguments(spec) == ["inspect", "--format", "{{.Id}}", JOB_CONTAINER]
    }

    fn record(&self, spec: &CommandSpec) {
        self.inner
            .commands
            .lock()
            .expect("command lock")
            .push(spec.clone());
    }
}

#[async_trait]
impl ProcessRunner for SlowJobDocker {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if is_job_run(spec) {
            tokio::time::sleep(self.run_delay).await;
        }
        if is_job_removal(spec) {
            self.record(spec);
            tokio::time::sleep(self.removal_delay).await;
            return Ok(if self.removal_in_progress {
                ProcessOutput {
                    success: false,
                    code: Some(1),
                    stdout: String::new(),
                    stderr: format!(
                        "Error response from daemon: removal of container {JOB_CONTAINER} is already in progress\n"
                    ),
                }
            } else {
                ProcessOutput {
                    success: true,
                    code: Some(0),
                    stdout: format!("{JOB_CONTAINER}\n"),
                    stderr: String::new(),
                }
            });
        }
        if Self::is_container_lookup(spec) {
            self.record(spec);
            // The removal in progress has finished by now.
            return Ok(ProcessOutput {
                success: false,
                code: Some(1),
                stdout: "[]\n".to_owned(),
                stderr: format!("error: no such object: {JOB_CONTAINER}\n"),
            });
        }
        self.inner.run(spec, sink).await
    }
}

#[tokio::test]
async fn a_job_past_its_timeout_reports_job_timeout_without_waiting_for_a_slow_removal() {
    // Staging, 2026-11-24: a job that ran into its 8 s timeout was reported
    // as `runtime_timeout`, because removing its gVisor container outlasted
    // the command deadline.
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowJobDocker {
        removal_delay: Duration::from_secs(60),
        ..SlowJobDocker::new(
            FakeRunner::new(true)
                .with_reuse_image_labels(live_image_labels())
                .with_follow_delay(Duration::from_secs(30)),
        )
    });
    let reporter = Arc::new(RecordingReporter::default());

    let started = std::time::Instant::now();
    let error = dispatch(
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone()),
        &job_command(json!({ "timeout_seconds": 1 })),
        Arc::clone(&reporter),
    )
    .await
    .expect_err("timeout");

    assert_eq!(error.code(), "job_timeout", "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the outcome does not wait for the removal: {:?}",
        started.elapsed()
    );
    assert_eq!(runner.inner.count_commands(is_job_removal), 1, "under way");
    assert_eq!(
        event_of(&reporter, "job.finished").metadata["timed_out"],
        true
    );
}

#[tokio::test]
async fn a_removal_already_in_progress_is_awaited_instead_of_failing() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowJobDocker {
        removal_in_progress: true,
        ..SlowJobDocker::new(FakeRunner::new(true).with_reuse_image_labels(live_image_labels()))
    });
    let reporter = Arc::new(RecordingReporter::default());

    dispatch(
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone()),
        &job_command(json!({})),
        Arc::clone(&reporter),
    )
    .await
    .expect("job");

    assert_eq!(
        runner.inner.count_commands(is_job_removal),
        1,
        "not asked again while Docker removes it"
    );
    assert!(
        runner
            .inner
            .count_commands(SlowJobDocker::is_container_lookup)
            >= 1
    );
    let logs = reporter.logs.lock().expect("log lock");
    assert!(
        !logs
            .iter()
            .any(|log| log.message.contains("cleanup warning")),
        "{logs:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_whose_container_does_not_start_in_time_fails_before_the_command_deadline() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(SlowJobDocker {
        run_delay: Duration::from_secs(600),
        ..SlowJobDocker::new(FakeRunner::new(true).with_reuse_image_labels(live_image_labels()))
    });

    let error = dispatch(
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone()),
        &job_command(json!({ "timeout_seconds": 8 })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("never started");

    assert_eq!(error.code(), "runtime_timeout", "{error}");
    assert!(error.to_string().contains("job container start"), "{error}");
}

// Managed Valkey (ADR-023): every container of a deployment or job joins the
// store's network when it is created.

const STORE_NETWORK: &str = "sakala-valkey-0b5c3f9e-1d2a-4e8b-9c7d-6a5f4e3d2c1b";
const STORE_SUBNET: &str = "10.213.0.32/27";
const STORE_HOST: &str = "10.213.0.34";
const LOCAL_AGENT: &str = "local-agent-01";

fn store_attachment() -> serde_json::Value {
    json!({ "network": STORE_NETWORK, "host": STORE_HOST })
}

/// The `--network` values of a `docker run`, in order.
fn networks_of(spec: &CommandSpec) -> Vec<String> {
    string_arguments(spec)
        .windows(2)
        .filter(|pair| pair[0] == "--network")
        .map(|pair| pair[1].clone())
        .collect()
}

fn is_store_network_inspect(spec: &CommandSpec) -> bool {
    spec.program == "docker"
        && string_arguments(spec).starts_with(&["network".to_owned(), "inspect".to_owned()])
        && spec.args.last().is_some_and(|name| name == STORE_NETWORK)
}

#[tokio::test]
async fn every_container_of_a_deployment_joins_its_store_network_at_creation() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner =
        Arc::new(FakeRunner::new(true).with_store_network("valkey", LOCAL_AGENT, STORE_SUBNET));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut deploy = deploy_with_workers(queue_worker());
    deploy.payload["release_command"] = json!("php artisan migrate --force");
    deploy.payload["replicas"] = json!(2);
    deploy.payload["valkey"] = store_attachment();

    dispatch(executor, &deploy, Arc::new(RecordingReporter::default()))
        .await
        .expect("the deployment completes");

    let check = runner
        .command_position(is_store_network_inspect)
        .expect("the store network is checked");
    let build = runner.command_position(is_buildx_build).expect("build");
    assert!(check < build, "checked before the build");
    let expected = vec![PROJECT_NETWORK.to_owned(), STORE_NETWORK.to_owned()];
    let runs = runner
        .commands
        .lock()
        .expect("commands")
        .iter()
        .filter(|spec| is_workload_run(spec) || is_release_run(spec))
        .map(networks_of)
        .collect::<Vec<_>>();
    // Two web replicas, one queue worker, and the release command.
    assert_eq!(runs.len(), 4, "{runs:?}");
    for networks in runs {
        assert_eq!(networks, expected, "the project network first");
    }
    assert_eq!(
        runner.count_commands(|spec| {
            string_arguments(spec).starts_with(&["network".to_owned(), "connect".to_owned()])
                && spec.args.iter().any(|arg| arg == STORE_NETWORK)
        }),
        0,
        "never connected after the start"
    );
}

#[tokio::test]
async fn a_deployment_without_a_store_keeps_one_network() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("the deployment completes");

    assert_eq!(
        networks_of(&find_command(&runner, is_workload_run)),
        [PROJECT_NETWORK]
    );
    assert!(runner.command_position(is_store_network_inspect).is_none());
}

#[tokio::test]
async fn a_store_network_that_cannot_be_joined_fails_the_deployment_before_the_build() {
    for (runner, reason) in [
        (FakeRunner::new(true), "does not exist on this node"),
        (
            FakeRunner::new(true).with_store_network("valkey", "another-agent", STORE_SUBNET),
            "is not a Valkey store network of this agent",
        ),
        (
            FakeRunner::new(true).with_store_network("project", LOCAL_AGENT, STORE_SUBNET),
            "is not a Valkey store network of this agent",
        ),
        (
            FakeRunner::new(true).with_store_network("valkey", LOCAL_AGENT, "10.213.0.64/27"),
            "is at 10.213.0.66, not at valkey.host 10.213.0.34",
        ),
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(runner);
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
        let mut deploy = deploy_command("auto");
        deploy.payload["valkey"] = store_attachment();

        let error = dispatch(executor, &deploy, Arc::new(RecordingReporter::default()))
            .await
            .expect_err("refused");

        assert_eq!(error.code(), "valkey_network_unavailable");
        assert!(error.to_string().contains(reason), "{error}");
        assert!(runner.command_position(is_buildx_build).is_none());
        assert_eq!(runner.count_commands(is_workload_run), 0);
    }
}

#[tokio::test]
async fn a_malformed_valkey_field_is_an_invalid_deployment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
    let mut deploy = deploy_command("auto");
    deploy.payload["valkey"] = json!({ "network": "host", "host": STORE_HOST });

    let error = dispatch(executor, &deploy, Arc::new(RecordingReporter::default()))
        .await
        .expect_err("refused");

    assert_eq!(error.code(), "invalid_runtime_command");
    assert!(error.to_string().contains("valkey.network"), "{error}");
    assert!(runner.commands.lock().expect("commands").is_empty());
}

#[tokio::test]
async fn a_job_joins_the_store_network_of_the_live_deployment() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(
        FakeRunner::new(true)
            .with_reuse_image_labels(live_image_labels())
            .with_store_network("valkey", LOCAL_AGENT, STORE_SUBNET),
    );

    run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({ "valkey": store_attachment() })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("job");

    assert_eq!(
        networks_of(&find_command(&runner, is_job_run)),
        [PROJECT_NETWORK, STORE_NETWORK]
    );

    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true).with_reuse_image_labels(live_image_labels()));
    let error = run_job(
        runner.clone(),
        runtime_config(&temp),
        &job_command(json!({ "valkey": store_attachment() })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("no store network");
    assert_eq!(error.code(), "valkey_network_unavailable");
    assert_eq!(runner.count_commands(is_job_run), 0);
}

/// The project's route with `custom` after its own domain, as an earlier
/// command with custom domains wrote it.
fn serving_route_with(custom: &str) -> String {
    format!(
        "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT}.\nportfolio.run.sakala.localhost:80{custom} {{\n\treverse_proxy app:3000\n}}\n"
    )
}

fn site_line(route: &std::path::Path) -> String {
    fs::read_to_string(route)
        .expect("route")
        .lines()
        .nth(1)
        .expect("site address line")
        .to_owned()
}

#[tokio::test]
async fn a_deployment_serves_its_custom_domains_on_the_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let runner = Arc::new(FakeRunner::new(true));
    let config = runtime_config(&temp);
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner);
    let mut command = deploy_command("auto");
    command.payload["custom_domains"] = json!(["www.contoh.com", "contoh.com", "www.contoh.com"]);

    dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect("deployment with custom domains");

    assert_eq!(
        site_line(&route_path(&config, PROJECT)),
        "portfolio.run.sakala.localhost:80, contoh.com:80, www.contoh.com:80 {"
    );
}

#[tokio::test]
async fn a_deployment_without_the_list_keeps_the_custom_domains_of_the_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &serving_route_with(", www.contoh.com:80"));
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    dispatch(
        executor,
        &deploy_command("auto"),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("redeployment");

    assert_eq!(
        site_line(&route),
        "portfolio.run.sakala.localhost:80, www.contoh.com:80 {"
    );
}

#[tokio::test]
async fn an_invalid_custom_domain_fails_the_deployment_before_any_process_runs() {
    for domain in [
        "api.sakala.dev",
        "other.sakala.app",
        "10.0.0.1",
        "*.contoh.com",
        "www.contoh.com {",
    ] {
        let temp = TempDir::new().expect("temp directory should be available");
        let runner = Arc::new(FakeRunner::new(true));
        let executor = DockerRuntimeExecutor::with_runner(runtime_config(&temp), runner.clone());
        let mut command = deploy_command("auto");
        command.payload["custom_domains"] = json!([domain]);

        let error = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
            .await
            .expect_err("refused");

        assert_eq!(error.code(), "runtime_custom_domain_invalid", "{domain}");
        assert!(!error.to_string().contains('\n'), "{error}");
        assert!(runner.commands.lock().expect("command lock").is_empty());
    }
    let temp = TempDir::new().expect("temp directory should be available");
    let executor =
        DockerRuntimeExecutor::with_runner(runtime_config(&temp), Arc::new(FakeRunner::new(true)));
    let mut command = deploy_command("auto");
    command.payload["custom_domains"] = json!(
        (0..33)
            .map(|index| format!("d{index}.contoh.com"))
            .collect::<Vec<_>>()
    );
    let error = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect_err("too many");
    assert_eq!(error.code(), "runtime_custom_domain_invalid");
}

#[tokio::test]
async fn sleep_and_wake_keep_the_custom_domains_unless_the_command_names_them() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &serving_route_with(", www.contoh.com:80"));

    let sleeper = DockerRuntimeExecutor::with_runner(
        config.clone(),
        Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD)),
    );
    RuntimeExecutor::sleep_project(
        &sleeper,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep");
    let content = fs::read_to_string(&route).expect("route");
    assert!(content.contains("(sleeping)"), "{content}");
    assert_eq!(
        site_line(&route),
        "portfolio.run.sakala.localhost:80, www.contoh.com:80 {"
    );

    let waker = DockerRuntimeExecutor::with_runner(
        config.clone(),
        Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD)),
    );
    RuntimeExecutor::wake_project(
        &waker,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake");
    assert!(
        !fs::read_to_string(&route)
            .expect("route")
            .contains("(sleeping)")
    );
    assert_eq!(
        site_line(&route),
        "portfolio.run.sakala.localhost:80, www.contoh.com:80 {"
    );

    // A wake that carries the list replaces them.
    write_route(&config, PROJECT, &sleeping_route(PROJECT, DEPLOYMENT));
    let waker = DockerRuntimeExecutor::with_runner(
        config,
        Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD)),
    );
    RuntimeExecutor::wake_project(
        &waker,
        WorkloadLifecycleRequest {
            custom_domains: sakala_agent_protocol::RequestedCustomDomains::List(vec![
                "contoh.net".to_owned(),
            ]),
            ..lifecycle_request()
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("wake");
    assert_eq!(
        site_line(&route),
        "portfolio.run.sakala.localhost:80, contoh.net:80 {"
    );
}

#[tokio::test]
async fn a_sleep_with_a_custom_domain_the_node_refuses_leaves_the_project_running() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &serving_route_with(""));
    let before = fs::read_to_string(&route).expect("route");
    let runner = Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::sleep_project(
        &executor,
        WorkloadLifecycleRequest {
            custom_domains: sakala_agent_protocol::RequestedCustomDomains::List(vec![
                "portfolio.sakala.app".to_owned(),
            ]),
            ..lifecycle_request()
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("refused");

    assert_eq!(error.code(), "runtime_custom_domain_invalid");
    assert_eq!(fs::read_to_string(&route).expect("route"), before);
    assert!(
        command_position(&runner, |args| args.first().is_some_and(|a| a == "stop")).is_none(),
        "nothing was stopped"
    );
}

fn update_domains_command(payload: serde_json::Value) -> AgentCommand {
    AgentCommand {
        id: Uuid::new_v4(),
        command_type: CommandType::UpdateProjectDomains,
        status: CommandStatus::Pending,
        project_id: Some(Uuid::parse_str(PROJECT).expect("project UUID")),
        deployment_id: None,
        payload,
    }
}

#[tokio::test]
async fn update_project_domains_rewrites_the_route_without_touching_containers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let runner = Arc::new(FakeRunner::new(true));

    // Without a route there is nothing to change.
    let output = dispatch(
        DockerRuntimeExecutor::with_runner(config.clone(), runner.clone()),
        &update_domains_command(json!({ "custom_domains": ["www.contoh.com"] })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("no route");
    assert_eq!(
        output.result,
        json!({ "status": "no_route", "custom_domains": [] })
    );

    let route = write_route(&config, PROJECT, &serving_route_with(""));
    let reporter = Arc::new(RecordingReporter::default());
    let output = dispatch(
        DockerRuntimeExecutor::with_runner(config.clone(), runner.clone()),
        &update_domains_command(json!({ "custom_domains": ["www.contoh.com", "contoh.com"] })),
        Arc::clone(&reporter),
    )
    .await
    .expect("update");
    assert_eq!(
        output.result,
        json!({ "status": "updated", "custom_domains": ["contoh.com", "www.contoh.com"] })
    );
    assert_eq!(
        site_line(&route),
        "portfolio.run.sakala.localhost:80, contoh.com:80, www.contoh.com:80 {"
    );
    let event_types = reporter
        .events
        .lock()
        .expect("events")
        .iter()
        .map(|event| event.event_type.clone())
        .collect::<Vec<_>>();
    assert_eq!(event_types, ["workload.domains.updated"]);
    assert!(
        runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .all(|command| command.args.iter().any(|arg| arg == "caddy")),
        "only the router was validated and reloaded"
    );

    let output = dispatch(
        DockerRuntimeExecutor::with_runner(config.clone(), runner.clone()),
        &update_domains_command(json!({ "custom_domains": ["contoh.com", "www.contoh.com"] })),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("same list");
    assert_eq!(output.result["status"], "unchanged");

    for (payload, code) in [
        (json!({}), "invalid_runtime_command"),
        (
            json!({ "custom_domains": "contoh.com" }),
            "invalid_runtime_command",
        ),
        (
            json!({ "custom_domains": ["sakala.dev"] }),
            "runtime_custom_domain_invalid",
        ),
    ] {
        let error = dispatch(
            DockerRuntimeExecutor::with_runner(config.clone(), runner.clone()),
            &update_domains_command(payload.clone()),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("refused");
        assert_eq!(error.code(), code, "{payload}");
    }
    let mut without_project = update_domains_command(json!({ "custom_domains": [] }));
    without_project.project_id = None;
    let error = dispatch(
        DockerRuntimeExecutor::with_runner(config, runner),
        &without_project,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("refused");
    assert_eq!(error.code(), "invalid_runtime_command");
}

#[tokio::test]
async fn update_project_search_hidden_rewrites_the_route_without_touching_containers() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let runner = Arc::new(FakeRunner::new(true));
    let update = |hidden: bool| AgentCommand {
        command_type: CommandType::UpdateProjectSearchHidden,
        ..update_domains_command(json!({ "search_hidden": hidden }))
    };
    let run = async |hidden: bool| {
        let reporter = Arc::new(RecordingReporter::default());
        let output = dispatch(
            DockerRuntimeExecutor::with_runner(config.clone(), runner.clone()),
            &update(hidden),
            Arc::clone(&reporter),
        )
        .await
        .expect("update");
        let events = reporter
            .events
            .lock()
            .expect("events")
            .iter()
            .map(|event| event.event_type.clone())
            .collect::<Vec<_>>();
        (output.result, events)
    };

    assert_eq!(
        run(true).await,
        (
            json!({ "status": "no_route", "search_hidden": false }),
            vec![]
        )
    );

    let route = write_route(&config, PROJECT, &serving_route_with(""));
    let before = fs::read_to_string(&route).expect("route");
    let updated = vec!["workload.search_hidden.updated".to_owned()];
    assert_eq!(
        run(true).await,
        (
            json!({ "status": "updated", "search_hidden": true }),
            updated.clone()
        )
    );
    assert!(
        fs::read_to_string(&route)
            .expect("route")
            .ends_with("\n\theader X-Robots-Tag noindex\n}\n")
    );
    assert_eq!(
        run(true).await,
        (
            json!({ "status": "unchanged", "search_hidden": true }),
            vec![]
        )
    );
    assert_eq!(
        run(false).await,
        (
            json!({ "status": "updated", "search_hidden": false }),
            updated
        )
    );
    assert_eq!(fs::read_to_string(&route).expect("route"), before);
    assert!(
        runner
            .commands
            .lock()
            .expect("command lock")
            .iter()
            .all(|command| command.args.iter().any(|arg| arg == "caddy")),
        "only the router was validated and reloaded"
    );
}

#[tokio::test]
async fn every_command_that_writes_the_route_writes_search_hidden_into_it() {
    let hidden = |route: &std::path::Path| {
        fs::read_to_string(route)
            .expect("route")
            .ends_with("\n\theader X-Robots-Tag noindex\n}\n")
    };
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &serving_route_with(""));
    let sleeper = DockerRuntimeExecutor::with_runner(
        config.clone(),
        Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD)),
    );
    RuntimeExecutor::sleep_project(
        &sleeper,
        WorkloadLifecycleRequest {
            search_hidden: Some(true),
            ..lifecycle_request()
        },
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("sleep");
    assert!(hidden(&route));

    // A wake that says nothing keeps it; one that does changes it.
    for (requested, expected) in [(None, true), (Some(false), false)] {
        write_route(&config, PROJECT, &{
            let sleeping = sleeping_route(PROJECT, DEPLOYMENT);
            format!(
                "{}\n\theader X-Robots-Tag noindex\n}}\n",
                sleeping.strip_suffix("\n}\n").expect("site block")
            )
        });
        let waker = DockerRuntimeExecutor::with_runner(
            config.clone(),
            Arc::new(FakeRunner::new(true).with_docker_ps(EXITED_WORKLOAD)),
        );
        RuntimeExecutor::wake_project(
            &waker,
            WorkloadLifecycleRequest {
                search_hidden: requested,
                ..lifecycle_request()
            },
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("wake");
        assert_eq!(hidden(&route), expected, "{requested:?}");
    }

    // A restart, through the dispatcher so the payload is read too.
    for requested in [true, false] {
        let shown = serving_route_with("");
        let before = if requested {
            shown
        } else {
            format!(
                "{}\n\theader X-Robots-Tag noindex\n}}\n",
                shown.strip_suffix("\n}\n").expect("site block")
            )
        };
        write_route(&config, PROJECT, &before);
        assert_eq!(hidden(&route), !requested);
        let restart = AgentCommand {
            command_type: CommandType::RestartProject,
            deployment_id: Some(DEPLOYMENT.parse().expect("deployment")),
            ..update_domains_command(json!({ "search_hidden": requested }))
        };
        dispatch(
            DockerRuntimeExecutor::with_runner(
                config.clone(),
                Arc::new(FakeRunner::new(true).with_docker_ps(RUNNING_WORKLOAD)),
            ),
            &restart,
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("restart");
        assert_eq!(hidden(&route), requested);
    }

    let mut command = deploy_command("auto");
    command.payload["search_hidden"] = json!(true);
    dispatch(
        DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true))),
        &command,
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("deploy");
    assert!(hidden(&route));
}

#[tokio::test]
async fn a_custom_domain_another_project_serves_fails_the_deployment_before_the_build() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let other = Uuid::new_v4().to_string();
    write_route(
        &config,
        &other,
        &format!(
            "# Managed by sakala-agent for project {other} deployment {DEPLOYMENT}.\nother.run.sakala.localhost:80, www.contoh.com:80 {{\n\treverse_proxy app:3000\n}}\n"
        ),
    );
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());
    let mut command = deploy_command("auto");
    command.payload["custom_domains"] = json!(["www.contoh.com"]);

    let error = dispatch(executor, &command, Arc::new(RecordingReporter::default()))
        .await
        .expect_err("taken");

    assert_eq!(error.code(), "runtime_custom_domain_taken");
    assert!(!error.to_string().contains(&other), "{error}");
    assert!(runner.commands.lock().expect("command lock").is_empty());
    assert!(!route_path(&config, PROJECT).exists());
}

/// What a deployment did, with the temporary directory written as `<temp>`
/// so two runs in different directories compare.
struct DeploymentTrace {
    commands: Vec<String>,
    route: String,
    result: serde_json::Value,
    events: Vec<String>,
}

async fn trace_deployment(
    static_files_configured: bool,
    payload_static_files: Option<serde_json::Value>,
) -> DeploymentTrace {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    if static_files_configured {
        config.static_files = Some(sakala_agent_runtime::static_files::StaticFilesConfig {
            host_dir: temp.path().join("static"),
            router_dir: "/srv/sakala-static".into(),
            limits: sakala_agent_runtime::static_files::ExtractLimits {
                max_bytes: 1_024,
                max_entries: 16,
            },
        });
    }
    let runner = Arc::new(FakeRunner::new(true));
    let reporter = Arc::new(RecordingReporter::default());
    let executor = DockerRuntimeExecutor::with_runner(config.clone(), runner.clone());
    let mut command = deploy_command("auto");
    if let Some(value) = payload_static_files {
        command.payload["static_files"] = value;
    }
    let output = dispatch(executor, &command, Arc::clone(&reporter))
        .await
        .expect("deployment should complete");
    let temp_path = temp.path().display().to_string();
    // A log follower is spawned, so it may or may not have run yet.
    let commands = runner
        .commands
        .lock()
        .expect("command lock")
        .iter()
        .filter(|command| !is_log_follower(command))
        .map(|command| {
            format!(
                "{} {}",
                command.program,
                command
                    .args
                    .iter()
                    .map(|argument| {
                        without_build_directory_id(
                            &argument.to_string_lossy().replace(&temp_path, "<temp>"),
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
        .collect();
    let route = fs::read_to_string(route_path(&config, PROJECT)).expect("route");
    let events = reporter
        .events
        .lock()
        .expect("events")
        .iter()
        .map(|event| event.event_type.clone())
        .collect();
    DeploymentTrace {
        commands,
        route,
        result: output.result,
        events,
    }
}

/// The Dockerfile build directory is named after a fresh UUID per build.
fn without_build_directory_id(argument: &str) -> String {
    const PREFIX: &str = "/dockerfile-";
    const UUID_LENGTH: usize = 36;
    match argument.find(PREFIX) {
        Some(start) if argument.len() >= start + PREFIX.len() + UUID_LENGTH => format!(
            "{}{PREFIX}<id>{}",
            &argument[..start],
            &argument[start + PREFIX.len() + UUID_LENGTH..]
        ),
        _ => argument.to_owned(),
    }
}

/// With static files off on the node, or not asked for, a deployment runs
/// exactly the commands, writes exactly the route, and reports exactly the
/// result it did before static files existed. Only a payload that asks for
/// them gets `serving` back, and it says `container`.
#[tokio::test]
async fn static_files_off_or_not_asked_for_deploy_exactly_as_before() {
    let before = trace_deployment(false, None).await;
    assert!(before.result.get("serving").is_none());
    for (configured, asked) in [
        (true, None),
        (true, Some(json!(false))),
        (false, Some(json!(false))),
        (false, Some(json!("yes"))),
        (false, Some(serde_json::Value::Null)),
    ] {
        let trace = trace_deployment(configured, asked.clone()).await;
        assert_eq!(trace.commands, before.commands, "{configured} {asked:?}");
        assert_eq!(trace.route, before.route, "{configured} {asked:?}");
        assert_eq!(trace.result, before.result, "{configured} {asked:?}");
        assert_eq!(trace.events, before.events, "{configured} {asked:?}");
    }
    // Asked for on a node that serves no static files, or whose preflight has
    // not passed yet: the same deployment, and the result says so.
    for configured in [false, true] {
        let trace = trace_deployment(configured, Some(json!(true))).await;
        assert_eq!(trace.commands, before.commands, "{configured}");
        assert_eq!(trace.route, before.route, "{configured}");
        assert_eq!(trace.events, before.events, "{configured}");
        let mut expected = before.result.clone();
        expected["serving"] = json!("container");
        assert_eq!(trace.result, expected, "{configured}");
    }
}

fn files_route_content() -> String {
    format!(
        "# Managed by sakala-agent for project {PROJECT} deployment {DEPLOYMENT} (files).\n\
         portfolio.run.sakala.localhost:80 {{\n\
         \t# Image sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\
         \troot * /srv/sakala-static/{PROJECT}/{DEPLOYMENT}\n\
         \trespond /health 200\n\
         }}\n"
    )
}

#[tokio::test]
async fn a_project_served_as_files_refuses_to_sleep_and_keeps_its_route() {
    let temp = TempDir::new().expect("temp directory should be available");
    let config = runtime_config(&temp);
    let route = write_route(&config, PROJECT, &files_route_content());
    let runner = Arc::new(FakeRunner::new(true));
    let executor = DockerRuntimeExecutor::with_runner(config, runner.clone());

    let error = RuntimeExecutor::sleep_project(
        &executor,
        sleep_request(SleepingPage::Waking),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect_err("a site served as files never sleeps");

    assert_eq!(error.code(), "static_files_never_sleep");
    assert_eq!(
        fs::read_to_string(route).expect("route"),
        files_route_content()
    );
    assert!(
        runner.commands.lock().expect("command lock").is_empty(),
        "nothing is stopped or reloaded"
    );
}

#[tokio::test]
async fn stopping_a_project_served_as_files_removes_its_route_and_folders() {
    let temp = TempDir::new().expect("temp directory should be available");
    let mut config = runtime_config(&temp);
    let static_dir = temp.path().join("static");
    config.static_files = Some(sakala_agent_runtime::static_files::StaticFilesConfig {
        host_dir: static_dir.clone(),
        router_dir: "/srv/sakala-static".into(),
        limits: sakala_agent_runtime::static_files::ExtractLimits {
            max_bytes: 1_024,
            max_entries: 16,
        },
    });
    let route = write_route(&config, PROJECT, &files_route_content());
    let site = static_dir.join(PROJECT).join(DEPLOYMENT);
    fs::create_dir_all(&site).expect("site");
    fs::write(site.join("index.html"), "home").expect("index");
    let executor = DockerRuntimeExecutor::with_runner(config, Arc::new(FakeRunner::new(true)));

    let output = RuntimeExecutor::stop_project(
        &executor,
        lifecycle_request(),
        Arc::new(RecordingReporter::default()),
    )
    .await
    .expect("stop should succeed");

    assert_eq!(output.result["status"], "already_stopped");
    assert!(!route.exists());
    assert!(!static_dir.join(PROJECT).exists());
}
