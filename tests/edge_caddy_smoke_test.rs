//! Runs `sakala-edge` against a real Caddy: the generated routes file is
//! imported by a static Caddyfile, validated and reloaded with the real
//! `caddy` binary, and requests are proxied to two upstream containers.
//!
//! Opt-in because it needs a Docker daemon and `caddy:2.11.3-alpine`:
//!
//! ```bash
//! cargo test -p sakala-edge --test edge_caddy_smoke_test -- --ignored --nocapture
//! ```
//!
//! Every container and network it creates starts with `sakala-edge-sm`, and it
//! removes only those.

use std::{
    collections::HashSet,
    path::Path,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::{StatusCode, Url, header::HOST};
use sakala_agent_core::ports::SecretString;
use sakala_agent_runtime::{ForbiddenZones, ProjectDomainSuffixes, TokioProcessRunner};
use sakala_edge::{
    caddy::{COMMAND_TIMEOUT, CaddyControl},
    files::EdgeFiles,
    source::{ROUTES_PATH, RouteSource},
    sync::{EdgeSync, SyncOutcome, SyncTiming},
    table::{RoutePolicy, UpstreamAllowlist},
};
use serde_json::json;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const CADDY_IMAGE: &str = "caddy:2.11.3-alpine";
const PREFIX: &str = "sakala-edge-sm";
const UPSTREAM_PORT: u16 = 8180;
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Static host configuration as an operator writes it: TLS and the answer for
/// unknown hosts stay here, the routes come from the imported file.
const STATIC_CADDYFILE: &str = "{
\tadmin localhost:2019
\tskip_install_trust
}

http://*.sakala.app:80 {
\timport /var/lib/sakala-edge/routes.caddy
\thandle {
\t\trespond \"unknown host\" 404
\t}
}

*.staging.sakala.app {
\ttls internal
\timport /var/lib/sakala-edge/routes.caddy
\thandle {
\t\trespond \"unknown host\" 404
\t}
}
";

struct Docker {
    names: Vec<String>,
    network: String,
}

impl Docker {
    fn new() -> Self {
        // One network per test, so the tests can run side by side.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let test = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let network = format!("{PREFIX}-{}-{test}", std::process::id());
        docker(&["network", "create", &network]);
        Self {
            names: Vec::new(),
            network,
        }
    }

    fn run(&mut self, suffix: &str, args: &[&str]) -> String {
        let name = format!("{}-{suffix}", self.network);
        let mut command = vec!["run", "-d", "--name", &name, "--network", &self.network];
        command.extend_from_slice(args);
        docker(&command);
        self.names.push(name.clone());
        name
    }

    fn address(name: &str) -> String {
        docker(&[
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
            name,
        ])
    }
}

impl Drop for Docker {
    fn drop(&mut self) {
        for name in &self.names {
            let _ = Command::new("docker").args(["rm", "-f", name]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker")
        .args(args)
        .output()
        .expect("docker CLI");
    assert!(
        output.status.success(),
        "docker {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

async fn get(client: &reqwest::Client, base: &str, host: &str) -> (StatusCode, String) {
    let response = client
        .get(base)
        .header(HOST, host)
        .send()
        .await
        .expect("request through Edge");
    let status = response.status();
    (status, response.text().await.unwrap_or_default())
}

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).expect("write file");
}

#[tokio::test]
#[ignore = "needs a Docker daemon and caddy:2.11.3-alpine"]
async fn real_caddy_serves_balances_and_fails_over_with_the_generated_routes() {
    let mut containers = Docker::new();
    let upstream = |body: &'static str| {
        move |containers: &mut Docker| {
            let listen = format!(":{UPSTREAM_PORT}");
            containers.run(
                body,
                &[
                    CADDY_IMAGE,
                    "caddy",
                    "respond",
                    "--listen",
                    &listen,
                    "--body",
                    body,
                ],
            )
        }
    };
    let upstream_a = upstream("upstream-a")(&mut containers);
    let upstream_b = upstream("upstream-b")(&mut containers);
    let address_a = format!("{}:{UPSTREAM_PORT}", Docker::address(&upstream_a));
    let address_b = format!("{}:{UPSTREAM_PORT}", Docker::address(&upstream_b));

    let etc = tempfile::tempdir().expect("tempdir");
    let state = tempfile::tempdir().expect("tempdir");
    write(&etc.path().join("Caddyfile"), STATIC_CADDYFILE);
    // The installer creates an empty routes file so Caddy starts before Edge.
    write(&state.path().join("routes.caddy"), "");
    let etc_mount = format!("{}:/etc/caddy:ro", etc.path().display());
    // The directory is mounted, not the file, so a rename is seen inside.
    let state_mount = format!("{}:/var/lib/sakala-edge:ro", state.path().display());
    let edge = containers.run(
        "edge",
        &[
            "-p",
            "127.0.0.1::80",
            "-v",
            &etc_mount,
            "-v",
            &state_mount,
            CADDY_IMAGE,
        ],
    );
    let port = docker(&["port", &edge, "80/tcp"]);
    let base = format!("http://{}/", port.lines().next().expect("published port"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");

    let started = Instant::now();
    loop {
        match client.get(&base).header(HOST, "x.sakala.app").send().await {
            Ok(response) if response.status() == StatusCode::NOT_FOUND => break,
            _ if started.elapsed() < READY_TIMEOUT => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            other => panic!("Edge Caddy never became ready: {other:?}"),
        }
    }

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ROUTES_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "generated_at": "2026-11-18T03:00:00Z",
            "revision": "smoke-1",
            "expected_minimum_routes": 3,
            "routes": [
                { "host": "blog.sakala.app", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a",
                  "upstreams": [address_a, address_b] },
                { "host": "solo.sakala.app", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b",
                  "upstreams": [address_a] },
                { "host": "blog.staging.sakala.app", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1c",
                  "upstreams": [address_b] },
            ],
        })))
        .mount(&api)
        .await;
    let validate = format!(
        "docker exec {edge} caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile"
    );
    let reload = format!(
        "docker exec {edge} caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile"
    );
    let mut sync = EdgeSync::new(
        RouteSource::new(
            &Url::parse(&api.uri()).expect("url"),
            SecretString::new("smoke"),
        )
        .expect("client"),
        RoutePolicy {
            domain_suffixes: ProjectDomainSuffixes::default(),
            upstreams: UpstreamAllowlist::default(),
            forbidden_zones: ForbiddenZones::default(),
        },
        CaddyControl::new(
            Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT)),
            validate.parse().expect("command"),
            reload.parse().expect("command"),
        ),
        EdgeFiles::new(state.path().to_path_buf()),
        SyncTiming {
            poll_interval: Duration::from_secs(5),
            max_backoff: Duration::from_secs(60),
        },
    );

    assert_eq!(
        sync.sync_once()
            .await
            .expect("real Caddy accepts the routes"),
        SyncOutcome::Applied
    );
    println!(
        "{}",
        std::fs::read_to_string(state.path().join("routes.caddy")).expect("routes")
    );

    let mut bodies = HashSet::new();
    for _ in 0..30 {
        let (status, body) = get(&client, &base, "blog.sakala.app").await;
        assert_eq!(status, StatusCode::OK);
        bodies.insert(body);
    }
    assert_eq!(
        bodies,
        HashSet::from(["upstream-a".to_owned(), "upstream-b".to_owned()])
    );
    assert_eq!(
        get(&client, &base, "solo.sakala.app").await,
        (StatusCode::OK, "upstream-a".to_owned())
    );
    assert_eq!(
        get(&client, &base, "other.sakala.app").await.0,
        StatusCode::NOT_FOUND
    );

    docker(&["kill", &upstream_a]);
    for _ in 0..20 {
        assert_eq!(
            get(&client, &base, "blog.sakala.app").await,
            (StatusCode::OK, "upstream-b".to_owned()),
            "a request failed after one node went away"
        );
    }
}

/// Host configuration for custom domains as `sakala-deployment` installs it,
/// except that the TLS snippet asks Caddy's internal CA instead of Let's
/// Encrypt, so the test needs no public name, and the not-found snippet answers
/// a short marker instead of the branded page, with the same shape: one
/// `handle` that sets its headers and responds 404. The generated file is
/// imported at the top level, beside the wildcard sites.
const CUSTOM_DOMAINS_CADDYFILE: &str = "{
\tadmin localhost:2019
\tskip_install_trust
}

(sakala_custom_domain_tls) {
\ttls internal
}

(sakala_not_found) {
\thandle {
\t\theader {
\t\t\tCache-Control \"no-store\"
\t\t\tX-Robots-Tag \"noindex\"
\t\t}
\t\trespond \"sakala not-found snippet\" 404
\t}
}

import /var/lib/sakala-edge/custom-domains.caddy

http://*.sakala.app:80 {
\timport /var/lib/sakala-edge/routes.caddy
\thandle {
\t\trespond \"unknown host\" 404
\t}
}
";

#[tokio::test]
#[ignore = "needs a Docker daemon and caddy:2.11.3-alpine"]
async fn real_caddy_serves_custom_domain_sites_from_the_generated_file() {
    let mut containers = Docker::new();
    let listen = format!(":{UPSTREAM_PORT}");
    // Answers with what reached it, so the test sees the Host and the
    // forwarded headers Edge sent.
    let upstream = containers.run(
        "custom-upstream",
        &[
            CADDY_IMAGE,
            "caddy",
            "respond",
            "--listen",
            &listen,
            "--body",
            "host={http.request.host} proto={http.request.header.X-Forwarded-Proto} for={http.request.header.X-Forwarded-For}",
        ],
    );
    let address = format!("{}:{UPSTREAM_PORT}", Docker::address(&upstream));

    let etc = tempfile::tempdir().expect("tempdir");
    let state = tempfile::tempdir().expect("tempdir");
    write(&etc.path().join("Caddyfile"), CUSTOM_DOMAINS_CADDYFILE);
    write(&state.path().join("routes.caddy"), "");
    write(&state.path().join("custom-domains.caddy"), "");
    let etc_mount = format!("{}:/etc/caddy:ro", etc.path().display());
    let state_mount = format!("{}:/var/lib/sakala-edge:ro", state.path().display());
    let edge = containers.run(
        "custom-edge",
        &[
            "-p",
            "127.0.0.1::80",
            "-p",
            "127.0.0.1::443",
            "-v",
            &etc_mount,
            "-v",
            &state_mount,
            CADDY_IMAGE,
        ],
    );
    let published = |port: &str| {
        docker(&["port", &edge, port])
            .lines()
            .next()
            .expect("published port")
            .parse::<std::net::SocketAddr>()
            .expect("socket address")
    };
    let http = published("80/tcp");
    let https = published("443/tcp");

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ROUTES_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "generated_at": "2026-11-25T03:00:00Z",
            "revision": "smoke-custom-1",
            "expected_minimum_routes": 1,
            "routes": [
                { "host": "blog.sakala.app", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a",
                  "upstreams": [address] },
            ],
            "expected_minimum_custom_routes": 2,
            "custom_routes": [
                { "host": "www.contoh-sakala.test", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a",
                  "upstreams": [address] },
                { "host": "kosong.contoh-sakala.test", "project_id": "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b",
                  "upstreams": [] },
            ],
        })))
        .mount(&api)
        .await;
    let validate = format!(
        "docker exec {edge} caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile"
    );
    let reload = format!(
        "docker exec {edge} caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile"
    );
    let started = Instant::now();
    while docker(&["exec", &edge, "caddy", "version"]).is_empty() {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Edge Caddy never started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut sync = EdgeSync::new(
        RouteSource::new(
            &Url::parse(&api.uri()).expect("url"),
            SecretString::new("smoke"),
        )
        .expect("client"),
        RoutePolicy {
            domain_suffixes: ProjectDomainSuffixes::default(),
            upstreams: UpstreamAllowlist::default(),
            forbidden_zones: ForbiddenZones::default(),
        },
        CaddyControl::new(
            Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT)),
            validate.parse().expect("command"),
            reload.parse().expect("command"),
        ),
        EdgeFiles::new(state.path().to_path_buf()),
        SyncTiming {
            poll_interval: Duration::from_secs(5),
            max_backoff: Duration::from_secs(60),
        },
    );
    assert_eq!(
        sync.sync_once()
            .await
            .expect("real Caddy accepts the custom domain sites"),
        SyncOutcome::Applied
    );
    assert_eq!(sync.status().custom_routes_error, None);
    let generated =
        std::fs::read_to_string(state.path().join("custom-domains.caddy")).expect("custom file");
    println!("{generated}");
    let adapted = docker(&[
        "exec",
        &edge,
        "caddy",
        "adapt",
        "--config",
        "/etc/caddy/Caddyfile",
        "--adapter",
        "caddyfile",
    ]);
    for host in ["www.contoh-sakala.test", "kosong.contoh-sakala.test"] {
        assert!(
            adapted.contains(&format!("\"{host}\"")),
            "{host} in {adapted}"
        );
    }

    // Each custom domain is its own TLS site, chosen by SNI. The client
    // trusts the internal CA of this Caddy, which `tls internal` creates when
    // it loads the sites, and verifies every certificate against it.
    let started = Instant::now();
    let root_pem = loop {
        let (found, pem) = {
            let output = Command::new("docker")
                .args([
                    "exec",
                    &edge,
                    "cat",
                    "/data/caddy/pki/authorities/local/root.crt",
                ])
                .output()
                .expect("docker CLI");
            (output.status.success(), output.stdout)
        };
        if found {
            break pem;
        }
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Caddy never created its internal CA"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let root = reqwest::Certificate::from_pem(&root_pem).expect("Caddy root certificate");
    let client = |host: &'static str| {
        reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(root.clone())
            .resolve(host, https)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .expect("client")
    };
    let www = "www.contoh-sakala.test";
    let started = Instant::now();
    let body = loop {
        let response = client(www)
            .get(format!("https://{www}:{}/", https.port()))
            .header("X-Forwarded-For", "203.0.113.9")
            .header("X-Forwarded-Proto", "http")
            .send()
            .await;
        match response {
            Ok(response) if response.status() == StatusCode::OK => {
                break response.text().await.expect("body");
            }
            _ if started.elapsed() < READY_TIMEOUT => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            other => panic!("the custom domain never answered: {other:?}"),
        }
    };
    println!("{www}: {body}");
    assert!(
        body.starts_with(&format!("host={www} proto=https for=")),
        "{body}"
    );
    assert!(
        !body.contains("203.0.113.9"),
        "a forwarded header from the visitor reached the app: {body}"
    );

    let kosong = "kosong.contoh-sakala.test";
    let response = client(kosong)
        .get(format!("https://{kosong}:{}/", https.port()))
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response
            .headers()
            .get("cache-control")
            .map(|v| v.as_bytes()),
        Some(&b"no-store"[..])
    );
    assert_eq!(
        response.text().await.expect("body"),
        "sakala not-found snippet"
    );

    // Plain HTTP on a custom domain is sent to HTTPS, which is also where
    // Caddy answers HTTP-01 challenges.
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client")
        .get(format!("http://{http}/"))
        .header(HOST, www)
        .send()
        .await
        .expect("request");
    assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);

    // The project route keeps working next to the custom sites.
    let (status, body) = get(
        &reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client"),
        &format!("http://{http}/"),
        "blog.sakala.app",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with("host=blog.sakala.app"), "{body}");
}

/// Host configuration for the hold test: the wildcard site over HTTP, and the
/// custom domain snippets of [`CUSTOM_DOMAINS_CADDYFILE`], so the hold blocks
/// of both generated files go through the real Caddy.
const HOLD_CADDYFILE: &str = "{
\tadmin localhost:2019
\tskip_install_trust
}

(sakala_custom_domain_tls) {
\ttls internal
}

(sakala_not_found) {
\thandle {
\t\trespond \"sakala not-found snippet\" 404
\t}
}

import /var/lib/sakala-edge/custom-domains.caddy

http://*.sakala.app:80 {
\timport /var/lib/sakala-edge/routes.caddy
\thandle {
\t\trespond \"unknown host\" 404
\t}
}
";

/// The runtime router of a node, as the sleeping route smoke test runs it.
const NODE_CADDYFILE: &str = "{
\tadmin localhost:2019
\tauto_https off
}

import /etc/caddy/sites/*.Caddyfile

:80 {
\trespond \"Not found\" 404
}
";

/// Where the routes file points Caddy at the handler; the test directory
/// holding the socket is mounted there.
const HOLD_SOCKET_DIR: &str = "/run/sakala-edge";
/// Short, so the timeout case does not take the default 30 seconds.
const HOLD_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the fake agent takes to bring the app back after the wake.
const NODE_START: Duration = Duration::from_millis(1_500);
/// Anything slower than this was held.
const NOT_HELD: Duration = Duration::from_secs(1);
const BLOG: &str = "blog.sakala.app";
const LATE: &str = "late.sakala.app";
const CUSTOM: &str = "www.contoh-sakala.test";
/// A serving project whose app forges the sleeping marker.
const FORGED: &str = "forged.sakala.app";
const FORGED_PROJECT: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1c";
const FORGED_BODY: &str = "forged waking page";
const BLOG_PROJECT: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1a";
const LATE_PROJECT: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1b";
const APP_BODY: &str = "the app";

struct NoopReporter;

#[async_trait::async_trait]
impl sakala_agent_core::ports::RuntimeReporter for NoopReporter {
    async fn event(
        &self,
        _event: sakala_agent_protocol::DeploymentEvent,
    ) -> Result<(), sakala_agent_core::ports::RuntimeExecutionError> {
        Ok(())
    }

    async fn log(
        &self,
        _log: sakala_agent_protocol::DeploymentLog,
    ) -> Result<(), sakala_agent_core::ports::RuntimeExecutionError> {
        Ok(())
    }
}

/// What one visit got and how long it took.
struct Visit {
    status: StatusCode,
    marker: Option<String>,
    body: String,
    took: Duration,
}

impl Visit {
    fn is_waking_page(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
            && self.marker.as_deref() == Some(sakala_edge::hold::SLEEPING_WAKING)
            && self
                .body
                .contains("<title>Aplikasi ini sedang dinyalakan</title>")
    }

    fn is_app(&self) -> bool {
        self.status == StatusCode::OK && self.body == APP_BODY
    }
}

async fn visit(
    client: &reqwest::Client,
    url: &str,
    host: Option<&str>,
    method: reqwest::Method,
    navigate: bool,
) -> Visit {
    let started = Instant::now();
    let mut request = client.request(method, url);
    if let Some(host) = host {
        request = request.header(HOST, host);
    }
    if navigate {
        request = request.header("Sec-Fetch-Mode", "navigate");
    }
    let response = request.send().await.expect("request through Edge");
    let status = response.status();
    let marker = response
        .headers()
        .get(sakala_edge::hold::SLEEPING_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.text().await.unwrap_or_default();
    Visit {
        status,
        marker,
        body,
        took: started.elapsed(),
    }
}

async fn wakes_of(api: &MockServer, label: &str) -> usize {
    let wake = format!("/api/v1/public/projects/{label}/wake");
    api.received_requests()
        .await
        .expect("recorded")
        .iter()
        .filter(|request| request.url.path() == wake)
        .count()
}

/// Plays the agent: once the project is asked to wake a new time, waits for
/// the app to start, then writes the serving route over the sleeping one.
/// Returns when it saw the wake request.
fn wake_when_asked(
    api: Arc<MockServer>,
    routes: Arc<sakala_agent_runtime::routing::CaddyFileRouteManager>,
    serving: sakala_agent_runtime::routing::RouteSpec,
    label: &'static str,
    before: usize,
) -> tokio::task::JoinHandle<Instant> {
    use sakala_agent_runtime::routing::RouteManager as _;
    tokio::spawn(async move {
        let started = Instant::now();
        while wakes_of(&api, label).await <= before {
            assert!(started.elapsed() < READY_TIMEOUT, "{label} was never woken");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let woken = Instant::now();
        tokio::time::sleep(NODE_START).await;
        routes
            .activate(&serving, &NoopReporter)
            .await
            .expect("the node accepts the serving route");
        woken
    })
}

/// Edge asks a project to wake at most once per `WAKE_REPEAT`, also across
/// holds, so a project put back to sleep right after a wake is only woken
/// again once that much time has passed. The test waits for it before the
/// next wake it expects.
async fn after_wake_repeat(woken: Instant) {
    tokio::time::sleep(sakala_edge::hold::WAKE_REPEAT.saturating_sub(woken.elapsed())).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Docker daemon and caddy:2.11.3-alpine"]
async fn real_caddy_holds_a_navigation_until_the_node_wakes() {
    use reqwest::Method;
    use sakala_agent_runtime::routing::{
        CaddyFileRouteManager, DockerExecCaddyReloader, RouteManager as _, RouteSpec,
        SleepingRoutePage, SleepingRouteSpec, wake_url,
    };
    use sakala_edge::{
        hold::{
            HoldIndex, HoldLimits, HoldRender, WakeUrlTemplate,
            registry::{HttpBackend, Registry},
            server::HoldListener,
        },
        render::{render, render_custom},
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    let mut containers = Docker::new();
    let app = containers.run(
        "hold-app",
        &[
            CADDY_IMAGE,
            "caddy",
            "respond",
            "--listen",
            ":3000",
            "--body",
            APP_BODY,
        ],
    );
    let forger = containers.run(
        "hold-forger",
        &[
            CADDY_IMAGE,
            "caddy",
            "respond",
            "--listen",
            ":3000",
            "--status",
            "503",
            "--header",
            "Sakala-Sleeping: waking",
            "--body",
            FORGED_BODY,
        ],
    );

    // The node: a runtime router whose sites the route manager writes.
    let node_dir = tempfile::tempdir().expect("tempdir");
    let sites = node_dir.path().join("sites");
    std::fs::create_dir_all(&sites).expect("sites");
    write(&node_dir.path().join("Caddyfile"), NODE_CADDYFILE);
    let node = containers.run(
        "hold-node",
        &[
            "-v",
            &format!(
                "{}:/etc/caddy/Caddyfile:ro",
                node_dir.path().join("Caddyfile").display()
            ),
            "-v",
            &format!("{}:/etc/caddy/sites:ro", sites.display()),
            CADDY_IMAGE,
        ],
    );
    let node_address = format!("{}:80", Docker::address(&node));
    let runner = Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT));
    let routes = Arc::new(CaddyFileRouteManager::new(
        sites.clone(),
        Arc::new(DockerExecCaddyReloader::new(runner.clone(), node.clone())),
    ));
    let started = Instant::now();
    while !docker(&["exec", &node, "caddy", "version"]).starts_with('v') {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "node Caddy never started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let deployment_id = Uuid::new_v4();
    let sleeping =
        |project: &str, domain: &str, custom: &[&str], page: SleepingRoutePage| SleepingRouteSpec {
            project_id: project.parse().expect("uuid"),
            deployment_id,
            domain: domain.to_owned(),
            custom_domains: custom.iter().map(|host| (*host).to_owned()).collect(),
            search_hidden: None,
            page,
            console_url: None,
        };
    let waking = |label: &str| SleepingRoutePage::Waking {
        wake_url: wake_url("https://api.staging.sakala.dev", label).expect("wake URL"),
    };
    let blog_sleeping = sleeping(BLOG_PROJECT, BLOG, &[CUSTOM], waking("blog"));
    let blog_serving = RouteSpec {
        project_id: BLOG_PROJECT.parse().expect("uuid"),
        deployment_id,
        domain: BLOG.to_owned(),
        custom_domains: vec![CUSTOM.to_owned()],
        search_hidden: None,
        upstreams: vec![app.clone()],
        port: 3000,
    };
    routes
        .activate_sleeping(&blog_sleeping, &NoopReporter)
        .await
        .expect("blog sleeps");
    routes
        .activate_sleeping(
            &sleeping(LATE_PROJECT, LATE, &[], waking("late")),
            &NoopReporter,
        )
        .await
        .expect("late sleeps");
    routes
        .activate(
            &RouteSpec {
                project_id: FORGED_PROJECT.parse().expect("uuid"),
                deployment_id,
                domain: FORGED.to_owned(),
                custom_domains: Vec::new(),
                search_hidden: None,
                upstreams: vec![forger.clone()],
                port: 3000,
            },
            &NoopReporter,
        )
        .await
        .expect("the forging app is served");

    // The control plane's public wake endpoint.
    let api = Arc::new(MockServer::start().await);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(202))
        .mount(&api)
        .await;

    // Edge: host Caddy, with the handler's socket directory mounted where the
    // routes file points.
    let etc = tempfile::tempdir().expect("tempdir");
    let state = tempfile::tempdir().expect("tempdir");
    let run = tempfile::tempdir().expect("tempdir");
    write(&etc.path().join("Caddyfile"), HOLD_CADDYFILE);
    write(&state.path().join("routes.caddy"), "");
    write(&state.path().join("custom-domains.caddy"), "");
    let edge = containers.run(
        "hold-edge",
        &[
            "-p",
            "127.0.0.1::80",
            "-p",
            "127.0.0.1::443",
            "-v",
            &format!("{}:/etc/caddy:ro", etc.path().display()),
            "-v",
            &format!("{}:/var/lib/sakala-edge:ro", state.path().display()),
            "-v",
            &format!("{}:{HOLD_SOCKET_DIR}", run.path().display()),
            CADDY_IMAGE,
        ],
    );
    let published = |port: &str| {
        docker(&["port", &edge, port])
            .lines()
            .next()
            .expect("published port")
            .parse::<std::net::SocketAddr>()
            .expect("socket address")
    };
    let base = format!("http://{}/", published("80/tcp"));
    let https = published("443/tcp");
    let started = Instant::now();
    while !docker(&["exec", &edge, "caddy", "version"]).starts_with('v') {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Edge Caddy never started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let table = json!({
        "generated_at": "2026-12-03T03:00:00Z",
        "revision": "hold-smoke-1",
        "expected_minimum_routes": 3,
        "routes": [
            { "host": BLOG, "project_id": BLOG_PROJECT, "upstreams": [node_address] },
            { "host": LATE, "project_id": LATE_PROJECT, "upstreams": [node_address] },
            { "host": FORGED, "project_id": FORGED_PROJECT, "upstreams": [node_address] },
        ],
        "expected_minimum_custom_routes": 1,
        "custom_routes": [
            { "host": CUSTOM, "project_id": BLOG_PROJECT, "upstreams": [node_address] },
        ],
    });
    let routes_api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ROUTES_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(&table))
        .mount(&routes_api)
        .await;
    let policy = RoutePolicy {
        domain_suffixes: ProjectDomainSuffixes::default(),
        upstreams: UpstreamAllowlist::default(),
        forbidden_zones: ForbiddenZones::default(),
    };
    let edge_sync = || {
        EdgeSync::new(
            RouteSource::new(
                &Url::parse(&routes_api.uri()).expect("url"),
                SecretString::new("smoke"),
            )
            .expect("client"),
            policy.clone(),
            CaddyControl::new(
                Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT)),
                format!(
                    "docker exec {edge} caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile"
                )
                .parse()
                .expect("command"),
                format!(
                    "docker exec {edge} caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile"
                )
                .parse()
                .expect("command"),
            ),
            EdgeFiles::new(state.path().to_path_buf()),
            SyncTiming {
                poll_interval: Duration::from_secs(5),
                max_backoff: Duration::from_secs(60),
            },
        )
    };

    // The handler, bound before the routes that point at it are served.
    let socket = run.path().join("hold.sock");
    let listener = HoldListener::bind(&socket).expect("hold socket");
    let (index, served) = tokio::sync::watch::channel(HoldIndex::default());
    let mut sync = edge_sync().with_hold(
        HoldRender {
            socket: format!("{HOLD_SOCKET_DIR}/hold.sock").into(),
            timeout: HOLD_TIMEOUT,
            crawlers: false,
        },
        index,
    );
    let handler_shutdown = CancellationToken::new();
    let handler = tokio::spawn(
        listener.serve(
            Registry::new(
                HttpBackend::new(Some(
                    WakeUrlTemplate::parse(&format!(
                        "{}/api/v1/public/projects/{{label}}/wake",
                        api.uri()
                    ))
                    .expect("template"),
                ))
                .expect("client"),
                HoldLimits {
                    timeout: HOLD_TIMEOUT,
                    ..HoldLimits::default()
                },
                handler_shutdown.clone(),
            ),
            served,
            handler_shutdown.clone(),
        ),
    );
    assert_eq!(
        sync.sync_once()
            .await
            .expect("real Caddy accepts the hold blocks of both files"),
        SyncOutcome::Applied
    );
    assert_eq!(sync.status().custom_routes_error, None);
    let generated = std::fs::read_to_string(state.path().join("routes.caddy")).expect("routes");
    println!("--- routes.caddy with the hold\n{generated}");
    println!(
        "--- custom-domains.caddy with the hold\n{}",
        std::fs::read_to_string(state.path().join("custom-domains.caddy")).expect("custom")
    );
    assert!(generated.contains("handle_response @sakala_edge_released {\n\t\t\t\t}\n"));

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let started = Instant::now();
    while visit(
        &client,
        &base,
        Some("unknown.sakala.app"),
        Method::GET,
        false,
    )
    .await
    .status
        != StatusCode::NOT_FOUND
    {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Edge never served the routes"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 1. A navigation to a sleeping project is held, the project is woken,
    // and the visitor gets the app once it is back. This proves the empty
    // handle_response passes the request on to the second proxy.
    let waker = wake_when_asked(api.clone(), routes.clone(), blog_serving.clone(), "blog", 0);
    let held = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    let woken = waker.await.expect("fake agent");
    println!("held navigation: {} after {:?}", held.status, held.took);
    assert!(held.is_app(), "{} {}", held.status, held.body);
    assert!(held.took >= NODE_START, "{:?}", held.took);
    assert_eq!(wakes_of(&api, "blog").await, 1);

    // 2. Back to sleep. Only navigations are held: a plain GET, a POST, and a
    // HEAD get the waking page at once, and nothing is woken.
    routes
        .activate_sleeping(&blog_sleeping, &NoopReporter)
        .await
        .expect("blog sleeps again");
    for (method, navigate) in [
        (Method::GET, false),
        (Method::POST, true),
        (Method::HEAD, true),
    ] {
        let page = visit(&client, &base, Some(BLOG), method.clone(), navigate).await;
        println!(
            "{method} navigate={navigate}: {} after {:?}",
            page.status, page.took
        );
        assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE, "{method}");
        assert_eq!(
            page.marker.as_deref(),
            Some(sakala_edge::hold::SLEEPING_WAKING),
            "{method}"
        );
        assert!(
            page.took < NOT_HELD,
            "{method} was held for {:?}",
            page.took
        );
    }
    assert_eq!(wakes_of(&api, "blog").await, 1);

    // An app that sends the marker itself: the app does send it, the node's
    // serving route drops it, so Edge never holds its visitors.
    let direct = visit(
        &client,
        &format!("http://{}:3000/", Docker::address(&forger)),
        None,
        Method::GET,
        false,
    )
    .await;
    assert_eq!(
        direct.marker.as_deref(),
        Some(sakala_edge::hold::SLEEPING_WAKING)
    );
    let page = visit(&client, &base, Some(FORGED), Method::GET, true).await;
    println!(
        "forged marker: {} {:?} after {:?}",
        page.status, page.marker, page.took
    );
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(page.body, FORGED_BODY);
    assert_eq!(page.marker, None, "the node passed the app's marker on");
    assert!(page.took < NOT_HELD, "held for {:?}", page.took);
    assert_eq!(wakes_of(&api, "forged").await, 0);

    // 3. The unavailable page is never held.
    routes
        .activate_sleeping(
            &sleeping(
                BLOG_PROJECT,
                BLOG,
                &[CUSTOM],
                SleepingRoutePage::Unavailable,
            ),
            &NoopReporter,
        )
        .await
        .expect("blog unavailable");
    let page = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    assert_eq!(page.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(page.marker.as_deref(), Some("unavailable"));
    assert!(page.took < NOT_HELD, "held for {:?}", page.took);
    assert_eq!(wakes_of(&api, "blog").await, 1);

    // 4. A Caddy reload while a navigation is held: the request finishes on
    // the configuration it started with, and the reload does not wait for it.
    routes
        .activate_sleeping(&blog_sleeping, &NoopReporter)
        .await
        .expect("blog sleeps again");
    after_wake_repeat(woken).await;
    let waker = wake_when_asked(api.clone(), routes.clone(), blog_serving.clone(), "blog", 1);
    let navigation = tokio::spawn({
        let client = client.clone();
        let base = base.clone();
        async move { visit(&client, &base, Some(BLOG), Method::GET, true).await }
    });
    tokio::time::sleep(Duration::from_millis(700)).await;
    let reload_started = Instant::now();
    docker(&[
        "exec",
        &edge,
        "caddy",
        "reload",
        "--force",
        "--config",
        "/etc/caddy/Caddyfile",
        "--adapter",
        "caddyfile",
    ]);
    let reload_took = reload_started.elapsed();
    let held = navigation.await.expect("navigation");
    let woken = waker.await.expect("fake agent");
    println!(
        "reload during a hold took {reload_took:?}; the navigation got {} after {:?}",
        held.status, held.took
    );
    assert!(held.is_app(), "{} {}", held.status, held.body);
    assert!(reload_took < NODE_START, "the reload waited for the hold");

    // 5. A custom domain of the project is held the same way, over HTTPS.
    routes
        .activate_sleeping(&blog_sleeping, &NoopReporter)
        .await
        .expect("blog sleeps again");
    let started = Instant::now();
    let root_pem = loop {
        let output = Command::new("docker")
            .args([
                "exec",
                &edge,
                "cat",
                "/data/caddy/pki/authorities/local/root.crt",
            ])
            .output()
            .expect("docker CLI");
        if output.status.success() {
            break output.stdout;
        }
        assert!(started.elapsed() < READY_TIMEOUT, "no internal CA");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let custom_client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_pem(&root_pem).expect("root"))
        .resolve(CUSTOM, https)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let custom_url = format!("https://{CUSTOM}:{}/", https.port());
    let started = Instant::now();
    loop {
        // Caddy issues the site's certificate in the background; a plain GET
        // is not held, so waiting for it wakes nothing.
        match custom_client.get(&custom_url).send().await {
            Ok(response) if response.status() == StatusCode::SERVICE_UNAVAILABLE => break,
            _ if started.elapsed() < READY_TIMEOUT => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            other => panic!("the custom domain never answered: {other:?}"),
        }
    }
    after_wake_repeat(woken).await;
    let waker = wake_when_asked(api.clone(), routes.clone(), blog_serving.clone(), "blog", 2);
    let held = visit(&custom_client, &custom_url, None, Method::GET, true).await;
    waker.await.expect("fake agent");
    println!(
        "custom domain navigation: {} after {:?}",
        held.status, held.took
    );
    assert!(held.is_app(), "{} {}", held.status, held.body);
    assert!(held.took >= NODE_START, "{:?}", held.took);
    assert_eq!(
        wakes_of(&api, "blog").await,
        3,
        "woken by the project's label"
    );

    // 6. A project that does not come back within the hold timeout: the
    // visitor gets the waking page, and the next navigation is not held.
    let page = visit(&client, &base, Some(LATE), Method::GET, true).await;
    println!(
        "timed out navigation: {} after {:?}",
        page.status, page.took
    );
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took >= HOLD_TIMEOUT, "{:?}", page.took);
    assert!(wakes_of(&api, "late").await >= 1);
    let page = visit(&client, &base, Some(LATE), Method::GET, true).await;
    assert!(page.is_waking_page());
    assert!(
        page.took < NOT_HELD,
        "held during the cooldown: {:?}",
        page.took
    );

    // 7. The handler is down. The nodes are the second upstream of its proxy,
    // so the visitor gets the waking page, not a 502: first with no socket,
    // then with a socket a dead handler left behind.
    routes
        .activate_sleeping(&blog_sleeping, &NoopReporter)
        .await
        .expect("blog sleeps again");
    handler_shutdown.cancel();
    handler.await.expect("handler stopped");
    assert!(!socket.exists());
    let page = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    println!("no socket: {} after {:?}", page.status, page.took);
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took < NOT_HELD, "{:?}", page.took);
    // Past the time Caddy keeps the failed socket out of rotation.
    tokio::time::sleep(Duration::from_secs(6)).await;
    drop(std::os::unix::net::UnixListener::bind(&socket).expect("stale socket"));
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o666))
        .expect("mode");
    let page = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    println!("stale socket: {} after {:?}", page.status, page.took);
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took < NOT_HELD, "{:?}", page.took);

    // 8. The handler dies during a hold: it reads the request and closes the
    // connection without an answer. Caddy retries on the nodes.
    tokio::time::sleep(Duration::from_secs(6)).await;
    std::fs::remove_file(&socket).expect("stale socket removed");
    let crashing = tokio::net::UnixListener::bind(&socket).expect("crashing handler");
    std::fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o666))
        .expect("mode");
    let crash = tokio::spawn(async move {
        use tokio::io::AsyncReadExt as _;
        let (mut stream, _) = crashing.accept().await.expect("connection from Caddy");
        let mut request = [0_u8; 1024];
        let _ = stream.read(&mut request).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let page = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    crash.await.expect("crashing handler");
    println!(
        "handler died during the hold: {} after {:?}",
        page.status, page.took
    );
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took >= Duration::from_secs(2), "{:?}", page.took);

    // 9. With the hold off, both files are exactly the render without it, and
    // nothing is held.
    let mut plain = edge_sync();
    assert_eq!(
        plain.sync_once().await.expect("plain routes"),
        SyncOutcome::Applied
    );
    let parsed = policy
        .parse(&serde_json::to_vec(&table).expect("json"))
        .expect("valid");
    let routes_file = std::fs::read_to_string(state.path().join("routes.caddy")).expect("routes");
    assert_eq!(routes_file, render(&parsed, None));
    assert!(!routes_file.contains("hold"), "{routes_file}");
    assert_eq!(
        std::fs::read_to_string(state.path().join("custom-domains.caddy")).expect("custom"),
        render_custom(parsed.custom_routes(), None)
    );
    let page = visit(&client, &base, Some(BLOG), Method::GET, true).await;
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took < NOT_HELD, "{:?}", page.took);
}

/// The address the crawler smoke test forges in `Sakala-Edge-Peer`, which
/// [`SmokeDns`] verifies as Googlebot.
const FORGED_PEER: &str = "66.249.66.1";
const FORGED_PEER_NAME: &str = "crawl-66-249-66-1.googlebot.com";
/// The name [`SmokeDns`] gives the real peer once it is told to.
const BING_NAME: &str = "msnbot-smoke.search.msn.com";
const GOOGLEBOT_UA: &str =
    "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
const BINGBOT_UA: &str = "Mozilla/5.0 (compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm)";
/// A sleeping project that never wakes, for the navigation that names a
/// crawler.
const THIRD: &str = "third.sakala.app";
const THIRD_PROJECT: &str = "0a6f7f3e-4f3b-4d0e-9b8e-1f1f1f1f1f1d";

/// DNS for the crawler smoke test: [`FORGED_PEER`] is Googlebot, and the
/// peer in `bing` is bingbot. Records every address it was asked about.
#[derive(Clone, Default)]
struct SmokeDns {
    asked: Arc<std::sync::Mutex<Vec<std::net::IpAddr>>>,
    bing: Arc<std::sync::Mutex<Option<std::net::IpAddr>>>,
}

impl sakala_edge::hold::crawler::Resolver for SmokeDns {
    async fn reverse(
        &self,
        address: std::net::IpAddr,
    ) -> Result<Vec<String>, sakala_edge::hold::crawler::LookupError> {
        self.asked.lock().expect("asked").push(address);
        Ok(
            if address == FORGED_PEER.parse::<std::net::IpAddr>().expect("ip") {
                vec![format!("{FORGED_PEER_NAME}.")]
            } else if Some(address) == *self.bing.lock().expect("bing") {
                vec![format!("{BING_NAME}.")]
            } else {
                Vec::new()
            },
        )
    }

    async fn forward(
        &self,
        name: &str,
        family: sakala_edge::hold::crawler::Family,
    ) -> Result<Vec<std::net::IpAddr>, sakala_edge::hold::crawler::LookupError> {
        let address = match name {
            FORGED_PEER_NAME => FORGED_PEER.parse().ok(),
            BING_NAME => *self.bing.lock().expect("bing"),
            _ => None,
        };
        Ok(address
            .filter(|address| sakala_edge::hold::crawler::Family::of(*address) == family)
            .into_iter()
            .collect())
    }
}

/// A plain `GET` with `user_agent` and the headers a client forges.
async fn crawl_visit(
    client: &reqwest::Client,
    url: &str,
    host: &str,
    user_agent: &str,
    forged: &[(&str, &str)],
) -> Visit {
    let started = Instant::now();
    let mut request = client
        .get(url)
        .header(HOST, host)
        .header(reqwest::header::USER_AGENT, user_agent);
    for (name, value) in forged {
        request = request.header(*name, *value);
    }
    let response = request.send().await.expect("request through Edge");
    let status = response.status();
    let marker = response
        .headers()
        .get(sakala_edge::hold::SLEEPING_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response.text().await.unwrap_or_default();
    Visit {
        status,
        marker,
        body,
        took: started.elapsed(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a Docker daemon and caddy:2.11.3-alpine"]
async fn real_caddy_holds_only_verified_crawlers_and_sets_the_peer_itself() {
    use sakala_agent_runtime::routing::{
        CaddyFileRouteManager, DockerExecCaddyReloader, RouteManager as _, RouteSpec,
        SleepingRoutePage, SleepingRouteSpec, wake_url,
    };
    use sakala_edge::hold::{
        CRAWLER_KIND, HOLD_KIND_HEADER, HoldIndex, HoldLimits, HoldRender, PEER_HEADER,
        WakeUrlTemplate,
        crawler::CrawlerVerifier,
        registry::{HttpBackend, Registry},
        server::HoldListener,
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    let mut containers = Docker::new();
    let app = containers.run(
        "crawl-app",
        &[
            CADDY_IMAGE,
            "caddy",
            "respond",
            "--listen",
            ":3000",
            "--body",
            APP_BODY,
        ],
    );
    let node_dir = tempfile::tempdir().expect("tempdir");
    let sites = node_dir.path().join("sites");
    std::fs::create_dir_all(&sites).expect("sites");
    write(&node_dir.path().join("Caddyfile"), NODE_CADDYFILE);
    let node = containers.run(
        "crawl-node",
        &[
            "-v",
            &format!(
                "{}:/etc/caddy/Caddyfile:ro",
                node_dir.path().join("Caddyfile").display()
            ),
            "-v",
            &format!("{}:/etc/caddy/sites:ro", sites.display()),
            CADDY_IMAGE,
        ],
    );
    let node_address = format!("{}:80", Docker::address(&node));
    let runner = Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT));
    let routes = Arc::new(CaddyFileRouteManager::new(
        sites.clone(),
        Arc::new(DockerExecCaddyReloader::new(runner.clone(), node.clone())),
    ));
    let started = Instant::now();
    while !docker(&["exec", &node, "caddy", "version"]).starts_with('v') {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "node Caddy never started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let deployment_id = Uuid::new_v4();
    let sleeping = |project: &str, domain: &str, label: &str| SleepingRouteSpec {
        project_id: project.parse().expect("uuid"),
        deployment_id,
        domain: domain.to_owned(),
        custom_domains: Vec::new(),
        search_hidden: None,
        page: SleepingRoutePage::Waking {
            wake_url: wake_url("https://api.staging.sakala.dev", label).expect("wake URL"),
        },
        console_url: None,
    };
    let blog_serving = RouteSpec {
        project_id: BLOG_PROJECT.parse().expect("uuid"),
        deployment_id,
        domain: BLOG.to_owned(),
        custom_domains: Vec::new(),
        search_hidden: None,
        upstreams: vec![app.clone()],
        port: 3000,
    };
    routes
        .activate_sleeping(&sleeping(BLOG_PROJECT, BLOG, "blog"), &NoopReporter)
        .await
        .expect("blog sleeps");
    routes
        .activate_sleeping(&sleeping(LATE_PROJECT, LATE, "late"), &NoopReporter)
        .await
        .expect("late sleeps");
    routes
        .activate_sleeping(&sleeping(THIRD_PROJECT, THIRD, "third"), &NoopReporter)
        .await
        .expect("third sleeps");

    let api = Arc::new(MockServer::start().await);
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(202))
        .mount(&api)
        .await;

    let etc = tempfile::tempdir().expect("tempdir");
    let state = tempfile::tempdir().expect("tempdir");
    let run = tempfile::tempdir().expect("tempdir");
    write(&etc.path().join("Caddyfile"), HOLD_CADDYFILE);
    write(&state.path().join("routes.caddy"), "");
    write(&state.path().join("custom-domains.caddy"), "");
    let edge = containers.run(
        "crawl-edge",
        &[
            "-p",
            "127.0.0.1::80",
            "-v",
            &format!("{}:/etc/caddy:ro", etc.path().display()),
            "-v",
            &format!("{}:/var/lib/sakala-edge:ro", state.path().display()),
            "-v",
            &format!("{}:{HOLD_SOCKET_DIR}", run.path().display()),
            CADDY_IMAGE,
        ],
    );
    let base = format!(
        "http://{}/robots.txt",
        docker(&["port", &edge, "80/tcp"])
            .lines()
            .next()
            .expect("published port")
    );
    let started = Instant::now();
    while !docker(&["exec", &edge, "caddy", "version"]).starts_with('v') {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Edge Caddy never started"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let table = json!({
        "generated_at": "2026-12-12T03:00:00Z",
        "revision": "crawl-smoke-1",
        "expected_minimum_routes": 3,
        "routes": [
            { "host": BLOG, "project_id": BLOG_PROJECT, "upstreams": [node_address] },
            { "host": LATE, "project_id": LATE_PROJECT, "upstreams": [node_address] },
            { "host": THIRD, "project_id": THIRD_PROJECT, "upstreams": [node_address] },
        ],
        "expected_minimum_custom_routes": 1,
        "custom_routes": [
            { "host": CUSTOM, "project_id": BLOG_PROJECT, "upstreams": [node_address] },
        ],
    });
    let routes_api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(ROUTES_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(&table))
        .mount(&routes_api)
        .await;
    let socket = run.path().join("hold.sock");
    let listener = HoldListener::bind(&socket).expect("hold socket");
    let (index, served) = tokio::sync::watch::channel(HoldIndex::default());
    let mut sync = EdgeSync::new(
        RouteSource::new(
            &Url::parse(&routes_api.uri()).expect("url"),
            SecretString::new("smoke"),
        )
        .expect("client"),
        RoutePolicy {
            domain_suffixes: ProjectDomainSuffixes::default(),
            upstreams: UpstreamAllowlist::default(),
            forbidden_zones: ForbiddenZones::default(),
        },
        CaddyControl::new(
            Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT)),
            format!("docker exec {edge} caddy validate --config /etc/caddy/Caddyfile --adapter caddyfile")
                .parse()
                .expect("command"),
            format!("docker exec {edge} caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile")
                .parse()
                .expect("command"),
        ),
        EdgeFiles::new(state.path().to_path_buf()),
        SyncTiming {
            poll_interval: Duration::from_secs(5),
            max_backoff: Duration::from_secs(60),
        },
    )
    .with_hold(
        HoldRender {
            socket: format!("{HOLD_SOCKET_DIR}/hold.sock").into(),
            timeout: HOLD_TIMEOUT,
            crawlers: true,
        },
        index,
    );
    let dns = SmokeDns::default();
    let shutdown = CancellationToken::new();
    let handler = tokio::spawn(
        listener.serve(
            Registry::new(
                HttpBackend::new(Some(
                    WakeUrlTemplate::parse(&format!(
                        "{}/api/v1/public/projects/{{label}}/wake",
                        api.uri()
                    ))
                    .expect("template"),
                ))
                .expect("client")
                .with_crawlers(CrawlerVerifier::new(dns.clone())),
                HoldLimits {
                    timeout: HOLD_TIMEOUT,
                    ..HoldLimits::default()
                },
                shutdown.clone(),
            ),
            served,
            shutdown.clone(),
        ),
    );
    assert_eq!(
        sync.sync_once()
            .await
            .expect("real Caddy accepts the crawler blocks of both files"),
        SyncOutcome::Applied
    );
    assert_eq!(sync.status().custom_routes_error, None);
    let generated = std::fs::read_to_string(state.path().join("routes.caddy")).expect("routes");
    println!("--- routes.caddy with crawlers\n{generated}");
    assert!(generated.contains("header_up Sakala-Edge-Peer {http.request.remote.host}"));

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let started = Instant::now();
    while crawl_visit(&client, &base, "unknown.sakala.app", "smoke", &[])
        .await
        .status
        != StatusCode::NOT_FOUND
    {
        assert!(
            started.elapsed() < READY_TIMEOUT,
            "Edge never served the routes"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // 1. A Googlebot User-Agent from a peer that is not Googlebot, with a
    // forged peer that is. Caddy overwrites the peer, so the handler checks
    // the real one, fails it, and the request gets the waking page at once
    // without a wake.
    let page = crawl_visit(
        &client,
        &base,
        BLOG,
        GOOGLEBOT_UA,
        &[(PEER_HEADER, FORGED_PEER), (HOLD_KIND_HEADER, CRAWLER_KIND)],
    )
    .await;
    println!(
        "unverified Googlebot: {} after {:?}",
        page.status, page.took
    );
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took < NOT_HELD, "held for {:?}", page.took);
    assert_eq!(wakes_of(&api, "blog").await, 0);
    let asked = dns.asked.lock().expect("asked").clone();
    println!("peers looked up: {asked:?}");
    assert_eq!(asked.len(), 1, "{asked:?}");
    let peer = asked[0];
    assert_ne!(
        peer,
        FORGED_PEER.parse::<std::net::IpAddr>().expect("ip"),
        "the forged peer reached the handler"
    );

    // 2. The same peer as bingbot, now verified: robots.txt is held, the
    // project woken, and the crawler gets the app.
    *dns.bing.lock().expect("bing") = Some(peer);
    let waker = wake_when_asked(api.clone(), routes.clone(), blog_serving, "blog", 0);
    let held = crawl_visit(
        &client,
        &base,
        BLOG,
        BINGBOT_UA,
        &[(PEER_HEADER, FORGED_PEER)],
    )
    .await;
    waker.await.expect("fake agent");
    println!("verified bingbot: {} after {:?}", held.status, held.took);
    assert!(held.is_app(), "{} {}", held.status, held.body);
    assert!(held.took >= NODE_START, "{:?}", held.took);
    assert_eq!(wakes_of(&api, "blog").await, 1);

    // 3. A verified crawler whose project does not come back in time gets
    // the 503 waking page, never a 200.
    let page = crawl_visit(&client, &base, LATE, BINGBOT_UA, &[]).await;
    println!(
        "verified bingbot, timed out: {} after {:?}",
        page.status, page.took
    );
    assert!(page.is_waking_page(), "{} {}", page.status, page.body);
    assert!(page.took >= HOLD_TIMEOUT, "{:?}", page.took);
    assert!(wakes_of(&api, "late").await >= 1);

    // 4. A browser navigation whose User-Agent names Googlebot and that
    // forges both headers takes the navigation block, which comes first and
    // overwrites the kind: it is held as a navigation, and no peer is looked
    // up. Had the forged kind reached the handler, the forged peer would
    // have been verified.
    let asked = dns.asked.lock().expect("asked").len();
    let started = Instant::now();
    let page = client
        .get(&base)
        .header(HOST, THIRD)
        .header(reqwest::header::USER_AGENT, GOOGLEBOT_UA)
        .header("Sec-Fetch-Mode", "navigate")
        .header(PEER_HEADER, FORGED_PEER)
        .header(HOLD_KIND_HEADER, CRAWLER_KIND)
        .send()
        .await
        .expect("request through Edge");
    let took = started.elapsed();
    println!(
        "navigation naming Googlebot: {} after {took:?}",
        page.status()
    );
    assert_eq!(page.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(took >= HOLD_TIMEOUT, "not held as a navigation: {took:?}");
    assert!(wakes_of(&api, "third").await >= 1);
    assert_eq!(
        dns.asked.lock().expect("asked").len(),
        asked,
        "a navigation was verified as a crawler"
    );

    shutdown.cancel();
    handler.await.expect("handler stopped");
}
