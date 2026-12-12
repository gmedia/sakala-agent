//! Drives `sakala-edge` against a fake control plane (wiremock) and a fake
//! Caddy (a process runner that records commands), with real files in a
//! temporary state directory.

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use reqwest::Url;
use sakala_agent_core::ports::SecretString;
use sakala_agent_runtime::{
    CommandSpec, ForbiddenZones, ProcessOutput, ProcessOutputSink, ProcessRunner,
    ProjectDomainSuffixes, RuntimeError,
};
use sakala_edge::{
    caddy::CaddyControl,
    files::EdgeFiles,
    hold::{HoldIndex, HoldRender},
    source::{
        APPLIED_REVISION_HEADER, NO_APPLIED_REVISION, ROUTES_PATH, RouteSource, STATUS_HEADER,
        STATUS_OK, USER_AGENT,
    },
    sync::{EdgeSync, SyncOutcome, SyncTiming},
    table::{CUSTOM_ROUTES_REJECTED, RoutePolicy, UpstreamAllowlist},
};
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const TOKEN: &str = "edge-test-token";
const PROJECT_A: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a";
const PROJECT_B: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b";

/// Records each Caddy command and answers with success unless told to fail
/// one action.
#[derive(Default)]
struct FakeCaddy {
    calls: Mutex<Vec<String>>,
    failing_action: Mutex<Option<&'static str>>,
    /// Validation fails while this file holds this text, like a Caddy that
    /// refuses one custom domain site.
    refused_content: Mutex<Option<(std::path::PathBuf, &'static str)>>,
}

impl FakeCaddy {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    fn fail(&self, action: Option<&'static str>) {
        *self.failing_action.lock().expect("failing action") = action;
    }
}

#[async_trait]
impl ProcessRunner for FakeCaddy {
    async fn run(
        &self,
        spec: &CommandSpec,
        _sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        let action = spec.args[0].to_string_lossy().into_owned();
        self.calls.lock().expect("calls").push(action.clone());
        let refused = action == "validate"
            && self
                .refused_content
                .lock()
                .expect("refused content")
                .as_ref()
                .is_some_and(|(path, text)| {
                    std::fs::read_to_string(path).is_ok_and(|content| content.contains(text))
                });
        let failing = refused
            || *self.failing_action.lock().expect("failing action") == Some(action.as_str());
        Ok(ProcessOutput {
            success: !failing,
            code: Some(i32::from(failing)),
            stdout: String::new(),
            stderr: if failing {
                "Error: adapting config".to_owned()
            } else {
                String::new()
            },
        })
    }
}

fn table(revision: &str, expected_minimum_routes: u64, routes: Value) -> Value {
    json!({
        "generated_at": "2026-11-18T03:00:00Z",
        "revision": revision,
        "expected_minimum_routes": expected_minimum_routes,
        "routes": routes,
    })
}

fn two_routes(revision: &str) -> Value {
    table(
        revision,
        2,
        json!([
            { "host": "blog.sakala.app", "project_id": PROJECT_A,
              "upstreams": ["10.0.47.201:8180", "10.0.47.202:8180"] },
            { "host": "shop.sakala.app", "project_id": PROJECT_B, "upstreams": ["10.0.47.201:8180"] },
        ]),
    )
}

fn edge(api_url: &str, dir: &Path, caddy: &Arc<FakeCaddy>) -> EdgeSync {
    let source = RouteSource::new(
        &Url::parse(api_url).expect("api url"),
        SecretString::new(TOKEN),
    )
    .expect("client");
    let runner: Arc<dyn ProcessRunner> = caddy.clone();
    EdgeSync::new(
        source,
        RoutePolicy {
            domain_suffixes: ProjectDomainSuffixes::default(),
            upstreams: UpstreamAllowlist::default(),
            forbidden_zones: ForbiddenZones::default(),
        },
        CaddyControl::new(
            runner,
            "caddy validate --config /etc/caddy/Caddyfile"
                .parse()
                .expect("command"),
            "caddy reload --config /etc/caddy/Caddyfile"
                .parse()
                .expect("command"),
        ),
        EdgeFiles::new(dir.to_path_buf()),
        SyncTiming {
            poll_interval: Duration::from_secs(5),
            max_backoff: Duration::from_secs(60),
        },
    )
}

async fn serve(server: &MockServer, response: ResponseTemplate) {
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(ROUTES_PATH))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(response)
        .mount(server)
        .await;
}

/// A URL nothing listens on. A dropped `MockServer` does not do: wiremock
/// returns it to a pool, and another test may be using it already.
fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    format!("http://{address}")
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).expect("readable file")
}

fn status(dir: &Path) -> Value {
    serde_json::from_str(&read(dir.join("status.json"))).expect("status json")
}

/// A state directory that already served `two_routes("rev-1")`.
async fn synced(server: &MockServer, dir: &Path, caddy: &Arc<FakeCaddy>) -> EdgeSync {
    serve(
        server,
        ResponseTemplate::new(200).set_body_json(two_routes("rev-1")),
    )
    .await;
    let mut sync = edge(&server.uri(), dir, caddy);
    assert_eq!(
        sync.sync_once().await.expect("first sync"),
        SyncOutcome::Applied
    );
    sync
}

#[tokio::test]
async fn with_the_hold_the_routes_hold_navigations_and_the_served_hosts_are_published() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(two_routes("rev-1")),
    )
    .await;
    let (index, served) = tokio::sync::watch::channel(HoldIndex::default());
    let mut sync = edge(&server.uri(), dir.path(), &caddy).with_hold(
        HoldRender {
            socket: "/run/sakala-edge/hold.sock".into(),
            timeout: Duration::from_secs(30),
            crawlers: false,
        },
        index,
    );

    assert_eq!(
        sync.sync_once().await.expect("first sync"),
        SyncOutcome::Applied
    );

    let routes = read(dir.path().join("routes.caddy"));
    for host in ["blog_sakala_app", "shop_sakala_app"] {
        assert!(
            routes.contains(&format!("handle @sakala_hold_{host} {{\n")),
            "{routes}"
        );
        assert!(
            routes.contains(&format!("handle @sakala_edge_{host} {{\n")),
            "{routes}"
        );
    }
    assert!(routes.contains("reverse_proxy unix//run/sakala-edge/hold.sock 10.0.47.201:8180 {"));
    let index = served.borrow().clone();
    assert_eq!(index.len(), 2);
    let blog = index.get("blog.sakala.app").expect("published");
    assert_eq!(blog.label.as_deref(), Some("blog"));
    assert_eq!(blog.upstreams.len(), 2);
}

#[tokio::test]
async fn a_refused_table_publishes_nothing_to_the_hold_handler() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    caddy.fail(Some("validate"));
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(two_routes("rev-1")),
    )
    .await;
    let (index, served) = tokio::sync::watch::channel(HoldIndex::default());
    let mut sync = edge(&server.uri(), dir.path(), &caddy).with_hold(
        HoldRender {
            socket: "/run/sakala-edge/hold.sock".into(),
            timeout: Duration::from_secs(30),
            crawlers: false,
        },
        index,
    );

    assert!(sync.sync_once().await.is_err());
    assert!(served.borrow().is_empty());
}

#[tokio::test]
async fn the_first_fetch_writes_the_routes_and_reloads_caddy() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());

    let sync = synced(&server, dir.path(), &caddy).await;

    assert_eq!(caddy.calls(), ["validate", "reload"]);
    let routes = read(dir.path().join("routes.caddy"));
    assert!(routes.contains("@sakala_edge_blog_sakala_app host blog.sakala.app\n"));
    assert!(routes.contains("reverse_proxy 10.0.47.201:8180 10.0.47.202:8180 {"));
    assert!(
        routes
            .contains("handle @sakala_edge_shop_sakala_app {\n\treverse_proxy 10.0.47.201:8180\n}")
    );
    let snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("json");
    assert_eq!(snapshot["revision"], "rev-1");
    assert_eq!(snapshot["routes"].as_array().map(Vec::len), Some(2));
    let status = status(dir.path());
    assert_eq!(status["revision"], "rev-1");
    assert_eq!(status["route_count"], 2);
    assert_eq!(status["source"], "api");
    assert_eq!(status["consecutive_failures"], 0);
    assert_eq!(status["last_error"], Value::Null);
    assert!(status["last_success_at"].is_string());
    assert_eq!(sync.current().map(|table| table.revision()), Some("rev-1"));
    let requests = server.received_requests().await.expect("recorded");
    assert!(requests[0].headers.get("if-none-match").is_none());
}

#[tokio::test]
async fn an_api_error_keeps_the_routes_and_records_the_failure() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = synced(&server, dir.path(), &caddy).await;
    let routes = read(dir.path().join("routes.caddy"));
    let snapshot = read(dir.path().join("routes.json"));

    serve(&server, ResponseTemplate::new(500)).await;
    let error = sync.sync_once().await.expect_err("500 fails");

    assert_eq!(error.code(), "api_status");
    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert_eq!(read(dir.path().join("routes.json")), snapshot);
    assert_eq!(caddy.calls(), ["validate", "reload"]);
    let status = status(dir.path());
    assert_eq!(status["revision"], "rev-1");
    assert_eq!(status["consecutive_failures"], 1);
    assert_eq!(status["last_error"]["code"], "api_status");

    serve(
        &server,
        ResponseTemplate::new(200).set_body_string("{\"routes\":"),
    )
    .await;
    assert_eq!(
        sync.sync_once().await.expect_err("malformed").code(),
        "malformed"
    );
    assert_eq!(status_of(dir.path(), "consecutive_failures"), json!(2));
}

fn status_of(dir: &Path, key: &str) -> Value {
    status(dir)[key].clone()
}

/// The applied revision and status the last request reported, after checking
/// the user agent and that the status is a code the API can store.
async fn reported(server: &MockServer) -> (String, String) {
    let requests = server.received_requests().await.expect("recorded");
    let request = requests.last().expect("one request");
    let value = |name: &str| {
        request
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_else(|| panic!("{name} is sent"))
            .to_owned()
    };
    assert_eq!(value("user-agent"), USER_AGENT);
    assert_eq!(
        USER_AGENT,
        format!("sakala-edge/{}", env!("CARGO_PKG_VERSION"))
    );
    let status = value(STATUS_HEADER);
    assert!(
        !status.is_empty()
            && status.len() <= 64
            && status
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
        "{status} is a lowercase snake_case code of at most 64 characters"
    );
    (value(APPLIED_REVISION_HEADER), status)
}

fn report(revision: &str, status: &str) -> (String, String) {
    (revision.to_owned(), status.to_owned())
}

#[tokio::test]
async fn every_fetch_reports_the_applied_revision_and_the_last_outcome() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());

    // Nothing applied yet, and no cycle has failed.
    let mut sync = synced(&server, dir.path(), &caddy).await;
    assert_eq!(
        reported(&server).await,
        report(NO_APPLIED_REVISION, STATUS_OK)
    );

    // After a successful apply, the next request reports its revision.
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    assert_eq!(reported(&server).await, report("rev-1", STATUS_OK));

    // A rejected table leaves the applied revision and reports its code.
    let shrunk = table(
        "rev-2",
        2,
        json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] }]),
    );
    serve(&server, ResponseTemplate::new(200).set_body_json(shrunk)).await;
    sync.sync_once().await.expect_err("rejected");
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    assert_eq!(
        reported(&server).await,
        report("rev-1", "below_expected_minimum")
    );

    // A 304 is a successful cycle: the status is back to ok.
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    assert_eq!(reported(&server).await, report("rev-1", STATUS_OK));

    // A new table Caddy accepts moves the applied revision.
    let moved = table(
        "rev-3",
        1,
        json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.48.9:8180"] }]),
    );
    serve(&server, ResponseTemplate::new(200).set_body_json(moved)).await;
    assert_eq!(sync.sync_once().await.expect("apply"), SyncOutcome::Applied);
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    assert_eq!(reported(&server).await, report("rev-3", STATUS_OK));
}

#[tokio::test]
async fn a_rolled_back_table_keeps_the_applied_revision_and_reports_the_caddy_code() {
    for failing_action in ["validate", "reload"] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let caddy = Arc::new(FakeCaddy::default());
        let mut sync = synced(&server, dir.path(), &caddy).await;

        serve(
            &server,
            ResponseTemplate::new(200).set_body_json(table(
                "rev-2",
                1,
                json!([{ "host": "new.sakala.app", "project_id": PROJECT_B, "upstreams": ["10.0.48.9:8180"] }]),
            )),
        )
        .await;
        caddy.fail(Some(failing_action));
        let error = sync.sync_once().await.expect_err("Caddy refuses");
        assert_eq!(error.code(), "caddy_refused", "{failing_action}");

        // The refused fetch itself still reported the state before it.
        assert_eq!(
            reported(&server).await,
            report("rev-1", STATUS_OK),
            "{failing_action}"
        );

        // The next poll reports the rollback code, still serving rev-1.
        caddy.fail(None);
        assert_eq!(sync.sync_once().await.expect("retry"), SyncOutcome::Applied);
        assert_eq!(
            reported(&server).await,
            report("rev-1", "caddy_refused"),
            "{failing_action}"
        );
        serve(&server, ResponseTemplate::new(304)).await;
        sync.sync_once().await.expect("unchanged");
        assert_eq!(
            reported(&server).await,
            report("rev-2", STATUS_OK),
            "{failing_action}"
        );
    }
}

#[tokio::test]
async fn a_restart_reports_the_snapshot_revision_it_serves() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    drop(synced(&server, dir.path(), &caddy).await);

    let caddy = Arc::new(FakeCaddy::default());
    let mut restarted = edge(&server.uri(), dir.path(), &caddy);
    assert!(restarted.restore_snapshot().await.expect("snapshot served"));
    serve(&server, ResponseTemplate::new(304)).await;
    restarted.sync_once().await.expect("unchanged");

    assert_eq!(reported(&server).await, report("rev-1", STATUS_OK));
}

#[tokio::test]
async fn a_refused_snapshot_reports_no_applied_revision_and_its_code() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    drop(synced(&server, dir.path(), &caddy).await);
    let mut snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("json");
    snapshot["routes"][0]["upstreams"] = json!(["8.8.8.8:80"]);
    std::fs::write(dir.path().join("routes.json"), snapshot.to_string()).expect("write");

    let mut restarted = edge(&server.uri(), dir.path(), &caddy);
    restarted.restore_snapshot().await.expect_err("refused");
    serve(&server, ResponseTemplate::new(500)).await;
    restarted.sync_once().await.expect_err("API error");

    assert_eq!(
        reported(&server).await,
        report(NO_APPLIED_REVISION, "upstream_not_allowed")
    );
}

#[tokio::test]
async fn a_table_smaller_than_the_expected_minimum_is_rejected() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = synced(&server, dir.path(), &caddy).await;
    let routes = read(dir.path().join("routes.caddy"));

    let shrunk = table(
        "rev-2",
        2,
        json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] }]),
    );
    serve(&server, ResponseTemplate::new(200).set_body_json(shrunk)).await;
    let error = sync.sync_once().await.expect_err("rejected");

    assert_eq!(error.code(), "below_expected_minimum");
    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert_eq!(caddy.calls(), ["validate", "reload"]);
    assert_eq!(status_of(dir.path(), "revision"), json!("rev-1"));

    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(table("rev-3", 0, json!([]))),
    )
    .await;
    assert_eq!(
        sync.sync_once().await.expect_err("empty").code(),
        "empty_table"
    );
}

#[tokio::test]
async fn a_restart_while_the_api_is_down_serves_the_snapshot() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    drop(synced(&server, dir.path(), &caddy).await);
    let routes = read(dir.path().join("routes.caddy"));
    // The routes file is lost, for example on a rebuilt host that kept only
    // the state directory's snapshot.
    std::fs::remove_file(dir.path().join("routes.caddy")).expect("remove routes");

    let caddy = Arc::new(FakeCaddy::default());
    let mut restarted = edge(&closed_port_url(), dir.path(), &caddy);
    assert!(restarted.restore_snapshot().await.expect("snapshot served"));

    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert_eq!(caddy.calls(), ["validate", "reload"]);
    assert_eq!(status_of(dir.path(), "source"), json!("snapshot"));
    assert_eq!(status_of(dir.path(), "revision"), json!("rev-1"));

    let error = restarted.sync_once().await.expect_err("API is down");
    assert_eq!(error.code(), "api_unreachable");
    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert_eq!(status_of(dir.path(), "source"), json!("snapshot"));
}

#[tokio::test]
async fn a_snapshot_that_matches_the_routes_file_does_not_reload_caddy() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    drop(synced(&server, dir.path(), &caddy).await);

    let caddy = Arc::new(FakeCaddy::default());
    let mut restarted = edge(&server.uri(), dir.path(), &caddy);
    assert!(restarted.restore_snapshot().await.expect("snapshot served"));

    assert!(caddy.calls().is_empty());
    assert_eq!(
        restarted.current().map(|table| table.revision()),
        Some("rev-1")
    );
    assert_eq!(status_of(dir.path(), "source"), json!("snapshot"));

    // The API confirms the revision with 304; the routes now count as current.
    serve(&server, ResponseTemplate::new(304)).await;
    assert_eq!(
        restarted.sync_once().await.expect("sync"),
        SyncOutcome::Unchanged
    );
    assert_eq!(status_of(dir.path(), "source"), json!("api"));
    assert!(caddy.calls().is_empty());
}

#[tokio::test]
async fn a_start_without_snapshot_waits_for_the_api() {
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = edge(&closed_port_url(), &dir.path().join("state"), &caddy);

    assert!(!sync.restore_snapshot().await.expect("no snapshot"));
    assert!(!dir.path().join("state/routes.caddy").exists());
    assert!(caddy.calls().is_empty());
}

#[tokio::test]
async fn a_snapshot_the_policy_now_refuses_leaves_the_routes_file_alone() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    drop(synced(&server, dir.path(), &caddy).await);
    let mut snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("json");
    snapshot["routes"][0]["upstreams"] = json!(["8.8.8.8:80"]);
    std::fs::write(dir.path().join("routes.json"), snapshot.to_string()).expect("write");
    let routes = read(dir.path().join("routes.caddy"));

    let caddy = Arc::new(FakeCaddy::default());
    let mut restarted = edge(&server.uri(), dir.path(), &caddy);
    let error = restarted.restore_snapshot().await.expect_err("refused");

    assert_eq!(error.code(), "upstream_not_allowed");
    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert!(caddy.calls().is_empty());
    assert!(restarted.current().is_none());
}

#[tokio::test]
async fn an_unchanged_revision_writes_nothing_and_is_sent_as_if_none_match() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = synced(&server, dir.path(), &caddy).await;
    let routes_modified = std::fs::metadata(dir.path().join("routes.caddy"))
        .and_then(|metadata| metadata.modified())
        .expect("mtime");
    let snapshot_modified = std::fs::metadata(dir.path().join("routes.json"))
        .and_then(|metadata| metadata.modified())
        .expect("mtime");

    // An API without conditional requests sends the same table again.
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(two_routes("rev-1")),
    )
    .await;
    assert_eq!(
        sync.sync_once().await.expect("sync"),
        SyncOutcome::Unchanged
    );
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(
        requests[0]
            .headers
            .get("if-none-match")
            .and_then(|value| value.to_str().ok()),
        Some("\"rev-1\"")
    );

    // An API with conditional requests answers 304.
    serve(&server, ResponseTemplate::new(304)).await;
    assert_eq!(
        sync.sync_once().await.expect("sync"),
        SyncOutcome::Unchanged
    );

    assert_eq!(caddy.calls(), ["validate", "reload"]);
    let after = |name: &str| {
        std::fs::metadata(dir.path().join(name))
            .and_then(|metadata| metadata.modified())
            .expect("mtime")
    };
    assert_eq!(after("routes.caddy"), routes_modified);
    assert_eq!(after("routes.json"), snapshot_modified);
    assert_eq!(status_of(dir.path(), "consecutive_failures"), json!(0));
}

#[tokio::test]
async fn a_new_revision_with_the_same_routes_moves_the_snapshot_without_a_reload() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = synced(&server, dir.path(), &caddy).await;

    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(two_routes("rev-2")),
    )
    .await;
    assert_eq!(
        sync.sync_once().await.expect("sync"),
        SyncOutcome::SameRoutes
    );

    assert_eq!(caddy.calls(), ["validate", "reload"]);
    let snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("json");
    assert_eq!(snapshot["revision"], "rev-2");
    assert_eq!(status_of(dir.path(), "revision"), json!("rev-2"));
}

#[tokio::test]
async fn a_table_caddy_refuses_is_rolled_back() {
    for failing_action in ["validate", "reload"] {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let caddy = Arc::new(FakeCaddy::default());
        let mut sync = synced(&server, dir.path(), &caddy).await;
        let routes = read(dir.path().join("routes.caddy"));
        let snapshot = read(dir.path().join("routes.json"));

        let moved = table(
            "rev-2",
            1,
            json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A, "upstreams": ["10.0.48.9:8180"] },
                   { "host": "new.sakala.app", "project_id": PROJECT_B, "upstreams": ["10.0.48.9:8180"] }]),
        );
        serve(&server, ResponseTemplate::new(200).set_body_json(moved)).await;
        caddy.fail(Some(failing_action));
        let error = sync.sync_once().await.expect_err("Caddy refuses");

        assert_eq!(error.code(), "caddy_refused", "{failing_action}");
        assert_eq!(
            read(dir.path().join("routes.caddy")),
            routes,
            "{failing_action}"
        );
        assert_eq!(
            read(dir.path().join("routes.json")),
            snapshot,
            "{failing_action}"
        );
        assert!(!dir.path().join("routes.caddy.tmp").exists());
        let expected: &[&str] = if failing_action == "validate" {
            &["validate", "reload", "validate", "reload"]
        } else {
            &["validate", "reload", "validate", "reload", "reload"]
        };
        assert_eq!(caddy.calls(), expected, "{failing_action}");
        assert_eq!(sync.current().map(|table| table.revision()), Some("rev-1"));

        // The next poll tries the same revision again once Caddy accepts it.
        caddy.fail(None);
        assert_eq!(sync.sync_once().await.expect("retry"), SyncOutcome::Applied);
        assert!(read(dir.path().join("routes.caddy")).contains("new.sakala.app"));
    }
}

#[tokio::test]
async fn the_api_path_is_appended_to_a_base_url_with_a_path() {
    let source = RouteSource::new(
        &Url::parse("https://example.test/sakala/").expect("url"),
        SecretString::new(TOKEN),
    )
    .expect("client");
    assert_eq!(
        source.url().as_str(),
        "https://example.test/sakala/api/edge/v1/routes"
    );
}

#[tokio::test]
async fn shutdown_abandons_a_fetch_in_flight() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    serve(
        &server,
        ResponseTemplate::new(200)
            .set_body_json(two_routes("rev-1"))
            .set_delay(Duration::from_secs(30)),
    )
    .await;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let worker = tokio::spawn(edge(&server.uri(), dir.path(), &caddy).run(shutdown.clone()));

    // Wait until the request reached the API, then stop.
    let started = std::time::Instant::now();
    while server
        .received_requests()
        .await
        .is_none_or(|requests| requests.is_empty())
    {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no request reached the API"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shutdown.cancel();

    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .expect("the loop stops without waiting for the response")
        .expect("worker");
    assert!(caddy.calls().is_empty());
    assert!(!dir.path().join("routes.caddy").exists());
}

fn with_custom(mut table: Value, expected_minimum: u64, custom_routes: Value) -> Value {
    table["expected_minimum_custom_routes"] = json!(expected_minimum);
    table["custom_routes"] = custom_routes;
    table
}

fn one_custom_domain(revision: &str) -> Value {
    with_custom(
        two_routes(revision),
        1,
        json!([{ "host": "www.contoh.com", "project_id": PROJECT_A,
                 "upstreams": ["10.0.47.201:8180"] }]),
    )
}

fn custom_file(dir: &Path) -> String {
    read(dir.join("custom-domains.caddy"))
}

#[tokio::test]
async fn custom_domains_get_their_own_file_next_to_the_project_routes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let mut sync = synced(&server, dir.path(), &caddy).await;
    // A table without custom routes still writes an empty custom file, so the
    // host Caddyfile can always import it.
    assert!(custom_file(dir.path()).contains("# Custom domains: 0\n"));
    let routes = read(dir.path().join("routes.caddy"));

    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(one_custom_domain("rev-2")),
    )
    .await;
    assert_eq!(sync.sync_once().await.expect("apply"), SyncOutcome::Applied);

    let custom = custom_file(dir.path());
    assert!(custom.contains("www.contoh.com {\n\timport sakala_custom_domain_tls\n\treverse_proxy 10.0.47.201:8180\n}\n"), "{custom}");
    assert_eq!(read(dir.path().join("routes.caddy")), routes);
    assert_eq!(status_of(dir.path(), "custom_route_count"), json!(1));
    assert_eq!(status_of(dir.path(), "custom_routes_error"), Value::Null);
    let snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("snapshot");
    assert_eq!(snapshot["custom_routes"][0]["host"], "www.contoh.com");
    assert_eq!(snapshot["expected_minimum_custom_routes"], 1);

    // A restart rebuilds the custom file from the snapshot.
    std::fs::remove_file(dir.path().join("custom-domains.caddy")).expect("remove");
    let caddy = Arc::new(FakeCaddy::default());
    let mut restarted = edge(&closed_port_url(), dir.path(), &caddy);
    assert!(restarted.restore_snapshot().await.expect("snapshot served"));
    assert_eq!(custom_file(dir.path()), custom);
    assert_eq!(caddy.calls(), ["validate", "reload"]);

    // A table that drops the domain removes its site.
    let mut sync = sync;
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(with_custom(two_routes("rev-3"), 0, json!([]))),
    )
    .await;
    assert_eq!(sync.sync_once().await.expect("apply"), SyncOutcome::Applied);
    assert!(!custom_file(dir.path()).contains("contoh"));
}

#[tokio::test]
async fn a_bad_custom_route_keeps_the_served_sites_and_applies_the_project_routes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(one_custom_domain("rev-1")),
    )
    .await;
    let mut sync = edge(&server.uri(), dir.path(), &caddy);
    sync.sync_once().await.expect("first sync");
    let custom = custom_file(dir.path());

    // The new table moves a project and lists a platform name as custom.
    let mut bad = with_custom(
        two_routes("rev-2"),
        2,
        json!([
            { "host": "www.contoh.com", "project_id": PROJECT_A, "upstreams": ["10.0.47.201:8180"] },
            { "host": "api.sakala.dev", "project_id": PROJECT_B, "upstreams": ["10.0.47.201:8180"] },
        ]),
    );
    bad["routes"][1]["upstreams"] = json!(["10.0.48.9:8180"]);
    serve(&server, ResponseTemplate::new(200).set_body_json(bad)).await;
    assert_eq!(
        sync.sync_once().await.expect("applied"),
        SyncOutcome::Applied
    );

    assert!(read(dir.path().join("routes.caddy")).contains("10.0.48.9:8180"));
    assert_eq!(custom_file(dir.path()), custom);
    let error = status_of(dir.path(), "custom_routes_error");
    assert_eq!(error["code"], CUSTOM_ROUTES_REJECTED);
    assert_eq!(error["reason"], "invalid_host");
    assert_eq!(status_of(dir.path(), "last_error"), Value::Null);
    assert_eq!(status_of(dir.path(), "custom_route_count"), json!(1));
    let snapshot: Value =
        serde_json::from_str(&read(dir.path().join("routes.json"))).expect("snapshot");
    assert_eq!(snapshot["revision"], "rev-2");
    assert_eq!(snapshot["custom_routes"].as_array().map(Vec::len), Some(1));

    // The API hears about it on every request while the revision stays.
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    sync.sync_once().await.expect("unchanged");
    assert_eq!(
        reported(&server).await,
        report("rev-2", CUSTOM_ROUTES_REJECTED)
    );

    // A fixed table clears it.
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(one_custom_domain("rev-3")),
    )
    .await;
    sync.sync_once().await.expect("apply");
    assert_eq!(status_of(dir.path(), "custom_routes_error"), Value::Null);
    serve(&server, ResponseTemplate::new(304)).await;
    sync.sync_once().await.expect("unchanged");
    assert_eq!(reported(&server).await, report("rev-3", STATUS_OK));
}

#[tokio::test]
async fn a_custom_site_caddy_refuses_never_holds_back_the_project_routes() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(one_custom_domain("rev-1")),
    )
    .await;
    let mut sync = edge(&server.uri(), dir.path(), &caddy);
    sync.sync_once().await.expect("first sync");
    let custom = custom_file(dir.path());
    *caddy.refused_content.lock().expect("lock") = Some((
        dir.path().join("custom-domains.caddy"),
        "refused.example.org",
    ));

    // Both files change; Caddy refuses only because of the new custom site.
    let mut next = with_custom(
        two_routes("rev-2"),
        1,
        json!([{ "host": "refused.example.org", "project_id": PROJECT_B, "upstreams": [] }]),
    );
    next["routes"][1]["upstreams"] = json!(["10.0.48.9:8180"]);
    serve(&server, ResponseTemplate::new(200).set_body_json(next)).await;
    let calls_before = caddy.calls().len();
    assert_eq!(
        sync.sync_once().await.expect("applied"),
        SyncOutcome::Applied
    );

    assert_eq!(
        caddy.calls()[calls_before..],
        ["validate", "validate", "reload"]
    );
    assert!(read(dir.path().join("routes.caddy")).contains("10.0.48.9:8180"));
    assert_eq!(custom_file(dir.path()), custom);
    let error = status_of(dir.path(), "custom_routes_error");
    assert_eq!(error["reason"], "caddy_refused");
    assert_eq!(
        sync.current()
            .map(|table| table.custom_routes().routes()[0].host.clone()),
        Some("www.contoh.com".to_owned())
    );

    // Only the custom file changes, and Caddy refuses it: nothing is served
    // differently, and the routes stay.
    let mut only_custom = with_custom(
        two_routes("rev-3"),
        1,
        json!([{ "host": "refused.example.org", "project_id": PROJECT_B, "upstreams": [] }]),
    );
    only_custom["routes"][1]["upstreams"] = json!(["10.0.48.9:8180"]);
    serve(
        &server,
        ResponseTemplate::new(200).set_body_json(only_custom),
    )
    .await;
    let calls_before = caddy.calls().len();
    assert_eq!(
        sync.sync_once().await.expect("applied"),
        SyncOutcome::SameRoutes
    );
    assert_eq!(caddy.calls()[calls_before..], ["validate", "reload"]);
    assert_eq!(custom_file(dir.path()), custom);
    assert_eq!(status_of(dir.path(), "revision"), json!("rev-3"));
    assert_eq!(
        status_of(dir.path(), "custom_routes_error")["reason"],
        "caddy_refused"
    );
}

#[tokio::test]
async fn the_custom_domain_route_table_example_is_accepted_as_a_whole() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let caddy = Arc::new(FakeCaddy::default());
    let example: Value = serde_json::from_str(include_str!(
        "../examples/edge/route-table-custom-domains.json"
    ))
    .expect("example");
    serve(&server, ResponseTemplate::new(200).set_body_json(example)).await;
    let mut sync = edge(&server.uri(), dir.path(), &caddy);

    assert_eq!(sync.sync_once().await.expect("apply"), SyncOutcome::Applied);
    assert_eq!(status_of(dir.path(), "custom_routes_error"), Value::Null);
    assert_eq!(status_of(dir.path(), "custom_route_count"), json!(2));
    let custom = custom_file(dir.path());
    assert!(
        custom.contains("contoh.net {\n\timport sakala_custom_domain_tls\n"),
        "{custom}"
    );
    assert!(custom.contains("www.contoh.com {\n\timport sakala_custom_domain_tls\n\treverse_proxy 10.0.47.201:8180\n}"), "{custom}");
}
