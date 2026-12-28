use std::{net::Ipv4Addr, num::NonZeroU32, sync::Arc, time::Duration};

use async_trait::async_trait;
use ipnet::Ipv4Net;
use sakala_agent_protocol::{
    CrashedWorkloadDetail, DeployProjectPayload, DeploymentEvent, DeploymentLog,
    DesiredWorkloadState, InspectProjectPayload, LogBounds, ReconcileWorkloadAction,
    RequestedCustomDomains, RunJobPayload, RuntimeCleanupTarget, SleepingPage, WorkloadMetrics,
    WorkloadProbe, WorkloadTraffic,
};
use serde_json::Value;
use thiserror::Error;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::RepositoryCredential;
use crate::logs::redactor::ValueRedactor;

/// One bridge network of the node. A project's network that this agent does not
/// manage is not listed, so its addresses have no known owner.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeNetwork {
    /// `None` for a network that is not a project's, such as the router's.
    pub project_id: Option<Uuid>,
    /// Docker hands the addresses of a removed network to the next one, so
    /// nothing before this moment belongs to it.
    pub created_at: OffsetDateTime,
    pub subnets: Vec<Ipv4Net>,
    /// Who holds which address now. Only listed for a project's network.
    pub holders: Vec<AddressHolder>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddressHolder {
    pub address: Ipv4Addr,
    pub owner: AddressOwner,
}

/// Who an address on a project's network belongs to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AddressOwner {
    /// A web replica or a worker of the project.
    Workload(WorkloadAddress),
    /// Another container of the project, such as a release command or a job.
    Project,
    /// The router, or another container that is not the project's.
    Platform,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkloadAddress {
    pub deployment_id: Uuid,
    pub replica: u32,
    /// The worker process, `None` for a web replica.
    pub process: Option<String>,
    /// A container that stops gives its address back, so nothing before this
    /// moment is certain to be this container's.
    pub started_at: OffsetDateTime,
}

#[derive(Clone, Debug)]
pub struct InspectProjectRequest {
    pub command_id: Uuid,
    pub payload: InspectProjectPayload,
    pub repository_credential: Option<RepositoryCredential>,
    pub cancellation: CancellationToken,
}

#[derive(Clone, Debug)]
pub struct DeployProjectRequest {
    pub command_id: Uuid,
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    pub payload: DeployProjectPayload,
    pub repository_credential: Option<RepositoryCredential>,
    pub cancellation: CancellationToken,
}

/// How long a `RunJob` has from the start of its execution until its
/// container runs: the image lookup, the wait for admission, and
/// `docker run`. The job's own `timeout_seconds` only starts once the
/// container runs. On staging (gVisor, two loaded vCPUs) this took 13 to 20
/// seconds on 2026-11-24.
pub const JOB_START_BUDGET: Duration = Duration::from_secs(45);

/// How long a `RunJob` has once its container ended or its timeout passed:
/// reading how it ended, a short wait for the removal of its container, and
/// returning the outcome. A removal that takes longer goes on in the
/// background, so it never replaces the job's own outcome.
pub const JOB_END_BUDGET: Duration = Duration::from_secs(15);

/// One run of a project command in a container of its live image.
#[derive(Clone, Debug)]
pub struct RunJobRequest {
    pub command_id: Uuid,
    pub project_id: Uuid,
    /// The live deployment, whose image and settings the job runs with.
    pub deployment_id: Uuid,
    pub payload: RunJobPayload,
    pub cancellation: CancellationToken,
}

/// Lifecycle request identified exclusively by the command record.
#[derive(Clone, Debug)]
pub struct WorkloadLifecycleRequest {
    pub command_id: Uuid,
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    /// Only `StopProject` reads it: once the containers are gone, every image
    /// of the project is removed as well. Set when the project was deleted.
    pub remove_images: bool,
    /// Only `SleepProject` reads it: the page the project's domain shows while
    /// it sleeps.
    pub sleeping_page: SleepingPage,
    /// `WakeProject`, `RestartProject`, and `SleepProject` read it: the custom
    /// domains the route they write serves. Absent keeps the route's own.
    pub custom_domains: RequestedCustomDomains,
    /// The same commands read it: whether the route they write sends
    /// `X-Robots-Tag: noindex`. `None` keeps what the route has.
    pub search_hidden: Option<bool>,
    pub cancellation: CancellationToken,
}

/// `UpdateProjectDomains`: the project's complete list of custom domains.
/// Applies to the project's route whatever deployment it serves, because the
/// domains belong to the project, so the command record's `deployment_id` is
/// optional and not matched.
#[derive(Clone, Debug)]
pub struct UpdateProjectDomainsRequest {
    pub command_id: Uuid,
    pub project_id: Uuid,
    pub custom_domains: Vec<String>,
    pub cancellation: CancellationToken,
}

/// `UpdateProjectSearchHidden`: whether the project's route sends
/// `X-Robots-Tag: noindex`. Like [`UpdateProjectDomainsRequest`], it applies
/// to the project's route whatever deployment it serves.
#[derive(Clone, Debug)]
pub struct UpdateProjectSearchHiddenRequest {
    pub command_id: Uuid,
    pub project_id: Uuid,
    pub search_hidden: bool,
    pub cancellation: CancellationToken,
}

/// What one image garbage collection removed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeImageCleanup {
    pub removed_images: u64,
    /// Docker's sizes of the removed images added up. Layers shared with
    /// images that remain are counted too, so this is an upper bound.
    pub reclaimed_bytes: u64,
}

/// What one project network reconciliation changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeNetworkReconciliation {
    /// Project networks removed because no container used them.
    pub removed: usize,
    /// Project networks the router was connected to again.
    pub router_attached: usize,
}

#[derive(Clone)]
pub struct ReconcileWorkloadRequest {
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    pub desired_state: DesiredWorkloadState,
    pub actions: Vec<ReconcileWorkloadAction>,
    pub cancellation: CancellationToken,
    /// Source of reporters bound to the workload's original `DeployProject`
    /// command. A restarted log follower must report under that identity:
    /// the control plane only accepts post-terminal logs for `DeployProject`,
    /// so a follower attached to the reconcile command would be rejected as
    /// soon as the reconcile command completes.
    pub reporter_factory: Option<Arc<dyn RuntimeReporterFactory>>,
}

impl std::fmt::Debug for ReconcileWorkloadRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReconcileWorkloadRequest")
            .field("project_id", &self.project_id)
            .field("deployment_id", &self.deployment_id)
            .field("desired_state", &self.desired_state)
            .field("actions", &self.actions)
            .field("reporter_factory", &self.reporter_factory.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct CleanupRuntimeRequest {
    pub command_id: Uuid,
    pub approved: bool,
    pub targets: Vec<RuntimeCleanupTarget>,
    pub cancellation: CancellationToken,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommandOutput {
    pub result: Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeOrphan {
    pub container_id: String,
    pub project_id: Option<Uuid>,
    /// Lets a sleeping route of an exited workload stay attributable to it.
    /// Not part of the heartbeat wire shape.
    pub deployment_id: Option<Uuid>,
    pub reason: String,
}

/// A Sakala-owned route file that no longer maps to any discovered workload.
/// This is a reconciliation finding, not authorization to delete the file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeStaleRoute {
    pub path: String,
    pub project_id: Uuid,
    pub deployment_id: Option<Uuid>,
}

/// A dangling Sakala-managed image discovered before an approved/local GC pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeStaleImage {
    pub image_id: String,
    pub project_id: Option<Uuid>,
    pub deployment_id: Option<Uuid>,
}

/// Managed runtime object created by an older Agent whose labels are not
/// sufficient for current recovery/lifecycle behavior.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeCompatibilityIssue {
    pub container_id: String,
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeWorkload {
    pub container_id: String,
    pub project_id: Uuid,
    pub deployment_id: Uuid,
    pub status: String,
}

/// Snapshot kesehatan workload yang dikumpulkan Agent dari runtime lokal.
///
/// Snapshot ini sengaja tidak memakai payload control-plane. Pelaporan ke API
/// akan ditambahkan setelah kontrak health lifecycle disepakati.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeHealthSnapshot {
    pub workload: RuntimeWorkload,
    pub ready: bool,
    pub reason: Option<String>,
    /// How many replicas the workload's deployment was started with. One for a
    /// deployment without replicas, and for a workload of an older Agent. For a
    /// worker, the replicas of its process.
    pub desired_replicas: NonZeroU32,
    /// The worker process the container runs, `None` for the web process.
    pub process: Option<String>,
}

/// What one pass over the replicas of running deployments changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RuntimeReplicaRestoration {
    /// Stopped replicas started again.
    pub restored: usize,
    /// Restore attempts that failed, for example because the node was full.
    pub failed: usize,
}

/// Kapasitas workload yang diketahui runtime lokal saat snapshot diambil.
///
/// Nilai `None` berarti driver tidak dapat menentukan kapasitas dengan aman;
/// control plane tidak boleh menganggapnya sebagai kapasitas tanpa batas.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuntimeCapacity {
    pub active_workloads: Option<usize>,
    pub stopped_workloads: Option<usize>,
    pub maximum_active_workloads: Option<usize>,
    pub active_builds: Option<usize>,
    pub maximum_concurrent_builds: Option<usize>,
    /// The most replicas one deployment may ask for on this node. `None` when
    /// the driver cannot run replicas.
    pub maximum_replicas_per_project: Option<u32>,
}

/// Host/runtime telemetry gathered by the injected runtime adapter.
/// Core serializes this snapshot but never executes host commands directly.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NodeTelemetry {
    pub hostname: Option<String>,
    pub uptime_seconds: Option<u64>,
    pub cpu_total: Option<usize>,
    pub cpu_load_1m: Option<f64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    pub disk_total_bytes: Option<u64>,
    pub disk_available_bytes: Option<u64>,
    pub workspace_used_bytes: Option<u64>,
    pub runtime_operational: Option<bool>,
    pub runtime_dependencies: Value,
}

impl RuntimeCapacity {
    #[must_use]
    pub fn available_workload_slots(&self) -> Option<usize> {
        self.maximum_active_workloads
            .zip(self.active_workloads)
            .map(|(maximum, active)| maximum.saturating_sub(active))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuntimeReconciliationReport {
    pub inspected_containers: usize,
    pub cleaned_workspaces: usize,
    pub reclaimed_image_bytes: u64,
    pub workloads: Vec<RuntimeWorkload>,
    /// Stopped containers of a sleeping project: the deployment its sleeping
    /// route names. Kept on purpose so a wake can start them again, so they are
    /// neither active workloads nor orphans.
    pub sleeping_workloads: Vec<RuntimeWorkload>,
    pub orphans: Vec<RuntimeOrphan>,
    pub stale_routes: Vec<RuntimeStaleRoute>,
    pub stale_images: Vec<RuntimeStaleImage>,
    pub reattached_log_followers: usize,
    pub recovered_execution_records: usize,
    pub compatibility_issues: Vec<RuntimeCompatibilityIssue>,
}

/// Result of a local runtime dependency check performed before command polling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimePreflightCheck {
    pub name: String,
    pub fatal: bool,
    pub ready: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RuntimePreflightReport {
    pub checks: Vec<RuntimePreflightCheck>,
}

impl RuntimePreflightReport {
    #[must_use]
    pub fn has_fatal_failure(&self) -> bool {
        self.checks.iter().any(|check| check.fatal && !check.ready)
    }
}

impl CommandOutput {
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_result(result: Value) -> Self {
        Self { result }
    }
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct RuntimeExecutionError {
    code: String,
    message: String,
}

impl RuntimeExecutionError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    #[must_use]
    pub fn reporting(message: impl Into<String>) -> Self {
        Self::new("runtime_reporting_failed", message)
    }

    #[must_use]
    pub fn invalid_command(message: impl Into<String>) -> Self {
        Self::new("invalid_runtime_command", message)
    }

    #[must_use]
    pub fn unsupported_command(message: impl Into<String>) -> Self {
        Self::new("unsupported_runtime_command", message)
    }

    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }
}

#[async_trait]
pub trait RuntimeReporter: Send + Sync {
    /// Reports one timeline event. Implementations may retry and may give an
    /// undeliverable event up without an error; a returned error means the
    /// control plane no longer accepts reports for this command, so the work
    /// it describes should stop.
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError>;

    /// Queues one log line. Implementations may batch delivery; a returned
    /// error means the line (or an earlier buffered batch) could not be
    /// delivered and further delivery for this command should stop.
    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError>;

    /// Delivers any buffered log lines. Core calls this before the terminal
    /// `complete`/`fail` transition so the control plane timeline is complete.
    async fn flush(&self) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    /// Marks the irreversible runtime cutover. Core uses this signal to avoid
    /// turning an already-live deployment into a timeout failure.
    fn mark_deployment_committed(&self, _output: CommandOutput) {}

    #[must_use]
    fn deployment_committed(&self) -> bool {
        false
    }

    /// Returns the terminal output captured at cutover when finalization must
    /// be deferred to an explicit control-plane repair after its bounded grace.
    #[must_use]
    fn committed_output(&self) -> Option<CommandOutput> {
        None
    }

    /// A reporter of the same command for the output of one worker process,
    /// with a log byte budget of its own, so a chatty worker cannot use up the
    /// budget the deployment's own lines need. It marks every line with
    /// `process`. `None` when this reporter has no such thing; use
    /// [`process_reporter`], which then marks the lines of this one.
    fn for_process(&self, _process: &str) -> Option<Arc<dyn RuntimeReporter>> {
        None
    }
}

/// The reporter for the output of worker `process`: the reporter's own
/// [`RuntimeReporter::for_process`], or one that marks the lines with
/// `process` and passes them on, sharing the budget.
#[must_use]
pub fn process_reporter(
    reporter: &Arc<dyn RuntimeReporter>,
    process: &str,
) -> Arc<dyn RuntimeReporter> {
    reporter.for_process(process).unwrap_or_else(|| {
        Arc::new(ProcessLogReporter {
            inner: Arc::clone(reporter),
            process: process.to_owned(),
        })
    })
}

/// Marks the log lines of one process and passes everything on.
struct ProcessLogReporter {
    inner: Arc<dyn RuntimeReporter>,
    process: String,
}

#[async_trait]
impl RuntimeReporter for ProcessLogReporter {
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        self.inner.event(event).await
    }

    async fn log(&self, mut log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        log.process.get_or_insert_with(|| self.process.clone());
        self.inner.log(log).await
    }

    async fn flush(&self) -> Result<(), RuntimeExecutionError> {
        self.inner.flush().await
    }
}

/// Creates the reporter of one running container's log follower, under the
/// `DeployProject` command that started the container. Each follower gets its
/// own, with the budget `log_bounds` describes for runtime lines (see
/// `LogBounds::runtime_max_bytes_per_day`).
///
/// The runtime only receives opaque reporters; API credentials and transport
/// remain owned by core.
pub trait RuntimeReporterFactory: Send + Sync {
    fn reporter(
        &self,
        command_id: Uuid,
        log_bounds: LogBounds,
        redactor: ValueRedactor,
    ) -> Arc<dyn RuntimeReporter>;
}

#[async_trait]
pub trait RuntimeExecutor: Send + Sync {
    async fn preflight(&self) -> Result<RuntimePreflightReport, RuntimeExecutionError> {
        Ok(RuntimePreflightReport::default())
    }

    async fn reconcile(&self) -> Result<RuntimeReconciliationReport, RuntimeExecutionError> {
        Ok(RuntimeReconciliationReport::default())
    }

    /// Rebuilds runtime-owned background state after an Agent restart.
    async fn recover(
        &self,
        _reporter_factory: Option<Arc<dyn RuntimeReporterFactory>>,
    ) -> Result<RuntimeReconciliationReport, RuntimeExecutionError> {
        self.reconcile().await
    }

    /// Removes the Sakala images nothing needs any more, by the same rules as the
    /// `stale_images` target of `CleanupRuntime`. The periodic image GC calls it.
    async fn collect_stale_images(&self) -> Result<RuntimeImageCleanup, RuntimeExecutionError> {
        Ok(RuntimeImageCleanup::default())
    }

    /// Connects the router to every project network it lost, for example after
    /// its container was recreated, and with `remove_unused` also removes the
    /// project networks no container uses. The periodic network worker and
    /// startup recovery call it.
    async fn reconcile_networks(
        &self,
        _remove_unused: bool,
    ) -> Result<RuntimeNetworkReconciliation, RuntimeExecutionError> {
        Ok(RuntimeNetworkReconciliation::default())
    }

    /// Mengambil kapasitas deployment lokal tanpa mengubah runtime.
    async fn capacity(&self) -> Result<RuntimeCapacity, RuntimeExecutionError> {
        Ok(RuntimeCapacity::default())
    }

    /// Mengambil kesehatan workload aktif tanpa melakukan mutasi runtime.
    async fn health_snapshot(&self) -> Result<Vec<RuntimeHealthSnapshot>, RuntimeExecutionError> {
        Ok(Vec::new())
    }

    /// Resolves crash details for the workloads of a health snapshot that the
    /// runtime sees as crashed. Takes the snapshot so a heartbeat keeps to one
    /// batch listing per interval instead of listing containers again.
    async fn crashed_workloads(
        &self,
        _snapshots: &[RuntimeHealthSnapshot],
    ) -> Result<Vec<CrashedWorkloadDetail>, RuntimeExecutionError> {
        Ok(Vec::new())
    }

    /// Starts again the stopped replicas of deployments that still serve with at
    /// least one other replica, with a bounded backoff per replica. A deployment
    /// with no running replica, such as a sleeping project, is never touched, and
    /// neither is a project with a command in flight. The health worker calls it
    /// once per interval.
    async fn restore_replicas(&self) -> Result<RuntimeReplicaRestoration, RuntimeExecutionError> {
        Ok(RuntimeReplicaRestoration::default())
    }

    /// Attaches a log follower to every running workload container that has
    /// none, so runtime logs come back after a wake, a restart, a replica
    /// restore, or a crash Docker's restart policy recovered. A follower reads
    /// from where the container's output was last sent, so no line is sent
    /// twice, and never runs twice for one container. A project with a command
    /// in flight is left to that command. Returns how many followers started.
    /// The health worker calls it once per interval.
    async fn ensure_log_followers(&self) -> Result<usize, RuntimeExecutionError> {
        Ok(0)
    }

    /// When the router last served each running workload, for idle sleep.
    /// `None` means unknown, for example because the router's request counters
    /// could not be read, which the heartbeat must not report as "no traffic".
    async fn workload_traffic(&self) -> Option<Vec<WorkloadTraffic>> {
        None
    }

    /// CPU, memory, and restart count of every running container of a managed
    /// workload, one entry per replica, from one batched sample. An error means
    /// the sample failed as a whole, which the heartbeat reports by leaving the
    /// list out; it never sends part of a sample. A runtime that runs no
    /// containers has nothing to sample.
    async fn workload_metrics(&self) -> Result<Vec<WorkloadMetrics>, RuntimeExecutionError> {
        Ok(Vec::new())
    }

    /// Every bridge network of the node with who holds its addresses now, to
    /// find the project behind an address. A runtime that runs no containers
    /// has none.
    async fn bridge_networks(&self) -> Result<Vec<RuntimeNetwork>, RuntimeExecutionError> {
        Ok(Vec::new())
    }

    /// One round of uptime probes: one result per running web deployment,
    /// from `GET /` to each replica through the router, `up` when any replica
    /// answers below 500. A deployment whose probe was inconclusive is left
    /// out. The round ends within `round_deadline`. A runtime that runs no
    /// containers has nothing to probe.
    async fn probe_workloads(
        &self,
        _round_deadline: Duration,
    ) -> Result<Vec<WorkloadProbe>, RuntimeExecutionError> {
        Ok(Vec::new())
    }

    async fn node_telemetry(&self) -> Result<NodeTelemetry, RuntimeExecutionError> {
        Ok(NodeTelemetry::default())
    }

    async fn shutdown(&self) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn inspect_project(
        &self,
        _request: InspectProjectRequest,
        reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        let _ = reporter;
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project inspection",
        ))
    }

    async fn deploy_project(
        &self,
        _request: DeployProjectRequest,
        reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        let _ = reporter;
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project deployment",
        ))
    }

    async fn restart_project(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project restart",
        ))
    }

    async fn stop_project(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project stop",
        ))
    }

    async fn sleep_project(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project sleep",
        ))
    }

    async fn wake_project(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support project wake",
        ))
    }

    async fn health_check(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support explicit health checks",
        ))
    }

    async fn refresh_route(
        &self,
        _request: WorkloadLifecycleRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support route refresh",
        ))
    }

    /// Replaces the custom domains of the project's route, serving or
    /// sleeping, without touching its containers.
    async fn update_project_domains(
        &self,
        _request: UpdateProjectDomainsRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support custom domains",
        ))
    }

    /// Shows the project's site to search engines or hides it, serving or
    /// sleeping, without touching its containers.
    async fn update_project_search_hidden(
        &self,
        _request: UpdateProjectSearchHiddenRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support hiding a site from search engines",
        ))
    }

    /// Runs one job and reports how it ended. Never holds the project: a job
    /// runs next to a deploy, restart, or sleep of the same project, and never
    /// starts or stops the project's web or worker containers.
    async fn run_job(
        &self,
        _request: RunJobRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support job runs",
        ))
    }

    async fn reconcile_workload(
        &self,
        _request: ReconcileWorkloadRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support workload reconciliation",
        ))
    }

    async fn cleanup_runtime(
        &self,
        _request: CleanupRuntimeRequest,
        _reporter: Arc<dyn RuntimeReporter>,
    ) -> Result<CommandOutput, RuntimeExecutionError> {
        Err(RuntimeExecutionError::unsupported_command(
            "runtime does not support approved cleanup",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::RuntimeCapacity;

    #[test]
    fn capacity_never_reports_negative_available_slots() {
        assert_eq!(
            RuntimeCapacity {
                active_workloads: Some(4),
                stopped_workloads: None,
                maximum_active_workloads: Some(2),
                active_builds: None,
                maximum_concurrent_builds: None,
                maximum_replicas_per_project: None,
            }
            .available_workload_slots(),
            Some(0)
        );
    }
}
