//! Proves static sites served without a container against a real Docker
//! daemon, real Railpack builds, and a real router: the same site deployed as
//! a container and then as files answers the same status, body, and template
//! headers for `/`, an `.html` path, a deep link, a missing page, `/.env`, and
//! `/health`, for Railpack's folder-of-files image and its single-page-app
//! image. Served as files, no container of the project runs, it refuses to
//! sleep, image GC keeps its live and previous images, moving back to a
//! container tags the files image as the previous one and removes its folder,
//! a repository with its own Caddyfile keeps its container, a site whose files
//! hold a symlink falls back after copying began and leaves no folder, and
//! stopping the project removes the route and the folder.
//!
//! Only the Git checkout is replaced: each repository is written into the
//! workspace. Opt-in, because it needs a daemon, `caddy:2.11.3-alpine` locally,
//! a Railpack sandbox image (`docker/railpack-sandbox`) pinned by ID, and a
//! BuildKit that can pull Railpack's images, Node, and Caddy:
//!
//! ```bash
//! SAKALA_RAILPACK_IMAGE=sha256:<sandbox image ID> BUILDX_BUILDER=<builder> \
//!     cargo test -p sakala-agent-runtime --test static_files_smoke_test \
//!     -- --ignored --nocapture --test-threads 1
//! ```
//!
//! `BUILDX_BUILDER` is optional, as in `railpack_labels_smoke_test`. Each
//! project gets a fresh UUID, so only what is named after it is removed, plus
//! the router and runtime network starting with `sakala-staticsm-`. Image GC
//! runs node-wide, as in `image_rollback_smoke_test`.

use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_core::ports::{
    DeployProjectRequest, RuntimeExecutionError, RuntimeExecutor, RuntimeReporter,
    WorkloadLifecycleRequest,
};
use sakala_agent_protocol::{
    DeployProjectPayload, DeploymentEvent, DeploymentLog, STATIC_FILES_SERVED_EVENT,
    STATIC_FILES_SKIPPED_EVENT, SleepingPage,
};
use sakala_agent_runtime::{
    CommandSpec, DockerRuntimeConfig, DockerRuntimeExecutor, ProcessOutput, ProcessOutputSink,
    ProcessRunner, RuntimeError, TokioProcessRunner,
    containers::{image_name, previous_image_reference, project_network_name},
    static_files::{
        BYTES_PER_MB, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_MB, ExtractLimits, PREFLIGHT_CHECK,
        StaticFilesConfig,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const ROUTER: &str = "sakala-staticsm-caddy";
const RUNTIME_NETWORK: &str = "sakala-staticsm-runtime";
const ROUTER_IMAGE: &str = "caddy:2.11.3-alpine";
const ROUTER_STATIC_DIR: &str = "/srv/sakala-static";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const REPOSITORY: &str = "https://github.com/gmedia/example-app.git";
const PORT: u16 = 3000;
const BUILD_STARTED_EVENT: &str = "deployment.build.started";
/// How long `fetch` keeps `nc`'s input open after the request.
const REQUEST_HOLD_SECONDS: &str = "1";

/// What the runtime Caddyfile of a node looks like.
const ROUTER_CADDYFILE: &str = "{
\tadmin localhost:2019
\tauto_https off
}

import /etc/caddy/sites/*.Caddyfile

:80 {
\trespond \"Not found\" 404
}
";

/// Paths every site answers for, in both modes.
const PATHS: [&str; 8] = [
    "/",
    "/index.html",
    "/about",
    "/assets/app.css",
    "/deep/link/page",
    "/missing.png",
    "/.env",
    "/health",
];
/// Response headers that must match between the modes, besides status and body.
const COMPARED_HEADERS: [&str; 5] = [
    "content-type",
    "x-content-type-options",
    "x-xss-protection",
    "referrer-policy",
    "content-security-policy",
];

/// Which repository `git init` writes.
#[derive(Clone, Copy, Debug)]
enum Site {
    /// `public/` with a 404 page: Railpack's folder-of-files image.
    Folder,
    /// A Node package whose build copies files into `dist`, served as a
    /// single-page app through `RAILPACK_SPA_OUTPUT_DIR`.
    SinglePageApp,
    /// The folder site with its own Caddyfile, which Railpack then uses.
    OwnCaddyfile,
    /// The folder site with a symlink among its files, which the copy
    /// refuses only once it reaches it.
    Symlink,
}

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    std::fs::write(&path, content).expect("file");
}

fn write_site(root: &Path, site: Site) {
    std::fs::create_dir_all(root).expect("source");
    let page = |title: &str| format!("<!doctype html><title>{title}</title><p>{title}</p>\n");
    match site {
        Site::Folder | Site::OwnCaddyfile | Site::Symlink => {
            write(root, "public/index.html", &page("folder home"));
            write(root, "public/about.html", &page("folder about"));
            write(root, "public/404.html", &page("folder not found"));
            write(root, "public/assets/app.css", "body { color: teal; }\n");
            write(root, "public/.env", "SECRET=folder\n");
            if matches!(site, Site::OwnCaddyfile) {
                write(
                    root,
                    "Caddyfile",
                    ":{$PORT:80} {\n\troot * public\n\tfile_server\n}\n",
                );
            }
            if matches!(site, Site::Symlink) {
                std::os::unix::fs::symlink("index.html", root.join("public/zz-home.html"))
                    .expect("symlink");
            }
        }
        Site::SinglePageApp => {
            write(root, "index.html", &page("spa home"));
            write(root, "about.html", &page("spa about"));
            write(root, "app.css", "body { color: navy; }\n");
            write(
                root,
                "package.json",
                r#"{"name":"spa-smoke","version":"1.0.0","private":true,"scripts":{"build":"mkdir -p dist/assets && cp index.html about.html dist/ && cp app.css dist/assets/ && echo SECRET=spa > dist/.env"}}"#,
            );
        }
    }
    // The sandbox reads the checkout as an unprivileged user.
    make_readable(root);
}

fn make_readable(path: &Path) {
    let mode = if path.is_dir() { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
    if path.is_dir() {
        for entry in std::fs::read_dir(path).expect("list") {
            make_readable(&entry.expect("entry").path());
        }
    }
}

/// Real processes, except Git: `git init` writes the current site, and the
/// other Git commands succeed without doing anything.
struct SmokeRunner {
    real: TokioProcessRunner,
    builder: Option<String>,
    site: Mutex<Site>,
}

#[async_trait]
impl ProcessRunner for SmokeRunner {
    async fn run(
        &self,
        spec: &CommandSpec,
        sink: &dyn ProcessOutputSink,
    ) -> Result<ProcessOutput, RuntimeError> {
        if spec.program == "git" {
            if spec.args.iter().any(|argument| argument == "init") {
                let source = Path::new(spec.args.last().expect("git init target"));
                write_site(source, *self.site.lock().expect("site lock"));
            }
            return Ok(ProcessOutput {
                success: true,
                code: Some(0),
                ..ProcessOutput::default()
            });
        }
        let mut spec = spec.clone();
        if let Some(builder) = &self.builder
            && spec.args.iter().any(|argument| argument == "buildx")
        {
            spec = spec.env("BUILDX_BUILDER", builder.clone());
        }
        self.real.run(&spec, sink).await
    }
}

#[derive(Default)]
struct RecordingReporter {
    events: Mutex<Vec<DeploymentEvent>>,
}

#[async_trait]
impl RuntimeReporter for RecordingReporter {
    async fn event(&self, event: DeploymentEvent) -> Result<(), RuntimeExecutionError> {
        self.events.lock().expect("event lock").push(event);
        Ok(())
    }

    async fn log(&self, log: DeploymentLog) -> Result<(), RuntimeExecutionError> {
        if log.message.to_lowercase().contains("error") {
            println!("log: {}", log.message);
        }
        Ok(())
    }
}

fn docker(args: &[&str]) -> (bool, String) {
    let output = Command::new("timeout")
        .arg("60")
        .arg("docker")
        .args(args)
        .output()
        .expect("docker should be installed");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text.trim().to_owned())
}

fn must(args: &[&str]) -> String {
    let (ok, text) = docker(args);
    assert!(ok, "docker {args:?} failed: {text}");
    text
}

fn image_id(reference: &str) -> String {
    must(&["image", "inspect", "--format", "{{.Id}}", reference])
}

fn image_exists(reference: &str) -> bool {
    docker(&["image", "inspect", "--format", "{{.Id}}", reference]).0
}

/// The running containers of a project, of any kind.
fn running_containers(project_id: Uuid) -> Vec<String> {
    must(&[
        "ps",
        "--quiet",
        "--filter",
        &format!("label=dev.sakala.project-id={project_id}"),
    ])
    .lines()
    .map(str::to_owned)
    .collect()
}

/// One response from the router, without compression.
#[derive(Debug, PartialEq, Eq)]
struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// The template headers of a response, by name, `None` when absent.
type ComparedHeaders<'a> = Vec<(&'a str, Option<&'a str>)>;

impl Response {
    fn compared(&self) -> (u16, ComparedHeaders<'_>, &[u8]) {
        (
            self.status,
            COMPARED_HEADERS
                .iter()
                .map(|name| (*name, self.headers.get(*name).map(String::as_str)))
                .collect(),
            &self.body,
        )
    }
}

/// A raw HTTP/1.0 request from inside the router to its own port, so the
/// body is never chunked and every status comes back. `nc`'s input stays open
/// for a moment after the request: BusyBox `nc` half-closes the connection at
/// the end of its input, and the router's reverse proxy takes that as the
/// client going away and answers an empty 200 instead of the app's reply.
fn fetch(domain: &str, path: &str) -> Response {
    let output = Command::new("timeout")
        .arg("30")
        .arg("docker")
        .args([
            "exec",
            ROUTER,
            "sh",
            "-c",
            "(printf 'GET %s HTTP/1.0\\r\\nHost: %s\\r\\n\\r\\n' \"$1\" \"$2\"; sleep \"$3\") | nc 127.0.0.1 80",
            "sh",
            path,
            domain,
            REQUEST_HOLD_SECONDS,
        ])
        .output()
        .expect("docker exec");
    let raw = output.stdout;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response for {path}: {raw:?}"));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse().ok())
        .expect("status line");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Response {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn responses(domain: &str) -> Vec<(&'static str, Response)> {
    PATHS
        .iter()
        .map(|path| (*path, fetch(domain, path)))
        .collect()
}

struct Deployed {
    id: Uuid,
    result: Value,
    events: Vec<DeploymentEvent>,
}

impl Deployed {
    fn types(&self) -> Vec<&str> {
        self.events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect()
    }

    fn metadata(&self, event_type: &str) -> Value {
        self.events
            .iter()
            .find(|event| event.event_type == event_type)
            .map(|event| event.metadata.clone())
            .unwrap_or_else(|| panic!("{event_type} missing from {:?}", self.types()))
    }
}

struct Harness {
    executor: DockerRuntimeExecutor,
    runner: Arc<SmokeRunner>,
    projects: Mutex<Vec<Uuid>>,
    static_dir: std::path::PathBuf,
    sites_dir: std::path::PathBuf,
    _temp: TempDir,
}

impl Harness {
    fn start(sandbox: String) -> Self {
        remove_router();
        let temp = TempDir::new().expect("temp directory");
        let sites = temp.path().join("sites");
        let static_dir = temp.path().join("static");
        std::fs::create_dir_all(&sites).expect("sites directory");
        std::fs::create_dir_all(&static_dir).expect("static directory");
        std::fs::create_dir_all(temp.path().join("builds")).expect("workspace");
        let caddyfile = temp.path().join("Caddyfile");
        std::fs::write(&caddyfile, ROUTER_CADDYFILE).expect("router Caddyfile");
        must(&["network", "create", RUNTIME_NETWORK]);
        must(&[
            "run",
            "-d",
            "--name",
            ROUTER,
            "--pull=never",
            "--network",
            RUNTIME_NETWORK,
            "-v",
            &format!("{}:/etc/caddy/Caddyfile:ro", caddyfile.display()),
            "-v",
            &format!("{}:/etc/caddy/sites:ro", sites.display()),
            "-v",
            &format!("{}:{ROUTER_STATIC_DIR}:ro", static_dir.display()),
            ROUTER_IMAGE,
        ]);
        let builder = std::env::var("BUILDX_BUILDER")
            .ok()
            .filter(|builder| !builder.is_empty());
        let runner = Arc::new(SmokeRunner {
            real: TokioProcessRunner::new(Duration::from_secs(900)),
            builder,
            site: Mutex::new(Site::Folder),
        });
        let executor = DockerRuntimeExecutor::with_runner(
            DockerRuntimeConfig {
                agent_id: "sakala-staticsm-agent".to_owned(),
                workspace_root: temp.path().join("builds"),
                caddy_container: ROUTER.to_owned(),
                caddy_sites_dir: sites.clone(),
                runtime_network: RUNTIME_NETWORK.to_owned(),
                railpack_image: sandbox,
                min_workspace_free_bytes: 0,
                static_files: Some(StaticFilesConfig {
                    host_dir: static_dir.clone(),
                    router_dir: ROUTER_STATIC_DIR.into(),
                    limits: ExtractLimits {
                        max_bytes: DEFAULT_MAX_MB * BYTES_PER_MB,
                        max_entries: DEFAULT_MAX_ENTRIES,
                    },
                }),
                ..DockerRuntimeConfig::default()
            },
            runner.clone(),
        );
        Self {
            executor,
            runner,
            projects: Mutex::new(Vec::new()),
            static_dir,
            sites_dir: sites,
            _temp: temp,
        }
    }

    fn project(&self) -> Uuid {
        let project = Uuid::new_v4();
        self.projects.lock().expect("projects").push(project);
        project
    }

    async fn deploy(
        &self,
        project: Uuid,
        site: Site,
        static_files: bool,
        reuse: Option<Uuid>,
    ) -> Deployed {
        *self.runner.site.lock().expect("site lock") = site;
        let deployment_id = Uuid::new_v4();
        let mut payload = json!({
            "repository_url": REPOSITORY,
            "commit_sha": COMMIT,
            "builder": "railpack",
            "domain": domain(project),
            "container_port": PORT,
            "static_files": static_files,
            "timeouts": {
                "build_timeout_seconds": 600,
                "start_timeout_seconds": 60,
                "command_timeout_seconds": 900
            }
        });
        if matches!(site, Site::SinglePageApp) {
            payload["environment"] = json!({ "RAILPACK_SPA_OUTPUT_DIR": "dist" });
        }
        if let Some(source) = reuse {
            payload["reuse_image_from_deployment_id"] = json!(source);
        }
        let payload: DeployProjectPayload = serde_json::from_value(payload).expect("payload");
        let reporter = Arc::new(RecordingReporter::default());
        let result = self
            .executor
            .deploy_project(
                DeployProjectRequest {
                    command_id: Uuid::new_v4(),
                    project_id: project,
                    deployment_id,
                    payload,
                    repository_credential: None,
                    cancellation: CancellationToken::new(),
                },
                Arc::clone(&reporter) as Arc<dyn RuntimeReporter>,
            )
            .await;
        let events = reporter.events.lock().expect("event lock").clone();
        let output = result.unwrap_or_else(|error| {
            panic!(
                "deployment failed: {error}; events {:?}",
                events
                    .iter()
                    .map(|event| event.event_type.as_str())
                    .collect::<Vec<_>>()
            )
        });
        Deployed {
            id: deployment_id,
            result: output.result,
            events,
        }
    }

    fn request(project: Uuid, deployment: Uuid) -> WorkloadLifecycleRequest {
        WorkloadLifecycleRequest {
            custom_domains: Default::default(),
            search_hidden: None,
            command_id: Uuid::new_v4(),
            project_id: project,
            deployment_id: deployment,
            remove_images: false,
            sleeping_page: SleepingPage::Waking,
            cancellation: CancellationToken::new(),
        }
    }

    fn route(&self, project: Uuid) -> String {
        std::fs::read_to_string(self.sites_dir.join(format!("{project}.Caddyfile")))
            .unwrap_or_default()
    }

    fn site_folders(&self, project: Uuid) -> Vec<String> {
        let mut folders = std::fs::read_dir(self.static_dir.join(project.to_string()))
            .map(|entries| {
                entries
                    .map(|entry| {
                        entry
                            .expect("entry")
                            .file_name()
                            .into_string()
                            .expect("UTF-8")
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        folders.sort();
        folders
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // First, because Docker keeps a network the router is still connected to.
        docker(&["rm", "-f", "-v", ROUTER]);
        for project in self.projects.lock().expect("projects").iter() {
            remove_project(*project);
        }
        remove_router();
    }
}

fn domain(project_id: Uuid) -> String {
    format!(
        "p{}.run.sakala.localhost",
        &project_id.simple().to_string()[..12]
    )
}

fn remove_router() {
    docker(&["rm", "-f", "-v", ROUTER]);
    docker(&["network", "rm", RUNTIME_NETWORK]);
}

/// Every container, network, and image named after `project_id`.
fn remove_project(project_id: Uuid) {
    let (_, containers) = docker(&[
        "ps",
        "-aq",
        "--filter",
        &format!("label=dev.sakala.project-id={project_id}"),
    ]);
    for id in containers.lines().filter(|id| !id.is_empty()) {
        docker(&["rm", "-f", "-v", id]);
    }
    docker(&["network", "rm", &project_network_name(project_id)]);
    let repository = format!("sakala/project-{project_id}");
    let (_, images) = docker(&[
        "image",
        "ls",
        "--format",
        "{{.Repository}}:{{.Tag}}",
        &repository,
    ]);
    for reference in images.lines().filter(|line| line.starts_with(&repository)) {
        docker(&["image", "rm", "-f", reference]);
    }
}

/// Every path answers the same status, body, and template headers in both
/// modes. Headers outside the template are printed, not compared.
fn assert_same_site(container: &[(&str, Response)], files: &[(&str, Response)]) {
    for ((path, container), (_, files)) in container.iter().zip(files) {
        println!(
            "{path}: container {} {:?} | files {} {:?}",
            container.status, container.headers, files.status, files.headers
        );
        assert_eq!(container.compared(), files.compared(), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a local Docker daemon, caddy:2.11.3-alpine, SAKALA_RAILPACK_IMAGE, and a BuildKit that can pull Railpack's images"]
async fn static_sites_served_as_files_answer_like_their_containers() {
    let sandbox = std::env::var("SAKALA_RAILPACK_IMAGE")
        .expect("SAKALA_RAILPACK_IMAGE names the sandbox image by ID or digest");
    let harness = Harness::start(sandbox);
    let preflight = harness.executor.preflight().await.expect("preflight");
    let check = preflight
        .checks
        .iter()
        .find(|check| check.name == PREFLIGHT_CHECK)
        .expect("static files check");
    assert!(check.ready, "{}", check.detail);

    // A folder of files: first as a container, then as files from that image.
    let project = harness.project();
    let container = harness.deploy(project, Site::Folder, false, None).await;
    assert!(container.result.get("serving").is_none());
    assert!(!running_containers(project).is_empty());
    let as_container = responses(&domain(project));
    assert_eq!(as_container[0].1.status, 200);

    let files = harness
        .deploy(project, Site::Folder, true, Some(container.id))
        .await;
    println!("events of the move to files: {:?}", files.types());
    assert_eq!(files.result["serving"], json!("files"));
    assert!(!files.types().contains(&BUILD_STARTED_EVENT));
    let served = files.metadata(STATIC_FILES_SERVED_EVENT);
    assert!(served["files"].as_u64().is_some_and(|count| count >= 4));
    assert!(running_containers(project).is_empty(), "no container runs");
    let route = harness.route(project);
    assert!(
        route.starts_with(&format!(
            "# Managed by sakala-agent for project {project} deployment {} (files).\n",
            files.id
        )),
        "{route}"
    );
    assert_eq!(harness.site_folders(project), [files.id.to_string()]);
    let folder = harness
        .static_dir
        .join(project.to_string())
        .join(files.id.to_string());
    assert_eq!(
        std::fs::metadata(folder.join(".env"))
            .expect("`.env`")
            .len(),
        0,
        "`.env` keeps its name, never its content"
    );
    let as_files = responses(&domain(project));
    assert_same_site(&as_container, &as_files);

    // A fresh build served as files makes the image it replaces the previous one.
    let rebuilt = harness.deploy(project, Site::Folder, true, None).await;
    assert_eq!(rebuilt.result["serving"], json!("files"));
    assert_eq!(harness.site_folders(project), [rebuilt.id.to_string()]);
    let first_image = image_name(project, container.id, COMMIT);
    let rebuilt_image = image_name(project, rebuilt.id, COMMIT);
    assert_eq!(
        image_id(&previous_image_reference(project)),
        image_id(&first_image)
    );

    // Nothing runs, so it never sleeps.
    let error = harness
        .executor
        .sleep_project(
            Harness::request(project, rebuilt.id),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect_err("a site served as files never sleeps");
    assert_eq!(error.code(), "static_files_never_sleep");
    assert!(harness.route(project).contains(" (files).\n"));

    // Image GC keeps the live image and the previous one of a project with
    // no container at all.
    harness
        .executor
        .collect_stale_images()
        .await
        .expect("image GC");
    assert!(image_exists(&rebuilt_image), "the live image stays");
    assert!(image_exists(&first_image), "the previous image stays");

    // Back to a container, from the first image: the files image becomes the
    // previous one, and the folder goes.
    let back = harness
        .deploy(project, Site::Folder, false, Some(container.id))
        .await;
    assert!(back.result.get("serving").is_none());
    assert!(!running_containers(project).is_empty());
    assert!(harness.site_folders(project).is_empty());
    assert_eq!(
        image_id(&previous_image_reference(project)),
        image_id(&rebuilt_image)
    );
    assert!(!harness.route(project).contains(" (files).\n"));

    // A single-page app, the same way.
    let spa = harness.project();
    let spa_container = harness.deploy(spa, Site::SinglePageApp, false, None).await;
    let spa_as_container = responses(&domain(spa));
    assert_eq!(spa_as_container[4].1.status, 200, "deep links fall back");
    let spa_files = harness
        .deploy(spa, Site::SinglePageApp, true, Some(spa_container.id))
        .await;
    assert_eq!(spa_files.result["serving"], json!("files"));
    assert!(running_containers(spa).is_empty());
    assert_same_site(&spa_as_container, &responses(&domain(spa)));

    // A repository with its own Caddyfile keeps its container.
    let own = harness.project();
    let kept = harness.deploy(own, Site::OwnCaddyfile, true, None).await;
    assert_eq!(kept.result["serving"], json!("container"));
    assert_eq!(
        kept.metadata(STATIC_FILES_SKIPPED_EVENT),
        json!({ "reason": "caddyfile_changed" })
    );
    assert!(!running_containers(own).is_empty());
    assert!(!harness.static_dir.join(own.to_string()).exists());
    assert_eq!(fetch(&domain(own), "/").status, 200);

    // A symlink is refused only once the copy reaches it: the project's
    // folder goes with the partial one, as if it fell back before copying.
    let linked = harness.project();
    let fell_back = harness.deploy(linked, Site::Symlink, true, None).await;
    assert_eq!(fell_back.result["serving"], json!("container"));
    assert_eq!(
        fell_back.metadata(STATIC_FILES_SKIPPED_EVENT),
        json!({ "reason": "unsupported_entry" })
    );
    assert!(!running_containers(linked).is_empty());
    assert!(
        !harness.static_dir.join(linked.to_string()).exists(),
        "{:?}",
        harness.site_folders(linked)
    );
    assert_eq!(fetch(&domain(linked), "/").status, 200);

    // Stopping a project served as files removes its route and its folder.
    let stopped = harness
        .executor
        .stop_project(
            Harness::request(spa, spa_files.id),
            Arc::new(RecordingReporter::default()),
        )
        .await
        .expect("stop");
    assert_eq!(stopped.result["status"], json!("already_stopped"));
    assert!(harness.route(spa).is_empty());
    assert!(!harness.static_dir.join(spa.to_string()).exists());
    assert_eq!(fetch(&domain(spa), "/").status, 404);
}
