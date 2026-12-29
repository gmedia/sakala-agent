//! The platform's export bucket, read and swept through `rc` in the RustFS
//! container, as root there and without a key in the agent.

use std::{net::SocketAddr, time::Duration};

use sakala_agent_core::ports::RuntimeExecutionError;
use sakala_agent_protocol::{DATABASE_EXPORTS_BUCKET, ExportObjectKey, buckets::error_codes};
use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tracing::{info, warn};

use crate::{
    CommandSpec, NullOutputSink, ProcessOutput, ProcessRunner, TokioProcessRunner,
    object_storage::{RC_ALIAS, RC_SCRIPT},
};

const RC_LIMIT: Duration = Duration::from_secs(30);
/// The container's `timeout` stops `rc` before the agent stops waiting.
const RC_SERVER_LIMIT_SECONDS: &str = "25";

/// The longest any file stays, whatever its name says.
const MAX_AGE: time::Duration = time::Duration::hours(25);

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    items: Vec<Object>,
}

#[derive(Debug, Deserialize)]
struct Object {
    key: String,
    #[serde(default)]
    last_modified: Option<String>,
}

#[derive(Deserialize)]
struct Quota {
    #[serde(default)]
    quota: Option<u64>,
}

impl Object {
    /// Past the expiry in its name, or older than any export may be.
    fn is_due(&self, now: OffsetDateTime) -> bool {
        let expired = ExportObjectKey::parse(&self.key)
            .is_some_and(|key| key.expires_at() <= now.unix_timestamp());
        let old = self
            .last_modified
            .as_deref()
            .and_then(|modified| OffsetDateTime::parse(modified, &Rfc3339).ok())
            .is_some_and(|modified| modified + MAX_AGE <= now);
        expired || old
    }

    /// Whether the key is a plain file name, safe as part of an `rc` path.
    fn is_plain(&self) -> bool {
        !self.key.is_empty()
            && self
                .key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    }
}

pub struct ExportBucket {
    runner: TokioProcessRunner,
    container: String,
}

impl ExportBucket {
    pub fn new(container: String) -> Self {
        Self {
            runner: TokioProcessRunner::new(RC_LIMIT),
            container,
        }
    }

    async fn exec(&self, args: &[&str]) -> Result<ProcessOutput, RuntimeExecutionError> {
        let spec = args.iter().fold(
            CommandSpec::new("docker").arg("exec").arg(&self.container),
            |spec, arg| spec.arg(*arg),
        );
        let output = self
            .runner
            .run(&spec, &NullOutputSink)
            .await
            .map_err(|error| unavailable(format!("docker exec could not run: {error}")))?;
        if output.success {
            Ok(output)
        } else {
            Err(unavailable(format!(
                "the object storage container refused a command ({})",
                crate::error::describe_exit(output.code)
            )))
        }
    }

    async fn rc(&self, args: &[&str]) -> Result<ProcessOutput, RuntimeExecutionError> {
        let command = [
            &["sh", "-c", RC_SCRIPT, "rc", RC_SERVER_LIMIT_SECONDS],
            args,
        ]
        .concat();
        self.exec(&command).await
    }

    /// Where RustFS listens on this node, which only its container knows.
    pub async fn address(&self) -> Result<SocketAddr, RuntimeExecutionError> {
        let output = self.exec(&["printenv", "RUSTFS_ADDRESS"]).await?;
        output
            .stdout
            .trim()
            .parse()
            .map_err(|_| unavailable("RUSTFS_ADDRESS is not an address and port".to_owned()))
    }

    /// The bucket must exist and have a quota: without one the total of all
    /// quotas cannot be computed and every new tenant bucket fails.
    pub async fn check(&self) -> Result<(), RuntimeExecutionError> {
        let output = self
            .rc(&["quota", "info", &target(""), "--json"])
            .await
            .map_err(|error| {
                unavailable(format!(
                    "bucket {DATABASE_EXPORTS_BUCKET} cannot be read: {error}"
                ))
            })?;
        let quota: Quota = serde_json::from_str(&output.stdout)
            .map_err(|_| unavailable("the bucket quota was not understood".to_owned()))?;
        if quota.quota.is_some_and(|quota| quota > 0) {
            Ok(())
        } else {
            Err(unavailable(format!(
                "bucket {DATABASE_EXPORTS_BUCKET} has no quota"
            )))
        }
    }

    /// Deletes every file that is due, without asking the control plane.
    pub async fn delete_expired(&self, now: OffsetDateTime) -> Result<(), RuntimeExecutionError> {
        let output = self.rc(&["ls", &target("/"), "--json"]).await?;
        let listing: Listing = serde_json::from_str(&output.stdout)
            .map_err(|_| unavailable("the bucket listing was not understood".to_owned()))?;
        for object in listing.items.iter().filter(|object| object.is_due(now)) {
            if !object.is_plain() {
                warn!("an old file in the export bucket has an unexpected name and was left");
                continue;
            }
            self.rc(&["rm", &target(&format!("/{}", object.key))])
                .await?;
            info!("deleted an expired export file");
        }
        Ok(())
    }
}

fn target(suffix: &str) -> String {
    format!("{RC_ALIAS}/{DATABASE_EXPORTS_BUCKET}{suffix}")
}

fn unavailable(message: String) -> RuntimeExecutionError {
    RuntimeExecutionError::new(error_codes::BUCKET_ADMIN_UNAVAILABLE, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_due_by_its_name_or_by_its_age() {
        // `rc ls sakala/x-database-exports/ --json` of rc 0.1.37.
        let listing: Listing = serde_json::from_str(
            r#"{"items":[
              {"key":"e1798550000-0123456789abcdef0123456789abcdef.dump","size_bytes":3,"size_human":"3 B","last_modified":"2026-12-29T01:07:00Z","etag":"x","storage_class":"STANDARD","is_dir":false},
              {"key":"stray name","last_modified":"2026-12-28T01:07:00Z","is_dir":false}
            ],"truncated":false}"#,
        )
        .expect("listing");
        let at = |seconds| OffsetDateTime::from_unix_timestamp(seconds).expect("time");
        let export = &listing.items[0];
        assert!(!export.is_due(at(1_798_549_999)));
        assert!(export.is_due(at(1_798_550_000)));
        assert!(export.is_plain());

        let stray = &listing.items[1];
        assert!(!stray.is_due(at(1_798_506_000)));
        assert!(stray.is_due(at(1_798_514_000)));
        assert!(!stray.is_plain());
    }
}
