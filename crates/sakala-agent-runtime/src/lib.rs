//! Runtime execution abstraction for Sakala.

pub mod atomic_file;
pub mod builders;
pub mod config;
pub mod containers;
pub mod database;
pub mod database_export;
mod docker_json;
pub mod domains;
pub mod error;
pub mod executor;
pub mod health;
mod inspections;
pub mod js_workspace;
pub mod logs;
pub mod object_storage;
pub mod process;
pub mod railpack;
mod repository_file;
pub mod routing;
pub mod static_files;
mod telemetry;
pub mod valkey;
pub mod workspace;

pub use config::{
    DEFAULT_CRASH_STABLE_WINDOW, DEFAULT_MAX_REPLICAS_PER_PROJECT, DEFAULT_RELEASE_COMMAND_TIMEOUT,
    DEFAULT_WORKER_STARTUP_WINDOW, DEFAULT_WORKER_STOP_GRACE, DockerRuntimeConfig,
    TimeoutSafetyConfig,
};
pub use containers::{
    ContainerLogLimits, DEFAULT_CONTAINER_LOG_MAX_FILES, DEFAULT_CONTAINER_LOG_MAX_SIZE_MB,
    MAX_CONTAINER_LOG_MAX_FILES, MAX_CONTAINER_LOG_MAX_SIZE_MB, MAX_REPLICAS_PER_PROJECT_CEILING,
    MIN_CONTAINER_LOG_MAX_FILES, MIN_CONTAINER_LOG_MAX_SIZE_MB, ResourceSafetyConfig,
};
pub use domains::{
    CustomDomainPolicy, CustomDomainRejection, DEFAULT_CUSTOM_DOMAIN_FORBIDDEN_ZONES,
    DEFAULT_PROJECT_DOMAIN_SUFFIXES, ForbiddenZones, ProjectDomainSuffixes,
};
pub use error::RuntimeError;
pub use executor::{DockerRuntimeExecutor, NoopRuntimeExecutor};
pub use process::{
    CommandSpec, NullOutputSink, ProcessOutput, ProcessOutputSink, ProcessRunner, ProcessStream,
    TokioProcessRunner,
};

pub(crate) use sakala_agent_core::ports::RuntimeReporter;
