use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;

use crate::RuntimeError;

mod docker;
mod host_check;
mod http_request;
pub(crate) mod uptime;

pub use docker::DockerHealthChecker;
pub use host_check::HostCheck;

/// What must hold for a workload to count as ready, and until when to wait.
#[derive(Clone, Debug)]
pub struct ReadinessRequest {
    /// Container name. It doubles as the DNS name the route will use.
    pub container: String,
    pub port: u16,
    /// When the wait started, which may be before the container was created.
    pub started_at: Instant,
    pub timeout: Duration,
    /// Restarts the container may already have. `None` takes the first observed
    /// count, for a workload with earlier restarts that are no longer relevant.
    pub expected_restarts: Option<u32>,
    /// Names the operation when Docker itself never answers before the deadline.
    pub operation: &'static str,
    /// The domain visitors use. When set, an answer of 400 or 403 is checked once
    /// more with this `Host`, so a framework that refuses it fails readiness.
    pub host: Option<String>,
    /// A faster pace for the start of the wait, when someone is waiting on it.
    /// `None` keeps the checker's own interval throughout.
    pub early_polling: Option<EarlyPolling>,
}

/// Checks every `interval` for the first `window` after
/// [`ReadinessRequest::started_at`], then at the checker's own interval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EarlyPolling {
    pub interval: Duration,
    pub window: Duration,
}

impl ReadinessRequest {
    /// The pause before the next check at `now`: the early pace inside its
    /// window, never slower than `default`, and `default` after it.
    #[must_use]
    pub fn poll_interval(&self, default: Duration, now: Instant) -> Duration {
        match self.early_polling {
            Some(early) if now.saturating_duration_since(self.started_at) < early.window => {
                early.interval.min(default)
            }
            _ => default,
        }
    }
}

/// What must hold for a worker to count as started: it keeps running,
/// without a restart, for `window` after `started_at`. A worker serves no
/// port, so nothing else can be checked.
#[derive(Clone, Debug)]
pub struct StabilityRequest {
    pub container: String,
    /// The worker process, for the failure message.
    pub process: String,
    /// When the container was started.
    pub started_at: Instant,
    pub window: Duration,
}

#[async_trait]
pub trait HealthChecker: Send + Sync {
    async fn wait_until_ready(&self, request: &ReadinessRequest) -> Result<(), RuntimeError>;

    /// Waits out the request's window and fails with
    /// [`RuntimeError::WorkerStartFailed`] as soon as the container exits or
    /// Docker restarts it, whatever its exit code.
    async fn wait_until_stable(&self, request: &StabilityRequest) -> Result<(), RuntimeError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const USUAL: Duration = Duration::from_secs(1);
    const EARLY: EarlyPolling = EarlyPolling {
        interval: Duration::from_millis(250),
        window: Duration::from_secs(15),
    };

    fn request(early_polling: Option<EarlyPolling>, started_at: Instant) -> ReadinessRequest {
        ReadinessRequest {
            container: "app".to_owned(),
            port: 3000,
            started_at,
            timeout: Duration::from_secs(60),
            expected_restarts: None,
            operation: "test",
            host: None,
            early_polling,
        }
    }

    #[test]
    fn early_polling_is_faster_inside_its_window_and_usual_after_it() {
        let started = Instant::now();
        let request = request(Some(EARLY), started);

        assert_eq!(request.poll_interval(USUAL, started), EARLY.interval);
        assert_eq!(
            request.poll_interval(USUAL, started + Duration::from_millis(14_999)),
            EARLY.interval
        );
        assert_eq!(request.poll_interval(USUAL, started + EARLY.window), USUAL);
        // Never slower than the checker's own interval.
        let quick = Duration::from_millis(100);
        assert_eq!(request.poll_interval(quick, started), quick);
    }

    #[test]
    fn without_early_polling_the_usual_interval_holds_throughout() {
        let started = Instant::now();
        let request = request(None, started);
        assert_eq!(request.poll_interval(USUAL, started), USUAL);
    }
}
