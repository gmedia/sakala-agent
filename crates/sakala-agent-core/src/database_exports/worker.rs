use std::{sync::Arc, time::Duration};

use tokio::{sync::watch, time::sleep};
use tracing::{info, warn};

use super::ExportReadiness;
use crate::ports::DatabaseExporter;

/// How often leftovers are removed. Also the longest an expired file outlives
/// its expiry while the agent runs.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

/// How often a node that cannot export looks again, so exports open soon after
/// the PostgreSQL and object storage containers started.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// Bounds one round, so a hanging Docker call does not end the cleanup.
const ROUND_DEADLINE: Duration = Duration::from_secs(300);

/// Cleans up and refreshes the readiness, at once and then per interval. The
/// first round is what removes the role and container of an agent that died in
/// the middle of an export.
pub async fn run(
    exporter: Arc<dyn DatabaseExporter>,
    readiness: Arc<ExportReadiness>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut last_reason: Option<Option<String>> = None;
    loop {
        let round = async {
            exporter.sweep().await;
            exporter.unavailable_reason().await
        };
        let reason = tokio::select! {
            outcome = tokio::time::timeout(ROUND_DEADLINE, round) => outcome
                .unwrap_or_else(|_| Some("the cleanup round timed out".to_owned())),
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
        };
        readiness.set(reason.is_none());
        if last_reason.as_ref() != Some(&reason) {
            match &reason {
                None => info!("database exports are available"),
                Some(reason) => warn!(%reason, "database exports are not available on this node"),
            }
        }
        let wait = if reason.is_none() {
            SWEEP_INTERVAL
        } else {
            RETRY_INTERVAL
        };
        last_reason = Some(reason);
        tokio::select! {
            () = sleep(wait) => {}
            result = shutdown.changed() => {
                if result.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    readiness.set(false);
    info!("database export worker stopped");
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use sakala_agent_protocol::{ExportDatabasePayload, ExportDatabaseResult};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::ports::RuntimeExecutionError;

    #[derive(Default)]
    struct FakeExporter {
        sweeps: Mutex<u32>,
        reasons: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl DatabaseExporter for FakeExporter {
        async fn export(
            &self,
            _payload: &ExportDatabasePayload,
            _cancellation: CancellationToken,
        ) -> Result<ExportDatabaseResult, RuntimeExecutionError> {
            Err(RuntimeExecutionError::unsupported_command("fake"))
        }

        async fn unavailable_reason(&self) -> Option<String> {
            let mut reasons = self.reasons.lock().expect("lock");
            if reasons.is_empty() {
                None
            } else {
                reasons.remove(0)
            }
        }

        async fn sweep(&self) {
            *self.sweeps.lock().expect("lock") += 1;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_becomes_ready_without_a_restart_and_sweeps_from_the_start() {
        let exporter = Arc::new(FakeExporter {
            reasons: Mutex::new(vec![Some("no bucket".to_owned())]),
            ..FakeExporter::default()
        });
        let readiness = Arc::new(ExportReadiness::default());
        let (shutdown, receiver) = watch::channel(false);
        let worker = tokio::spawn(run(
            Arc::clone(&exporter) as Arc<dyn DatabaseExporter>,
            Arc::clone(&readiness),
            receiver,
        ));
        sleep(Duration::from_secs(1)).await;
        assert_eq!(*exporter.sweeps.lock().expect("lock"), 1);
        assert!(!readiness.is_ready());

        sleep(RETRY_INTERVAL).await;
        assert_eq!(*exporter.sweeps.lock().expect("lock"), 2);
        assert!(readiness.is_ready());

        sleep(SWEEP_INTERVAL).await;
        assert_eq!(*exporter.sweeps.lock().expect("lock"), 3);
        shutdown.send(true).expect("shutdown");
        worker.await.expect("worker");
        assert!(!readiness.is_ready());
    }
}
