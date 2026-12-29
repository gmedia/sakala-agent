//! Core workers and control-plane API integration for the Sakala agent.

pub mod api;
pub mod commands;
pub mod config;
pub mod database_exports;
pub mod error;
pub mod health;
pub mod heartbeat;
pub mod image_gc;
pub mod logs;
pub mod networks;
pub mod node_state;
pub mod ports;
pub mod probes;
pub mod reporting;
pub mod repositories;
pub mod scheduler;
pub mod support;

pub use config::{
    AgentConfig, AgentMode, DEFAULT_MAX_CONCURRENT_JOBS, DEFAULT_RESERVED_WAKE_SLOTS,
    EDGE_ADDRESS_ENV, MAX_CONCURRENT_JOBS_ENV, REGION_ENV, RESERVED_WAKE_SLOTS_ENV,
};
pub use error::CoreError;
pub use node_state::{NodeLifecycle, NodeLifecycleState};
