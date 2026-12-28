//! Proves against a real Caddy what search engines are told: a hidden
//! project's route adds `X-Robots-Tag: noindex` to every response, whether an
//! app, a folder of files, or the sleeping page answers, on the project's
//! domain and its custom domain, and next to a value the app sends itself;
//! a project that is not hidden adds nothing; and the router's own errors
//! carry it for every project.
//!
//! Opt-in, because it needs a daemon and `caddy:2.11.3-alpine` locally:
//!
//! ```bash
//! cargo test -p sakala-agent-runtime --test search_hidden_smoke_test -- --ignored --nocapture
//! ```
//!
//! It creates and removes one container, `sakala-smhidden-caddy`. The app is a
//! second site of that same Caddy.

use std::{process::Command, sync::Arc, time::Duration};

use async_trait::async_trait;
use sakala_agent_core::ports::{RuntimeExecutionError, RuntimeReporter};
use sakala_agent_protocol::{DeploymentEvent, DeploymentLog, ProjectRouteUpdate};
use sakala_agent_runtime::{
    TokioProcessRunner,
    routing::{
        CaddyFileRouteManager, DockerExecCaddyReloader, FilesRouteSpec, RouteManager, RouteSpec,
        SleepingRoutePage, SleepingRouteSpec, wake_url,
    },
    static_files::SiteKind,
};
use tempfile::TempDir;
use uuid::Uuid;

const ROUTER: &str = "sakala-smhidden-caddy";
const ROUTER_IMAGE: &str = "caddy:2.11.3-alpine";
const DOMAIN: &str = "portfolio.sakala.app";
const CUSTOM: &str = "www.contoh.com";
const APP_PORT: u16 = 9001;
/// Nothing listens here, so the router answers 502 itself.
const DEAD_PORT: u16 = 9002;
const STATIC_DIR: &str = "/srv/sakala-static";
const IMAGE_ID: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const ROUTER_CADDYFILE: &str = "{
\tadmin localhost:2019
\tauto_https off
}

import /etc/caddy/sites/*.Caddyfile

:80 {
\trespond \"Not found\" 404
}

:9001 {
\theader /own X-Robots-Tag nofollow
\trespond /error \"app error\" 500
\trespond \"app\" 200
}
";

fn docker(args: &[&str]) -> (bool, String) {
    let output = Command::new("timeout")
        .arg("30")
        .arg("docker")
        .args(args)
        .output()
        .expect("docker should be installed");
    (
        output.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

struct Cleanup;

impl Drop for Cleanup {
    fn drop(&mut self) {
        docker(&["rm", "-f", "-v", ROUTER]);
    }
}

struct NoopReporter;

#[async_trait]
impl RuntimeReporter for NoopReporter {
    async fn event(&self, _event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }

    async fn log(&self, _log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        Ok(())
    }
}

/// Status and `X-Robots-Tag` values of one request, sent with `nc` because
/// BusyBox `wget` prints no headers for an error. Its input stays open for a
/// second: Caddy reads an early end as a visitor who left.
fn robots(host: &str, path: &str) -> (u16, Vec<String>) {
    let (_, answer) = docker(&[
        "exec",
        ROUTER,
        "sh",
        "-c",
        &format!(
            "(printf 'GET {path} HTTP/1.1\\r\\nHost: {host}\\r\\nConnection: close\\r\\n\\r\\n'; sleep 1) | nc 127.0.0.1 80"
        ),
    ]);
    let head = answer.split("\r\n\r\n").next().unwrap_or_default();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("no status for {host}{path}: {answer}"));
    let values = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-robots-tag"))
        .map(|(_, value)| value.trim().to_owned())
        .collect();
    println!("{host}{path}: {status} {values:?}");
    (status, values)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a local Docker daemon and caddy:2.11.3-alpine"]
async fn real_caddy_hides_only_hidden_projects_and_its_own_errors() {
    docker(&["rm", "-f", "-v", ROUTER]);
    let _cleanup = Cleanup;
    let temp = TempDir::new().expect("temp directory");
    let sites = temp.path().join("sites");
    std::fs::create_dir_all(&sites).expect("sites directory");
    let caddyfile = temp.path().join("Caddyfile");
    std::fs::write(&caddyfile, ROUTER_CADDYFILE).expect("router Caddyfile");
    let project_id = Uuid::new_v4();
    let deployment_id = Uuid::new_v4();
    let static_dir = temp.path().join("static");
    let site = static_dir.join(format!("{project_id}/{deployment_id}"));
    std::fs::create_dir_all(&site).expect("site directory");
    std::fs::write(site.join("index.html"), "files").expect("index");
    let (started, output) = docker(&[
        "run",
        "-d",
        "--name",
        ROUTER,
        "--pull=never",
        "-v",
        &format!("{}:/etc/caddy/Caddyfile:ro", caddyfile.display()),
        "-v",
        &format!("{}:/etc/caddy/sites:ro", sites.display()),
        "-v",
        &format!("{}:{STATIC_DIR}:ro", static_dir.display()),
        ROUTER_IMAGE,
    ]);
    assert!(started, "{output}");

    let runner = Arc::new(TokioProcessRunner::new(Duration::from_secs(30)));
    let routes = CaddyFileRouteManager::new(
        sites,
        Arc::new(DockerExecCaddyReloader::new(runner, ROUTER.to_owned())),
    );
    let serving = |port, search_hidden| RouteSpec {
        project_id,
        deployment_id,
        domain: DOMAIN.to_owned(),
        custom_domains: vec![CUSTOM.to_owned()],
        search_hidden,
        upstreams: vec!["127.0.0.1".to_owned()],
        port,
    };
    let noindex = || vec!["noindex".to_owned()];

    // Not hidden: the app's answers pass as they are, its own errors too.
    routes
        .activate(&serving(APP_PORT, Some(false)), &NoopReporter)
        .await
        .expect("route");
    assert_eq!(robots(DOMAIN, "/"), (200, vec![]));
    assert_eq!(robots(DOMAIN, "/own"), (200, vec!["nofollow".to_owned()]));
    assert_eq!(robots(DOMAIN, "/error"), (500, vec![]));

    // Hidden without a deployment, on both domains, added to the app's value.
    assert_eq!(
        routes
            .update_search_hidden(project_id, true, &NoopReporter)
            .await
            .expect("hide"),
        ProjectRouteUpdate::Updated
    );
    for host in [DOMAIN, CUSTOM] {
        assert_eq!(robots(host, "/"), (200, noindex()));
        assert_eq!(
            robots(host, "/own"),
            (200, vec!["noindex".to_owned(), "nofollow".to_owned()])
        );
        assert_eq!(robots(host, "/error"), (500, noindex()));
    }

    // The router's own error, for a project that is not hidden.
    routes
        .activate(&serving(DEAD_PORT, Some(false)), &NoopReporter)
        .await
        .expect("route");
    assert_eq!(robots(DOMAIN, "/"), (502, noindex()));

    // A site served as files, in both of Railpack's kinds.
    for (kind, missing) in [
        (SiteKind::SinglePageApp, 200),
        (
            SiteKind::StaticFiles {
                index_fallback: false,
            },
            404,
        ),
    ] {
        for hidden in [false, true] {
            routes
                .activate_files(
                    &FilesRouteSpec {
                        project_id,
                        deployment_id,
                        domain: DOMAIN.to_owned(),
                        custom_domains: vec![CUSTOM.to_owned()],
                        search_hidden: Some(hidden),
                        root: format!("{STATIC_DIR}/{project_id}/{deployment_id}"),
                        image_id: IMAGE_ID.to_owned(),
                        site: kind,
                    },
                    &NoopReporter,
                )
                .await
                .expect("files route");
            let expected = if hidden { noindex() } else { vec![] };
            assert_eq!(robots(DOMAIN, "/"), (200, expected.clone()));
            assert_eq!(robots(CUSTOM, "/"), (200, expected.clone()));
            let (status, values) = robots(DOMAIN, "/tidak-ada");
            assert_eq!(status, missing);
            assert_eq!(values, if status == 404 { noindex() } else { expected });
        }
    }

    // The sleeping page always says noindex, once, and the wake that says
    // nothing about it gets the setting back.
    routes
        .activate_sleeping(
            &SleepingRouteSpec {
                project_id,
                deployment_id,
                domain: DOMAIN.to_owned(),
                custom_domains: Vec::new(),
                search_hidden: None,
                page: SleepingRoutePage::Waking {
                    wake_url: wake_url("https://api.sakala.dev", "portfolio").expect("wake URL"),
                },
                console_url: None,
            },
            &NoopReporter,
        )
        .await
        .expect("sleeping route");
    assert_eq!(robots(DOMAIN, "/"), (503, noindex()));
    routes
        .activate_after_wake(&serving(APP_PORT, None), &NoopReporter)
        .await
        .expect("wake");
    assert_eq!(robots(DOMAIN, "/"), (200, noindex()));
    routes
        .update_search_hidden(project_id, false, &NoopReporter)
        .await
        .expect("show");
    assert_eq!(robots(DOMAIN, "/"), (200, vec![]));
}
