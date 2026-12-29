use std::sync::{Arc, RwLock};

use anyhow::Context;
use sakala_agent_core::{
    AgentMode, NodeLifecycle,
    api::ApiClient,
    heartbeat,
    ports::{
        DatabaseAdmin, DatabaseExporter, ObjectStorageAdmin, RuntimeExecutor,
        RuntimePreflightReport, RuntimeReconciliationReport, RuntimeReporterFactory, ValkeyAdmin,
    },
    reporting::ApiRuntimeReporterFactory,
    scheduler,
};
use sakala_agent_protocol::STATIC_FILES_CAPABILITY;
use sakala_agent_runtime::{
    DockerRuntimeExecutor, NoopRuntimeExecutor,
    database::PostgresDatabaseAdmin,
    database_export::{PgDumpExporter, remove_export_leftovers},
    object_storage::RcObjectStorageAdmin,
    static_files::PREFLIGHT_CHECK as STATIC_FILES_PREFLIGHT_CHECK,
    valkey::DockerValkeyAdmin,
};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{AppConfig, RuntimeDriver};

/// How often the router is reconnected to project networks it lost, which is
/// how long project routes can fail after its container is recreated.
const PROJECT_NETWORK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

pub async fn run(mut config: AppConfig) -> anyhow::Result<()> {
    info!(
        agent_id = %config.agent.agent_id,
        mode = %config.agent.mode,
        api_url = %config.agent.api_url,
        public_api_url = %config.docker_runtime.public_api_url,
        public_console_url = config.docker_runtime.public_console_url.as_deref().unwrap_or(""),
        runtime_network = %config.agent.runtime_network,
        runtime_driver = %config.runtime_driver,
        "starting Sakala agent"
    );
    for setting in &config.ignored_settings {
        warn!(
            setting,
            "configuration setting is no longer used and is ignored"
        );
    }

    let client = match config.agent.mode {
        AgentMode::Local => None,
        AgentMode::Connected => Some(ApiClient::from_config(&config.agent)?),
    };
    let minimum_workspace_free_bytes = config.docker_runtime.min_workspace_free_bytes;
    let max_traffic_items = config.docker_runtime.max_active_containers as usize;
    // One entry per container: every replica of every running deployment, as
    // many as the node could run if each project used its maximum replicas.
    let max_metric_items =
        max_traffic_items.saturating_mul(config.docker_runtime.max_replicas_per_project as usize);
    let reconciliation = Arc::new(RwLock::new(RuntimeReconciliationReport::default()));
    // Log followers report under the command that deployed their container,
    // through reporters core makes, also after this process restarted.
    let reporter_factory = client.clone().map(|client| {
        Arc::new(ApiRuntimeReporterFactory::new(client)) as Arc<dyn RuntimeReporterFactory>
    });
    let runtime: Arc<dyn RuntimeExecutor> = match config.runtime_driver {
        RuntimeDriver::Noop => Arc::new(NoopRuntimeExecutor),
        RuntimeDriver::Docker => {
            let executor = DockerRuntimeExecutor::new(config.docker_runtime);
            Arc::new(match &reporter_factory {
                Some(factory) => executor.with_reporter_factory(Arc::clone(factory)),
                None => executor,
            })
        }
    };
    let preflight = runtime
        .preflight()
        .await
        .context("runtime preflight failed")?;
    log_preflight(&preflight);
    if preflight.has_fatal_failure() {
        anyhow::bail!("runtime preflight found one or more fatal dependency failures");
    }
    if !static_files_ready(&preflight) {
        let advertised = config.agent.capabilities.len();
        config
            .agent
            .capabilities
            .retain(|capability| capability != STATIC_FILES_CAPABILITY);
        if config.agent.capabilities.len() != advertised {
            warn!(
                capability = STATIC_FILES_CAPABILITY,
                "static files are configured but the router cannot read them; every site runs as a container"
            );
        }
    }
    if config.database_exports.is_none()
        && let Some(database) = &config.database
    {
        // In the background: the instance may still be starting.
        tokio::spawn(remove_export_leftovers(database.admin.clone()));
    }
    let database = config.database.map(|database| {
        let admin: Arc<dyn DatabaseAdmin> = Arc::new(PostgresDatabaseAdmin::new(database.admin));
        (admin, database.endpoint)
    });
    if let Some((admin, endpoint)) = &database {
        // Not fatal: the instance may still be starting. The node reports
        // `degraded` and database commands fail until it answers.
        match admin.check().await {
            Ok(()) => info!(
                endpoint_host = %endpoint.host,
                endpoint_port = endpoint.port,
                "managed PostgreSQL instance is reachable as superuser"
            ),
            Err(error) => warn!(
                error_code = error.code(),
                %error,
                "managed PostgreSQL instance is not ready; database commands fail until it is"
            ),
        }
    }
    let object_storage = config.object_storage.map(|object_storage| {
        let admin: Arc<dyn ObjectStorageAdmin> =
            Arc::new(RcObjectStorageAdmin::new(object_storage.admin));
        (admin, object_storage.identity)
    });
    if let Some((admin, identity)) = &object_storage {
        // Not fatal: the instance may still be starting. The node reports
        // `degraded` and bucket commands fail until it answers.
        match admin.check().await {
            Ok(()) => info!(
                endpoint = %identity.endpoint,
                region = %identity.region,
                capacity_mb = identity.capacity_mb,
                "managed object storage instance is reachable"
            ),
            Err(error) => warn!(
                error_code = error.code(),
                %error,
                "managed object storage instance is not ready; bucket commands fail until it is"
            ),
        }
    }
    let valkey = config.valkey.map(|valkey| {
        let capacity_mb = valkey.total_memory_mb;
        let admin: Arc<dyn ValkeyAdmin> = Arc::new(DockerValkeyAdmin::new(valkey));
        (admin, capacity_mb)
    });
    if let Some((admin, _)) = &valkey {
        // Not fatal: Docker may still be starting. The node reports
        // `degraded` while the stores cannot be read.
        if let Err(error) = admin.check().await {
            warn!(
                error_code = error.code(),
                %error,
                "managed Valkey role is not ready; Valkey commands fail until it is"
            );
        }
    }
    let startup_reconciliation_at = time::OffsetDateTime::now_utc();
    match runtime.recover(reporter_factory).await {
        Ok(report) => {
            if let Ok(mut snapshot) = reconciliation.write() {
                *snapshot = report.clone();
            }
            info!(
                inspected_containers = report.inspected_containers,
                discovered_workloads = report.workloads.len(),
                sleeping_workloads = report.sleeping_workloads.len(),
                orphaned_containers = report.orphans.len(),
                cleaned_workspaces = report.cleaned_workspaces,
                reattached_log_followers = report.reattached_log_followers,
                recovered_execution_records = report.recovered_execution_records,
                compatibility_issues = report.compatibility_issues.len(),
                "runtime reconciliation scan completed"
            );
            for orphan in report.orphans {
                warn!(
                    container_id = %orphan.container_id,
                    project_id = ?orphan.project_id,
                    reason = %orphan.reason,
                    "orphaned Sakala container detected; automatic deletion is disabled"
                );
            }
        }
        Err(error) => warn!(%error, "runtime reconciliation scan failed"),
    }
    match runtime.health_snapshot().await {
        Ok(snapshots) => {
            let unhealthy = snapshots.iter().filter(|snapshot| !snapshot.ready).count();
            info!(
                inspected_workloads = snapshots.len(),
                unhealthy_workloads = unhealthy,
                "startup workload health verification completed"
            );
            for snapshot in snapshots.into_iter().filter(|snapshot| !snapshot.ready) {
                warn!(
                    container_id = %snapshot.workload.container_id,
                    project_id = %snapshot.workload.project_id,
                    deployment_id = %snapshot.workload.deployment_id,
                    status = %snapshot.workload.status,
                    reason = ?snapshot.reason,
                    "recovered workload is not ready"
                );
            }
        }
        Err(error) => warn!(%error, "startup workload health verification failed"),
    }
    let desired_lifecycle = match &client {
        Some(client) => client
            .node_lifecycle()
            .await
            .context("failed to restore authoritative node lifecycle state")?
            .desired_state
            .into(),
        None => sakala_agent_core::NodeLifecycleState::Active,
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let node_lifecycle = Arc::new(NodeLifecycle::with_state(desired_lifecycle));
    let scheduler_metrics = Arc::new(scheduler::metrics::SchedulerMetrics::default());

    let runtime_health_task = tokio::spawn(sakala_agent_core::health::worker::run(
        Arc::clone(&runtime),
        config.agent.agent_id.clone(),
        config.runtime_health_interval,
        shutdown_rx.clone(),
    ));
    let image_gc_task = tokio::spawn(sakala_agent_core::image_gc::worker::run(
        Arc::clone(&runtime),
        config.image_gc_interval,
        Arc::clone(&scheduler_metrics),
        shutdown_rx.clone(),
    ));
    let network_task = tokio::spawn(sakala_agent_core::networks::worker::run(
        Arc::clone(&runtime),
        valkey.as_ref().map(|(admin, _)| Arc::clone(admin)),
        PROJECT_NETWORK_INTERVAL,
        Arc::clone(&scheduler_metrics),
        shutdown_rx.clone(),
    ));
    let probe_rounds = config
        .workload_probe_interval
        .map(|_| Arc::new(sakala_agent_core::probes::ProbeRounds::default()));
    let probe_task = config
        .workload_probe_interval
        .zip(probe_rounds.clone())
        .map(|(interval, rounds)| {
            tokio::spawn(sakala_agent_core::probes::worker::run(
                Arc::clone(&runtime),
                interval,
                rounds,
                shutdown_rx.clone(),
            ))
        });
    let database_exporter = config.database_exports.map(|exports| {
        let exporter: Arc<dyn DatabaseExporter> = Arc::new(PgDumpExporter::new(exports));
        let readiness = Arc::new(sakala_agent_core::database_exports::ExportReadiness::default());
        (exporter, readiness)
    });
    let export_task = database_exporter.as_ref().map(|(exporter, readiness)| {
        tokio::spawn(sakala_agent_core::database_exports::worker::run(
            Arc::clone(exporter),
            Arc::clone(readiness),
            shutdown_rx.clone(),
        ))
    });
    let heartbeat_task = tokio::spawn(heartbeat::worker::run(
        config.agent.clone(),
        client.clone(),
        heartbeat::worker::HeartbeatRuntimeContext {
            node_lifecycle: Arc::clone(&node_lifecycle),
            runtime_driver: config.runtime_driver.to_string(),
            runtime: Arc::clone(&runtime),
            scheduler_metrics: Arc::clone(&scheduler_metrics),
            reconciliation: Arc::clone(&reconciliation),
            startup_reconciliation_at,
            minimum_workspace_free_bytes,
            max_traffic_items,
            metrics: (config.runtime_driver == RuntimeDriver::Docker).then(|| {
                heartbeat::metrics::WorkloadMetricsSampler::new(
                    config.metrics_interval,
                    max_metric_items,
                )
            }),
            probes: probe_rounds,
            egress: config
                .egress_summary_file
                .map(heartbeat::egress::EgressHeartbeat::new),
            database: database.as_ref().map(|(admin, endpoint)| {
                heartbeat::databases::DatabaseHeartbeat::new(Arc::clone(admin), endpoint.clone())
            }),
            object_storage: object_storage.as_ref().map(|(admin, identity)| {
                heartbeat::object_storage::ObjectStorageHeartbeat::new(
                    Arc::clone(admin),
                    identity.clone(),
                )
            }),
            valkey: valkey.as_ref().map(|(admin, capacity_mb)| {
                heartbeat::valkey::ValkeyHeartbeat::new(Arc::clone(admin), *capacity_mb)
            }),
            database_exports: database_exporter
                .as_ref()
                .map(|(_, readiness)| Arc::clone(readiness)),
        },
        shutdown_rx.clone(),
    ));
    let poller_task = tokio::spawn(scheduler::poller::run(
        config.agent,
        client,
        Arc::clone(&runtime),
        node_lifecycle,
        scheduler_metrics,
        scheduler::poller::ResourceAdmins {
            database: database.map(|(admin, _)| admin),
            object_storage: object_storage.map(|(admin, _)| admin),
            valkey: valkey.map(|(admin, _)| admin),
            database_exporter: database_exporter.map(|(exporter, _)| exporter),
        },
        shutdown_rx,
    ));

    tokio::signal::ctrl_c()
        .await
        .context("failed to listen for Ctrl+C")?;
    info!("shutdown signal received");
    shutdown_tx
        .send(true)
        .context("failed to notify agent workers of shutdown")?;

    heartbeat_task
        .await
        .context("heartbeat worker task failed")?;
    poller_task.await.context("command poller task failed")?;
    runtime_health_task
        .await
        .context("runtime health worker task failed")?;
    image_gc_task.await.context("image GC worker task failed")?;
    network_task
        .await
        .context("project network worker task failed")?;
    if let Some(probe_task) = probe_task {
        probe_task
            .await
            .context("uptime probe worker task failed")?;
    }
    if let Some(export_task) = export_task {
        export_task
            .await
            .context("database export worker task failed")?;
    }
    runtime
        .shutdown()
        .await
        .context("failed to shut down runtime background tasks")?;
    info!("Sakala agent shutdown complete");

    Ok(())
}

/// Whether the preflight found that the router serves the static files
/// folder. A node without static files has no such check.
fn static_files_ready(report: &RuntimePreflightReport) -> bool {
    report
        .checks
        .iter()
        .any(|check| check.name == STATIC_FILES_PREFLIGHT_CHECK && check.ready)
}

fn log_preflight(report: &RuntimePreflightReport) {
    for check in &report.checks {
        if check.ready {
            info!(check = %check.name, detail = %check.detail, "runtime preflight check passed");
        } else if check.fatal {
            warn!(check = %check.name, detail = %check.detail, "runtime preflight check failed");
        } else {
            warn!(check = %check.name, detail = %check.detail, "runtime preflight warning");
        }
    }
}

#[cfg(test)]
mod tests {
    use sakala_agent_core::ports::RuntimePreflightCheck;

    use super::*;

    fn report(checks: &[(&str, bool)]) -> RuntimePreflightReport {
        RuntimePreflightReport {
            checks: checks
                .iter()
                .map(|(name, ready)| RuntimePreflightCheck {
                    name: (*name).to_owned(),
                    fatal: false,
                    ready: *ready,
                    detail: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn static_files_are_ready_only_when_their_check_passed() {
        assert!(static_files_ready(&report(&[
            ("docker", true),
            (STATIC_FILES_PREFLIGHT_CHECK, true)
        ])));
        assert!(!static_files_ready(&report(&[(
            STATIC_FILES_PREFLIGHT_CHECK,
            false
        )])));
        assert!(!static_files_ready(&report(&[("docker", true)])));
    }
}
