use std::time::{Duration, SystemTime};

use reqwest::{
    Client, Method, RequestBuilder, Response, StatusCode, Url,
    header::{ACCEPT, HeaderMap, RETRY_AFTER},
};
use sakala_agent_protocol::{
    CommandPoll, CommandStatus, CompleteCommandPayload, DeploymentEvent, DeploymentLog,
    HeartbeatPayload, NodeLifecyclePayload,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    AgentConfig, CoreError,
    ports::{RepositoryCredential, SecretString},
    support::retry::RetryPolicy,
};

use super::endpoints;

/// Control-plane sanitisation limits for `fail` bodies. The agent applies the
/// same limits before sending so a report is never rejected for cosmetic
/// reasons after the runtime already failed.
const MAX_ERROR_CODE_CHARS: usize = 64;
const MAX_ERROR_MESSAGE_CHARS: usize = 1_000;

/// Authenticated outbound client for the Sakala control-plane agent API.
#[derive(Clone)]
pub struct ApiClient {
    http: Client,
    base_url: String,
    agent_id: String,
    token: String,
    retry: RetryPolicy,
}

/// Acknowledgement returned by the batch report endpoints.
///
/// `accepted_count` is the number of items in the request; `duplicate_count`
/// is the subset the control plane had already persisted under the same
/// `Idempotency-Key`. All fields are mandatory on a `200` response.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReportAcknowledgement {
    pub accepted_count: u64,
    pub duplicate_count: u64,
    pub first_sequence: u64,
    pub last_sequence: u64,
}

/// Outcome of one report request that did not deliver the batch.
#[derive(Debug)]
pub enum ReportAttemptError {
    /// The batch may succeed when resent unchanged under the same key: a
    /// connection or timeout failure, an unreadable body, `408`, `429`, or
    /// `5xx`. `retry_after` carries the server's `Retry-After`, when present
    /// and readable.
    Transient {
        detail: String,
        retry_after: Option<Duration>,
    },
    /// Resending cannot succeed: `409`, `413`, `422`, another `4xx`, or a
    /// `200` without a valid acknowledgement. See
    /// [`CoreError::stops_report_delivery`].
    Rejected(CoreError),
}

impl ReportAttemptError {
    fn transient(error: &reqwest::Error) -> Self {
        Self::Transient {
            detail: error.to_string(),
            retry_after: None,
        }
    }
}

impl std::fmt::Display for ReportAttemptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient { detail, .. } => formatter.write_str(detail),
            Self::Rejected(error) => error.fmt(formatter),
        }
    }
}

impl ApiClient {
    pub fn from_config(config: &AgentConfig) -> Result<Self, CoreError> {
        let token = config.agent_token.clone().ok_or_else(|| {
            CoreError::InvalidConfiguration("connected mode requires SAKALA_AGENT_TOKEN".to_owned())
        })?;

        Self::new(&config.api_url, &config.agent_id, token)
    }

    pub fn new(
        base_url: impl AsRef<str>,
        agent_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, CoreError> {
        let base_url = base_url.as_ref().trim_end_matches('/').to_owned();
        let parsed_url = Url::parse(&base_url).map_err(|error| {
            CoreError::InvalidConfiguration(format!("SAKALA_API_URL is invalid: {error}"))
        })?;

        if !matches!(parsed_url.scheme(), "http" | "https") {
            return Err(CoreError::InvalidConfiguration(
                "SAKALA_API_URL must use http or https".to_owned(),
            ));
        }

        let agent_id = agent_id.into();
        let token = token.into();

        if agent_id.trim().is_empty() || token.trim().is_empty() {
            return Err(CoreError::InvalidConfiguration(
                "agent id and token must not be empty".to_owned(),
            ));
        }

        let http = Client::builder()
            // Agent requests carry a machine credential. The control plane URL is an
            // explicit runtime setting, so do not leak that traffic through ambient
            // HTTP proxy environment variables.
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("sakala-agent/", env!("CARGO_PKG_VERSION")))
            .build()?;

        Ok(Self {
            http,
            base_url,
            agent_id,
            token,
            retry: RetryPolicy::default(),
        })
    }

    /// Overrides the bounded retry policy used for idempotent requests.
    #[must_use]
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    pub async fn poll_commands(&self) -> Result<CommandPoll, CoreError> {
        let response = self
            .request(Method::GET, endpoints::COMMANDS)
            .send()
            .await?
            .error_for_status()?;

        Ok(response.json::<CommandPoll>().await?)
    }

    pub async fn heartbeat(&self, payload: &HeartbeatPayload) -> Result<(), CoreError> {
        self.request(Method::POST, endpoints::HEARTBEAT)
            .json(payload)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Fetches the authoritative lifecycle state before the scheduler can claim work.
    pub async fn node_lifecycle(&self) -> Result<NodeLifecyclePayload, CoreError> {
        let response = self
            .request(Method::GET, endpoints::NODE_STATE)
            .send()
            .await?
            .error_for_status()?;
        Ok(response
            .json::<ApiEnvelope<NodeLifecyclePayload>>()
            .await?
            .data)
    }

    /// Claims a pending command. The claim is deliberately not retried: a
    /// repeated claim after an ambiguous network failure would observe `409`
    /// for its own successful first attempt and skip the command. The
    /// response body (full command resource) is intentionally ignored; the
    /// polled record is the payload source.
    pub async fn claim(&self, command_id: Uuid) -> Result<(), CoreError> {
        let response = self
            .request(
                Method::POST,
                &endpoints::command_action(command_id, "claim"),
            )
            .json(&json!({}))
            .send()
            .await?;
        if response.status() == StatusCode::CONFLICT {
            return Err(CoreError::CommandNotClaimable);
        }
        response.error_for_status()?;
        Ok(())
    }

    pub async fn event(
        &self,
        command_id: Uuid,
        payload: &DeploymentEvent,
    ) -> Result<ReportAcknowledgement, CoreError> {
        self.events(command_id, std::slice::from_ref(payload)).await
    }

    /// Reports one batch of events under one `Idempotency-Key`. Retries reuse
    /// the same key so the control plane deduplicates repeated items.
    pub async fn events(
        &self,
        command_id: Uuid,
        events: &[DeploymentEvent],
    ) -> Result<ReportAcknowledgement, CoreError> {
        self.report(
            &endpoints::command_action(command_id, "events"),
            &json!({ "events": events }),
            events.len(),
        )
        .await
    }

    pub async fn log(
        &self,
        command_id: Uuid,
        payload: &DeploymentLog,
    ) -> Result<ReportAcknowledgement, CoreError> {
        self.logs(command_id, std::slice::from_ref(payload)).await
    }

    /// Reports one batch of redacted log lines under one `Idempotency-Key`.
    pub async fn logs(
        &self,
        command_id: Uuid,
        logs: &[DeploymentLog],
    ) -> Result<ReportAcknowledgement, CoreError> {
        self.report(
            &endpoints::command_action(command_id, "logs"),
            &json!({ "logs": logs }),
            logs.len(),
        )
        .await
    }

    pub async fn complete(
        &self,
        command_id: Uuid,
        payload: &CompleteCommandPayload,
    ) -> Result<(), CoreError> {
        self.post_terminal(
            &endpoints::command_action(command_id, "complete"),
            payload,
            CommandStatus::Succeeded,
        )
        .await
    }

    pub async fn fail(
        &self,
        command_id: Uuid,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), CoreError> {
        self.post_terminal(
            &endpoints::command_action(command_id, "fail"),
            &FailCommandPayload {
                error_code: &sanitize_error_code(error_code),
                error_message: &sanitize_error_message(error_message),
            },
            CommandStatus::Failed,
        )
        .await
    }

    pub async fn repository_credential(
        &self,
        command_id: Uuid,
    ) -> Result<RepositoryCredential, CoreError> {
        let response = self
            .request(Method::POST, &endpoints::repository_credential(command_id))
            .json(&json!({}))
            .send()
            .await?
            .error_for_status()?;
        let payload = response.json::<RepositoryCredentialLeasePayload>().await?;
        if payload.username.trim().is_empty() || payload.token.trim().is_empty() {
            return Err(CoreError::InvalidConfiguration(
                "repository credential lease is missing username or token".to_owned(),
            ));
        }
        Ok(RepositoryCredential {
            username: payload.username,
            token: SecretString::new(payload.token),
        })
    }

    fn request(&self, method: Method, endpoint: &str) -> RequestBuilder {
        self.http
            .request(method, format!("{}{endpoint}", self.base_url))
            .bearer_auth(&self.token)
            .header("X-Agent-Id", &self.agent_id)
            .header(ACCEPT, "application/json")
    }

    /// Sends one batch of redacted log lines once, under the caller's
    /// `Idempotency-Key`.
    ///
    /// The caller owns the retry: it must resend the identical batch under the
    /// same key after a [`ReportAttemptError::Transient`] outcome, so the
    /// control plane returns the original sequence range instead of storing the
    /// lines twice.
    pub async fn logs_attempt(
        &self,
        command_id: Uuid,
        idempotency_key: &str,
        logs: &[DeploymentLog],
    ) -> Result<ReportAcknowledgement, ReportAttemptError> {
        self.report_attempt(
            &endpoints::command_action(command_id, "logs"),
            idempotency_key,
            &json!({ "logs": logs }),
            logs.len(),
        )
        .await
    }

    /// Sends one batch of redacted events once, under the caller's
    /// `Idempotency-Key`. The caller owns the retry, under the same rules as
    /// [`Self::logs_attempt`].
    pub async fn events_attempt(
        &self,
        command_id: Uuid,
        idempotency_key: &str,
        events: &[DeploymentEvent],
    ) -> Result<ReportAcknowledgement, ReportAttemptError> {
        self.report_attempt(
            &endpoints::command_action(command_id, "events"),
            idempotency_key,
            &json!({ "events": events }),
            events.len(),
        )
        .await
    }

    /// Sends one report batch under one `Idempotency-Key`, retrying transient
    /// outcomes with the bounded [`RetryPolicy`] and honouring `Retry-After`.
    ///
    /// A `204` from an older control plane is accepted as delivered. A `200`
    /// must carry a valid acknowledgement envelope: a body that cannot be read
    /// is retried under the same key (that is what the key is for), while a
    /// body that parses but does not match the contract is surfaced as a
    /// delivery failure so a batch is never dropped as "acknowledged" on a
    /// broken response. The acknowledgement must account for every item of
    /// the batch (`accepted_count == item_count`); a partial acknowledgement is
    /// equally undelivered.
    async fn report<T: Serialize + ?Sized>(
        &self,
        endpoint: &str,
        payload: &T,
        item_count: usize,
    ) -> Result<ReportAcknowledgement, CoreError> {
        let idempotency_key = Uuid::new_v4().to_string();
        let attempts = self.retry.max_attempts.max(1);
        let mut backoff = self.retry.backoff();
        let mut attempt: u32 = 1;
        loop {
            let (transient, retry_after) = match self
                .report_attempt(endpoint, &idempotency_key, payload, item_count)
                .await
            {
                Ok(acknowledgement) => return Ok(acknowledgement),
                Err(ReportAttemptError::Rejected(error)) => return Err(error),
                Err(ReportAttemptError::Transient {
                    detail,
                    retry_after,
                }) => (detail, retry_after),
            };
            let Some(step) = backoff.next() else {
                return Err(CoreError::InvalidReportAcknowledgement(format!(
                    "report not acknowledged after {attempts} attempts: {transient}"
                )));
            };
            let delay = self.retry.delay(step, retry_after);
            warn!(
                error = %transient,
                attempt,
                delay_ms = delay.as_millis(),
                "control-plane report will be retried with the same idempotency key"
            );
            tokio::time::sleep(delay).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// Sends one report request and classifies the outcome.
    async fn report_attempt<T: Serialize + ?Sized>(
        &self,
        endpoint: &str,
        idempotency_key: &str,
        payload: &T,
        item_count: usize,
    ) -> Result<ReportAcknowledgement, ReportAttemptError> {
        let outcome = self
            .request(Method::POST, endpoint)
            .header("Idempotency-Key", idempotency_key)
            .json(payload)
            .send()
            .await;
        match outcome {
            Ok(response) if is_retryable_status(response.status()) => {
                Err(ReportAttemptError::Transient {
                    detail: format!("HTTP {}", response.status().as_u16()),
                    retry_after: retry_after(response.headers()),
                })
            }
            Ok(response) => match Self::report_outcome(response, item_count).await {
                Ok(acknowledgement) => Ok(acknowledgement),
                Err(CoreError::Api(error)) if is_retryable_transport_error(&error) => {
                    Err(ReportAttemptError::transient(&error))
                }
                Err(error) => Err(ReportAttemptError::Rejected(error)),
            },
            Err(error) if is_retryable_transport_error(&error) => {
                Err(ReportAttemptError::transient(&error))
            }
            Err(error) => Err(ReportAttemptError::Rejected(CoreError::Api(error))),
        }
    }

    async fn report_outcome(
        response: Response,
        item_count: usize,
    ) -> Result<ReportAcknowledgement, CoreError> {
        let status = response.status();
        if status == StatusCode::CONFLICT {
            return Err(CoreError::ReportRejected {
                status: status.as_u16(),
                detail: conflict_detail(response).await,
            });
        }
        if status == StatusCode::UNPROCESSABLE_ENTITY || status == StatusCode::PAYLOAD_TOO_LARGE {
            return Err(CoreError::ReportRejected {
                status: status.as_u16(),
                detail: rejection_detail(response).await,
            });
        }
        let response = response.error_for_status()?;
        if response.status() == StatusCode::NO_CONTENT {
            return Ok(ReportAcknowledgement::default());
        }
        if response.status() != StatusCode::OK {
            return Err(CoreError::InvalidReportAcknowledgement(format!(
                "unexpected HTTP {} for report",
                response.status().as_u16()
            )));
        }
        // Body read failures are transport errors and retried by the caller.
        let body = response.bytes().await?;
        let acknowledgement = serde_json::from_slice::<ApiEnvelope<ReportAcknowledgement>>(&body)
            .map(|envelope| envelope.data)
            .map_err(|error| {
                CoreError::InvalidReportAcknowledgement(format!(
                    "acknowledgement body does not match the contract: {error}"
                ))
            })?;
        // The control plane defines `accepted_count` as the number of items in
        // the request, duplicates included. Anything else means part of the
        // batch is not known to be persisted.
        if u64::try_from(item_count)
            .is_ok_and(|expected| acknowledgement.accepted_count != expected)
        {
            return Err(CoreError::InvalidReportAcknowledgement(format!(
                "acknowledgement accepted {} of {item_count} items",
                acknowledgement.accepted_count
            )));
        }
        if acknowledgement.duplicate_count > acknowledgement.accepted_count
            || acknowledgement.last_sequence < acknowledgement.first_sequence
        {
            return Err(CoreError::InvalidReportAcknowledgement(format!(
                "acknowledgement counters are inconsistent: {} duplicates of {} items, sequence {} to {}",
                acknowledgement.duplicate_count,
                acknowledgement.accepted_count,
                acknowledgement.first_sequence,
                acknowledgement.last_sequence
            )));
        }
        if acknowledgement.duplicate_count > 0 {
            debug!(
                duplicate_count = acknowledgement.duplicate_count,
                "control plane deduplicated retried report items"
            );
        }
        Ok(acknowledgement)
    }

    async fn post_terminal<T: Serialize + ?Sized>(
        &self,
        endpoint: &str,
        payload: &T,
        expected: CommandStatus,
    ) -> Result<(), CoreError> {
        let response = self
            .send_with_retry(|| self.request(Method::POST, endpoint).json(payload))
            .await?;
        if response.status() != StatusCode::CONFLICT {
            response.error_for_status()?;
            return Ok(());
        }
        let terminal = response.json::<TerminalConflictPayload>().await?;
        if terminal.status == expected {
            return Ok(());
        }
        Err(CoreError::CommandTerminalConflict(
            match terminal.terminal_at {
                Some(terminal_at) => format!("{:?} at {terminal_at}", terminal.status),
                None => format!("{:?}", terminal.status),
            },
        ))
    }

    /// Sends an idempotent request, retrying transport failures and
    /// `408`/`429`/`5xx` responses with bounded exponential backoff and
    /// jitter, waiting at least as long as a `Retry-After` header asks (see
    /// [`RetryPolicy::delay`]). Any other response is returned to the caller
    /// for status-specific handling.
    async fn send_with_retry(
        &self,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<Response, CoreError> {
        let mut backoff = self.retry.backoff();
        let mut attempt: u32 = 1;
        loop {
            let outcome = build().send().await;
            let retryable = match &outcome {
                Ok(response) => is_retryable_status(response.status()),
                Err(error) => is_retryable_transport_error(error),
            };
            if !retryable {
                return outcome.map_err(CoreError::Api);
            }
            let Some(step) = backoff.next() else {
                return outcome.map_err(CoreError::Api);
            };
            match &outcome {
                Ok(response) => {
                    let delay = self.retry.delay(step, retry_after(response.headers()));
                    warn!(
                        status = response.status().as_u16(),
                        attempt,
                        delay_ms = delay.as_millis(),
                        "control-plane request will be retried"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(error) => {
                    warn!(
                        %error,
                        attempt,
                        delay_ms = step.as_millis(),
                        "control-plane request will be retried"
                    );
                    tokio::time::sleep(step).await;
                }
            }
            attempt = attempt.saturating_add(1);
        }
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

fn is_retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

/// Reads `Retry-After` as delay-seconds or an HTTP-date (RFC 9110 §10.2.3).
/// A date in the past means "now"; anything unreadable is ignored.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = httpdate::parse_http_date(value).ok()?;
    Some(
        at.duration_since(SystemTime::now())
            .unwrap_or(Duration::ZERO),
    )
}

async fn conflict_detail(response: Response) -> String {
    match response.json::<ConflictPayload>().await {
        Ok(ConflictPayload {
            status: Some(status),
            terminal_at: Some(terminal_at),
            ..
        }) => format!("command is {status:?} at {terminal_at}"),
        Ok(ConflictPayload {
            status: Some(status),
            ..
        }) => format!("command is {status:?}"),
        Ok(ConflictPayload {
            message: Some(message),
            ..
        }) => message,
        _ => "command conflict".to_owned(),
    }
}

async fn rejection_detail(response: Response) -> String {
    response
        .json::<RejectionPayload>()
        .await
        .ok()
        .and_then(|payload| payload.message)
        .unwrap_or_else(|| "report rejected by control plane".to_owned())
}

/// Restricts the code to `[A-Za-z0-9._-]` and 64 characters as the control
/// plane does, so a rejected code never masks the runtime failure.
fn sanitize_error_code(code: &str) -> String {
    let sanitized = code
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .take(MAX_ERROR_CODE_CHARS)
        .collect::<String>();
    if sanitized.is_empty() {
        "runtime_execution_failed".to_owned()
    } else {
        sanitized
    }
}

/// Removes control, bidi, and zero-width characters and bounds the message to
/// 1000 characters, matching the control-plane sanitisation.
fn sanitize_error_message(message: &str) -> String {
    let sanitized = message
        .chars()
        .filter(|character| !is_disallowed_message_char(*character))
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect::<String>();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        "runtime execution failed".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_disallowed_message_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    data: T,
}

#[derive(Debug, Serialize)]
struct FailCommandPayload<'a> {
    error_code: &'a str,
    error_message: &'a str,
}

#[derive(Deserialize)]
struct TerminalConflictPayload {
    status: CommandStatus,
    #[serde(default)]
    terminal_at: Option<String>,
}

#[derive(Deserialize)]
struct ConflictPayload {
    #[serde(default)]
    status: Option<CommandStatus>,
    #[serde(default)]
    terminal_at: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct RejectionPayload {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize)]
struct RepositoryCredentialLeasePayload {
    username: String,
    token: String,
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    use super::{retry_after, sanitize_error_code, sanitize_error_message};

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_str(value).expect("header value"),
        );
        headers
    }

    #[test]
    fn retry_after_reads_seconds_and_http_dates() {
        assert_eq!(retry_after(&headers("7")), Some(Duration::from_secs(7)));
        assert_eq!(retry_after(&headers(" 0 ")), Some(Duration::ZERO));
        let later = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(120));
        let delay = retry_after(&headers(&later)).expect("an HTTP-date is a delay");
        assert!(delay > Duration::from_secs(100) && delay <= Duration::from_secs(120));
        assert_eq!(
            retry_after(&headers("Wed, 21 Oct 2015 07:28:00 GMT")),
            Some(Duration::ZERO),
            "a date in the past means retry now"
        );
        assert_eq!(retry_after(&headers("soon")), None);
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn error_code_is_restricted_to_the_control_plane_alphabet() {
        assert_eq!(
            sanitize_error_code("runtime build/failed: x"),
            "runtime_build_failed__x"
        );
        assert_eq!(sanitize_error_code("").as_str(), "runtime_execution_failed");
        assert_eq!(sanitize_error_code(&"a".repeat(100)).len(), 64);
    }

    #[test]
    fn error_message_drops_control_and_bidi_characters_and_is_bounded() {
        assert_eq!(
            sanitize_error_message("git\u{202E} failed\n\u{200B}badly\u{FEFF}"),
            "git failedbadly"
        );
        assert_eq!(
            sanitize_error_message(&"x".repeat(2_000)).chars().count(),
            1_000
        );
        assert_eq!(sanitize_error_message("\n\t"), "runtime execution failed");
    }
}
