//! `metadata.workloads.egress`: outbound connections per project, from the
//! summary `sakala-egress-watch` writes on the node.
//!
//! The summary knows addresses, and Docker gives the address of a stopped
//! container to the next one that starts. An address is therefore only read as
//! a container's, or a project's, when that container or network already existed
//! before the first connection of the window. What is not certain is counted as
//! unattributed and never blames a project.
//!
//! Nothing here can fail a heartbeat: without a fresh, whole summary the report
//! is left out.

use std::{
    io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use sakala_agent_protocol::{
    EGRESS_SUMMARY_VERSION, EgressCounts, EgressSource, EgressSummary, MAX_TOP_DESTINATION_PORTS,
    MAX_WORKLOAD_EGRESS_ITEMS, NodeEgress, WorkloadEgress, WorkloadEgressReport,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{fs::File, io::AsyncReadExt};
use tracing::{info, warn};

use crate::ports::{AddressOwner, RuntimeExecutor, RuntimeNetwork, WorkloadAddress};

/// Path of the summary. Unset, the default, turns the report off.
pub const EGRESS_SUMMARY_FILE_ENV: &str = "SAKALA_EGRESS_SUMMARY_FILE";

/// `metadata.workloads.egress` and `metadata.detail_counts.egress`.
const EGRESS_METADATA_KEY: &str = "egress";

/// A source is reported when its last minute reaches either of these. An app
/// that keeps its connections open stays far below both.
const REPORTED_NEW_CONNS: u64 = 60;
const REPORTED_DISTINCT_IPS: u64 = 20;

/// The watcher writes once a minute, so an older summary means it stopped.
const MAX_SUMMARY_AGE: time::Duration = time::Duration::seconds(150);
/// A summary from the future was written with another clock.
const MAX_SUMMARY_LEAD: time::Duration = time::Duration::seconds(5);

/// The largest summary the watcher writes is below a quarter of this.
const MAX_SUMMARY_BYTES: u64 = 1_024 * 1_024;

/// No node opens this many connections in 10 minutes. A larger number is
/// nonsense that the control plane might refuse together with the heartbeat.
const MAX_PLAUSIBLE_COUNT: u64 = u32::MAX as u64;

/// How long the watcher may take to see a connection: an event of a container
/// that stopped waits in the watcher's buffer and is stamped when it is read,
/// within a few seconds even for the largest buffer it accepts. What started
/// less than this before the first connection is not certain to have opened it.
const ATTRIBUTION_MARGIN: time::Duration = time::Duration::seconds(10);

/// How long reading the file and asking Docker may take together.
fn read_timeout() -> Duration {
    #[cfg(test)]
    {
        Duration::from_millis(200)
    }
    #[cfg(not(test))]
    {
        Duration::from_secs(7)
    }
}

/// Reads each summary once and remembers whether that fails, so a failure
/// streak is logged once.
pub struct EgressHeartbeat {
    path: PathBuf,
    state: Mutex<ReadState>,
}

#[derive(Default)]
struct ReadState {
    /// `last_minute.ended_at` of the summary reported last.
    reported: Option<OffsetDateTime>,
    failing: bool,
}

/// A report with the number of entries before the list was cut.
pub(crate) struct CountedReport {
    report: WorkloadEgressReport,
    found: usize,
}

impl EgressHeartbeat {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(ReadState::default()),
        }
    }

    /// The report of a summary that was not reported yet. A summary whose
    /// addresses could not be looked up is tried again at the next heartbeat.
    pub(crate) async fn report_if_new(
        &self,
        runtime: &dyn RuntimeExecutor,
    ) -> Option<CountedReport> {
        let result = match tokio::time::timeout(read_timeout(), self.read(runtime)).await {
            Ok(result) => result,
            Err(_) => Err("the read took too long".to_owned()),
        };
        match result {
            Ok(report) => {
                self.set_failing(None);
                report
            }
            Err(error) => {
                self.set_failing(Some(&error));
                None
            }
        }
    }

    /// `None` when the summary is the one reported last.
    async fn read(&self, runtime: &dyn RuntimeExecutor) -> Result<Option<CountedReport>, String> {
        let bytes = read_bounded(&self.path)
            .await
            .map_err(|error| error.to_string())?;
        let summary = parse(&bytes, OffsetDateTime::now_utc())?;
        let ended_at = summary.last_minute.ended_at;
        if self
            .state
            .lock()
            .is_ok_and(|state| state.reported == Some(ended_at))
        {
            return Ok(None);
        }
        let networks = if summary.sources.is_empty() {
            Vec::new()
        } else {
            runtime
                .bridge_networks()
                .await
                .map_err(|error| error.to_string())?
        };
        if let Ok(mut state) = self.state.lock() {
            state.reported = Some(ended_at);
        }
        Ok(Some(report(summary, &networks)))
    }

    fn set_failing(&self, error: Option<&str>) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let was_failing = std::mem::replace(&mut state.failing, error.is_some());
        match (was_failing, error) {
            (false, Some(error)) => warn!(
                path = %self.path.display(),
                error,
                "the egress summary could not be used; heartbeats omit egress until it can"
            ),
            (true, None) => info!("the egress summary is used again"),
            _ => {}
        }
    }
}

/// Adds the report only for a summary that was not reported yet.
pub(crate) fn insert_egress(metadata: &mut Value, counted: Option<&CountedReport>) {
    let Some(counted) = counted else { return };
    let Ok(report) = serde_json::to_value(&counted.report) else {
        return;
    };
    metadata["workloads"][EGRESS_METADATA_KEY] = report;
    metadata["detail_counts"][EGRESS_METADATA_KEY] = json!(counted.found);
}

async fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    // Opening a pipe would wait for its writer.
    if !tokio::fs::metadata(path).await?.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .await?
        .take(MAX_SUMMARY_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() as u64 > MAX_SUMMARY_BYTES {
        return Err(io::Error::other("it is too large"));
    }
    Ok(bytes)
}

fn parse(bytes: &[u8], now: OffsetDateTime) -> Result<EgressSummary, String> {
    /// Read first, so a newer layout is named as such and not as damage.
    #[derive(serde::Deserialize)]
    struct Versioned {
        version: u32,
    }

    let version = serde_json::from_slice::<Versioned>(bytes)
        .map_err(|error| format!("it is not a summary: {error}"))?
        .version;
    if version != EGRESS_SUMMARY_VERSION {
        return Err(format!("its version {version} is not supported"));
    }
    let summary = serde_json::from_slice::<EgressSummary>(bytes)
        .map_err(|error| format!("it is not a summary: {error}"))?;
    let age = now - summary.last_minute.ended_at;
    if age > MAX_SUMMARY_AGE || age < -MAX_SUMMARY_LEAD {
        return Err(format!("it is {} seconds old", age.whole_seconds()));
    }
    if !is_plausible(&summary) {
        return Err("its numbers contradict each other".to_owned());
    }
    Ok(summary)
}

fn is_plausible(summary: &EgressSummary) -> bool {
    let coverage = [&summary.last_minute, &summary.last_10_minutes];
    let node = [
        Some(summary.untracked_new_conns),
        summary.refused_new_conns,
        summary.conntrack_entries,
        summary.conntrack_max,
    ];
    let small = |count: u64| count <= MAX_PLAUSIBLE_COUNT;
    coverage.iter().all(|window| {
        small(window.observed_seconds)
            && window.lost_events.is_none_or(small)
            && window.started_at <= window.ended_at
    }) && node.into_iter().flatten().all(small)
        && summary
            .sources
            .iter()
            .flat_map(|source| [&source.last_minute.counts, &source.last_10_minutes.counts])
            .all(|counts| {
                small(counts.new_conns)
                    && counts.distinct_dst_pairs <= counts.new_conns
                    && counts.distinct_dst_ips <= counts.distinct_dst_pairs
                    && counts.distinct_dst_ports <= counts.distinct_dst_pairs
                    && counts.top_dst_ports.len() <= MAX_TOP_DESTINATION_PORTS
                    && counts
                        .top_dst_ports
                        .iter()
                        .all(|port| port.new_conns <= counts.new_conns)
            })
}

fn report(summary: EgressSummary, networks: &[RuntimeNetwork]) -> CountedReport {
    let mut node = NodeEgress {
        new_conns: summary.untracked_new_conns,
        unattributed_new_conns: 0,
        untracked_new_conns: summary.untracked_new_conns,
        refused_new_conns: summary.refused_new_conns,
        conntrack_entries: summary.conntrack_entries,
        conntrack_max: summary.conntrack_max,
    };
    let mut items = Vec::new();
    for source in summary.sources {
        let new_conns = source.last_minute.counts.new_conns;
        match attribute(source, networks) {
            Attribution::Platform => continue,
            Attribution::Unknown => node.unattributed_new_conns += new_conns,
            Attribution::Project(item) if is_reported(&item.last_minute) => items.push(item),
            Attribution::Project(_) => {}
        }
        node.new_conns += new_conns;
    }
    items.sort_by_key(|item| {
        std::cmp::Reverse((
            item.last_minute.distinct_dst_pairs,
            item.last_minute.new_conns,
        ))
    });
    let found = items.len();
    items.truncate(MAX_WORKLOAD_EGRESS_ITEMS);
    CountedReport {
        report: WorkloadEgressReport {
            last_minute: summary.last_minute,
            last_10_minutes: summary.last_10_minutes,
            node,
            items,
        },
        found,
    }
}

fn is_reported(counts: &EgressCounts) -> bool {
    counts.new_conns >= REPORTED_NEW_CONNS || counts.distinct_dst_ips >= REPORTED_DISTINCT_IPS
}

enum Attribution {
    Project(WorkloadEgress),
    /// The router or another container of the platform.
    Platform,
    Unknown,
}

/// A project's network belongs to that project alone, so the project is certain
/// when the network is older than the window, whichever of its containers held
/// the address. The container is certain only when it is older as well.
fn attribute(source: EgressSource, networks: &[RuntimeNetwork]) -> Attribution {
    let Some(network) = networks.iter().find(|network| {
        network
            .subnets
            .iter()
            .any(|subnet| subnet.contains(&source.address))
    }) else {
        return Attribution::Unknown;
    };
    if !existed_before(network.created_at, source.last_minute.first_seen_at) {
        return Attribution::Unknown;
    }
    let Some(project_id) = network.project_id else {
        return Attribution::Platform;
    };
    let workload = match owner(network, source.address) {
        Some(AddressOwner::Platform) => return Attribution::Platform,
        Some(AddressOwner::Workload(workload)) => Some(workload)
            .filter(|workload| {
                existed_before(workload.started_at, source.last_minute.first_seen_at)
            })
            .cloned(),
        Some(AddressOwner::Project) | None => None,
    };
    let (deployment_id, replica, process) = match workload {
        Some(WorkloadAddress {
            deployment_id,
            replica,
            process,
            ..
        }) => (Some(deployment_id), Some(replica), process),
        None => (None, None, None),
    };
    Attribution::Project(WorkloadEgress {
        project_id,
        deployment_id,
        replica,
        process,
        last_minute: source.last_minute.counts,
        last_10_minutes: existed_before(network.created_at, source.last_10_minutes.first_seen_at)
            .then_some(source.last_10_minutes.counts),
    })
}

fn owner(network: &RuntimeNetwork, address: Ipv4Addr) -> Option<&AddressOwner> {
    network
        .holders
        .iter()
        .find(|holder| holder.address == address)
        .map(|holder| &holder.owner)
}

fn existed_before(created_at: OffsetDateTime, first_seen_at: OffsetDateTime) -> bool {
    first_seen_at - created_at >= ATTRIBUTION_MARGIN
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use sakala_agent_protocol::{EgressCoverage, EgressPort, EgressProtocol, EgressSourceWindow};
    use uuid::Uuid;

    use super::*;
    use crate::ports::{AddressHolder, RuntimeExecutionError};

    const PROJECT: Uuid = Uuid::from_u128(1);
    const OTHER_PROJECT: Uuid = Uuid::from_u128(2);
    const DEPLOYMENT: Uuid = Uuid::from_u128(3);
    const APP: Ipv4Addr = Ipv4Addr::new(10, 78, 0, 2);
    const ROUTER: Ipv4Addr = Ipv4Addr::new(10, 78, 0, 9);

    fn now() -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }

    fn ago(seconds: i64) -> OffsetDateTime {
        now() - time::Duration::seconds(seconds)
    }

    fn counts(new_conns: u64, pairs: u64, ips: u64) -> EgressCounts {
        EgressCounts {
            new_conns,
            distinct_dst_ips: ips,
            distinct_dst_pairs: pairs,
            distinct_dst_ports: pairs,
            distinct_capped: false,
            top_dst_ports: vec![EgressPort {
                protocol: EgressProtocol::Tcp,
                port: 22,
                new_conns: 1,
            }],
        }
    }

    fn source(address: Ipv4Addr, minute: (i64, u64), ten_minutes: (i64, u64)) -> EgressSource {
        let window = |(first_seen, conns): (i64, u64)| EgressSourceWindow {
            first_seen_at: ago(first_seen),
            counts: counts(conns, conns, 1),
        };
        EgressSource {
            address,
            last_minute: window(minute),
            last_10_minutes: window(ten_minutes),
        }
    }

    fn summary(sources: Vec<EgressSource>) -> EgressSummary {
        let coverage = |seconds: i64| EgressCoverage {
            started_at: ago(seconds),
            ended_at: ago(1),
            observed_seconds: seconds.unsigned_abs(),
            lost_events: Some(0),
        };
        EgressSummary {
            version: EGRESS_SUMMARY_VERSION,
            last_minute: coverage(60),
            last_10_minutes: coverage(600),
            untracked_new_conns: 7,
            refused_new_conns: Some(0),
            conntrack_entries: Some(100),
            conntrack_max: Some(65_536),
            sources,
        }
    }

    fn workload(started: i64) -> AddressOwner {
        AddressOwner::Workload(WorkloadAddress {
            deployment_id: DEPLOYMENT,
            replica: 1,
            process: Some("queue".to_owned()),
            started_at: ago(started),
        })
    }

    /// A network created `created` seconds ago where `app` holds the address of
    /// the app, next to the router.
    fn network(project: Option<Uuid>, created: i64, app: Option<AddressOwner>) -> RuntimeNetwork {
        let holders = [(ROUTER, Some(AddressOwner::Platform)), (APP, app)];
        RuntimeNetwork {
            project_id: project,
            created_at: ago(created),
            subnets: vec!["10.78.0.0/24".parse().expect("subnet")],
            holders: holders
                .into_iter()
                .filter_map(|(address, owner)| {
                    Some(AddressHolder {
                        address,
                        owner: owner?,
                    })
                })
                .collect(),
        }
    }

    fn report_of(source: EgressSource, network: RuntimeNetwork) -> WorkloadEgressReport {
        report(summary(vec![source]), &[network]).report
    }

    #[test]
    fn a_long_running_container_is_named_with_both_windows() {
        let report = report_of(
            source(APP, (50, 1_000), (500, 3_000)),
            network(Some(PROJECT), 9_000, Some(workload(9_000))),
        );

        assert_eq!(report.items.len(), 1);
        let item = &report.items[0];
        assert_eq!(item.project_id, PROJECT);
        assert_eq!(item.deployment_id, Some(DEPLOYMENT));
        assert_eq!(item.replica, Some(1));
        assert_eq!(item.process.as_deref(), Some("queue"));
        assert_eq!(item.last_minute.new_conns, 1_000);
        assert_eq!(
            item.last_10_minutes.as_ref().map(|counts| counts.new_conns),
            Some(3_000)
        );
        assert_eq!(report.node.new_conns, 1_007);
        assert_eq!(report.node.unattributed_new_conns, 0);
        assert_eq!(report.node.untracked_new_conns, 7);
    }

    #[test]
    fn a_container_that_took_over_the_address_is_not_blamed_only_its_project() {
        let report = report_of(
            source(APP, (50, 1_000), (500, 3_000)),
            network(Some(PROJECT), 9_000, Some(workload(30))),
        );

        let item = &report.items[0];
        assert_eq!(item.project_id, PROJECT);
        assert_eq!(item.deployment_id, None);
        assert_eq!(item.replica, None);
        assert_eq!(item.process, None);
        assert!(item.last_10_minutes.is_some());
    }

    #[test]
    fn a_project_whose_network_took_over_the_addresses_is_never_blamed() {
        let report = report_of(
            source(APP, (50, 1_000), (500, 3_000)),
            network(Some(OTHER_PROJECT), 30, Some(workload(29))),
        );

        assert_eq!(report.items, Vec::new());
        assert_eq!(report.node.unattributed_new_conns, 1_000);
        assert_eq!(report.node.new_conns, 1_007);
    }

    #[test]
    fn ten_minutes_an_earlier_project_may_share_are_left_out() {
        let report = report_of(
            source(APP, (50, 1_000), (500, 3_000)),
            network(Some(OTHER_PROJECT), 120, Some(workload(110))),
        );

        let item = &report.items[0];
        assert_eq!(item.project_id, OTHER_PROJECT);
        assert_eq!(item.last_minute.new_conns, 1_000);
        assert_eq!(item.last_10_minutes, None);
    }

    #[test]
    fn a_connection_within_the_margin_after_the_start_is_not_certain() {
        let first_seen = ago(50);
        let margin = ATTRIBUTION_MARGIN;

        assert!(existed_before(first_seen - margin, first_seen));
        assert!(!existed_before(
            first_seen - margin + time::Duration::milliseconds(1),
            first_seen
        ));
        assert!(!existed_before(first_seen + margin, first_seen));
    }

    #[test]
    fn a_job_or_a_container_that_is_gone_still_names_the_project() {
        for app in [Some(AddressOwner::Project), None] {
            let report = report_of(
                source(APP, (50, 1_000), (500, 1_000)),
                network(Some(PROJECT), 9_000, app),
            );

            assert_eq!(report.items[0].project_id, PROJECT);
            assert_eq!(report.items[0].deployment_id, None);
        }
    }

    #[test]
    fn the_platform_is_left_out_and_an_unknown_network_is_unattributed() {
        let router = source(ROUTER, (50, 1_000), (500, 1_000));
        let report = report_of(router, network(Some(PROJECT), 9_000, None));
        assert_eq!(report.items, Vec::new());
        assert_eq!(report.node.new_conns, 7);

        let app = || source(APP, (50, 1_000), (500, 1_000));
        let report = report_of(app(), network(None, 9_000, None));
        assert_eq!(report.items, Vec::new());
        assert_eq!(report.node.new_conns, 7);

        let report = super::report(summary(vec![app()]), &[]).report;
        assert_eq!(report.items, Vec::new());
        assert_eq!(report.node.unattributed_new_conns, 1_000);
    }

    #[test]
    fn only_sources_at_the_floor_are_listed_but_all_count_for_the_node() {
        let reported = |conns, ips| {
            let mut source = source(APP, (50, conns), (500, conns));
            source.last_minute.counts = counts(conns, ips, ips);
            !report_of(source, network(Some(PROJECT), 9_000, None))
                .items
                .is_empty()
        };

        assert!(reported(60, 1));
        assert!(reported(20, 20));
        assert!(!reported(59, 19));
        let quiet = report_of(
            source(APP, (50, 5), (500, 5)),
            network(Some(PROJECT), 9_000, None),
        );
        assert_eq!(quiet.node.new_conns, 12);
    }

    #[test]
    fn the_list_keeps_the_worst_and_the_full_count() {
        let sources = (0..60_u8)
            .map(|index| {
                source(
                    Ipv4Addr::new(10, 78, 0, 100 + index),
                    (50, 100 + u64::from(index)),
                    (500, 200),
                )
            })
            .collect();
        let counted = report(summary(sources), &[network(Some(PROJECT), 9_000, None)]);

        assert_eq!(counted.found, 60);
        assert_eq!(counted.report.items.len(), MAX_WORKLOAD_EGRESS_ITEMS);
        assert_eq!(counted.report.items[0].last_minute.new_conns, 159);

        let mut metadata = json!({ "workloads": {}, "detail_counts": {} });
        insert_egress(&mut metadata, None);
        assert_eq!(metadata, json!({ "workloads": {}, "detail_counts": {} }));
        insert_egress(&mut metadata, Some(&counted));
        assert_eq!(metadata["detail_counts"]["egress"], 60);
        assert_eq!(
            metadata["workloads"]["egress"]["items"]
                .as_array()
                .map(Vec::len),
            Some(50)
        );
        assert!(!metadata.to_string().contains("10.78."), "no address");
    }

    #[test]
    fn damaged_stale_or_implausible_summaries_are_refused() {
        let valid = || summary(vec![source(APP, (50, 100), (500, 100))]);
        let refused = |summary: &EgressSummary| {
            parse(&serde_json::to_vec(summary).expect("json"), now()).expect_err("refused")
        };
        let bytes = serde_json::to_vec(&valid()).expect("json");
        assert!(parse(&bytes, now()).is_ok());

        for end in [0, 1, bytes.len() / 2, bytes.len() - 1] {
            assert!(parse(&bytes[..end], now()).is_err(), "cut at {end}");
        }
        assert!(parse(b"[]", now()).is_err());
        assert!(parse(b"{\"version\":1}", now()).is_err());
        assert_eq!(
            parse(b"{\"version\":2}", now()),
            Err("its version 2 is not supported".to_owned())
        );
        assert!(parse(&bytes, now() + time::Duration::seconds(151)).is_err());
        assert!(parse(&bytes, now() - time::Duration::seconds(8)).is_err());

        let mut huge = valid();
        huge.sources[0].last_minute.counts.new_conns = u64::MAX;
        assert!(refused(&huge).contains("contradict"));
        let mut huge = valid();
        huge.last_minute.lost_events = Some(u64::MAX);
        refused(&huge);
        let mut contradicting = valid();
        contradicting.sources[0]
            .last_minute
            .counts
            .distinct_dst_pairs = 101;
        refused(&contradicting);
        let mut long = valid();
        let ports = &mut long.sources[0].last_10_minutes.counts.top_dst_ports;
        *ports = vec![ports[0]; MAX_TOP_DESTINATION_PORTS + 1];
        refused(&long);
    }

    #[derive(Default)]
    struct Node {
        failing: AtomicBool,
        lookups: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl RuntimeExecutor for Node {
        async fn bridge_networks(&self) -> Result<Vec<RuntimeNetwork>, RuntimeExecutionError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(RuntimeExecutionError::new("runtime_container_failed", "no"));
            }
            Ok(vec![network(Some(PROJECT), 9_000, Some(workload(9_000)))])
        }
    }

    #[tokio::test]
    async fn each_summary_is_reported_once_and_a_failed_lookup_is_tried_again() {
        let directory = std::env::temp_dir().join(format!("sakala-egress-{}", Uuid::new_v4()));
        fs::create_dir(&directory).expect("directory");
        let path = directory.join("summary.json");
        let heartbeat = EgressHeartbeat::new(path.clone());
        let node = Node::default();
        let failing = || heartbeat.state.lock().expect("state").failing;

        assert!(heartbeat.report_if_new(&node).await.is_none(), "no file");
        assert!(failing());

        let write = |summary: &EgressSummary| {
            fs::write(&path, serde_json::to_vec(summary).expect("json")).expect("write");
        };
        write(&summary(vec![source(APP, (50, 100), (500, 100))]));
        node.failing.store(true, Ordering::SeqCst);
        assert!(heartbeat.report_if_new(&node).await.is_none(), "no Docker");
        assert!(failing());
        node.failing.store(false, Ordering::SeqCst);
        let counted = heartbeat.report_if_new(&node).await.expect("a report");
        assert_eq!(counted.report.items[0].deployment_id, Some(DEPLOYMENT));
        assert!(!failing());
        assert!(heartbeat.report_if_new(&node).await.is_none(), "sent once");
        assert!(!failing());
        assert_eq!(node.lookups.load(Ordering::SeqCst), 2);

        write(&summary(Vec::new()));
        assert!(heartbeat.report_if_new(&node).await.is_some());
        assert_eq!(node.lookups.load(Ordering::SeqCst), 2, "nothing to look up");

        fs::write(&path, vec![b' '; MAX_SUMMARY_BYTES as usize + 1]).expect("write");
        assert!(heartbeat.report_if_new(&node).await.is_none(), "too large");
        assert!(failing());
        fs::remove_file(&path).expect("remove");
        fs::create_dir(&path).expect("directory");
        assert!(heartbeat.report_if_new(&node).await.is_none(), "no file");
        fs::remove_dir_all(directory).expect("clean up");
    }
}
