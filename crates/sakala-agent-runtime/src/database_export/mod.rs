//! Exports of managed databases (`SAKALA_DATABASE_EXPORTS_ENABLED`): one
//! `pg_dump` in a throwaway container as a temporary role, spooled to an
//! unnamed file, then uploaded to the platform's export bucket.
//!
//! What each step may reach is kept narrow. The role is a member of one tenant
//! role and admitted by `pg_hba.conf` to managed databases from loopback only;
//! it is disarmed before the upload starts. The container has no capabilities,
//! no writable root, and no log driver, because `pg_dump` prints the data on
//! stdout and Docker would keep it. The spool file has no name, so the kernel
//! frees it when the agent dies.
//!
//! No error or log line here holds the upload URL, a password, or what
//! `pg_dump` printed.

mod bucket;
mod dump;
mod role;
mod sql;
mod upload;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::ports::{DatabaseExporter, RuntimeExecutionError};
use sakala_agent_protocol::{ExportDatabasePayload, ExportDatabaseResult, export_error_codes};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use self::{bucket::ExportBucket, dump::DumpRunner, role::ExportRoles};
use crate::database::PostgresAdminConfig;

pub use dump::EXPORT_CONTAINER_LABEL;
pub use sql::ExportRoleName;

/// Turns exports on for a node that hosts both databases and buckets.
pub const DATABASE_EXPORTS_ENABLED_ENV: &str = "SAKALA_DATABASE_EXPORTS_ENABLED";

/// Names the container that runs PostgreSQL, whose image `pg_dump` comes from.
pub const DATABASE_CONTAINER_ENV: &str = "SAKALA_DATABASE_CONTAINER";

/// The container `compose.databases.yaml` in sakala-deployment starts.
pub const DEFAULT_DATABASE_CONTAINER: &str = "sakala-databases-postgres-1";

/// Longest wait for the role to be removed inside the command. What is left
/// is disarmed already and goes with the next sweep.
const CLEANUP_LIMIT: Duration = Duration::from_secs(30);

/// Longest one sweep spends on removing roles. A tenant can hold a lock that
/// keeps a disarmed role from being dropped, and that must delay neither the
/// other cleanup nor the node's readiness.
const ROLE_SWEEP_LIMIT: Duration = Duration::from_secs(60);

/// How often [`remove_export_leftovers`] tries a PostgreSQL that does not
/// answer yet.
const LEFTOVERS_RETRY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct DatabaseExportConfig {
    pub admin: PostgresAdminConfig,
    /// The container that runs PostgreSQL.
    pub database_container: String,
    /// The container that runs RustFS.
    pub object_storage_container: String,
    /// `https://host[:port]` the control plane signs upload URLs for.
    pub public_endpoint: String,
    /// Where the unnamed spool file is made.
    pub spool_dir: PathBuf,
    /// Disk that stays free on the node, in bytes.
    pub min_free_bytes: u64,
}

/// [`DatabaseExporter`] over Docker, PostgreSQL, and RustFS on this node.
pub struct PgDumpExporter {
    inner: Arc<Inner>,
}

struct Inner {
    public_endpoint: String,
    roles: ExportRoles,
    dump: DumpRunner,
    bucket: ExportBucket,
    /// The export that is running, set before its role and container exist and
    /// cleared after they are gone, so a sweep never takes them away.
    running: Mutex<Option<Uuid>>,
}

/// Holds the node's only export slot.
struct Slot<'a>(&'a Inner);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        *self.0.lock_running() = None;
    }
}

impl PgDumpExporter {
    #[must_use]
    pub fn new(config: DatabaseExportConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                public_endpoint: config.public_endpoint,
                roles: ExportRoles::new(config.admin),
                dump: DumpRunner::new(
                    config.database_container,
                    config.spool_dir,
                    config.min_free_bytes,
                ),
                bucket: ExportBucket::new(config.object_storage_container),
                running: Mutex::new(None),
            }),
        }
    }
}

impl Inner {
    fn lock_running(&self) -> std::sync::MutexGuard<'_, Option<Uuid>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_running(&self, name: &str) -> bool {
        self.lock_running().is_some_and(|id| {
            ExportRoleName::new(id).as_str() == name || dump::container(id) == name
        })
    }

    fn take_slot(&self, id: Uuid) -> Result<Slot<'_>, RuntimeExecutionError> {
        let mut running = self.lock_running();
        if running.is_some() {
            return Err(RuntimeExecutionError::new(
                export_error_codes::BUSY,
                "another export is running on this node",
            ));
        }
        *running = Some(id);
        Ok(Slot(self))
    }

    async fn export(
        &self,
        payload: &ExportDatabasePayload,
        cancellation: &CancellationToken,
    ) -> Result<ExportDatabaseResult, RuntimeExecutionError> {
        if payload.upload_url.origin() != self.public_endpoint {
            return Err(RuntimeExecutionError::new(
                export_error_codes::UPLOAD_URL_INVALID,
                "upload_url is not on this node's object storage endpoint",
            ));
        }
        if payload.upload_url.key().expires_at() <= OffsetDateTime::now_utc().unix_timestamp() {
            return Err(RuntimeExecutionError::new(
                export_error_codes::UPLOAD_URL_INVALID,
                "the file the export was asked for has already expired",
            ));
        }
        let id = Uuid::new_v4();
        let _slot = self.take_slot(id)?;
        // Before the dump, so a stopped object storage costs no work.
        let address = self.bucket.address().await.map_err(|error| {
            RuntimeExecutionError::new(export_error_codes::STORAGE_UNAVAILABLE, error.to_string())
        })?;
        let role = ExportRoleName::new(id);
        let spool = self.dump.spool(payload.limits.file_bytes).await?;
        let image = self.dump.image().await?;

        // From here on the role may exist, so it is removed on every path.
        let dumped = async {
            let login = self
                .roles
                .create(&role, payload, dump::limit(&payload.limits))
                .await?;
            if cancellation.is_cancelled() {
                return Err(cancelled());
            }
            self.dump
                .run(id, &image, &login, payload, spool, cancellation)
                .await
        }
        .await;
        match tokio::time::timeout(CLEANUP_LIMIT, self.roles.remove(role.as_str())).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(
                role = role.as_str(), %error,
                "the export role could not be removed; the next sweep tries again"
            ),
            Err(_) => warn!(
                role = role.as_str(),
                "removing the export role took too long; the next sweep tries again"
            ),
        }
        let file = dumped?;

        tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = upload::put(address, &payload.upload_url, &file) => result?,
        }
        info!(
            database = %payload.database,
            size_bytes = file.size_bytes,
            "database exported"
        );
        Ok(ExportDatabaseResult {
            database: payload.database.clone(),
            object_key: payload.upload_url.key().clone(),
            size_bytes: file.size_bytes,
            sha256: file.sha256,
        })
    }

    async fn sweep(&self) {
        if let Err(error) = self.bucket.delete_expired(OffsetDateTime::now_utc()).await {
            warn!(%error, "expired export files could not be deleted");
        }
        remove_leftovers(&self.roles, |name| self.is_running(name)).await;
    }
}

/// Removes the containers and roles of exports that were interrupted. False
/// when the roles could not even be listed, as while PostgreSQL starts.
async fn remove_leftovers(roles: &ExportRoles, is_running: impl Fn(&str) -> bool) -> bool {
    match dump::leftovers().await {
        Ok(containers) => {
            for container in containers.iter().filter(|name| !is_running(name)) {
                info!(%container, "removing the container of an interrupted export");
                dump::remove(container).await;
            }
        }
        Err(error) => warn!(%error, "leftover export containers could not be listed"),
    }
    let leftovers = match roles.leftovers().await {
        Ok(leftovers) => leftovers,
        Err(error) => {
            warn!(%error, "leftover export roles could not be listed");
            return false;
        }
    };
    // Every role is made harmless before any time goes into dropping one.
    for role in leftovers.iter().filter(|name| !is_running(name)) {
        if let Err(error) = roles.disarm(role).await {
            warn!(%role, %error, "a leftover export role could not be disarmed");
        }
    }
    let removed = async {
        for role in leftovers.iter().filter(|name| !is_running(name)) {
            match roles.remove(role).await {
                Ok(()) => info!(%role, "removed the role of an interrupted export"),
                Err(error) => warn!(
                    %role, %error,
                    "a leftover export role is disarmed but could not be removed"
                ),
            }
        }
    };
    if tokio::time::timeout(ROLE_SWEEP_LIMIT, removed)
        .await
        .is_err()
    {
        warn!(
            roles = leftovers.len(),
            "removing leftover export roles took too long; the next sweep goes on"
        );
    }
    true
}

/// Removes once what an interrupted export left on a node whose exports were
/// turned off since, as soon as PostgreSQL answers. Changes nothing on a node
/// that never had one.
pub async fn remove_export_leftovers(admin: PostgresAdminConfig) {
    let roles = ExportRoles::new(admin);
    while !remove_leftovers(&roles, |_| false).await {
        tokio::time::sleep(LEFTOVERS_RETRY_INTERVAL).await;
    }
}

fn cancelled() -> RuntimeExecutionError {
    RuntimeExecutionError::new(export_error_codes::CANCELLED, "the export was cancelled")
}

#[async_trait]
impl DatabaseExporter for PgDumpExporter {
    /// Runs in its own task: the processor drops this future one second after
    /// a deadline, which is less than removing the role can take.
    async fn export(
        &self,
        payload: &ExportDatabasePayload,
        cancellation: CancellationToken,
    ) -> Result<ExportDatabaseResult, RuntimeExecutionError> {
        let token = cancellation.child_token();
        let _cancel_when_dropped = token.clone().drop_guard();
        let inner = Arc::clone(&self.inner);
        let payload = payload.clone();
        tokio::spawn(async move { inner.export(&payload, &token).await })
            .await
            .unwrap_or_else(|_| {
                Err(RuntimeExecutionError::new(
                    export_error_codes::FAILED,
                    "the export stopped unexpectedly",
                ))
            })
    }

    async fn unavailable_reason(&self) -> Option<String> {
        let checks = async {
            self.inner.roles.check().await?;
            self.inner.dump.image().await?;
            self.inner.bucket.address().await?;
            self.inner.bucket.check().await
        };
        checks.await.err().map(|error| error.to_string())
    }

    async fn sweep(&self) {
        self.inner.sweep().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sakala_agent_core::ports::SecretString;

    fn exporter() -> PgDumpExporter {
        PgDumpExporter::new(DatabaseExportConfig {
            admin: PostgresAdminConfig::parse(&SecretString::new(
                "postgresql://postgres:x@127.0.0.1:1/postgres",
            ))
            .expect("dsn"),
            database_container: "sakala-no-such-container".to_owned(),
            object_storage_container: "sakala-no-such-container".to_owned(),
            public_endpoint: "https://s3.example.test".to_owned(),
            spool_dir: std::env::temp_dir(),
            min_free_bytes: 0,
        })
    }

    #[test]
    fn one_export_holds_the_slot_and_only_its_own_leftovers_are_spared() {
        let exporter = exporter();
        let id = Uuid::new_v4();
        let slot = exporter.inner.take_slot(id).expect("slot");
        let busy = exporter
            .inner
            .take_slot(Uuid::new_v4())
            .err()
            .expect("busy");
        assert_eq!(busy.code(), export_error_codes::BUSY);
        assert!(exporter.inner.is_running(ExportRoleName::new(id).as_str()));
        assert!(exporter.inner.is_running(&dump::container(id)));
        assert!(!exporter.inner.is_running(&dump::container(Uuid::new_v4())));
        drop(slot);
        assert!(!exporter.inner.is_running(&dump::container(id)));
    }

    #[tokio::test]
    async fn a_url_for_another_endpoint_or_an_expired_file_starts_nothing() {
        let payload = |origin: &str, expiry: u32| {
            ExportDatabasePayload::from_value(&serde_json::json!({
                "database": "p_0123456789abcdef",
                "role": "p_fedcba9876543210",
                "upload_url": format!("{origin}/x-database-exports/e{expiry}-0123456789abcdef0123456789abcdef.dump?X-Amz-Signature=5ecre7"),
                "limits": { "database_bytes": 1, "file_bytes": 1, "timeout_seconds": 1 },
            }))
            .expect("payload")
        };
        let exporter = exporter();
        for payload in [
            payload("https://attacker.example", 4_000_000_000),
            payload("http://s3.example.test", 4_000_000_000),
            payload("https://s3.example.test", 1_700_000_000),
        ] {
            let error = exporter
                .export(&payload, CancellationToken::new())
                .await
                .expect_err("refused");
            assert_eq!(error.code(), export_error_codes::UPLOAD_URL_INVALID);
            assert!(!error.to_string().contains("5ecre7"));
        }
    }
}
