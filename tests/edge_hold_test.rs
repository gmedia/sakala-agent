//! Drives the hold handler of `sakala-edge` over its real unix socket, with
//! raw HTTP/1.1 requests as Caddy sends them, a fake control plane wake
//! endpoint, and a fake node (both wiremock).

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use sakala_agent_runtime::ProjectDomainSuffixes;
use sakala_edge::{
    hold::{
        CONNECTION_MARGIN, HoldIndex, HoldLimits, SLEEPING_HEADER, SLEEPING_WAKING,
        WakeUrlTemplate,
        registry::{HttpBackend, Registry},
        server::HoldListener,
    },
    source::USER_AGENT,
    table::{RoutePolicy, UpstreamAllowlist},
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
    sync::watch,
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, Request, Respond, ResponseTemplate,
    matchers::{method, path},
};

const HOST: &str = "blog.sakala.app";
const PROJECT: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a";
const WAKE_PATH: &str = "/api/v1/public/projects/blog/wake";
/// Long enough that a hold the test expects to end early never runs out.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A node whose router answers with the waking page until `awake` is set.
#[derive(Clone, Default)]
struct Node {
    awake: Arc<AtomicBool>,
}

impl Respond for Node {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        if self.awake.load(Ordering::SeqCst) {
            ResponseTemplate::new(200)
        } else {
            ResponseTemplate::new(503).insert_header(SLEEPING_HEADER, SLEEPING_WAKING)
        }
    }
}

struct Handler {
    socket: std::path::PathBuf,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
    _dir: tempfile::TempDir,
}

/// The handler on a fresh socket, serving one route to `node`, waking through
/// `api` when given.
async fn handler(node: &MockServer, api: Option<&MockServer>) -> Handler {
    handler_with(
        node,
        api,
        HoldLimits {
            timeout: TEST_TIMEOUT,
            ..HoldLimits::default()
        },
    )
    .await
}

async fn handler_with(node: &MockServer, api: Option<&MockServer>, limits: HoldLimits) -> Handler {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("hold.sock");
    let policy = RoutePolicy {
        domain_suffixes: ProjectDomainSuffixes::default(),
        upstreams: UpstreamAllowlist::parse("127.0.0.0/8").expect("loopback"),
        forbidden_zones: Default::default(),
    };
    let table = policy
        .parse(
            &serde_json::to_vec(&json!({
                "generated_at": "2026-12-03T03:00:00Z",
                "revision": "hold-1",
                "expected_minimum_routes": 1,
                "routes": [{ "host": HOST, "project_id": PROJECT,
                             "upstreams": [node.address().to_string()] }],
            }))
            .expect("json"),
        )
        .expect("valid table");
    let (_, index) = watch::channel(HoldIndex::from_table(&table, &policy.domain_suffixes));
    let wake_url = api.map(|api| {
        WakeUrlTemplate::parse(&format!(
            "{}/api/v1/public/projects/{{label}}/wake",
            api.uri()
        ))
        .expect("template")
    });
    let shutdown = CancellationToken::new();
    let registry = Registry::new(
        HttpBackend::new(wake_url).expect("client"),
        limits,
        shutdown.clone(),
    );
    let listener = HoldListener::bind(&socket).expect("bind");
    let task = tokio::spawn(listener.serve(registry, index, shutdown.clone()));
    Handler {
        socket,
        shutdown,
        task,
        _dir: dir,
    }
}

/// One navigation as Caddy forwards it, and the raw response.
async fn navigate(socket: &Path, host: &str) -> String {
    let mut stream = UnixStream::connect(socket).await.expect("connect");
    stream
        .write_all(
            format!(
                "GET /artikel?id=1 HTTP/1.1\r\nHost: {host}\r\nSec-Fetch-Mode: navigate\r\n\
                 User-Agent: Mozilla/5.0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("write");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("response");
    response
}

async fn node() -> (MockServer, Node) {
    let server = MockServer::start().await;
    let node = Node::default();
    Mock::given(method("HEAD"))
        .respond_with(node.clone())
        .mount(&server)
        .await;
    (server, node)
}

async fn api(status: u16) -> MockServer {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(WAKE_PATH))
        .respond_with(ResponseTemplate::new(status))
        .mount(&api)
        .await;
    api
}

#[tokio::test]
async fn a_navigation_is_held_until_the_node_stops_answering_waking() {
    let (node_server, node) = node().await;
    let api = api(202).await;
    let handler = handler(&node_server, Some(&api)).await;

    let started = Instant::now();
    let request = tokio::spawn({
        let socket = handler.socket.clone();
        async move { navigate(&socket, HOST).await }
    });
    // The handler wakes the project at once, then checks the node.
    while api.received_requests().await.expect("recorded").is_empty() {
        assert!(started.elapsed() < TEST_TIMEOUT, "no wake request");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(!request.is_finished(), "released before the node woke");
    node.awake.store(true, Ordering::SeqCst);
    let woke = Instant::now();

    let response = request.await.expect("request");
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    assert!(
        woke.elapsed() < Duration::from_secs(2),
        "{:?}",
        woke.elapsed()
    );

    let wakes = api.received_requests().await.expect("recorded");
    assert_eq!(wakes.len(), 1);
    let wake = &wakes[0];
    assert_eq!(
        wake.headers.get("user-agent").map(|v| v.as_bytes()),
        Some(USER_AGENT.as_bytes())
    );
    assert!(wake.headers.get("authorization").is_none());
    assert!(wake.headers.get("cookie").is_none());
    assert!(wake.body.is_empty());

    // Every check asked the node for the project's host, as given.
    let checks = node_server.received_requests().await.expect("recorded");
    assert!(checks.len() >= 2, "{}", checks.len());
    for check in &checks {
        assert_eq!(check.url.path(), "/");
        assert_eq!(
            check.headers.get("host").map(|v| v.as_bytes()),
            Some(HOST.as_bytes())
        );
    }

    handler.shutdown.cancel();
    handler.task.await.expect("handler");
}

#[tokio::test]
async fn a_refused_wake_releases_at_once_and_the_project_cools_down() {
    let (node_server, _node) = node().await;
    let api = api(409).await;
    let handler = handler(&node_server, Some(&api)).await;

    let started = Instant::now();
    let response = navigate(&handler.socket, HOST).await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    let response = navigate(&handler.socket, HOST).await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    // The second navigation came during the cooldown: no second wake.
    assert_eq!(api.received_requests().await.expect("recorded").len(), 1);

    handler.shutdown.cancel();
    handler.task.await.expect("handler");
}

#[tokio::test]
async fn a_wake_url_that_refuses_edge_releases_at_once() {
    let (node_server, _node) = node().await;
    // Such as a bot check in front of the API.
    let api = api(403).await;
    let handler = handler(&node_server, Some(&api)).await;

    let started = Instant::now();
    let response = navigate(&handler.socket, HOST).await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(api.received_requests().await.expect("recorded").len(), 1);

    handler.shutdown.cancel();
    handler.task.await.expect("handler");
}

#[tokio::test]
async fn an_unknown_host_is_released_without_a_wake() {
    let (node_server, _node) = node().await;
    let api = api(202).await;
    let handler = handler(&node_server, Some(&api)).await;

    let started = Instant::now();
    let response = navigate(&handler.socket, "other.sakala.app").await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(api.received_requests().await.expect("recorded").is_empty());

    handler.shutdown.cancel();
    handler.task.await.expect("handler");
}

#[tokio::test]
async fn shutdown_answers_every_hold_and_removes_the_socket() {
    let (node_server, _node) = node().await;
    let handler = handler(&node_server, None).await;
    let socket = handler.socket.clone();

    let request = tokio::spawn({
        let socket = socket.clone();
        async move { navigate(&socket, HOST).await }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!request.is_finished(), "held without a wake URL");

    handler.shutdown.cancel();
    let response = request.await.expect("request");
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");
    handler.task.await.expect("handler");
    assert!(!socket.exists());
}

#[tokio::test]
async fn connections_over_the_cap_are_closed_at_once() {
    let (node_server, _node) = node().await;
    let handler = handler_with(
        &node_server,
        None,
        HoldLimits {
            timeout: TEST_TIMEOUT,
            max_per_project: 1,
            max_total: 1,
        },
    )
    .await;
    // Idle connections fill every slot: the total cap plus the margin.
    let mut idle = Vec::new();
    for _ in 0..=CONNECTION_MARGIN {
        idle.push(UnixStream::connect(&handler.socket).await.expect("connect"));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The handler may close it before or while the request is written.
    let started = Instant::now();
    let mut stream = UnixStream::connect(&handler.socket).await.expect("connect");
    let _ = stream
        .write_all(format!("GET / HTTP/1.1\r\nHost: {HOST}\r\n\r\n").as_bytes())
        .await;
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response).await;
    assert_eq!(response, "", "closed without an answer");
    assert!(started.elapsed() < Duration::from_secs(1));

    // A freed slot is used again.
    drop(idle.pop());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let response = navigate(&handler.socket, "other.sakala.app").await;
    assert!(response.starts_with("HTTP/1.1 204"), "{response}");

    handler.shutdown.cancel();
    handler.task.await.expect("handler");
}

#[tokio::test]
async fn binding_replaces_a_stale_socket_but_nothing_else() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("hold.sock");
    // A socket left behind by a handler that died.
    drop(std::os::unix::net::UnixListener::bind(&socket).expect("stale socket"));
    let listener = HoldListener::bind(&socket).expect("replaces the stale socket");
    let mode = std::fs::metadata(&socket)
        .expect("socket")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o666);
    drop(listener);

    let file = dir.path().join("routes.caddy");
    std::fs::write(&file, "not a socket").expect("file");
    assert!(HoldListener::bind(&file).is_err());
    assert_eq!(
        std::fs::read_to_string(&file).expect("kept"),
        "not a socket"
    );
}
