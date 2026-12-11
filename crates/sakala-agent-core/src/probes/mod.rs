//! Uptime probes of the web deployments a node serves (`workload-probes`).
//!
//! A worker runs one round per `SAKALA_WORKLOAD_PROBE_INTERVAL_SECONDS` and
//! keeps the latest result in [`ProbeRounds`]; the first heartbeat after a
//! fresh round takes it and sends it as `metadata.workloads.probes`. A
//! heartbeat without the list has no new round, which the control plane must
//! not read as "nothing answered". The control plane keeps the state of each
//! project and decides when to alert.

use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use sakala_agent_protocol::WorkloadProbe;

pub mod worker;

/// How often one round of uptime probes runs, in seconds. `0` turns probing,
/// and the `workload-probes` capability, off.
pub const WORKLOAD_PROBE_INTERVAL_ENV: &str = "SAKALA_WORKLOAD_PROBE_INTERVAL_SECONDS";

/// Default of [`WORKLOAD_PROBE_INTERVAL_ENV`]: off.
pub const DEFAULT_WORKLOAD_PROBE_INTERVAL_SECONDS: u64 = 0;

/// Shortest accepted round interval. A round of four parallel probes of at
/// most seven seconds each needs room to finish within its interval.
pub const MIN_WORKLOAD_PROBE_INTERVAL: Duration = Duration::from_secs(15);

/// Longest accepted round interval. The control plane treats a project as
/// unmonitored once no probe has arrived for 300 seconds
/// (`SAKALA_UPTIME_STALE_AFTER_SECONDS`), so rounds must come well within
/// that, and it alerts after three failed rounds, which must not take long.
pub const MAX_WORKLOAD_PROBE_INTERVAL: Duration = Duration::from_secs(120);

/// The latest round of uptime probes, until a heartbeat takes it.
#[derive(Debug, Default)]
pub struct ProbeRounds {
    latest: Mutex<Option<Vec<WorkloadProbe>>>,
}

impl ProbeRounds {
    /// Keeps a finished round, replacing one no heartbeat took yet.
    pub fn store(&self, probes: Vec<WorkloadProbe>) {
        *self.lock() = Some(probes);
    }

    /// The round finished since the last call, if any.
    #[must_use]
    pub fn take_fresh(&self) -> Option<Vec<WorkloadProbe>> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Vec<WorkloadProbe>>> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use sakala_agent_protocol::{WorkloadProbe, WorkloadProbeOutcome};
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::ProbeRounds;

    #[test]
    fn a_round_is_taken_by_one_heartbeat_only() {
        let rounds = ProbeRounds::default();
        assert_eq!(rounds.take_fresh(), None);

        rounds.store(vec![WorkloadProbe {
            project_id: Uuid::nil(),
            deployment_id: Uuid::nil(),
            checked_at: OffsetDateTime::UNIX_EPOCH,
            outcome: WorkloadProbeOutcome::Up,
            status_code: Some(200),
            failure: None,
            duration_ms: 3,
        }]);

        assert_eq!(rounds.take_fresh().map(|round| round.len()), Some(1));
        assert_eq!(
            rounds.take_fresh(),
            None,
            "the next heartbeat has no fresh round"
        );
    }
}
