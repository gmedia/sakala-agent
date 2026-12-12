//! Holds a page navigation to a sleeping project until the project is back.
//!
//! The waking page of a sleeping project carries
//! [`SLEEPING_HEADER`]`: `[`SLEEPING_WAKING`]. The routes file sends a `GET`
//! navigation that gets such a 503 to [`server`] over a unix socket. The
//! handler wakes the project through the control plane's public wake
//! endpoint, checks the project's nodes until none answers with the waking
//! page or the hold times out, and answers 204. Caddy then proxies the
//! original request to the node again, so the visitor gets the app, or the
//! waking page as before when the app is not up yet. The Edge token stays
//! read-only: the wake endpoint is the one browsers call.
//!
//! With `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED` as well, a `GET` whose
//! `User-Agent` names Googlebot or bingbot is held the same way, for any
//! path, `robots.txt` included, once [`crawler`] verified the peer. A crawler
//! is never held without that check.
//!
//! The whole feature is behind `SAKALA_EDGE_HOLD_ENABLED`. Without it the
//! routes file is the same, byte for byte, as without this module, and with
//! the hold but without the crawler flag it is the same as before crawlers
//! could be held.

pub mod crawler;
pub mod probe;
pub mod registry;
pub mod server;
pub mod wake;

use std::{
    collections::HashMap,
    fmt,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use reqwest::Url;
use sakala_agent_runtime::ProjectDomainSuffixes;
pub use sakala_agent_runtime::routing::{SLEEPING_HEADER, SLEEPING_WAKING};
use uuid::Uuid;

use crate::table::RouteTable;
use crawler::Crawler;

/// Where the handler listens when the operator names no socket. The systemd
/// unit creates `/run/sakala-edge` with `RuntimeDirectory=sakala-edge`.
pub const DEFAULT_SOCKET: &str = "/run/sakala-edge/hold.sock";
/// How long one navigation is held at most, by default. Measured wakes take
/// 3 to 11 seconds in production; a hold that runs out shows the waking page,
/// which keeps reloading on its own.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Shortest and longest hold an operator may set.
pub const MIN_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_TIMEOUT: Duration = Duration::from_secs(60);
/// Navigations held at once for one project, by default. A navigation over
/// the cap gets the waking page at once.
pub const DEFAULT_MAX_PER_PROJECT: usize = 50;
/// Navigations held at once for all projects, by default. Each costs one
/// connection from Caddy to the handler and one file descriptor.
pub const DEFAULT_MAX_TOTAL: usize = 500;
/// Verified crawler requests held at once for one project. They count
/// toward [`HoldLimits::max_per_project`] and [`HoldLimits::max_total`] as
/// well, so crawlers never take more than navigations could.
pub const MAX_CRAWLER_HOLDS_PER_PROJECT: usize = 5;
/// The most either cap may be set to. With [`CONNECTION_MARGIN`] and the
/// sockets Edge needs besides, it stays well under the unit's
/// `LimitNOFILE=4096`, and far under the largest semaphore tokio allows.
pub const MAX_HOLDS: usize = 2_000;

/// How often the nodes of a project with holds are checked.
pub const PROBE_INTERVAL: Duration = Duration::from_millis(500);
/// How long one check of one node may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a project with holds is asked to wake again. One loop per
/// project makes at most four requests a minute, under the control plane's
/// limit of six a minute per address and project
/// (`sakala.rate_limits.project_wake`), and the same interval the waking
/// page uses.
pub const WAKE_REPEAT: Duration = Duration::from_secs(15);
/// How long one wake request may take.
pub const WAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a project is not held after a hold ran out or the control plane
/// refused to wake it, so reloading the waking page does not hold every
/// visitor again for nothing.
pub const COOLDOWN: Duration = Duration::from_secs(120);

/// How long the handler waits for the head of a request on a connection,
/// including a kept-alive connection waiting for its next request: hyper 1.9
/// starts this timer whenever the connection is ready to read a head, idle or
/// not, and closes the connection when it runs out. It only works with a
/// timer, which the server sets.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long Caddy keeps an idle connection to the handler (`keepalive` of its
/// transport). Shorter than [`HEADER_READ_TIMEOUT`], so Caddy always closes an
/// idle connection before the handler does, and never sends a request on a
/// connection the handler is closing, which Caddy would count as a failed
/// handler and route around for its `fail_duration`.
pub const CADDY_KEEPALIVE: Duration = Duration::from_secs(10);
const _: () = assert!(CADDY_KEEPALIVE.as_secs() < HEADER_READ_TIMEOUT.as_secs());
/// Connections the handler accepts beyond [`HoldLimits::max_total`]: Caddy's
/// idle kept-alive connections, and requests released at once. A connection
/// over the cap is closed at once; Caddy then sends the request to the node.
pub const CONNECTION_MARGIN: usize = 64;

/// Header the routes file sets on every request it sends to the handler
/// once crawlers are held: [`NAVIGATION_KIND`] or [`CRAWLER_KIND`]. Caddy
/// sets it, so whatever a client sent is overwritten.
pub const HOLD_KIND_HEADER: &str = "Sakala-Edge-Hold";
pub const NAVIGATION_KIND: &str = "navigation";
pub const CRAWLER_KIND: &str = "crawler";
/// Header carrying the TCP peer of a crawler request, the
/// `{http.request.remote.host}` of Caddy, set over anything the client sent.
pub const PEER_HEADER: &str = "Sakala-Edge-Peer";

/// The placeholder `SAKALA_EDGE_HOLD_WAKE_URL` holds for the project label.
pub const LABEL_PLACEHOLDER: &str = "{label}";
/// [`LABEL_PLACEHOLDER`] as the URL parser writes it in a path.
const ENCODED_LABEL_PLACEHOLDER: &str = "%7Blabel%7D";
/// Characters a socket path may hold besides ASCII letters and digits. The
/// path is written into the routes file, so nothing in it may mean anything
/// to Caddy.
const SOCKET_PATH_PUNCTUATION: &str = "/._-";

/// The control plane's public wake endpoint with [`LABEL_PLACEHOLDER`] where
/// the project label goes, such as
/// `https://api.sakala.dev/api/v1/public/projects/{label}/wake`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WakeUrlTemplate(Url);

impl WakeUrlTemplate {
    /// An `http` or `https` URL without credentials, query, or fragment, with
    /// [`LABEL_PLACEHOLDER`] exactly once, in the path. The error is the
    /// reason, for the caller to name its setting.
    pub fn parse(value: &str) -> Result<Self, String> {
        if value.matches(LABEL_PLACEHOLDER).count() != 1 {
            return Err(format!("must hold {LABEL_PLACEHOLDER} exactly once"));
        }
        let url = Url::parse(value).map_err(|error| format!("is not a URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err("must be an http or https URL".to_owned());
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("must not hold credentials, a query, or a fragment".to_owned());
        }
        if url.path().matches(ENCODED_LABEL_PLACEHOLDER).count() != 1 {
            return Err(format!("must hold {LABEL_PLACEHOLDER} in the path"));
        }
        Ok(Self(url))
    }

    /// The wake URL of the project with `label`, a DNS label taken from a
    /// host the route table check accepted.
    #[must_use]
    pub fn for_label(&self, label: &str) -> Url {
        let url = self
            .0
            .as_str()
            .replacen(ENCODED_LABEL_PLACEHOLDER, label, 1);
        Url::parse(&url).expect("a DNS label in the path of a valid URL keeps it valid")
    }
}

impl fmt::Display for WakeUrlTemplate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0.as_str().replacen(
            ENCODED_LABEL_PLACEHOLDER,
            LABEL_PLACEHOLDER,
            1,
        ))
    }
}

/// Checks the socket path: absolute, and only `[A-Za-z0-9/._-]`.
pub fn check_socket_path(value: &str) -> Result<PathBuf, String> {
    let safe = value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || SOCKET_PATH_PUNCTUATION.as_bytes().contains(&byte)
    });
    if !value.starts_with('/') || !safe || value.ends_with('/') {
        return Err(format!(
            "must be an absolute file path of letters, digits, and {SOCKET_PATH_PUNCTUATION}"
        ));
    }
    Ok(PathBuf::from(value))
}

/// The settings of the hold, present only when it is enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldConfig {
    /// `None` holds without waking, for an upstream that is not a Sakala
    /// node, and is logged as a warning at start.
    pub wake_url: Option<WakeUrlTemplate>,
    pub limits: HoldLimits,
    pub socket: PathBuf,
    /// Set when `SAKALA_EDGE_HOLD_CRAWLERS_ENABLED=true`: verified Googlebot
    /// and bingbot requests are held as well.
    pub crawlers: bool,
}

impl HoldConfig {
    /// What the routes file needs to send navigations to the handler.
    #[must_use]
    pub fn render(&self) -> HoldRender {
        HoldRender {
            socket: self.socket.clone(),
            timeout: self.limits.timeout,
            crawlers: self.crawlers,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HoldLimits {
    pub timeout: Duration,
    pub max_per_project: usize,
    pub max_total: usize,
}

impl Default for HoldLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_per_project: DEFAULT_MAX_PER_PROJECT,
            max_total: DEFAULT_MAX_TOTAL,
        }
    }
}

/// The part of [`HoldConfig`] that ends up in the routes file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldRender {
    /// Passed [`check_socket_path`].
    pub socket: PathBuf,
    /// The longest hold, which bounds how long Caddy waits for the handler.
    pub timeout: Duration,
    /// Whether every route also gets the crawler block. Without it the files
    /// are the same, byte for byte, as before crawlers could be held.
    pub crawlers: bool,
}

impl HoldRender {
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }
}

/// What the handler knows about one host it may hold.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HoldTarget {
    pub project_id: Uuid,
    /// The project's label, its slug in the control plane, which the wake
    /// URL takes. A custom domain takes the label of its project's route.
    /// `None` when the table has no project route for the project.
    pub label: Option<String>,
    pub upstreams: Vec<SocketAddr>,
}

/// Every host of the table Caddy serves, by host. Published by the route
/// sync after each table Caddy accepted.
#[derive(Clone, Debug, Default)]
pub struct HoldIndex(Arc<HashMap<String, HoldTarget>>);

impl HoldIndex {
    /// The project routes and the custom domains with a node of `table`.
    #[must_use]
    pub fn from_table(table: &RouteTable, suffixes: &ProjectDomainSuffixes) -> Self {
        let mut labels = HashMap::new();
        let mut hosts = HashMap::new();
        for route in table.routes() {
            let label = suffixes.project_label(&route.host).map(str::to_owned);
            if let Some(label) = &label {
                labels
                    .entry(route.project_id)
                    .or_insert_with(|| label.clone());
            }
            hosts.insert(
                route.host.clone(),
                HoldTarget {
                    project_id: route.project_id,
                    label,
                    upstreams: route.upstreams.clone(),
                },
            );
        }
        for route in table.custom_routes().routes() {
            if route.upstreams.is_empty() {
                continue;
            }
            hosts.insert(
                route.host.clone(),
                HoldTarget {
                    project_id: route.project_id,
                    label: labels.get(&route.project_id).cloned(),
                    upstreams: route.upstreams.clone(),
                },
            );
        }
        Self(Arc::new(hosts))
    }

    /// The target of a `Host` header: any port dropped, case ignored.
    #[must_use]
    pub fn get(&self, host: &str) -> Option<&HoldTarget> {
        let host = host.rsplit_once(':').map_or(host, |(name, port)| {
            if port.bytes().all(|byte| byte.is_ascii_digit()) {
                name
            } else {
                host
            }
        });
        self.0.get(&host.to_ascii_lowercase())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What the handler was asked to hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoldKind {
    /// A page navigation of a browser.
    Navigation,
    /// A request that claims to come from `crawler`, from `peer`, the TCP
    /// peer Caddy saw. `None` when the `User-Agent` names no crawler, or the
    /// peer cannot be read.
    Crawler {
        crawler: Option<Crawler>,
        peer: Option<IpAddr>,
    },
}

impl HoldKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Navigation => NAVIGATION_KIND,
            Self::Crawler { .. } => CRAWLER_KIND,
        }
    }
}

/// How one hold ended, as logged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// No node answers with the waking page any more.
    Ready,
    /// The hold ran out; the project is cooling down.
    Timeout,
    OverProjectCap,
    OverTotalCap,
    /// [`MAX_CRAWLER_HOLDS_PER_PROJECT`] crawler requests of the project are
    /// held already.
    OverCrawlerCap,
    /// The crawler request did not pass [`crawler`] verification, which
    /// includes the lookups being busy. Not held, nothing woken.
    CrawlerUnverified,
    /// The project is cooling down and was not held.
    Cooldown,
    /// The control plane refused to wake the project (409), or the wake URL
    /// cannot be used (404, 403, or another 4xx but 408 and 429).
    CannotWake,
    /// A wake URL is set, but the table has no label for the project.
    NoWakeTarget,
    /// The host is not in the table Caddy serves.
    UnknownHost,
    /// `sakala-edge` is stopping.
    Shutdown,
    /// Caddy closed the connection before the hold ended, for example
    /// because the visitor left.
    Cancelled,
}

impl Outcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Timeout => "timeout",
            Self::OverProjectCap => "over_project_cap",
            Self::OverTotalCap => "over_total_cap",
            Self::OverCrawlerCap => "over_crawler_cap",
            Self::CrawlerUnverified => "crawler_unverified",
            Self::Cooldown => "cooldown",
            Self::CannotWake => "cannot_wake",
            Self::NoWakeTarget => "no_wake_target",
            Self::UnknownHost => "unknown_host",
            Self::Shutdown => "shutdown",
            Self::Cancelled => "cancelled",
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::table::tests::{PROJECT_A, PROJECT_B, body, policy};

    const TEMPLATE: &str = "https://api.sakala.dev/api/v1/public/projects/{label}/wake";

    #[test]
    fn the_wake_url_puts_the_label_in_the_path() {
        let template = WakeUrlTemplate::parse(TEMPLATE).expect("valid");
        assert_eq!(
            template.for_label("portfolio").as_str(),
            "https://api.sakala.dev/api/v1/public/projects/portfolio/wake"
        );
        assert_eq!(template.to_string(), TEMPLATE);
    }

    #[test]
    fn a_wake_url_template_must_be_plain_and_hold_the_label_once_in_the_path() {
        for value in [
            "https://api.sakala.dev/api/v1/public/projects/wake",
            "https://api.sakala.dev/{label}/{label}",
            "ftp://api.sakala.dev/{label}",
            "https://user:pw@api.sakala.dev/{label}",
            "https://api.sakala.dev/wake?project={label}",
            "https://api.sakala.dev/wake#{label}",
            "https://{label}.sakala.dev/wake",
            "not a url {label}",
        ] {
            assert!(WakeUrlTemplate::parse(value).is_err(), "{value}");
        }
    }

    #[test]
    fn a_socket_path_is_absolute_and_plain() {
        assert_eq!(
            check_socket_path("/run/sakala-edge/hold.sock"),
            Ok(PathBuf::from("/run/sakala-edge/hold.sock"))
        );
        for value in [
            "run/hold.sock",
            "/run/sakala edge/hold.sock",
            "/run/{env.HOME}",
            "/run/hold.sock\n",
            "/run/",
            "",
        ] {
            assert!(check_socket_path(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn the_index_labels_project_hosts_and_custom_domains_by_project() {
        let mut body: serde_json::Value = serde_json::from_slice(&body(
            json!([{ "host": "blog.sakala.app", "project_id": PROJECT_A,
                     "upstreams": ["10.0.0.1:80"] }]),
            0,
        ))
        .expect("json");
        body["custom_routes"] = json!([
            { "host": "www.contoh.com", "project_id": PROJECT_A, "upstreams": ["10.0.0.1:80"] },
            { "host": "lain.contoh.com", "project_id": PROJECT_B, "upstreams": ["10.0.0.2:80"] },
            { "host": "kosong.contoh.com", "project_id": PROJECT_B, "upstreams": [] },
        ]);
        let table = policy()
            .parse(&serde_json::to_vec(&body).expect("json"))
            .expect("valid");

        let index = HoldIndex::from_table(&table, &ProjectDomainSuffixes::default());

        assert_eq!(index.len(), 3);
        let blog = index.get("blog.sakala.app").expect("project host");
        assert_eq!(blog.label.as_deref(), Some("blog"));
        assert_eq!(blog.upstreams, ["10.0.0.1:80".parse().expect("addr")]);
        assert_eq!(
            index
                .get("WWW.contoh.com:443")
                .expect("custom")
                .label
                .as_deref(),
            Some("blog")
        );
        // A custom domain of a project without a project route has no label.
        assert_eq!(index.get("lain.contoh.com").expect("custom").label, None);
        // A custom domain without a node serves not found, so it is never held.
        assert!(index.get("kosong.contoh.com").is_none());
        assert!(index.get("other.sakala.app").is_none());
    }
}
