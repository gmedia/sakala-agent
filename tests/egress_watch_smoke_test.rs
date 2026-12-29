//! Sends one real heartbeat from the summary of a running `sakala-egress-watch`
//! and the networks of the real Docker. `scripts/smoke-egress-watch.sh` starts
//! both, opens the connections, and names what must be found.
//!
//! ```text
//! EGRESS_SMOKE_SUMMARY=/run/sakala-egress-watch/summary.json \
//! EGRESS_SMOKE_AGENT=smoke EGRESS_SMOKE_DEPLOYMENT=<uuid> \
//! cargo test -p sakala-agent --test egress_watch_smoke_test -- --ignored --nocapture a_real
//! ```

use std::{
    env,
    sync::{Arc, RwLock},
    time::Duration,
};

use sakala_agent_core::{
    AgentConfig, NodeLifecycle,
    api::ApiClient,
    heartbeat::{
        egress::EgressHeartbeat,
        worker::{HeartbeatRuntimeContext, run},
    },
    ports::RuntimeReconciliationReport,
    scheduler::metrics::SchedulerMetrics,
};
use sakala_agent_protocol::{HeartbeatPayload, WorkloadEgressReport};
use sakala_agent_runtime::{DockerRuntimeConfig, DockerRuntimeExecutor};
use tokio::sync::watch;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

fn setting(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("{name} is not set"))
}

/// The report in the first heartbeat of a worker that reads the real node.
async fn reported() -> WorkloadEgressReport {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let agent_id = setting("EGRESS_SMOKE_AGENT");
    let client = ApiClient::new(server.uri(), agent_id.clone(), "test-agent-token")
        .expect("test client should be valid");
    let context = HeartbeatRuntimeContext {
        node_lifecycle: Arc::new(NodeLifecycle::default()),
        runtime_driver: "docker".to_owned(),
        runtime: Arc::new(DockerRuntimeExecutor::new(DockerRuntimeConfig {
            agent_id,
            ..DockerRuntimeConfig::default()
        })),
        scheduler_metrics: Arc::new(SchedulerMetrics::default()),
        reconciliation: Arc::new(RwLock::new(RuntimeReconciliationReport::default())),
        startup_reconciliation_at: time::OffsetDateTime::now_utc(),
        minimum_workspace_free_bytes: 0,
        max_traffic_items: 20,
        metrics: None,
        probes: None,
        egress: Some(EgressHeartbeat::new(setting("EGRESS_SMOKE_SUMMARY").into())),
        database: None,
        object_storage: None,
        valkey: None,
        database_exports: None,
    };
    let (stop, stopped) = watch::channel(false);
    let worker = tokio::spawn(run(
        AgentConfig::from_values(&Default::default()).expect("defaults are valid"),
        Some(client),
        context,
        stopped,
    ));
    tokio::time::sleep(Duration::from_secs(8)).await;
    stop.send(true).expect("the worker runs");
    worker.await.expect("the worker stops");

    let requests = server.received_requests().await.expect("requests");
    let heartbeat = serde_json::from_slice::<HeartbeatPayload>(&requests[0].body)
        .expect("a heartbeat the contract accepts");
    let egress = &heartbeat.metadata["workloads"]["egress"];
    println!("{}", serde_json::to_string_pretty(egress).expect("json"));
    serde_json::from_value(egress.clone()).expect("the heartbeat carries the report")
}

#[tokio::test]
#[ignore = "needs a running sakala-egress-watch and Docker"]
async fn a_real_heartbeat_names_the_container_behind_the_connections() {
    let report = reported().await;
    let deployment = setting("EGRESS_SMOKE_DEPLOYMENT");
    let item = report
        .items
        .iter()
        .find(|item| item.deployment_id.map(|id| id.to_string()) == Some(deployment.clone()))
        .expect("the scanning container is named");
    assert!(item.last_minute.distinct_dst_pairs >= 1_000);
    assert!(item.last_10_minutes.is_some());
}

#[tokio::test]
#[ignore = "needs a running sakala-egress-watch and Docker"]
async fn a_project_that_took_over_an_address_is_not_blamed_for_the_scan_before_it() {
    let report = reported().await;
    let next = setting("EGRESS_SMOKE_NEXT_PROJECT");

    assert!(
        report
            .items
            .iter()
            .all(|item| item.project_id.to_string() != next)
    );
    assert!(report.node.unattributed_new_conns >= 1_200);
}
