use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use sakala_agent_protocol::ProjectRouteUpdate;
use tokio::fs;
use uuid::Uuid;

use crate::{
    RuntimeError, RuntimeReporter,
    atomic_file::{self, FileMode},
    routing::{
        CaddyReloader, FilesRoute, FilesRouteSpec, KnownRoutes, ROUTER_PORT, RouteIdentity,
        RouteManager, RouteSpec, SLEEPING_HEADER, SleepingRouteSpec, site_addresses, sleeping_page,
    },
    static_files::is_image_id,
};
use sakala_agent_core::ports::RuntimeStaleRoute;

use crate::containers::{ServedImage, ServedImages};

const MANAGED_ROUTE_PREFIX: &str = "# Managed by sakala-agent for project ";
const SLEEPING_MARKER: &str = " (sleeping)";
/// Marks a route that serves a deployment's files instead of a container.
const FILES_MARKER: &str = " (files)";
/// The comment line, right after the address line, of a route that serves
/// files: the ID of the image its files came from, for image GC.
const FILES_IMAGE_COMMENT: &str = "\t# Image ";
/// What every route that serves files writes after its root, as Railpack's
/// static-site templates do (see `static_files::classify`): `/health` answered
/// by the router, the template's headers without `Server`, `.git` and `.env*`
/// hidden, and gzip and zstd.
const FILES_HEALTH: &str = "\trespond /health 200\n";
const FILES_SERVER_HEADER_REMOVAL: &str = "-Server";
const FILES_HIDDEN: [&str; 2] = [".git", ".env*"];
const FILES_ENCODINGS: [&str; 2] = ["gzip", "zstd"];
/// `try_files` of both templates, then the `/index.html` fallback when the
/// site has one.
const FILES_TRY: &str = "\ttry_files {path} {path}.html {path}/index.html";
const FILES_INDEX_FALLBACK: &str = " /index.html";
/// The folder-of-files template's error pages.
const FILES_ERROR_PAGES: &str = "\thandle_errors {\n\t\theader X-Robots-Tag noindex\n\t\trewrite * /{err.status_code}.html\n\t\tfile_server\n\t}\n";
/// Marks the router's own error answers, such as the 502 of an app that does
/// not answer, as not for search engines. Caddy runs `handle_errors` only for
/// errors of the router itself, never for a response of the app, and answers
/// with the error's status when nothing in the block does.
const ROUTER_ERRORS: &str = "\thandle_errors {\n\t\theader X-Robots-Tag noindex\n\t}\n";

/// How every route this Agent writes ends.
const SITE_BLOCK_ENDING: &str = "\n}\n";
/// How a route ends when its project is hidden from search engines, and the
/// only record of that on the node. Caddy sorts directives itself, so the line
/// may come last. It is set before the app answers, so an `X-Robots-Tag` of
/// the app is added next to it instead of replacing it, and search engines
/// apply the most restrictive of the two.
const SEARCH_HIDDEN_ENDING: &str = "\n\theader X-Robots-Tag noindex\n}\n";

/// How the router picks a replica: the one with the fewest requests in flight,
/// so a replica stuck on slow requests gets fewer new ones.
const LB_POLICY: &str = "least_conn";
/// How long one request keeps looking for a replica that answers it. A request
/// that reaches a stopped replica is sent to another one within this window
/// instead of failing. Caddy retries only while the window is still open, and a
/// request on a kept-alive connection to a replica that was killed takes about
/// three seconds to fail (measured 2.8 s), so the window leaves room for that.
const LB_TRY_DURATION: Duration = Duration::from_secs(5);
/// Pause between two of those attempts.
const LB_TRY_INTERVAL: Duration = Duration::from_millis(250);
/// How long a replica that failed a request, by refusing the connection or not
/// resolving, gets no requests. This is Caddy's passive health check, the only
/// kind used: an active check in Caddy 2.11 accepts a single status class, while
/// Sakala treats every answer below 500 as healthy, so an app answering 404 on
/// `/` would be taken out of its own route. Kept short because Caddy does not
/// fall back to a replica it marked down, so a failure that hits every replica
/// at once, such as a DNS hiccup, makes the site answer 503 for this long.
const FAIL_DURATION: Duration = Duration::from_secs(10);

/// Request headers that carry exactly one address to the app: the visitor's.
/// The router resolves that address itself as `{client_ip}`: from the
/// `X-Forwarded-For` of host Caddy or Sakala Edge when the connection comes
/// from an address in the router's `trusted_proxies`, read right to left so a
/// value the visitor wrote is skipped, and the connection's own address
/// otherwise, such as a workload calling the router directly. Without this the
/// router appends the edge's address to `X-Forwarded-For`, so an app that trusts
/// only its immediate peer (Laravel `trustProxies(at: '*')`, Express
/// `trust proxy 1`) reports the edge as the client, and a client-supplied
/// `X-Real-IP` reaches the app untouched.
const CLIENT_IP_HEADERS: [&str; 2] = ["X-Forwarded-For", "X-Real-IP"];
/// Caddy's placeholder for the client address it resolved for the request.
const CLIENT_IP_PLACEHOLDER: &str = "{client_ip}";

/// The response header whose values lose their `Domain` attribute.
const SET_COOKIE_HEADER: &str = "Set-Cookie";
/// One `Domain` attribute of a `Set-Cookie` value, in any case, with the `;`
/// before it, optional spaces around the name, and the value up to the next `;`
/// or the end. Removing it makes the cookie host-only. Every project shares the
/// registrable domain `sakala.app` until it is on the Public Suffix List, so a
/// cookie one app sets for `Domain=sakala.app` would otherwise reach every other
/// app. The leading `;` keeps cookie values such as `pref=domain%3Dx` and a
/// cookie named `domain` untouched, and the trailing attributes keep their own
/// `;`. Caddy applies the replacement to each `Set-Cookie` value separately.
/// Written for Go's RE2 inside a double-quoted Caddyfile token, so it holds no
/// `"`, and no `{`, which Caddy would read as a placeholder.
const COOKIE_DOMAIN_ATTRIBUTE_PATTERN: &str = r"(?i);\s*domain\s*=[^;]*";
/// Caddy's `header_down` prefix that deletes a response header.
const DELETE_HEADER_PREFIX: &str = "-";

/// What the first line of a route file says about its owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RouteOwner {
    /// Written before routes named their deployment.
    Legacy,
    /// Proxies to the deployment's container.
    Serving(Uuid),
    /// Answers with the sleeping page while the deployment's container is stopped.
    Sleeping(Uuid),
    /// Serves the deployment's files; no container of it runs.
    Files(Uuid),
}

impl RouteOwner {
    fn deployment_id(self) -> Option<Uuid> {
        match self {
            Self::Legacy => None,
            Self::Serving(deployment_id)
            | Self::Sleeping(deployment_id)
            | Self::Files(deployment_id) => Some(deployment_id),
        }
    }
}

/// `None` when Sakala does not own the route of `project_id`, including when the
/// line names a deployment in a form this Agent does not write.
fn route_owner(content: &[u8], project_id: Uuid) -> Option<RouteOwner> {
    let first_line = content.split(|byte| *byte == b'\n').next()?;
    let first_line = std::str::from_utf8(first_line).ok()?;
    let rest = first_line
        .strip_prefix(MANAGED_ROUTE_PREFIX)?
        .strip_prefix(&project_id.to_string())?;
    if rest == "." {
        return Some(RouteOwner::Legacy);
    }
    let deployment = rest.strip_prefix(" deployment ")?.strip_suffix('.')?;
    if let Some(deployment) = deployment.strip_suffix(SLEEPING_MARKER) {
        return Uuid::parse_str(deployment).ok().map(RouteOwner::Sleeping);
    }
    if let Some(deployment) = deployment.strip_suffix(FILES_MARKER) {
        return Uuid::parse_str(deployment).ok().map(RouteOwner::Files);
    }
    Uuid::parse_str(deployment).ok().map(RouteOwner::Serving)
}

/// The kind of route an owner line marks, after the deployment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RouteKind {
    Serving,
    Sleeping,
    Files,
}

impl RouteKind {
    const fn marker(self) -> &'static str {
        match self {
            Self::Serving => "",
            Self::Sleeping => SLEEPING_MARKER,
            Self::Files => FILES_MARKER,
        }
    }
}

fn owner_line(project_id: Uuid, deployment_id: Uuid, kind: RouteKind) -> String {
    format!(
        "{MANAGED_ROUTE_PREFIX}{project_id} deployment {deployment_id}{}.\n",
        kind.marker()
    )
}

/// The image a route that serves files records, when it is an image ID.
fn files_route_image(content: &str) -> Option<String> {
    content
        .lines()
        .nth(2)?
        .strip_prefix(FILES_IMAGE_COMMENT)
        .filter(|id| is_image_id(id))
        .map(str::to_owned)
}

/// What opens the site block after the address line of every route this
/// Agent writes.
const SITE_BLOCK_OPENING: &str = " {";
/// Separates two addresses on the address line.
const ADDRESS_SEPARATOR: &str = ", ";

/// The hosts of a route this Agent wrote: the address line, which follows the
/// owner line, as `<domain>:80[, <custom>:80]... {`. The project's domain comes
/// first. `None` for any other shape, so a file this Agent did not write is
/// never read as a claim on a host.
fn route_hosts(content: &str) -> Option<Vec<String>> {
    let address_line = content.lines().nth(1)?;
    let addresses = address_line.strip_suffix(SITE_BLOCK_OPENING)?;
    let port = format!(":{ROUTER_PORT}");
    addresses
        .split(ADDRESS_SEPARATOR)
        .map(|address| {
            address
                .strip_suffix(port.as_str())
                .filter(|host| {
                    !host.is_empty()
                        && host.bytes().all(|byte| {
                            byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || matches!(byte, b'.' | b'-')
                        })
                })
                .map(str::to_owned)
        })
        .collect()
}

/// `content` with its address line rewritten to serve `custom_domains` after
/// the project's own domain. `None` when the file is not in the shape
/// [`route_hosts`] reads.
fn with_custom_domains(content: &str, custom_domains: &[String]) -> Option<String> {
    let hosts = route_hosts(content)?;
    let (owner, rest) = content.split_once('\n')?;
    let (_, body) = rest.split_once('\n')?;
    Some(format!(
        "{owner}\n{}{SITE_BLOCK_OPENING}\n{body}",
        site_addresses(&hosts[0], custom_domains)
    ))
}

fn is_search_hidden(content: &str) -> bool {
    content.ends_with(SEARCH_HIDDEN_ENDING)
}

/// `content` with or without the line that hides the site from search
/// engines, everything else unchanged. `None` when the file does not end like
/// a route this Agent wrote.
fn with_search_hidden(content: &str, search_hidden: bool) -> Option<String> {
    let body = content
        .strip_suffix(SEARCH_HIDDEN_ENDING)
        .or_else(|| content.strip_suffix(SITE_BLOCK_ENDING))?;
    let ending = if search_hidden {
        SEARCH_HIDDEN_ENDING
    } else {
        SITE_BLOCK_ENDING
    };
    Some(format!("{body}{ending}"))
}

pub struct CaddyFileRouteManager {
    sites_dir: PathBuf,
    reloader: Arc<dyn CaddyReloader>,
    mutation_lock: tokio::sync::Mutex<()>,
}

impl CaddyFileRouteManager {
    #[must_use]
    pub fn new(sites_dir: PathBuf, reloader: Arc<dyn CaddyReloader>) -> Self {
        Self {
            sites_dir,
            reloader,
            mutation_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// The project's route file as text. `None` without a route Sakala owns.
    async fn owned_route(&self, project_id: Uuid) -> Result<Option<Vec<u8>>, RuntimeError> {
        match fs::read(route_path(&self.sites_dir, project_id)).await {
            Ok(content) => Ok(route_owner(&content, project_id)
                .is_some()
                .then_some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// A new route's `content`, hidden from search engines when `requested`
    /// says so, or, when it says nothing, when the route it replaces is. The
    /// caller holds the mutation lock, so no update is lost in between.
    async fn apply_search_hidden(
        &self,
        project_id: Uuid,
        content: String,
        requested: Option<bool>,
    ) -> Result<String, RuntimeError> {
        let search_hidden = match requested {
            Some(search_hidden) => search_hidden,
            None => self
                .owned_route(project_id)
                .await?
                .is_some_and(|route| std::str::from_utf8(&route).is_ok_and(is_search_hidden)),
        };
        Ok(with_search_hidden(&content, search_hidden)
            .expect("a route this Agent just built ends like one"))
    }

    /// Changes the project's route file with `change`, whichever kind of
    /// route it is, and reloads the router when that changed anything.
    /// `custom_domains` are the ones no other project may serve.
    async fn update_route(
        &self,
        project_id: Uuid,
        custom_domains: &[String],
        change: impl Fn(&str) -> Option<String> + Send,
        reporter: &dyn RuntimeReporter,
    ) -> Result<ProjectRouteUpdate, RuntimeError> {
        let _mutation_guard = self.mutation_lock.lock().await;
        let Some(content) = self.owned_route(project_id).await? else {
            return Ok(ProjectRouteUpdate::NoRoute);
        };
        let content = String::from_utf8(content).ok();
        let Some((content, updated)) = content.and_then(|content| {
            let updated = change(&content)?;
            Some((content, updated))
        }) else {
            return Err(RuntimeError::Routing(format!(
                "the route of project {project_id} is not in the form this Agent writes; refresh or redeploy it first"
            )));
        };
        if updated == content {
            return Ok(ProjectRouteUpdate::Unchanged);
        }
        ensure_unclaimed(&self.sites_dir, project_id, custom_domains).await?;
        self.write_and_reload(project_id, updated, reporter).await?;
        Ok(ProjectRouteUpdate::Updated)
    }

    /// Writes the project's route, after making sure no other project's
    /// route serves one of its custom domains. Both happen under the mutation
    /// lock, so two projects cannot claim one host at the same time.
    async fn replace_route(
        &self,
        project_id: Uuid,
        content: String,
        custom_domains: &[String],
        search_hidden: Option<bool>,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.replace_route_with(
            project_id,
            content,
            custom_domains,
            search_hidden,
            RouterCheck::ValidateThenReload,
            reporter,
        )
        .await
    }

    async fn replace_route_with(
        &self,
        project_id: Uuid,
        content: String,
        custom_domains: &[String],
        search_hidden: Option<bool>,
        check: RouterCheck,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        let _mutation_guard = self.mutation_lock.lock().await;
        ensure_unclaimed(&self.sites_dir, project_id, custom_domains).await?;
        let content = self
            .apply_search_hidden(project_id, content, search_hidden)
            .await?;
        self.write_and_reload_with(project_id, content, check, reporter)
            .await
    }

    async fn write_and_reload(
        &self,
        project_id: Uuid,
        content: String,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.write_and_reload_with(
            project_id,
            content,
            RouterCheck::ValidateThenReload,
            reporter,
        )
        .await
    }

    async fn write_and_reload_with(
        &self,
        project_id: Uuid,
        content: String,
        check: RouterCheck,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        let snapshot = write_route(&self.sites_dir, project_id, content).await?;
        let applied = match check {
            RouterCheck::ValidateThenReload => self.reloader.validate_and_reload(reporter).await,
            RouterCheck::ReloadOnly => self.reloader.reload(reporter).await,
        };
        if let Err(error) = applied {
            snapshot.restore().await?;
            self.reloader.reload_after_rollback().await;
            return Err(error);
        }
        Ok(())
    }
}

/// Refuses a custom domain that the route of another project already serves.
/// Only routes Sakala owns count; their hosts were checked when written.
async fn ensure_unclaimed(
    sites_dir: &Path,
    project_id: Uuid,
    custom_domains: &[String],
) -> Result<(), RuntimeError> {
    if custom_domains.is_empty() {
        return Ok(());
    }
    for route in managed_routes(sites_dir).await? {
        if route.project_id == project_id {
            continue;
        }
        if let Some(taken) = custom_domains
            .iter()
            .find(|domain| route.hosts.contains(domain))
        {
            tracing::warn!(
                %project_id,
                holder = %route.project_id,
                domain = %taken,
                "refusing a custom domain the route of another project serves"
            );
            return Err(RuntimeError::CustomDomainTaken {
                domain: taken.clone(),
            });
        }
    }
    Ok(())
}

/// How the router takes a written route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RouterCheck {
    /// `caddy validate`, then `caddy reload`: every route change but a wake.
    ValidateThenReload,
    /// `caddy reload` alone. Caddy's reload refuses an invalid configuration
    /// and keeps serving the running one, which is all the validation adds;
    /// verified on `caddy:2.11.3-alpine` for an adapt error, an unknown module,
    /// and a provisioning error. Used when a wake puts the serving route back,
    /// to save one `docker exec` while a visitor waits.
    ReloadOnly,
}

struct RouteSnapshot {
    path: PathBuf,
    previous: Option<Vec<u8>>,
    changed: bool,
}

fn serving_route(route: &RouteSpec) -> String {
    let mut content = format!(
        "{}{}{SITE_BLOCK_OPENING}\n\treverse_proxy",
        owner_line(route.project_id, route.deployment_id, RouteKind::Serving),
        site_addresses(&route.domain, &route.custom_domains),
    );
    for upstream in &route.upstreams {
        let _ = write!(content, " {upstream}:{}", route.port);
    }
    content.push_str(" {\n");
    if route.upstreams.len() > 1 {
        let _ = write!(
            content,
            "\t\tlb_policy {LB_POLICY}\n\t\tlb_try_duration {}\n\t\tlb_try_interval {}\n\t\tfail_duration {}\n",
            caddy_duration(LB_TRY_DURATION),
            caddy_duration(LB_TRY_INTERVAL),
            caddy_duration(FAIL_DURATION),
        );
    }
    for header in CLIENT_IP_HEADERS {
        let _ = writeln!(content, "\t\theader_up {header} {CLIENT_IP_PLACEHOLDER}");
    }
    // Every upstream cookie becomes host-only; the empty replacement deletes
    // the attribute.
    let _ = writeln!(
        content,
        "\t\theader_down {SET_COOKIE_HEADER} \"{COOKIE_DOMAIN_ATTRIBUTE_PATTERN}\" \"\""
    );
    // Only the Agent's own sleeping pages may carry the marker Sakala Edge
    // holds navigations on. An app that sent it would have its visitors held
    // for nothing and use hold slots every other project shares.
    let _ = writeln!(
        content,
        "\t\theader_down {DELETE_HEADER_PREFIX}{SLEEPING_HEADER}"
    );
    content.push_str("\t}\n");
    content.push_str(ROUTER_ERRORS);
    content.push_str("}\n");
    content
}

/// A route that serves a deployment's files from its folder, with what
/// Railpack's template of the site adds. Every value is a constant, a checked
/// domain, a UUID, a checked image ID, or the operator's checked folder.
fn files_route(route: &FilesRouteSpec) -> String {
    let mut content = format!(
        "{}{}{SITE_BLOCK_OPENING}\n{FILES_IMAGE_COMMENT}{}\n\troot * {}\n{FILES_HEALTH}\theader {{\n",
        owner_line(route.project_id, route.deployment_id, RouteKind::Files),
        site_addresses(&route.domain, &route.custom_domains),
        route.image_id,
        route.root,
    );
    for (name, value) in route.site.headers() {
        let _ = writeln!(content, "\t\t{name} {value}");
    }
    let _ = writeln!(content, "\t\t{FILES_SERVER_HEADER_REMOVAL}\n\t}}");
    content.push_str("\tfile_server {\n");
    for hidden in FILES_HIDDEN {
        let _ = writeln!(content, "\t\thide {hidden}");
    }
    content.push_str("\t}\n\tencode {\n");
    for encoding in FILES_ENCODINGS {
        let _ = writeln!(content, "\t\t{encoding}");
    }
    content.push_str("\t}\n");
    content.push_str(FILES_TRY);
    if route.site.index_fallback() {
        content.push_str(FILES_INDEX_FALLBACK);
    }
    content.push('\n');
    content.push_str(if route.site.error_pages() {
        FILES_ERROR_PAGES
    } else {
        ROUTER_ERRORS
    });
    content.push_str("}\n");
    content
}

/// A duration as a Caddyfile value: whole seconds as `3s`, anything else in
/// milliseconds.
fn caddy_duration(duration: Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn sleeping_route(route: &SleepingRouteSpec) -> Result<String, RuntimeError> {
    Ok(format!(
        "{}{}",
        owner_line(route.project_id, route.deployment_id, RouteKind::Sleeping),
        sleeping_page::site_block(route)?
    ))
}

fn route_path(sites_dir: &Path, project_id: Uuid) -> PathBuf {
    sites_dir.join(format!("{project_id}.Caddyfile"))
}

/// Replaces the project's route file atomically and durably, so neither Caddy
/// nor a restart after a power cut reads half of one, and keeps the previous
/// content for a rollback.
async fn write_route(
    sites_dir: &Path,
    project_id: Uuid,
    content: String,
) -> Result<RouteSnapshot, RuntimeError> {
    fs::create_dir_all(sites_dir).await?;
    let path = route_path(sites_dir, project_id);
    let previous = match fs::read(&path).await {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };

    atomic_file::write(&path, content, FileMode::Umask).await?;

    Ok(RouteSnapshot {
        path,
        previous,
        changed: true,
    })
}

impl RouteSnapshot {
    async fn restore(self) -> Result<(), RuntimeError> {
        match self.previous {
            Some(content) => fs::write(self.path, content).await?,
            None => match fs::remove_file(self.path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
        }

        Ok(())
    }
}

async fn remove_route(
    sites_dir: &Path,
    identity: RouteIdentity,
) -> Result<RouteSnapshot, RuntimeError> {
    let project_id = identity.project_id;
    let path = route_path(sites_dir, project_id);
    let previous = match fs::read(&path).await {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(content) = &previous {
        let Some(owner) = route_owner(content, project_id) else {
            tracing::warn!(route = %path.display(), "refusing to delete a route Sakala does not own");
            return Err(RuntimeError::Routing(format!(
                "refusing to delete the route of project {project_id} because it is not owned by Sakala"
            )));
        };
        // A serving or sleeping route of another deployment is newer than the
        // command, so it stays. `None` means "still legacy", not a wildcard: a
        // stale legacy discovery may race with a deployment-aware activation.
        if owner.deployment_id() != identity.deployment_id {
            return Ok(RouteSnapshot {
                path,
                previous,
                changed: false,
            });
        }
        fs::remove_file(&path).await?;
    }
    let changed = previous.is_some();
    Ok(RouteSnapshot {
        path,
        previous,
        changed,
    })
}

/// A route file Sakala owns, with what its first line says about the owner
/// and the hosts its address line serves (empty for a shape this Agent does
/// not write).
struct ManagedRoute {
    path: PathBuf,
    project_id: Uuid,
    owner: RouteOwner,
    hosts: Vec<String>,
    /// The image a route that serves files records; `None` for other routes.
    image_id: Option<String>,
}

impl ManagedRoute {
    /// The hosts after the project's own domain.
    fn custom_domains(&self) -> &[String] {
        self.hosts.get(1..).unwrap_or_default()
    }
}

/// Every route file in `sites_dir` that Sakala owns. Other files, symlinks, and
/// routes whose first line this Agent does not recognise are skipped.
async fn managed_routes(sites_dir: &Path) -> Result<Vec<ManagedRoute>, RuntimeError> {
    let mut entries = match fs::read_dir(sites_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut routes = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let file_type = entry.file_type().await?;
        if !file_type.is_file() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(project) = name.strip_suffix(".Caddyfile") else {
            continue;
        };
        let Ok(project_id) = Uuid::parse_str(project) else {
            continue;
        };
        let content = fs::read(&path).await?;
        let Some(owner) = route_owner(&content, project_id) else {
            continue;
        };
        let text = std::str::from_utf8(&content).ok();
        let hosts = text.and_then(route_hosts).unwrap_or_default();
        let image_id = match owner {
            RouteOwner::Files(_) => text.and_then(files_route_image),
            RouteOwner::Legacy | RouteOwner::Serving(_) | RouteOwner::Sleeping(_) => None,
        };
        routes.push(ManagedRoute {
            path,
            project_id,
            owner,
            hosts,
            image_id,
        });
    }
    Ok(routes)
}

#[async_trait]
impl RouteManager for CaddyFileRouteManager {
    async fn discover_stale_routes(
        &self,
        known_routes: &KnownRoutes,
    ) -> Result<Vec<RuntimeStaleRoute>, RuntimeError> {
        let mut stale_routes = Vec::new();
        for route in managed_routes(&self.sites_dir).await? {
            let project_id = route.project_id;
            let identity = RouteIdentity {
                project_id,
                deployment_id: route.owner.deployment_id(),
            };
            let known = match route.owner {
                RouteOwner::Legacy => known_routes
                    .serving
                    .iter()
                    .any(|identity| identity.project_id == project_id),
                RouteOwner::Serving(_) => known_routes.serving.contains(&identity),
                RouteOwner::Sleeping(_) => known_routes.sleeping.contains(&identity),
                // No container ever backs it. It goes only with its project,
                // or when another deployment replaces it.
                RouteOwner::Files(_) => true,
            };
            if known {
                continue;
            }
            stale_routes.push(RuntimeStaleRoute {
                path: route.path.display().to_string(),
                project_id,
                deployment_id: identity.deployment_id,
            });
        }
        Ok(stale_routes)
    }

    async fn sleeping_routes(&self) -> Result<HashSet<RouteIdentity>, RuntimeError> {
        Ok(managed_routes(&self.sites_dir)
            .await?
            .into_iter()
            .filter_map(|route| match route.owner {
                RouteOwner::Sleeping(deployment_id) => Some(RouteIdentity {
                    project_id: route.project_id,
                    deployment_id: Some(deployment_id),
                }),
                RouteOwner::Legacy | RouteOwner::Serving(_) | RouteOwner::Files(_) => None,
            })
            .collect())
    }

    async fn files_route(&self, project_id: Uuid) -> Result<Option<FilesRoute>, RuntimeError> {
        let path = route_path(&self.sites_dir, project_id);
        let content = match fs::read(&path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Some(RouteOwner::Files(deployment_id)) = route_owner(&content, project_id) else {
            return Ok(None);
        };
        Ok(Some(FilesRoute {
            project_id,
            deployment_id,
            image_id: std::str::from_utf8(&content)
                .ok()
                .and_then(files_route_image),
        }))
    }

    async fn files_routes(&self) -> Result<Vec<FilesRoute>, RuntimeError> {
        Ok(managed_routes(&self.sites_dir)
            .await?
            .into_iter()
            .filter_map(|route| match route.owner {
                RouteOwner::Files(deployment_id) => Some(FilesRoute {
                    project_id: route.project_id,
                    deployment_id,
                    image_id: route.image_id,
                }),
                RouteOwner::Legacy | RouteOwner::Serving(_) | RouteOwner::Sleeping(_) => None,
            })
            .collect())
    }

    async fn custom_domains(&self, project_id: Uuid) -> Result<Option<Vec<String>>, RuntimeError> {
        let path = route_path(&self.sites_dir, project_id);
        let content = match fs::read(&path).await {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if route_owner(&content, project_id).is_none() {
            return Ok(None);
        }
        Ok(Some(
            std::str::from_utf8(&content)
                .ok()
                .and_then(route_hosts)
                .map(|hosts| hosts.into_iter().skip(1).collect())
                .unwrap_or_default(),
        ))
    }

    async fn custom_domains_by_project(&self) -> Result<HashMap<Uuid, Vec<String>>, RuntimeError> {
        Ok(managed_routes(&self.sites_dir)
            .await?
            .into_iter()
            .filter(|route| !route.custom_domains().is_empty())
            .map(|route| (route.project_id, route.custom_domains().to_vec()))
            .collect())
    }

    async fn update_custom_domains(
        &self,
        project_id: Uuid,
        custom_domains: &[String],
        reporter: &dyn RuntimeReporter,
    ) -> Result<ProjectRouteUpdate, RuntimeError> {
        self.update_route(
            project_id,
            custom_domains,
            |content| with_custom_domains(content, custom_domains),
            reporter,
        )
        .await
    }

    async fn update_search_hidden(
        &self,
        project_id: Uuid,
        search_hidden: bool,
        reporter: &dyn RuntimeReporter,
    ) -> Result<ProjectRouteUpdate, RuntimeError> {
        self.update_route(
            project_id,
            &[],
            |content| {
                route_hosts(content)?;
                with_search_hidden(content, search_hidden)
            },
            reporter,
        )
        .await
    }

    async fn activate(
        &self,
        route: &RouteSpec,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.replace_route(
            route.project_id,
            serving_route(route),
            &route.custom_domains,
            route.search_hidden,
            reporter,
        )
        .await
    }

    async fn activate_files(
        &self,
        route: &FilesRouteSpec,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        if !is_image_id(&route.image_id) {
            return Err(RuntimeError::Routing(
                "a route that serves files needs the ID of its image".to_owned(),
            ));
        }
        let _mutation_guard = self.mutation_lock.lock().await;
        ensure_unclaimed(&self.sites_dir, route.project_id, &route.custom_domains).await?;
        let content = self
            .apply_search_hidden(route.project_id, files_route(route), route.search_hidden)
            .await?;
        let snapshot = write_route(&self.sites_dir, route.project_id, content).await?;
        let applied = match self.reloader.validate_and_reload(reporter).await {
            Ok(()) => {
                self.reloader
                    .verify_files_route(&route.domain, &route.root)
                    .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = applied {
            snapshot.restore().await?;
            self.reloader.reload_after_rollback().await;
            return Err(error);
        }
        Ok(())
    }

    async fn activate_after_wake(
        &self,
        route: &RouteSpec,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.replace_route_with(
            route.project_id,
            serving_route(route),
            &route.custom_domains,
            route.search_hidden,
            RouterCheck::ReloadOnly,
            reporter,
        )
        .await
    }

    async fn activate_sleeping(
        &self,
        route: &SleepingRouteSpec,
        reporter: &dyn RuntimeReporter,
    ) -> Result<(), RuntimeError> {
        self.replace_route(
            route.project_id,
            sleeping_route(route)?,
            &route.custom_domains,
            route.search_hidden,
            reporter,
        )
        .await
    }

    async fn deactivate(
        &self,
        identity: RouteIdentity,
        reporter: &dyn RuntimeReporter,
    ) -> Result<bool, RuntimeError> {
        let _mutation_guard = self.mutation_lock.lock().await;
        let snapshot = remove_route(&self.sites_dir, identity).await?;
        if !snapshot.changed {
            return Ok(false);
        }
        if let Err(error) = self.reloader.validate_and_reload(reporter).await {
            snapshot.restore().await?;
            self.reloader.reload_after_rollback().await;
            return Err(error);
        }
        Ok(true)
    }

    async fn cleanup_stale_routes(
        &self,
        known_routes: &KnownRoutes,
        reporter: &dyn RuntimeReporter,
    ) -> Result<usize, RuntimeError> {
        let stale = self.discover_stale_routes(known_routes).await?;
        let mut cleaned = 0;
        for route in stale {
            if self
                .deactivate(
                    RouteIdentity {
                        project_id: route.project_id,
                        deployment_id: route.deployment_id,
                    },
                    reporter,
                )
                .await?
            {
                cleaned += 1;
            }
        }
        Ok(cleaned)
    }
}

/// Image GC reads the routes that serve files under its claim on a project,
/// so a site's image and its previous image stay while the route serves.
#[async_trait]
impl ServedImages for CaddyFileRouteManager {
    async fn served_images(&self) -> Result<Vec<ServedImage>, RuntimeError> {
        Ok(self
            .files_routes()
            .await?
            .into_iter()
            .filter_map(|route| {
                Some(ServedImage {
                    project_id: route.project_id,
                    image_id: route.image_id?,
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    fn route(upstreams: &[&str]) -> RouteSpec {
        RouteSpec {
            custom_domains: Vec::new(),
            search_hidden: None,
            project_id: Uuid::parse_str("ff66ed4a-6303-4be6-8ef4-63c28b112680").expect("project"),
            deployment_id: Uuid::parse_str("4f1f21ef-730d-42d5-a46d-d965353cb993")
                .expect("deployment"),
            domain: "portfolio.sakala.app".to_owned(),
            upstreams: upstreams
                .iter()
                .map(|upstream| (*upstream).to_owned())
                .collect(),
            port: 3000,
        }
    }

    #[test]
    fn one_replica_proxies_with_the_client_address_makes_cookies_host_only_and_drops_the_sleeping_marker()
     {
        assert_eq!(
            serving_route(&route(&["app"])),
            "# Managed by sakala-agent for project ff66ed4a-6303-4be6-8ef4-63c28b112680 deployment 4f1f21ef-730d-42d5-a46d-d965353cb993.\n\
             portfolio.sakala.app:80 {\n\
             \treverse_proxy app:3000 {\n\
             \t\theader_up X-Forwarded-For {client_ip}\n\
             \t\theader_up X-Real-IP {client_ip}\n\
             \t\theader_down Set-Cookie \"(?i);\\s*domain\\s*=[^;]*\" \"\"\n\
             \t\theader_down -Sakala-Sleeping\n\
             \t}\n\
             \thandle_errors {\n\
             \t\theader X-Robots-Tag noindex\n\
             \t}\n\
             }\n"
        );
    }

    #[test]
    fn the_cookie_pattern_fits_a_quoted_caddyfile_token() {
        // A `"` would end the token early and a `{` would turn the pattern into
        // a Caddy placeholder, so Caddy would match something else.
        assert!(!COOKIE_DOMAIN_ATTRIBUTE_PATTERN.contains(['"', '{', '}']));
        assert!(COOKIE_DOMAIN_ATTRIBUTE_PATTERN.starts_with("(?i)"));
    }

    #[test]
    fn several_replicas_share_one_balanced_site() {
        assert_eq!(
            serving_route(&route(&["app-r0", "app-r1", "app-r2"])),
            "# Managed by sakala-agent for project ff66ed4a-6303-4be6-8ef4-63c28b112680 deployment 4f1f21ef-730d-42d5-a46d-d965353cb993.\n\
             portfolio.sakala.app:80 {\n\
             \treverse_proxy app-r0:3000 app-r1:3000 app-r2:3000 {\n\
             \t\tlb_policy least_conn\n\
             \t\tlb_try_duration 5s\n\
             \t\tlb_try_interval 250ms\n\
             \t\tfail_duration 10s\n\
             \t\theader_up X-Forwarded-For {client_ip}\n\
             \t\theader_up X-Real-IP {client_ip}\n\
             \t\theader_down Set-Cookie \"(?i);\\s*domain\\s*=[^;]*\" \"\"\n\
             \t\theader_down -Sakala-Sleeping\n\
             \t}\n\
             \thandle_errors {\n\
             \t\theader X-Robots-Tag noindex\n\
             \t}\n\
             }\n"
        );
    }

    #[test]
    fn custom_domains_are_extra_site_addresses_after_the_project_domain() {
        let route = RouteSpec {
            custom_domains: vec!["contoh.com".to_owned(), "www.contoh.com".to_owned()],
            ..route(&["app"])
        };
        let content = serving_route(&route);

        assert!(content.contains(
            "\nportfolio.sakala.app:80, contoh.com:80, www.contoh.com:80 {\n\treverse_proxy app:3000 {\n"
        ));
        assert_eq!(
            route_hosts(&content),
            Some(vec![
                "portfolio.sakala.app".to_owned(),
                "contoh.com".to_owned(),
                "www.contoh.com".to_owned()
            ])
        );
        // Without custom domains the file is byte for byte what it was before.
        assert_eq!(
            route_hosts(&serving_route(&route_spec_without_custom())),
            Some(vec!["portfolio.sakala.app".to_owned()])
        );
    }

    fn route_spec_without_custom() -> RouteSpec {
        route(&["app"])
    }

    #[test]
    fn rewriting_the_custom_domains_keeps_everything_else() {
        let before = serving_route(&route(&["app-r0", "app-r1"]));
        let after =
            with_custom_domains(&before, &["www.contoh.com".to_owned()]).expect("our shape");

        assert_eq!(
            after,
            before.replacen(
                "portfolio.sakala.app:80 {",
                "portfolio.sakala.app:80, www.contoh.com:80 {",
                1
            )
        );
        assert_eq!(with_custom_domains(&after, &[]).expect("our shape"), before);
    }

    #[test]
    fn only_the_shape_this_agent_writes_is_read_as_hosts() {
        for content in [
            "",
            "# Managed by sakala-agent for project x.\n",
            "# owner\nportfolio.sakala.app {\n}\n",
            "# owner\nportfolio.sakala.app:80,www.contoh.com:80 {\n}\n",
            "# owner\n:80 {\n}\n",
            "# owner\nportfolio.sakala.app:443 {\n}\n",
        ] {
            assert_eq!(route_hosts(content), None, "{content:?}");
        }
    }

    const IMAGE_ID: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn files(site: crate::static_files::SiteKind) -> FilesRouteSpec {
        let serving = route(&["app"]);
        FilesRouteSpec {
            project_id: serving.project_id,
            deployment_id: serving.deployment_id,
            domain: serving.domain,
            custom_domains: Vec::new(),
            search_hidden: None,
            root: "/srv/sakala-static/ff66ed4a-6303-4be6-8ef4-63c28b112680/4f1f21ef-730d-42d5-a46d-d965353cb993".to_owned(),
            image_id: IMAGE_ID.to_owned(),
            site,
        }
    }

    #[test]
    fn a_single_page_app_route_serves_its_folder_as_railpacks_template_does() {
        assert_eq!(
            files_route(&files(crate::static_files::SiteKind::SinglePageApp)),
            "# Managed by sakala-agent for project ff66ed4a-6303-4be6-8ef4-63c28b112680 deployment 4f1f21ef-730d-42d5-a46d-d965353cb993 (files).\n\
             portfolio.sakala.app:80 {\n\
             \t# Image sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n\
             \troot * /srv/sakala-static/ff66ed4a-6303-4be6-8ef4-63c28b112680/4f1f21ef-730d-42d5-a46d-d965353cb993\n\
             \trespond /health 200\n\
             \theader {\n\
             \t\tX-Content-Type-Options \"nosniff\"\n\
             \t\t-Server\n\
             \t}\n\
             \tfile_server {\n\
             \t\thide .git\n\
             \t\thide .env*\n\
             \t}\n\
             \tencode {\n\
             \t\tgzip\n\
             \t\tzstd\n\
             \t}\n\
             \ttry_files {path} {path}.html {path}/index.html /index.html\n\
             \thandle_errors {\n\
             \t\theader X-Robots-Tag noindex\n\
             \t}\n\
             }\n"
        );
    }

    #[test]
    fn a_folder_of_files_route_adds_the_headers_and_error_pages_of_its_template() {
        let content = files_route(&files(crate::static_files::SiteKind::StaticFiles {
            index_fallback: false,
        }));
        assert!(content.contains("\t\tX-XSS-Protection \"1; mode=block\"\n"));
        assert!(content.contains("\t\tReferrer-Policy \"strict-origin-when-cross-origin\"\n"));
        assert!(content.contains("\t\tContent-Security-Policy \"default-src 'self';"));
        assert!(content.contains("\ttry_files {path} {path}.html {path}/index.html\n"));
        assert!(content.ends_with(
            "\thandle_errors {\n\t\theader X-Robots-Tag noindex\n\t\trewrite * /{err.status_code}.html\n\t\tfile_server\n\t}\n}\n"
        ));
        let with_fallback = files_route(&files(crate::static_files::SiteKind::StaticFiles {
            index_fallback: true,
        }));
        assert!(
            with_fallback
                .contains("\ttry_files {path} {path}.html {path}/index.html /index.html\n")
        );
    }

    #[test]
    fn a_files_route_reads_back_as_files_with_its_image_and_hosts() {
        let spec = FilesRouteSpec {
            custom_domains: vec!["contoh.com".to_owned()],
            ..files(crate::static_files::SiteKind::SinglePageApp)
        };
        let content = files_route(&spec);
        assert_eq!(
            route_owner(content.as_bytes(), spec.project_id),
            Some(RouteOwner::Files(spec.deployment_id))
        );
        assert_eq!(files_route_image(&content).as_deref(), Some(IMAGE_ID));
        assert_eq!(
            route_hosts(&content),
            Some(vec![
                "portfolio.sakala.app".to_owned(),
                "contoh.com".to_owned()
            ])
        );
        // A custom domain change keeps the image line where it is read.
        let updated = with_custom_domains(&content, &[]).expect("our shape");
        assert_eq!(files_route_image(&updated).as_deref(), Some(IMAGE_ID));
        assert_eq!(
            updated,
            files_route(&files(crate::static_files::SiteKind::SinglePageApp))
        );
        // Serving and sleeping routes read back as before, never as files.
        let serving = serving_route(&route(&["app"]));
        assert_eq!(
            route_owner(serving.as_bytes(), spec.project_id),
            Some(RouteOwner::Serving(spec.deployment_id))
        );
        assert_eq!(files_route_image(&serving), None);
        let tampered = content.replace(IMAGE_ID, "sha256:not-an-image");
        assert_eq!(files_route_image(&tampered), None);
    }

    #[derive(Default)]
    struct RecordingReloader {
        refuse_check: bool,
        checks: std::sync::Mutex<Vec<(String, String)>>,
        reloads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl CaddyReloader for RecordingReloader {
        async fn validate_and_reload(
            &self,
            _reporter: &dyn RuntimeReporter,
        ) -> Result<(), RuntimeError> {
            self.reloads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn reload_after_rollback(&self) {
            self.reloads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }

        async fn verify_files_route(&self, host: &str, root: &str) -> Result<(), RuntimeError> {
            self.checks
                .lock()
                .expect("checks")
                .push((host.to_owned(), root.to_owned()));
            if self.refuse_check {
                Err(RuntimeError::Routing("not served".to_owned()))
            } else {
                Ok(())
            }
        }
    }

    struct NoReporter;

    #[async_trait]
    impl RuntimeReporter for NoReporter {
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

    #[tokio::test]
    async fn activating_files_checks_the_router_and_restores_the_old_route_when_it_fails() {
        let sites = tempfile::TempDir::new().expect("sites");
        let reloader = Arc::new(RecordingReloader {
            refuse_check: true,
            ..RecordingReloader::default()
        });
        let manager = CaddyFileRouteManager::new(sites.path().to_owned(), reloader.clone());
        let spec = files(crate::static_files::SiteKind::SinglePageApp);
        let serving = serving_route(&route(&["app"]));
        let path = route_path(sites.path(), spec.project_id);
        std::fs::write(&path, &serving).expect("old route");

        let refused = manager.activate_files(&spec, &NoReporter).await;

        assert!(refused.is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("route"), serving);
        assert_eq!(
            reloader.checks.lock().expect("checks").as_slice(),
            [(spec.domain.clone(), spec.root.clone())]
        );
        assert_eq!(
            manager.files_route(spec.project_id).await.expect("read"),
            None
        );
    }

    #[tokio::test]
    async fn a_files_route_is_never_stale_never_sleeping_and_keeps_its_image_for_gc() {
        let sites = tempfile::TempDir::new().expect("sites");
        let manager = CaddyFileRouteManager::new(
            sites.path().to_owned(),
            Arc::new(RecordingReloader::default()),
        );
        let spec = files(crate::static_files::SiteKind::SinglePageApp);
        manager
            .activate_files(&spec, &NoReporter)
            .await
            .expect("activated");

        assert_eq!(
            manager.files_route(spec.project_id).await.expect("read"),
            Some(FilesRoute {
                project_id: spec.project_id,
                deployment_id: spec.deployment_id,
                image_id: Some(IMAGE_ID.to_owned()),
            })
        );
        assert!(
            manager
                .discover_stale_routes(&KnownRoutes::default())
                .await
                .expect("discover")
                .is_empty()
        );
        assert!(
            manager
                .sleeping_routes()
                .await
                .expect("sleeping")
                .is_empty()
        );
        assert_eq!(
            manager.served_images().await.expect("served"),
            [ServedImage {
                project_id: spec.project_id,
                image_id: IMAGE_ID.to_owned(),
            }]
        );
        // The deployment's own stop removes it; another deployment's does not.
        let other = RouteIdentity {
            project_id: spec.project_id,
            deployment_id: Some(Uuid::new_v4()),
        };
        assert!(!manager.deactivate(other, &NoReporter).await.expect("kept"));
        let own = RouteIdentity {
            project_id: spec.project_id,
            deployment_id: Some(spec.deployment_id),
        };
        assert!(manager.deactivate(own, &NoReporter).await.expect("removed"));
        assert_eq!(
            manager.files_route(spec.project_id).await.expect("read"),
            None
        );
    }

    #[tokio::test]
    async fn an_image_that_is_not_an_id_is_never_written() {
        let sites = tempfile::TempDir::new().expect("sites");
        let manager = CaddyFileRouteManager::new(
            sites.path().to_owned(),
            Arc::new(RecordingReloader::default()),
        );
        let spec = FilesRouteSpec {
            image_id: "sakala/project-x:tag\n\troot * /".to_owned(),
            ..files(crate::static_files::SiteKind::SinglePageApp)
        };
        assert!(manager.activate_files(&spec, &NoReporter).await.is_err());
        assert!(!route_path(sites.path(), spec.project_id).exists());
    }

    #[test]
    fn durations_use_the_shortest_exact_unit() {
        assert_eq!(caddy_duration(Duration::from_secs(10)), "10s");
        assert_eq!(caddy_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(caddy_duration(Duration::from_millis(1_500)), "1500ms");
    }
}
