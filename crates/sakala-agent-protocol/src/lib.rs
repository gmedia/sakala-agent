//! Shared protocol types between the Sakala control plane and runtime agent.

/// Wire-contract revision implemented by this agent build.
///
/// This is intentionally independent from the crate semantic version so the
/// control plane can reject an incompatible agent before assigning work.
pub const PROTOCOL_VERSION: u32 = 4;

pub mod buckets;
pub mod commands;
pub mod custom_domains;
pub mod database_exports;
pub mod databases;
pub mod deployments;
pub mod egress;
pub mod events;
pub mod heartbeat;
pub mod inspections;
pub mod jobs;
pub mod logs;
pub mod node;
pub mod placement;
pub mod processes;
pub mod repositories;
pub mod static_files;
pub mod status;
pub mod valkey;

pub use buckets::{
    AccessKeyId, BUCKET_NAME_PATTERN, BucketKeyPayload, BucketName, BucketPayloadError,
    BucketQuotaMb, CreateBucketPayload, DeleteBucketPayload, MANAGED_S3_CAPABILITY,
    ManagedBucketUsage, ObjectStorageMetadata, RotateBucketKeyPayload, SecretAccessKey,
    SetBucketQuotaPayload,
};
pub use commands::{
    AgentCommand, CleanupRuntimePayload, CommandPoll, CommandType, CompleteCommandPayload,
    DesiredWorkloadState, ReconcileWorkloadAction, ReconcileWorkloadPayload, RuntimeCleanupTarget,
    SleepProjectPayload, SleepingPage, StopProjectPayload,
};
pub use custom_domains::{
    CUSTOM_DOMAINS_CAPABILITY, CustomDomainsPayload, MAX_CUSTOM_DOMAINS_PER_PROJECT,
    ProjectDomainsUpdate, RequestedCustomDomains, UpdateProjectDomainsPayload,
    UpdateProjectDomainsResult,
};
pub use database_exports::{
    DATABASE_EXPORTS_BUCKET, DATABASE_EXPORTS_CAPABILITY, ExportDatabasePayload,
    ExportDatabaseResult, ExportLimits, ExportObjectKey, ExportPayloadError, ExportUploadUrl,
    export_error_codes,
};
pub use databases::{
    CreateDatabasePayload, DatabaseEndpoint, DatabaseExtension, DatabasePassword,
    DatabasePayloadError, DatabaseTargetPayload, DropDatabasePayload,
    InstallDatabaseExtensionPayload, MANAGED_NAME_PATTERN, MANAGED_POSTGRES_CAPABILITY,
    ManagedDatabaseSize, ManagedName, RotateDatabasePasswordPayload,
};
pub use deployments::{
    AppliedRuntimeResources, DeployProjectPayload, DeployProjectResult, DeploymentBuilder,
    FinalizationDeferredReason, IMAGE_REUSE_CAPABILITY, IMAGE_REUSE_SKIPPED_EVENT,
    IMAGE_REUSED_EVENT, IMAGE_ROLLBACK_CAPABILITY, ImageReuseFallbackReason, LogBounds,
    RUNTIME_LOG_WINDOW_CAPABILITY, RequestedImageReuse, RequestedReplicas, RuntimeResourceLimits,
    RuntimeTimeoutLimits,
};
pub use egress::{
    EGRESS_SUMMARY_VERSION, EGRESS_WATCH_CAPABILITY, EgressCounts, EgressCoverage, EgressPort,
    EgressProtocol, EgressSource, EgressSourceWindow, EgressSummary, MAX_TOP_DESTINATION_PORTS,
    MAX_WORKLOAD_EGRESS_ITEMS, NodeEgress, WorkloadEgress, WorkloadEgressReport,
};
pub use events::{DeploymentEvent, DeploymentEventLevel};
pub use heartbeat::{
    CrashedWorkloadDetail, HeartbeatPayload, MAX_HTTP_STATUS, MAX_WORKLOAD_PROBES, MIN_HTTP_STATUS,
    WORKLOAD_PROBES_CAPABILITY, WorkloadMetrics, WorkloadProbe, WorkloadProbeFailure,
    WorkloadProbeOutcome, WorkloadReplicas, WorkloadTraffic,
};
pub use inspections::{
    DatabaseEngine, DatabaseHint, DatabaseSignal, DatabaseSignalKind, EnvExample, EnvExampleEntry,
    EnvExampleFile, InspectProjectPayload, JsFramework, JsPackageManager, JsWorkspace,
    ProjectInspection, SuggestedReleaseCommand,
};
pub use jobs::{
    DEFAULT_JOB_TIMEOUT_SECONDS, JOB_FINISHED_EVENT, JOB_STARTED_EVENT, MAX_JOB_TIMEOUT_SECONDS,
    RunJobPayload, RunJobResult, SCHEDULED_JOBS_CAPABILITY,
};
pub use logs::{DeploymentLog, LogStream};
pub use node::{DesiredNodeLifecycleState, NodeInfo, NodeLifecyclePayload};
pub use placement::{
    EDGE_ADDRESS_MAX_LENGTH, EDGE_ADDRESS_MAX_PORT, EdgeAddress, InvalidEdgeAddress, InvalidRegion,
    NodePlacement, REGION_MAX_LENGTH, REGION_PATTERN, Region,
};
pub use processes::{
    JOB_PROCESS, MAX_PROCESS_NAME_LENGTH, MAX_WORKER_PROCESSES, PROCESSES_IGNORED_EVENT,
    RELEASE_PROCESS, RESERVED_PROCESS_NAMES, RequestedProcesses, WEB_PROCESS,
    WORKER_PROCESSES_CAPABILITY, WorkerProcess, is_valid_process_name,
};
pub use repositories::RepositoryAccess;
pub use static_files::{
    STATIC_FILES_CAPABILITY, STATIC_FILES_SERVED_EVENT, STATIC_FILES_SKIPPED_EVENT, ServingMode,
    StaticFilesFallbackReason,
};
pub use status::{CommandStatus, NodeStatus};
pub use valkey::{
    CreateValkeyPayload, MANAGED_VALKEY_CAPABILITY, ManagedValkeyUsage, ResizeValkeyPayload,
    RotateValkeyPasswordPayload, VALKEY_NAME_PREFIX, VALKEY_PORT, ValkeyAttachment, ValkeyEndpoint,
    ValkeyHostMetadata, ValkeyMemoryMb, ValkeyMode, ValkeyPassword, ValkeyPayloadError,
    ValkeyTargetPayload, valkey_resource_name,
};
