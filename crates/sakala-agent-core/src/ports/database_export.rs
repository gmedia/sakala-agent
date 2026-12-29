use async_trait::async_trait;
use sakala_agent_protocol::{ExportDatabasePayload, ExportDatabaseResult};
use tokio_util::sync::CancellationToken;

use super::RuntimeExecutionError;

/// Exports managed databases to the platform's export bucket.
///
/// A separate port from [`super::DatabaseAdmin`] and
/// [`super::ObjectStorageAdmin`] because it needs both hosts on one node and
/// runs for minutes: it must hold neither the PostgreSQL admin connection nor
/// the bucket command lock meanwhile.
#[async_trait]
pub trait DatabaseExporter: Send + Sync {
    /// Dumps one database and uploads the file. The temporary role and the
    /// container are gone when this returns, whatever the outcome; what a
    /// killed agent leaves behind is removed by [`Self::sweep`].
    async fn export(
        &self,
        payload: &ExportDatabasePayload,
        cancellation: CancellationToken,
    ) -> Result<ExportDatabaseResult, RuntimeExecutionError>;

    /// Why the node cannot export right now, `None` when it can.
    async fn unavailable_reason(&self) -> Option<String>;

    /// Removes leftover export roles and containers, and export files past
    /// their expiry. Never touches the export that is running. Problems are
    /// logged; the next sweep tries again.
    async fn sweep(&self);
}
