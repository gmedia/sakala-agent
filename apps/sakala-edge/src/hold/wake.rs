//! Asks the control plane to wake a project, through the same public wake
//! endpoint the waking page calls. No credential is sent: the endpoint is
//! public and idempotent, and the Edge token stays read-only.

use reqwest::{Client, StatusCode, redirect};
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use super::{WAKE_TIMEOUT, WakeUrlTemplate};
use crate::source::USER_AGENT;

/// What a wake request means for the holds of its project.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeAnswer {
    /// 2xx: the wake is queued; keep waiting.
    Accepted,
    /// 409: the control plane will not wake the project, for example because
    /// its workspace is full. Release its holds.
    Refused,
    /// Any other 4xx but 408 and 429: the wake URL is wrong for this control
    /// plane (404), or something in front of it refuses Edge, such as a bot
    /// check answering 403. Asking again will not help, so release the holds:
    /// the waking page can still wake the project from the visitor's browser.
    Unusable(StatusCode),
    /// 408, 429, 5xx, a redirect, or no answer. Keep waiting: the node check
    /// decides, and the next wake goes out after the repeat interval.
    Retry,
}

impl WakeAnswer {
    #[must_use]
    pub fn of(status: StatusCode) -> Self {
        match status {
            status if status.is_success() => Self::Accepted,
            StatusCode::CONFLICT => Self::Refused,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => Self::Retry,
            status if status.is_client_error() => Self::Unusable(status),
            _ => Self::Retry,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Waker {
    http: Client,
    template: WakeUrlTemplate,
}

impl Waker {
    pub fn new(template: WakeUrlTemplate) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            // An explicit URL, like the route table request.
            .no_proxy()
            .redirect(redirect::Policy::none())
            .timeout(WAKE_TIMEOUT)
            .user_agent(USER_AGENT)
            .build()?;
        Ok(Self { http, template })
    }

    /// `POST`s to the wake URL of `label` without a body, and logs the status
    /// and how long it took.
    pub async fn wake(&self, project_id: Uuid, label: &str) -> WakeAnswer {
        let url = self.template.for_label(label);
        let started = Instant::now();
        let result = self.http.post(url).send().await;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok(response) => {
                let status = response.status();
                let answer = WakeAnswer::of(status);
                info!(
                    %project_id,
                    label,
                    status = status.as_u16(),
                    latency_ms,
                    answer = ?answer,
                    "hold wake requested"
                );
                answer
            }
            Err(error) => {
                warn!(
                    %project_id,
                    label,
                    latency_ms,
                    error = %error,
                    "hold wake request failed"
                );
                WakeAnswer::Retry
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_what_the_holds_do() {
        for (status, answer) in [
            (StatusCode::OK, WakeAnswer::Accepted),
            (StatusCode::ACCEPTED, WakeAnswer::Accepted),
            (StatusCode::CONFLICT, WakeAnswer::Refused),
            (
                StatusCode::NOT_FOUND,
                WakeAnswer::Unusable(StatusCode::NOT_FOUND),
            ),
            (
                StatusCode::FORBIDDEN,
                WakeAnswer::Unusable(StatusCode::FORBIDDEN),
            ),
            (StatusCode::GONE, WakeAnswer::Unusable(StatusCode::GONE)),
            (StatusCode::TOO_MANY_REQUESTS, WakeAnswer::Retry),
            (StatusCode::REQUEST_TIMEOUT, WakeAnswer::Retry),
            (StatusCode::BAD_GATEWAY, WakeAnswer::Retry),
            (StatusCode::MOVED_PERMANENTLY, WakeAnswer::Retry),
        ] {
            assert_eq!(WakeAnswer::of(status), answer, "{status}");
        }
    }
}
