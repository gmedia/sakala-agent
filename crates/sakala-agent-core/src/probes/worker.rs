use std::{sync::Arc, time::Duration};

use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval, timeout},
};
use tracing::{info, warn};

use super::ProbeRounds;
use crate::ports::RuntimeExecutor;

/// How much sooner than the interval the runtime must finish a round. The
/// interval itself stays the outer limit, so a round that ends a moment late
/// is still kept rather than thrown away whole.
const ROUND_DEADLINE_MARGIN: Duration = Duration::from_secs(1);

/// Runs one round of uptime probes per `round_interval` and keeps each in
/// `rounds` for the next heartbeat. The runtime gets the interval less
/// [`ROUND_DEADLINE_MARGIN`] as its deadline, and the interval cuts a round
/// off, so rounds never overlap; one that fails or is cut off is not kept,
/// and a failure streak is logged once.
pub async fn run(
    runtime: Arc<dyn RuntimeExecutor>,
    round_interval: Duration,
    rounds: Arc<ProbeRounds>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut ticks = interval(round_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut failing = false;
    loop {
        tokio::select! {
            _ = ticks.tick() => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        let round = tokio::select! {
            round = timeout(
                round_interval,
                runtime.probe_workloads(round_interval.saturating_sub(ROUND_DEADLINE_MARGIN)),
            ) => round,
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
        };
        let error = match round {
            Ok(Ok(probes)) => {
                if std::mem::replace(&mut failing, false) {
                    info!("uptime probe rounds run again");
                }
                rounds.store(probes);
                continue;
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => format!(
                "the round did not finish within its {} second interval",
                round_interval.as_secs()
            ),
        };
        if !std::mem::replace(&mut failing, true) {
            warn!(
                %error,
                "uptime probe round failed; heartbeats omit probes until a round succeeds"
            );
        }
    }
    info!("uptime probe worker stopped");
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sakala_agent_protocol::{WorkloadProbe, WorkloadProbeFailure, WorkloadProbeOutcome};
    use time::OffsetDateTime;
    use uuid::Uuid;

    use super::*;
    use crate::ports::RuntimeExecutionError;

    /// Answers every round with one `down` probe and counts the rounds, after
    /// failing the first one.
    #[derive(Default)]
    struct ProbingRuntime {
        rounds: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl RuntimeExecutor for ProbingRuntime {
        async fn probe_workloads(
            &self,
            _round_deadline: Duration,
        ) -> Result<Vec<WorkloadProbe>, RuntimeExecutionError> {
            if self.rounds.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(RuntimeExecutionError::new(
                    "probe_failed",
                    "router listing failed",
                ));
            }
            Ok(vec![WorkloadProbe {
                project_id: Uuid::nil(),
                deployment_id: Uuid::nil(),
                checked_at: OffsetDateTime::UNIX_EPOCH,
                outcome: WorkloadProbeOutcome::Down,
                status_code: Some(502),
                failure: Some(WorkloadProbeFailure::Http5xx),
                duration_ms: 4,
            }])
        }
    }

    #[derive(Default)]
    struct DeadlineRuntime {
        deadline: std::sync::Mutex<Option<Duration>>,
    }

    #[async_trait::async_trait]
    impl RuntimeExecutor for DeadlineRuntime {
        async fn probe_workloads(
            &self,
            round_deadline: Duration,
        ) -> Result<Vec<WorkloadProbe>, RuntimeExecutionError> {
            *self.deadline.lock().expect("deadline") = Some(round_deadline);
            Ok(Vec::new())
        }
    }

    /// The runtime's deadline leaves a margin inside the interval, so a round
    /// finishing right at its deadline is still kept.
    #[tokio::test]
    async fn the_runtime_deadline_leaves_a_margin_inside_the_interval() {
        let runtime = Arc::new(DeadlineRuntime::default());
        let rounds = Arc::new(ProbeRounds::default());
        let (shutdown, receiver) = watch::channel(false);
        let interval = Duration::from_secs(15);
        let worker = tokio::spawn(run(
            Arc::clone(&runtime) as Arc<dyn RuntimeExecutor>,
            interval,
            Arc::clone(&rounds),
            receiver,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while rounds.take_fresh().is_none() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the first round runs at once");
        shutdown.send(true).expect("worker listens");
        worker.await.expect("worker stops");

        assert_eq!(
            *runtime.deadline.lock().expect("deadline"),
            Some(interval - ROUND_DEADLINE_MARGIN)
        );
    }

    #[tokio::test]
    async fn every_interval_runs_a_round_and_keeps_only_the_ones_that_succeed() {
        let runtime = Arc::new(ProbingRuntime::default());
        let rounds = Arc::new(ProbeRounds::default());
        let (shutdown, receiver) = watch::channel(false);
        let worker = tokio::spawn(run(
            Arc::clone(&runtime) as Arc<dyn RuntimeExecutor>,
            Duration::from_millis(10),
            Arc::clone(&rounds),
            receiver,
        ));

        let round = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(round) = rounds.take_fresh() {
                    return round;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("a round is kept after the failed one");
        shutdown.send(true).expect("worker listens");
        worker.await.expect("worker stops");

        assert!(runtime.rounds.load(Ordering::SeqCst) >= 2);
        assert_eq!(round[0].failure, Some(WorkloadProbeFailure::Http5xx));
    }

    /// A runtime that hangs is cut off at the interval, so the next round
    /// still starts and rounds never overlap.
    #[tokio::test]
    async fn a_round_that_hangs_is_cut_off_at_its_interval() {
        #[derive(Default)]
        struct HangingRuntime {
            rounds: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl RuntimeExecutor for HangingRuntime {
            async fn probe_workloads(
                &self,
                _round_deadline: Duration,
            ) -> Result<Vec<WorkloadProbe>, RuntimeExecutionError> {
                self.rounds.fetch_add(1, Ordering::SeqCst);
                std::future::pending().await
            }
        }

        let runtime = Arc::new(HangingRuntime::default());
        let rounds = Arc::new(ProbeRounds::default());
        let (shutdown, receiver) = watch::channel(false);
        let worker = tokio::spawn(run(
            Arc::clone(&runtime) as Arc<dyn RuntimeExecutor>,
            Duration::from_millis(20),
            Arc::clone(&rounds),
            receiver,
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.rounds.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a hanging round is cut off and the next one starts");
        shutdown.send(true).expect("worker listens");
        tokio::time::timeout(Duration::from_secs(1), worker)
            .await
            .expect("the worker stops at once")
            .expect("worker task");

        assert_eq!(rounds.take_fresh(), None);
    }
}
