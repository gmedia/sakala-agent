//! Static sites served by the node's router instead of a container.
//!
//! When the operator sets `SAKALA_STATIC_FILES_DIR` and the control plane asks
//! for it, a deployment whose image is one of Railpack's static-file images
//! ([`classify`]) gets its files copied out of that image into
//! `<dir>/<project>/<deployment>`, and the router serves them from the same
//! folder, mounted read-only at `SAKALA_STATIC_FILES_ROUTER_DIR`. No container
//! of the deployment ever runs: the image is read through a container that is
//! created with `--network none`, never started, and removed right after.
//!
//! Every step that finds something it does not expect falls back to the usual
//! container, with one [`StaticFilesFallbackReason`]: falling back is always
//! correct, only heavier.

use std::{
    io::Read,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use sakala_agent_core::ports::RuntimePreflightCheck;
use sakala_agent_protocol::{DeploymentBuilder, StaticFilesFallbackReason};
use serde::Deserialize;
use tokio::{fs, io::AsyncReadExt};
use tokio_util::io::SyncIoBridge;
use tracing::warn;
use uuid::Uuid;

use crate::{
    CommandSpec, NullOutputSink, ProcessRunner,
    containers::{AGENT_ID_LABEL, ROLE_LABEL_KEY},
    process::inherited_by_children,
};

mod classify;
mod extract;

pub use classify::{RAILPACK_TEMPLATES_VERSION, SiteKind, TemplateHeader};
pub use extract::ExtractLimits;

use classify::{ImageConfig, StaticSite, classify_caddyfile};
use extract::{DIRECTORY_MODE, ExtractError, Extracted, FILE_MODE, extract};

/// Where the router sees the folder unless `SAKALA_STATIC_FILES_ROUTER_DIR`
/// says otherwise.
pub const DEFAULT_ROUTER_DIR: &str = "/srv/sakala-static";
/// The most one site may hold, in MB, unless `SAKALA_STATIC_FILES_MAX_MB`
/// says otherwise.
pub const DEFAULT_MAX_MB: u64 = 200;
/// The most files and directories one site may hold, unless
/// `SAKALA_STATIC_FILES_MAX_ENTRIES` says otherwise.
pub const DEFAULT_MAX_ENTRIES: u64 = 20_000;
pub const BYTES_PER_MB: u64 = 1_024 * 1_024;

/// The name of the preflight check, and of the capability it gates.
pub const PREFLIGHT_CHECK: &str = "static-files";

/// The `dev.sakala.role` of the container an image is read through. Any role
/// keeps it out of every workload listing; this one is never a release or a
/// job, so their sweep leaves it to the command that created it.
const COPY_ROLE: &str = "static-files-copy";
/// Names that container, so an operator can tell what one left behind is.
const COPY_CONTAINER_PREFIX: &str = "sakala-static-copy-";
/// Where a site is written before it gets its deployment's name.
const PARTIAL_PREFIX: &str = ".partial-";
/// Where the folder of a deployment that is written again goes while the new
/// one takes its name.
const REPLACED_PREFIX: &str = ".replaced-";
/// The file the preflight writes and the router must read back.
const PREFLIGHT_PROBE_PREFIX: &str = ".sakala-preflight-";
/// The most a Caddyfile of Railpack's template can plausibly be.
const MAX_CADDYFILE_BYTES: u64 = 64 * 1_024;
/// `docker image inspect`, `docker container create`, and `docker rm`.
const DOCKER_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Reading the Caddyfile out of the image.
const CADDYFILE_COPY_TIMEOUT: Duration = Duration::from_secs(30);
/// Copying a whole site out of the image, at most the size limit.
const SITE_COPY_TIMEOUT: Duration = Duration::from_secs(180);
/// How long `docker cp` gets to exit once its output was read or dropped.
const COPY_EXIT_WAIT: Duration = Duration::from_secs(5);
/// Of `docker cp`'s stderr, what the operator log keeps.
const MAX_STDERR_BYTES: u64 = 4_096;
const DOCKER: &str = "docker";
/// What `docker image inspect` prints for the copy: the ID and the config.
const IMAGE_INSPECT_FORMAT: &str = r#"{"id":{{json .Id}},"config":{{json .Config}}}"#;
/// The digest algorithm of image IDs, and the length of its hex.
const IMAGE_ID_PREFIX: &str = "sha256:";
const IMAGE_ID_HEX_LENGTH: usize = 64;

/// What the operator configured.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticFilesConfig {
    /// `SAKALA_STATIC_FILES_DIR`: where the Agent writes, on the node.
    pub host_dir: PathBuf,
    /// `SAKALA_STATIC_FILES_ROUTER_DIR`: the same folder inside the router.
    pub router_dir: PathBuf,
    pub limits: ExtractLimits,
}

/// `SAKALA_STATIC_FILES_DIR` must be an absolute path.
pub fn check_host_dir(path: &Path) -> Result<(), &'static str> {
    if path.is_absolute() {
        Ok(())
    } else {
        Err("must be an absolute path")
    }
}

/// `SAKALA_STATIC_FILES_ROUTER_DIR` is written into route files, so it may
/// only hold plain path characters.
pub fn check_router_dir(path: &Path) -> Result<(), &'static str> {
    let Some(text) = path.to_str() else {
        return Err("must be UTF-8");
    };
    let plain = text.starts_with('/')
        && text.len() > 1
        && text
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "/._-".contains(character))
        && text
            .split('/')
            .skip(1)
            .all(|component| !component.is_empty() && component != "." && component != "..");
    if plain {
        Ok(())
    } else {
        Err(
            "must be an absolute path of letters, digits, '.', '_', '-', and '/' without '.' or '..' components",
        )
    }
}

/// Whether `id` is an image ID as Docker prints it, which is all a route file
/// may record.
#[must_use]
pub fn is_image_id(id: &str) -> bool {
    id.strip_prefix(IMAGE_ID_PREFIX).is_some_and(|hex| {
        hex.len() == IMAGE_ID_HEX_LENGTH
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// What a deployment asks of its image besides serving files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SiteRequest {
    pub builder: DeploymentBuilder,
    /// A start command, a release command, or a worker process is set.
    pub has_commands: bool,
}

/// A site written to its deployment's folder, ready for its route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedSite {
    pub kind: SiteKind,
    /// The image ID, which the route records for image GC.
    pub image_id: String,
    /// The folder as the router sees it.
    pub router_root: String,
    pub files: u64,
    pub bytes: u64,
}

/// Why a deployment runs as a container after all, with what the operator
/// log keeps about it.
#[derive(Debug)]
pub struct Fallback {
    pub reason: StaticFilesFallbackReason,
    /// Node details, such as a path or Docker's message. Never sent to the
    /// control plane.
    pub detail: Option<String>,
}

impl From<StaticFilesFallbackReason> for Fallback {
    fn from(reason: StaticFilesFallbackReason) -> Self {
        Self {
            reason,
            detail: None,
        }
    }
}

impl Fallback {
    fn copy_failed(detail: impl Into<String>) -> Self {
        Self {
            reason: StaticFilesFallbackReason::CopyFailed,
            detail: Some(detail.into()),
        }
    }
}

pub struct StaticFiles {
    config: StaticFilesConfig,
    runner: Arc<dyn ProcessRunner>,
    router_container: String,
    agent_id: String,
    /// Set by the last preflight: the router reads what the Agent writes.
    ready: AtomicBool,
}

impl StaticFiles {
    #[must_use]
    pub fn new(
        config: StaticFilesConfig,
        runner: Arc<dyn ProcessRunner>,
        router_container: String,
        agent_id: String,
    ) -> Self {
        Self {
            config,
            runner,
            router_container,
            agent_id,
            ready: AtomicBool::new(false),
        }
    }

    /// Whether the last preflight passed. Until it does, every deployment
    /// runs as a container.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Not fatal: a node whose router cannot read the folder still runs every
    /// site as a container, and does not advertise the capability.
    pub async fn preflight(&self) -> RuntimePreflightCheck {
        let checked = self.router_reads_folder().await;
        self.ready.store(checked.is_ok(), Ordering::Release);
        RuntimePreflightCheck {
            name: PREFLIGHT_CHECK.to_owned(),
            fatal: false,
            ready: checked.is_ok(),
            detail: checked.unwrap_or_else(|reason| reason),
        }
    }

    /// Writes a file with a random value into the folder and reads it back
    /// through the router, which proves the mount is the same folder.
    async fn router_reads_folder(&self) -> Result<String, String> {
        let host_dir = &self.config.host_dir;
        let router_dir = &self.config.router_dir;
        let describe = |error: std::io::Error| format!("{}: {error}", host_dir.display());
        fs::create_dir_all(host_dir).await.map_err(describe)?;
        fs::set_permissions(host_dir, std::fs::Permissions::from_mode(DIRECTORY_MODE))
            .await
            .map_err(describe)?;
        let probe = format!("{PREFLIGHT_PROBE_PREFIX}{}", Uuid::new_v4());
        let token = Uuid::new_v4().to_string();
        let host_probe = host_dir.join(&probe);
        fs::write(&host_probe, &token).await.map_err(describe)?;
        fs::set_permissions(&host_probe, std::fs::Permissions::from_mode(FILE_MODE))
            .await
            .map_err(describe)?;
        let read = CommandSpec::new(DOCKER)
            .arg("exec")
            .arg(&self.router_container)
            .arg("cat")
            .arg(router_dir.join(&probe))
            .timeout(DOCKER_COMMAND_TIMEOUT);
        let output = self.runner.run(&read, &NullOutputSink).await;
        let _ = fs::remove_file(&host_probe).await;
        let mismatch = || {
            format!(
                "the router container {} does not see {} at {} (SAKALA_STATIC_FILES_DIR, SAKALA_STATIC_FILES_ROUTER_DIR); every site runs as a container",
                self.router_container,
                host_dir.display(),
                router_dir.display()
            )
        };
        match output {
            Ok(output) if output.success && output.stdout.trim() == token => Ok(format!(
                "{} is served by {} at {}",
                host_dir.display(),
                self.router_container,
                router_dir.display()
            )),
            Ok(_) | Err(_) => Err(mismatch()),
        }
    }

    /// The folder of a deployment on the node.
    fn site_dir(&self, project_id: Uuid, deployment_id: Uuid) -> PathBuf {
        self.project_dir(project_id).join(deployment_id.to_string())
    }

    fn project_dir(&self, project_id: Uuid) -> PathBuf {
        self.config.host_dir.join(project_id.to_string())
    }

    /// The folder of a deployment as the router sees it.
    #[must_use]
    pub fn router_root(&self, project_id: Uuid, deployment_id: Uuid) -> String {
        format!(
            "{}/{project_id}/{deployment_id}",
            self.config.router_dir.display()
        )
    }

    /// Classifies `image` and, when it is a static site, writes its files to
    /// the deployment's folder. Anything else is a [`Fallback`]. Dropping the
    /// future removes what it created so far.
    pub async fn prepare(
        &self,
        project_id: Uuid,
        deployment_id: Uuid,
        image: &str,
        request: SiteRequest,
    ) -> Result<PreparedSite, Fallback> {
        if request.builder != DeploymentBuilder::Railpack {
            return Err(StaticFilesFallbackReason::BuilderNotRailpack.into());
        }
        if request.has_commands {
            return Err(StaticFilesFallbackReason::CustomCommands.into());
        }
        let (image_id, config) = self.inspect(image).await?;
        let caddy_image = config
            .railpack_caddy_image()
            .ok_or(StaticFilesFallbackReason::ImageCommand)?;
        let container = CopyContainer::create(self, &image_id).await?;
        let caddyfile = self
            .copy_out(
                &container.name,
                caddy_image.caddyfile_path(),
                CADDYFILE_COPY_TIMEOUT,
                read_single_file,
            )
            .await?;
        let site = classify_caddyfile(caddy_image, &caddyfile?)?;
        let written = self
            .write_site(&container.name, &site, project_id, deployment_id)
            .await;
        container.remove().await;
        let extracted = written?;
        Ok(PreparedSite {
            kind: site.kind,
            image_id,
            router_root: self.router_root(project_id, deployment_id),
            files: extracted.files,
            bytes: extracted.bytes,
        })
    }

    async fn inspect(&self, image: &str) -> Result<(String, ImageConfig), Fallback> {
        #[derive(Deserialize)]
        struct Inspected {
            id: String,
            config: serde_json::Value,
        }
        let command = CommandSpec::new(DOCKER)
            .arg("image")
            .arg("inspect")
            .arg("--format")
            .arg(IMAGE_INSPECT_FORMAT)
            .arg(image)
            .timeout(DOCKER_COMMAND_TIMEOUT);
        let output = self
            .runner
            .run(&command, &NullOutputSink)
            .await
            .map_err(|error| Fallback::copy_failed(format!("image inspection: {error}")))?;
        if !output.success {
            return Err(Fallback::copy_failed(format!(
                "image inspection failed with {}",
                crate::error::describe_exit(output.code)
            )));
        }
        let inspected = serde_json::from_str::<Inspected>(output.stdout.trim())
            .map_err(|error| Fallback::copy_failed(format!("image inspection: {error}")))?;
        if !is_image_id(&inspected.id) {
            return Err(Fallback::copy_failed(
                "image inspection printed no image ID",
            ));
        }
        let config = ImageConfig::parse(&inspected.config.to_string())
            .ok_or(StaticFilesFallbackReason::ImageCommand)?;
        Ok((inspected.id, config))
    }

    /// Copies the site out of `container` into the deployment's folder.
    async fn write_site(
        &self,
        container: &str,
        site: &StaticSite,
        project_id: Uuid,
        deployment_id: Uuid,
    ) -> Result<Extracted, Fallback> {
        let limits = self.config.limits;
        let path = format!("{}/.", site.root);
        publish_site(
            &self.project_dir(project_id),
            &self.site_dir(project_id, deployment_id),
            |destination| {
                self.copy_out(container, &path, SITE_COPY_TIMEOUT, move |archive| {
                    let extracted = extract(archive, &destination, limits);
                    // On this thread, after the last write: a cancelled copy
                    // keeps running here until `docker cp` is killed, so a
                    // removal from the dropped future could race it.
                    if extracted.is_err() {
                        remove_with_empty_parent(&destination);
                    }
                    extracted
                })
            },
        )
        .await
    }

    /// Streams `docker cp <container>:<path> -` into `consume`, on a blocking
    /// thread, and returns what it returned. `docker cp` must also succeed
    /// unless `consume` stopped early with a refusal of its own: an archive
    /// that ends because Docker failed would otherwise read as a short site.
    async fn copy_out<T, F>(
        &self,
        container: &str,
        path: &str,
        deadline: Duration,
        consume: F,
    ) -> Result<T, Fallback>
    where
        T: Send + 'static + CopyOutcome,
        F: FnOnce(SyncIoBridge<tokio::process::ChildStdout>) -> T + Send + 'static,
    {
        let mut command = tokio::process::Command::new(DOCKER);
        command
            .env_clear()
            .envs(std::env::vars_os().filter(|(name, _)| {
                name.to_str()
                    .is_some_and(|name| inherited_by_children(name, true))
            }))
            .arg("cp")
            .arg(format!("{container}:{path}"))
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            Fallback::copy_failed(format!("could not start docker cp: {error}"))
        })?;
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(Fallback::copy_failed("could not capture docker cp output"));
        };
        let errors = tokio::spawn(async move {
            let mut text = String::new();
            let _ = stderr
                .take(MAX_STDERR_BYTES)
                .read_to_string(&mut text)
                .await;
            text
        });
        let handle = tokio::runtime::Handle::current();
        let mut reading = tokio::task::spawn_blocking(move || {
            consume(SyncIoBridge::new_with_handle(stdout, handle))
        });
        let consumed = match tokio::time::timeout(deadline, &mut reading).await {
            Ok(joined) => joined,
            Err(_) => {
                let _ = child.kill().await;
                // The reader ends once the pipe closes; let it finish writing.
                let _ = reading.await;
                return Err(Fallback::copy_failed(format!(
                    "docker cp did not finish within {} seconds",
                    deadline.as_secs()
                )));
            }
        }
        .map_err(|error| Fallback::copy_failed(format!("copy task failed: {error}")))?;
        let status = match tokio::time::timeout(COPY_EXIT_WAIT, child.wait()).await {
            Ok(status) => status.ok(),
            Err(_) => {
                let _ = child.kill().await;
                None
            }
        };
        let stderr = errors.await.unwrap_or_default();
        if consumed.refused() || status.is_some_and(|status| status.success()) {
            return Ok(consumed);
        }
        Err(Fallback::copy_failed(format!(
            "docker cp of {path} failed: {}",
            stderr.trim()
        )))
    }

    /// Removes every folder of the project but `keep`'s, and the project's
    /// folder too when nothing is kept. Best effort: a folder left behind
    /// holds no secret and is removed with the project's next deployment.
    pub async fn remove_sites(&self, project_id: Uuid, keep: Option<Uuid>) {
        let project_dir = self.project_dir(project_id);
        let removed = match keep {
            None => remove_directory(&project_dir).await,
            Some(keep) => remove_other_entries(&project_dir, &keep.to_string()).await,
        };
        if let Err(error) = removed {
            warn!(%project_id, %error, "static site folders were not all removed");
        }
    }

    /// Removes the copy containers a crash left behind. Called when the Agent
    /// starts, before any command runs, so none of them is in use.
    pub async fn sweep_copy_containers(&self) {
        let list = CommandSpec::new(DOCKER)
            .arg("ps")
            .arg("--all")
            .arg("--quiet")
            .arg("--filter")
            .arg(format!("label={ROLE_LABEL_KEY}={COPY_ROLE}"))
            .arg("--filter")
            .arg(format!("label={AGENT_ID_LABEL}={}", self.agent_id))
            .timeout(DOCKER_COMMAND_TIMEOUT);
        let ids = match self.runner.run(&list, &NullOutputSink).await {
            Ok(output) if output.success => output.stdout,
            Ok(_) | Err(_) => {
                warn!("static files copy containers could not be listed");
                return;
            }
        };
        for id in ids.split_whitespace() {
            remove_container(self.runner.as_ref(), id).await;
        }
    }
}

/// What the consumer of a copy says about stopping early.
trait CopyOutcome {
    /// The consumer refused the archive, so a failed `docker cp` after it
    /// stopped reading is expected.
    fn refused(&self) -> bool;
}

impl CopyOutcome for Result<Extracted, ExtractError> {
    fn refused(&self) -> bool {
        matches!(self, Err(ExtractError::Refused(_)))
    }
}

impl CopyOutcome for Result<String, StaticFilesFallbackReason> {
    fn refused(&self) -> bool {
        self.is_err()
    }
}

/// The content of the one regular file a `docker cp` of a file prints. Anything
/// else, such as a symlink or a file too large or not UTF-8, is not Railpack's
/// Caddyfile.
fn read_single_file(archive: impl Read) -> Result<String, StaticFilesFallbackReason> {
    let changed = StaticFilesFallbackReason::CaddyfileChanged;
    let mut archive = tar::Archive::new(archive);
    let mut entries = archive.entries().map_err(|_| changed)?;
    let mut entry = entries.next().ok_or(changed)?.map_err(|_| changed)?;
    if entry.header().entry_type() != tar::EntryType::Regular || entry.size() > MAX_CADDYFILE_BYTES
    {
        return Err(changed);
    }
    let mut content = String::new();
    (&mut entry)
        .take(MAX_CADDYFILE_BYTES)
        .read_to_string(&mut content)
        .map_err(|_| changed)?;
    drop(entry);
    if entries.next().is_some() {
        return Err(changed);
    }
    Ok(content)
}

/// The container an image is read through: created, never started, and
/// removed when the copy is done or, when the future is dropped, in the
/// background.
struct CopyContainer {
    name: String,
    runner: Arc<dyn ProcessRunner>,
    armed: bool,
}

impl CopyContainer {
    async fn create(files: &StaticFiles, image_id: &str) -> Result<Self, Fallback> {
        let name = format!("{COPY_CONTAINER_PREFIX}{}", Uuid::new_v4());
        let create = CommandSpec::new(DOCKER)
            .arg("container")
            .arg("create")
            .arg("--pull")
            .arg("never")
            .arg("--network")
            .arg("none")
            .arg("--name")
            .arg(&name)
            .arg("--label")
            .arg(format!("{ROLE_LABEL_KEY}={COPY_ROLE}"))
            .arg("--label")
            .arg(format!("{AGENT_ID_LABEL}={}", files.agent_id))
            .arg(image_id)
            .timeout(DOCKER_COMMAND_TIMEOUT);
        let container = Self {
            name,
            runner: Arc::clone(&files.runner),
            armed: true,
        };
        match files.runner.run(&create, &NullOutputSink).await {
            Ok(output) if output.success => Ok(container),
            Ok(output) => Err(Fallback::copy_failed(format!(
                "copy container could not be created ({})",
                crate::error::describe_exit(output.code)
            ))),
            Err(error) => Err(Fallback::copy_failed(format!(
                "copy container could not be created: {error}"
            ))),
        }
    }

    async fn remove(mut self) {
        self.armed = false;
        remove_container(self.runner.as_ref(), &self.name).await;
    }
}

impl Drop for CopyContainer {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let runner = Arc::clone(&self.runner);
        let name = std::mem::take(&mut self.name);
        handle.spawn(async move { remove_container(runner.as_ref(), &name).await });
    }
}

async fn remove_container(runner: &dyn ProcessRunner, name: &str) {
    let remove = CommandSpec::new(DOCKER)
        .arg("rm")
        .arg("--force")
        .arg("--volumes")
        .arg(name)
        .timeout(DOCKER_COMMAND_TIMEOUT);
    match runner.run(&remove, &NullOutputSink).await {
        Ok(output) if output.success => {}
        Ok(_) | Err(_) => warn!(
            container = name,
            "static files copy container was not removed"
        ),
    }
}

/// Writes a site through `fill` into a partial folder of `project_dir`, then
/// gives it the name `target`, so the router never sees half a site under
/// that name. A fallback while copying leaves nothing of the attempt behind: not the
/// partial folder, and not `project_dir` when nothing else is in it, so the
/// node looks as it does after a fallback decided before copying. A folder
/// the router still serves keeps `project_dir` in place.
async fn publish_site<F, Fut>(
    project_dir: &Path,
    target: &Path,
    fill: F,
) -> Result<Extracted, Fallback>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<Result<Extracted, ExtractError>, Fallback>>,
{
    let partial =
        RemoveOnDrop::new(project_dir.join(format!("{PARTIAL_PREFIX}{}", Uuid::new_v4())));
    let published = publish_through(project_dir, partial.path(), target, fill).await;
    if published.is_ok() {
        partial.disarm();
    } else {
        partial.remove().await;
    }
    published
}

async fn publish_through<F, Fut>(
    project_dir: &Path,
    partial: &Path,
    target: &Path,
    fill: F,
) -> Result<Extracted, Fallback>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<Result<Extracted, ExtractError>, Fallback>>,
{
    let io_failed = |error: std::io::Error| Fallback::copy_failed(error.to_string());
    create_directory(project_dir).await.map_err(io_failed)?;
    match create_directory(partial).await {
        Ok(()) => {}
        // The cleanup of a cancelled attempt, still running in the
        // background, removed the empty project folder in between.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_directory(project_dir).await.map_err(io_failed)?;
            create_directory(partial).await.map_err(io_failed)?;
        }
        Err(error) => return Err(io_failed(error)),
    }
    let extracted = match fill(partial.to_path_buf()).await? {
        Ok(extracted) => extracted,
        Err(ExtractError::Refused(reason)) => return Err(reason.into()),
        Err(ExtractError::Io(error)) => return Err(io_failed(error)),
    };
    replace_directory(partial, target, project_dir)
        .await
        .map_err(io_failed)?;
    Ok(extracted)
}

/// Removes `path`, then its parent when that is left empty: the project's
/// folder, when the site that fell back was the only thing to go in it.
fn remove_with_empty_parent(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
    if let Some(parent) = path.parent() {
        // Refused, and the folder kept, while it holds anything else, such
        // as the folder of the deployment the router serves.
        let _ = std::fs::remove_dir(parent);
    }
}

/// A folder that is removed, with its parent when that is left empty, when
/// dropped before [`RemoveOnDrop::disarm`].
struct RemoveOnDrop {
    path: Option<PathBuf>,
}

impl RemoveOnDrop {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("armed until disarmed")
    }

    fn disarm(mut self) {
        self.path = None;
    }

    /// Removes the folder now, and waits for it, instead of when dropped.
    async fn remove(mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || remove_with_empty_parent(&path)).await;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || remove_with_empty_parent(&path));
            }
            Err(_) => remove_with_empty_parent(&path),
        }
    }
}

async fn create_directory(path: &Path) -> std::io::Result<()> {
    match fs::create_dir(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    fs::set_permissions(path, std::fs::Permissions::from_mode(DIRECTORY_MODE)).await
}

/// Puts `source` at `target`. A folder already there, from an earlier run of
/// the same deployment, is moved aside first and removed after.
async fn replace_directory(source: &Path, target: &Path, parent: &Path) -> std::io::Result<()> {
    let replaced = parent.join(format!("{REPLACED_PREFIX}{}", Uuid::new_v4()));
    let moved_aside = match fs::rename(target, &replaced).await {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    fs::rename(source, target).await?;
    if moved_aside {
        remove_directory(&replaced).await?;
    }
    Ok(())
}

async fn remove_directory(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

async fn remove_other_entries(directory: &Path, keep: &str) -> std::io::Result<()> {
    let mut entries = match fs::read_dir(directory).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_name() == keep {
            continue;
        }
        let path = entry.path();
        if entry.file_type().await?.is_dir() {
            remove_directory(&path).await?;
        } else {
            fs::remove_file(&path).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn the_router_folder_is_a_plain_absolute_path() {
        for good in ["/srv/sakala-static", "/srv/sakala_static.v2", "/a"] {
            assert_eq!(check_router_dir(Path::new(good)), Ok(()), "{good}");
        }
        for bad in [
            "srv/static",
            "/",
            "/srv/../etc",
            "/srv/./static",
            "/srv//static",
            "/srv/static/",
            "/srv/sakala static",
            "/srv/{env.X}",
            "/srv/\"x\"",
        ] {
            assert!(check_router_dir(Path::new(bad)).is_err(), "{bad}");
        }
        assert!(check_host_dir(Path::new("/var/lib/sakala/static")).is_ok());
        assert!(check_host_dir(Path::new("static")).is_err());
    }

    #[test]
    fn only_a_full_sha256_image_id_is_one() {
        let id = format!("sha256:{}", "ab".repeat(32));
        assert!(is_image_id(&id));
        for bad in [
            "sha256:abc",
            &format!("sha256:{}", "AB".repeat(32)),
            &format!("sha512:{}", "ab".repeat(32)),
            &format!("{id}\n"),
            "",
        ] {
            assert!(!is_image_id(bad), "{bad:?}");
        }
    }

    fn archive(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, kind, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            if *kind == tar::EntryType::Symlink {
                builder
                    .append_link(&mut header, name, "/etc/passwd")
                    .expect("link");
            } else {
                builder
                    .append_data(&mut header, name, *content)
                    .expect("entry");
            }
        }
        builder.into_inner().expect("archive")
    }

    #[test]
    fn a_caddyfile_is_one_regular_file_of_bounded_size() {
        let caddyfile = archive(&[("Caddyfile", tar::EntryType::Regular, b":80 {\n}\n")]);
        assert_eq!(
            read_single_file(caddyfile.as_slice()).as_deref(),
            Ok(":80 {\n}\n")
        );
        let changed = Err(StaticFilesFallbackReason::CaddyfileChanged);
        let large = vec![b'#'; usize::try_from(MAX_CADDYFILE_BYTES).expect("size") + 1];
        for refused in [
            archive(&[("Caddyfile", tar::EntryType::Symlink, b"")]),
            archive(&[("Caddyfile", tar::EntryType::Regular, &large)]),
            archive(&[("Caddyfile", tar::EntryType::Regular, b"\xff\xfe")]),
            archive(&[
                ("Caddyfile", tar::EntryType::Regular, b"a"),
                ("other", tar::EntryType::Regular, b"b"),
            ]),
            Vec::new(),
        ] {
            assert_eq!(read_single_file(refused.as_slice()), changed);
        }
    }

    #[tokio::test]
    async fn a_folder_written_again_replaces_the_old_one_whole() {
        let temp = TempDir::new().expect("temp");
        let parent = temp.path();
        let target = parent.join("deployment");
        std::fs::create_dir(&target).expect("target");
        std::fs::write(target.join("old.html"), "old").expect("old");
        let source = parent.join(".partial-x");
        std::fs::create_dir(&source).expect("source");
        std::fs::write(source.join("new.html"), "new").expect("new");

        replace_directory(&source, &target, parent)
            .await
            .expect("replaced");

        assert!(target.join("new.html").exists());
        assert!(!target.join("old.html").exists());
        let left = std::fs::read_dir(parent).expect("list").count();
        assert_eq!(left, 1, "only the deployment's folder stays");
    }

    const LIMITS: ExtractLimits = ExtractLimits {
        max_bytes: DEFAULT_MAX_MB * BYTES_PER_MB,
        max_entries: DEFAULT_MAX_ENTRIES,
    };

    fn entries(directory: &Path) -> Vec<String> {
        let mut names = std::fs::read_dir(directory)
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("UTF-8")
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    /// A site whose second entry is a symlink: refused after `index.html`
    /// was already written.
    fn site_with_symlink() -> Vec<u8> {
        archive(&[
            ("index.html", tar::EntryType::Regular, b"<p>home</p>"),
            ("link", tar::EntryType::Symlink, b""),
        ])
    }

    #[tokio::test]
    async fn a_late_fallback_leaves_no_project_folder_behind() {
        let temp = TempDir::new().expect("temp");
        let project_dir = temp.path().join("project");
        let target = project_dir.join("deployment");
        let archive = site_with_symlink();

        let refused = publish_site(&project_dir, &target, |destination| async move {
            Ok(extract(archive.as_slice(), &destination, LIMITS))
        })
        .await
        .expect_err("a symlink falls back");
        assert_eq!(refused.reason, StaticFilesFallbackReason::UnsupportedEntry);
        assert!(!project_dir.exists(), "the empty project folder is removed");

        // Docker failing after part of the site was written, too.
        let failed = publish_site(&project_dir, &target, |destination| async move {
            std::fs::write(destination.join("index.html"), "partial").expect("write");
            Err(Fallback::copy_failed("docker cp failed"))
        })
        .await
        .expect_err("copy failed");
        assert_eq!(failed.reason, StaticFilesFallbackReason::CopyFailed);
        assert!(!project_dir.exists());
        assert_eq!(entries(temp.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_late_fallback_keeps_the_folder_the_router_serves() {
        let temp = TempDir::new().expect("temp");
        let project_dir = temp.path().join("project");
        let live = project_dir.join("live");
        std::fs::create_dir_all(&live).expect("live");
        std::fs::write(live.join("index.html"), "live").expect("live page");
        let archive = site_with_symlink();

        publish_site(
            &project_dir,
            &project_dir.join("next"),
            |destination| async move { Ok(extract(archive.as_slice(), &destination, LIMITS)) },
        )
        .await
        .expect_err("a symlink falls back");

        assert_eq!(entries(&project_dir), ["live"]);
        assert_eq!(
            std::fs::read_to_string(live.join("index.html")).expect("live page"),
            "live"
        );
    }

    #[tokio::test]
    async fn a_published_site_takes_the_deployment_name() {
        let temp = TempDir::new().expect("temp");
        let project_dir = temp.path().join("project");
        let target = project_dir.join("deployment");
        let archive = archive(&[("index.html", tar::EntryType::Regular, b"<p>home</p>")]);

        let extracted = publish_site(&project_dir, &target, |destination| async move {
            Ok(extract(archive.as_slice(), &destination, LIMITS))
        })
        .await
        .expect("published");

        assert_eq!(extracted.files, 1);
        assert_eq!(entries(&project_dir), ["deployment"]);
        assert!(target.join("index.html").is_file());
    }

    #[tokio::test]
    async fn a_cancelled_copy_leaves_no_project_folder_behind() {
        let temp = TempDir::new().expect("temp");
        let project_dir = temp.path().join("project");
        let target = project_dir.join("deployment");

        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            publish_site(&project_dir, &target, |destination| async move {
                std::fs::write(destination.join("index.html"), "partial").expect("write");
                std::future::pending().await
            }),
        )
        .await;
        assert!(cancelled.is_err(), "the copy never finishes");

        // Removed in the background once the future is dropped.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while project_dir.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!project_dir.exists());
    }

    #[tokio::test]
    async fn removing_sites_keeps_only_the_live_folder() {
        let temp = TempDir::new().expect("temp");
        let files = StaticFiles::new(
            StaticFilesConfig {
                host_dir: temp.path().to_path_buf(),
                router_dir: PathBuf::from(DEFAULT_ROUTER_DIR),
                limits: ExtractLimits {
                    max_bytes: DEFAULT_MAX_MB * BYTES_PER_MB,
                    max_entries: DEFAULT_MAX_ENTRIES,
                },
            },
            Arc::new(crate::TokioProcessRunner::default()),
            "sakala-caddy".to_owned(),
            "agent".to_owned(),
        );
        let project = Uuid::new_v4();
        let live = Uuid::new_v4();
        let old = Uuid::new_v4();
        for folder in [
            live.to_string(),
            old.to_string(),
            ".partial-left".to_owned(),
        ] {
            std::fs::create_dir_all(files.project_dir(project).join(folder)).expect("folder");
        }

        files.remove_sites(project, Some(live)).await;
        let left = std::fs::read_dir(files.project_dir(project))
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("UTF-8")
            })
            .collect::<Vec<_>>();
        assert_eq!(left, [live.to_string()]);
        assert_eq!(
            files.router_root(project, live),
            format!("/srv/sakala-static/{project}/{live}")
        );

        files.remove_sites(project, None).await;
        assert!(!files.project_dir(project).exists());
    }
}
