//! One round of uptime probes over the web deployments the node serves.
//!
//! Every running web replica that is old enough and whose project has no
//! command in flight gets one probe; at most [`MAX_PARALLEL_PROBES`] run at
//! once, and none starts once it could not finish before the round's
//! deadline. The replicas' answers then make one result per deployment (see
//! [`deployment_probes`]).

use std::{sync::Arc, time::Duration};

use sakala_agent_protocol::WorkloadProbe;
use time::OffsetDateTime;
use tokio::{task::JoinSet, time::Instant};
use tracing::{debug, warn};

use super::project_locks::ProjectLocks;
use crate::{
    RuntimeError,
    containers::{ContainerEngine, ProbeTarget},
    health::uptime::{
        ReplicaProbe, UPTIME_PROBE_MAX_DURATION, UptimeProbe, UptimeProber, deployment_probes,
    },
};

/// Most probes that run at the same time, so one round stays a handful of
/// `docker exec` calls on the router however many projects the node serves.
pub(super) const MAX_PARALLEL_PROBES: usize = 4;

/// A replica that started less recently is not probed: it may still be
/// booting, and a wake or restart has its own readiness check.
pub(super) const MIN_PROBE_UPTIME: time::Duration = time::Duration::seconds(30);

/// Probes the node's web replicas once and returns one result per
/// deployment, all within `round_deadline`.
pub(super) async fn probe_round(
    containers: &dyn ContainerEngine,
    prober: &Arc<UptimeProber>,
    locks: &ProjectLocks,
    round_deadline: Duration,
) -> Result<Vec<WorkloadProbe>, RuntimeError> {
    let round_started = Instant::now();
    let now = OffsetDateTime::now_utc();
    // A replica whose start time is unknown cannot be told from one that is
    // booting, and a project whose command runs is changing.
    let mut pending = containers
        .probe_targets()
        .await?
        .into_iter()
        .filter(|target| {
            target
                .started_at
                .is_some_and(|started_at| now - started_at >= MIN_PROBE_UPTIME)
                && !locks.is_locked(target.project_id)
        })
        .collect::<Vec<_>>()
        .into_iter();

    let mut running = JoinSet::new();
    let mut probed = Vec::<(ProbeTarget, UptimeProbe)>::new();
    let mut out_of_time = 0_usize;
    loop {
        while running.len() < MAX_PARALLEL_PROBES && out_of_time == 0 {
            let Some(target) = pending.next() else { break };
            if round_started.elapsed() + UPTIME_PROBE_MAX_DURATION > round_deadline {
                out_of_time = 1 + pending.len();
                break;
            }
            let prober = Arc::clone(prober);
            running.spawn(async move {
                let probe = prober.probe_once(&target.name, target.port).await;
                (target, probe)
            });
        }
        match running.join_next().await {
            Some(Ok(done)) => probed.push(done),
            Some(Err(error)) => debug!(%error, "an uptime probe task ended without a result"),
            None => break,
        }
    }
    if out_of_time > 0 {
        warn!(
            replicas = out_of_time,
            round_deadline_seconds = round_deadline.as_secs(),
            "uptime round ran out of time; these replicas are left out of this round"
        );
    }

    // A command that started meanwhile may have stopped or replaced the
    // replica, so what was seen of its project says nothing now.
    let replicas = probed
        .into_iter()
        .filter(|(target, _)| !locks.is_locked(target.project_id))
        .map(|(target, probe)| ReplicaProbe {
            project_id: target.project_id,
            deployment_id: target.deployment_id,
            probe,
        })
        .collect::<Vec<_>>();
    Ok(deployment_probes(&replicas))
}
