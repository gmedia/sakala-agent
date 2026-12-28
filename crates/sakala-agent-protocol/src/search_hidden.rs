//! The per-project option that asks search engines to leave a site out: the
//! node router adds `X-Robots-Tag: noindex` to every response of the
//! project's route, on its own domain and its custom domains alike.
//!
//! Every command that writes a project route may carry the current value, and
//! [`CommandType::UpdateProjectSearchHidden`](crate::CommandType::UpdateProjectSearchHidden)
//! changes it without a deployment. Sent only to a node that advertises
//! [`SEARCH_HIDDEN_CAPABILITY`].

use serde::{Deserialize, Serialize};

use crate::ProjectRouteUpdate;

/// Capability of a node that reads `search_hidden` on `DeployProject`,
/// `WakeProject`, `RestartProject`, and `SleepProject`, and runs
/// `UpdateProjectSearchHidden`.
pub const SEARCH_HIDDEN_CAPABILITY: &str = "search-hidden";

/// Payload of `UpdateProjectSearchHidden`. The field is required.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UpdateProjectSearchHiddenPayload {
    pub search_hidden: bool,
}

/// Result of `UpdateProjectSearchHidden`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UpdateProjectSearchHiddenResult {
    pub status: ProjectRouteUpdate,
    /// Whether the project's route sends `noindex` now. `false` with
    /// `no_route`.
    pub search_hidden: bool,
}
