//! Outbound connections of workloads, as two contracts:
//!
//! - [`EgressSummary`], the file `sakala-egress-watch` writes on a runtime node
//!   and the agent reads. It knows container addresses, not projects.
//! - [`WorkloadEgressReport`], the optional `metadata.workloads.egress` of a
//!   heartbeat, where the agent has replaced addresses with projects.
//!
//! Neither ever holds a destination address: only counts and destination ports.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// Capability of a node whose agent reads the summary of `sakala-egress-watch`
/// and reports `metadata.workloads.egress`. Advertised only while
/// `SAKALA_EGRESS_SUMMARY_FILE` is set.
pub const EGRESS_WATCH_CAPABILITY: &str = "egress-watch";

/// Version of [`EgressSummary`]. A reader ignores a file of another version.
pub const EGRESS_SUMMARY_VERSION: u32 = 1;

/// How many destination ports a window names at most.
pub const MAX_TOP_DESTINATION_PORTS: usize = 5;

/// Most entries of `metadata.workloads.egress.items` in one heartbeat;
/// `metadata.detail_counts.egress` keeps the full count.
pub const MAX_WORKLOAD_EGRESS_ITEMS: usize = 50;

/// Transport protocol of a destination port.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EgressProtocol {
    Tcp,
    Udp,
    /// Another protocol with ports, such as SCTP.
    Other,
}

/// A destination port with the connections opened to it, on any address.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressPort {
    pub protocol: EgressProtocol,
    pub port: u16,
    pub new_conns: u64,
}

/// What one source opened during a window.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressCounts {
    /// New connections: TCP connections, UDP flows, and ICMP exchanges.
    /// Always the full count, also when `distinct_capped` is `true`.
    pub new_conns: u64,
    pub distinct_dst_ips: u64,
    /// Distinct address, protocol, and port combinations.
    pub distinct_dst_pairs: u64,
    /// Distinct protocol and port combinations. ICMP has no port.
    pub distinct_dst_ports: u64,
    /// Whether the source passed the number of pairs the watcher remembers per
    /// minute, so that the `distinct_*` values are lower bounds.
    pub distinct_capped: bool,
    /// The ports with the most new connections, most first.
    pub top_dst_ports: Vec<EgressPort>,
}

/// How completely a window was observed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressCoverage {
    #[serde(with = "time::serde::rfc3339")]
    pub started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub ended_at: OffsetDateTime,
    /// Seconds of the window during which events were being received.
    pub observed_seconds: u64,
    /// New connections of the node, of any source, whose event was lost, so the
    /// counts are too low by at most this many. `null` when it is unknown.
    pub lost_events: Option<u64>,
}

/// `summary.json` of `sakala-egress-watch`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressSummary {
    pub version: u32,
    pub last_minute: EgressCoverage,
    /// Covers less than 10 minutes after the watcher started.
    pub last_10_minutes: EgressCoverage,
    /// Connections of the last minute from container addresses beyond the
    /// number the watcher follows.
    pub untracked_new_conns: u64,
    /// Packets the kernel dropped in the last minute because it could not
    /// follow their connection, mostly a full connection table. They never
    /// become events. `null` when the kernel does not say.
    pub refused_new_conns: Option<u64>,
    /// Connections the kernel follows now, and the most it can follow.
    pub conntrack_entries: Option<u64>,
    pub conntrack_max: Option<u64>,
    /// Every container address that opened a connection in the last minute.
    pub sources: Vec<EgressSource>,
}

/// One container address of [`EgressSummary`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressSource {
    pub address: Ipv4Addr,
    pub last_minute: EgressSourceWindow,
    pub last_10_minutes: EgressSourceWindow,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EgressSourceWindow {
    /// When the first connection of the window was seen. A container or a
    /// network younger than this cannot have opened it, which is how the agent
    /// avoids blaming the next holder of a reused address.
    #[serde(with = "time::serde::rfc3339")]
    pub first_seen_at: OffsetDateTime,
    #[serde(flatten)]
    pub counts: EgressCounts,
}

/// `metadata.workloads.egress`, sent once per summary.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkloadEgressReport {
    pub last_minute: EgressCoverage,
    pub last_10_minutes: EgressCoverage,
    pub node: NodeEgress,
    /// Only sources above the report floor, the most distinct pairs first.
    pub items: Vec<WorkloadEgress>,
}

/// New connections of every workload of the node in the last minute, also of
/// those below the report floor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct NodeEgress {
    /// All of them, the unattributed and untracked ones included.
    pub new_conns: u64,
    /// Those whose project is not certain, for example because the container
    /// and its network were gone when the agent looked.
    pub unattributed_new_conns: u64,
    pub untracked_new_conns: u64,
    pub refused_new_conns: Option<u64>,
    pub conntrack_entries: Option<u64>,
    pub conntrack_max: Option<u64>,
}

/// One entry of `metadata.workloads.egress.items`: what one container address
/// of a project opened.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WorkloadEgress {
    pub project_id: Uuid,
    /// `null` when the project is certain but the container is not: a release
    /// or job container, or an address that changed hands inside the project
    /// during the minute. `replica` is then `null` too and `process` is absent.
    pub deployment_id: Option<Uuid>,
    pub replica: Option<u32>,
    /// The worker process of the container. Absent for the web process, and
    /// when `deployment_id` is `null`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    pub last_minute: EgressCounts,
    /// The same address over 10 minutes, all of it by this project but maybe by
    /// more than one of its containers. `null` when an earlier project may have
    /// held the address during that time.
    pub last_10_minutes: Option<EgressCounts>,
}
