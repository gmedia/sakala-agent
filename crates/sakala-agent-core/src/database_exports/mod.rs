//! Exports of managed databases: the periodic cleanup, and whether the node
//! advertises `database-exports`.

pub mod worker;

use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the node can export right now, written by the worker and read by
/// every heartbeat. `pg_hba.conf` and the export bucket belong to the operator
/// and can be put in place, or taken away, while the agent runs.
#[derive(Debug, Default)]
pub struct ExportReadiness(AtomicBool);

impl ExportReadiness {
    pub fn set(&self, ready: bool) {
        self.0.store(ready, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}
