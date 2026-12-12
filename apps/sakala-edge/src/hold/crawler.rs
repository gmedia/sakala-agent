//! Tells a search engine crawler from a client that only borrows its name.
//!
//! The routes file sends a `GET` whose `User-Agent` names Googlebot or
//! bingbot to the handler with [`HOLD_KIND_HEADER`]`: `[`CRAWLER_KIND`] and
//! the TCP peer of the connection in [`PEER_HEADER`], which Caddy sets itself
//! and so overwrites whatever the client sent. The handler holds such a
//! request, and wakes the project, only when the peer is the crawler it
//! claims to be, checked the way Google and Bing document it:
//!
//! 1. a reverse (PTR) lookup of the peer gives a name under the crawler's
//!    domain, matched at a label boundary: `googlebot.com` for Googlebot,
//!    `search.msn.com` for bingbot. `google.com` and `googleusercontent.com`
//!    are not accepted: they also hold hosts that are not Googlebot;
//! 2. a forward lookup of that name (A for an IPv4 peer, AAAA for IPv6)
//!    returns the peer again. Whoever owns the reverse zone of an address can
//!    write any name into it, but not into the crawler's forward zone.
//!
//! Verdicts are cached per crawler and address, positive for
//! [`POSITIVE_TTL`] and negative for [`NEGATIVE_TTL`], at most
//! [`MAX_CACHE_ENTRIES`] of them. At most [`MAX_LOOKUPS_IN_FLIGHT`]
//! verifications run at once; a request over that is not held and wakes
//! nothing, and that answer is not cached. Every lookup is bounded by
//! [`LOOKUP_TIMEOUT`], and a failed or timed-out lookup is a negative verdict:
//! the check fails closed, so the request gets the waking page as before.
//!
//! A request that reaches Edge through another proxy, such as a custom domain
//! a tenant put behind Cloudflare, has that proxy as its peer and is never
//! verified. That is safe: it gets the waking page, as without this module.
//!
//! [`HOLD_KIND_HEADER`]: super::HOLD_KIND_HEADER
//! [`CRAWLER_KIND`]: super::CRAWLER_KIND
//! [`PEER_HEADER`]: super::PEER_HEADER

use std::{
    fmt,
    future::Future,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use hickory_resolver::{
    TokioResolver,
    config::ResolveHosts,
    net::NetError,
    proto::rr::{Name, RData},
};
use ipnet::IpNet;
use moka::{Expiry, future::Cache};
use tokio::sync::Semaphore;

/// How long a peer that passed stays verified.
pub const POSITIVE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// How long a peer that failed, or whose lookup failed, stays unverified.
pub const NEGATIVE_TTL: Duration = Duration::from_secs(60 * 60);
/// Verdicts kept at most. A flood of new addresses evicts the least used
/// ones; the crawlers that come back often stay.
pub const MAX_CACHE_ENTRIES: u64 = 10_000;
/// Verifications running at once at most, each one reverse lookup and its
/// forward lookups. A request over that is released without a wake.
pub const MAX_LOOKUPS_IN_FLIGHT: usize = 16;
/// How long one DNS lookup may take.
pub const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// PTR names of one address that are looked at. An address has one in
/// practice; a reverse zone that lists more cannot make Edge do more.
pub const MAX_PTR_NAMES: usize = 3;

/// A crawler the handler may hold, named by the `User-Agent` of a request.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Crawler {
    Googlebot,
    Bingbot,
}

impl Crawler {
    /// Every crawler that may be held.
    pub const ALL: [Self; 2] = [Self::Googlebot, Self::Bingbot];

    /// The crawler a `User-Agent` names as a whole word, case ignored, as the
    /// routes file matches it with `(?i)\b(googlebot|bingbot)\b`. `None` when
    /// it names neither, or both.
    #[must_use]
    pub fn from_user_agent(user_agent: &str) -> Option<Self> {
        let user_agent = user_agent.to_ascii_lowercase();
        let mut named = Self::ALL
            .into_iter()
            .filter(|crawler| contains_word(&user_agent, crawler.token()));
        match (named.next(), named.next()) {
            (Some(crawler), None) => Some(crawler),
            _ => None,
        }
    }

    /// The word of the `User-Agent`, lowercase.
    #[must_use]
    pub fn token(self) -> &'static str {
        match self {
            Self::Googlebot => "googlebot",
            Self::Bingbot => "bingbot",
        }
    }

    /// As logged.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.token()
    }

    /// The domain the crawler's reverse names are under.
    #[must_use]
    pub fn domain(self) -> &'static str {
        match self {
            Self::Googlebot => "googlebot.com",
            Self::Bingbot => "search.msn.com",
        }
    }

    /// Whether `name` is a host under [`Self::domain`]: at least one label
    /// before it, split at a dot, case and a final dot ignored. The domain
    /// itself is not a crawler host. Only letters, digits, `-`, `_`, and dots
    /// are accepted, so a dot inside a label, which the resolver writes as
    /// `\.`, can never pass for a label boundary.
    #[must_use]
    pub fn owns(self, name: &str) -> bool {
        let name = normalize(name);
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return false;
        }
        name.strip_suffix(self.domain())
            .and_then(|host| host.strip_suffix('.'))
            .is_some_and(|host| !host.is_empty() && !host.ends_with('.'))
    }
}

impl fmt::Display for Crawler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// `name` in lowercase, without a final dot.
fn normalize(name: &str) -> String {
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

/// Whether `word` is in `text` with no ASCII letter, digit, or `_` right
/// before or after it, which is what `\b` means to Caddy's Go regexp.
fn contains_word(text: &str, word: &str) -> bool {
    let is_word = |byte: Option<&u8>| byte.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    let bytes = text.as_bytes();
    text.match_indices(word).any(|(start, _)| {
        let end = start + word.len();
        !is_word(start.checked_sub(1).and_then(|before| bytes.get(before)))
            && !is_word(bytes.get(end))
    })
}

/// The record type of a forward lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Family {
    /// A records.
    V4,
    /// AAAA records.
    V6,
}

impl Family {
    #[must_use]
    pub fn of(address: IpAddr) -> Self {
        match address {
            IpAddr::V4(_) => Self::V4,
            IpAddr::V6(_) => Self::V6,
        }
    }
}

/// A DNS lookup that did not answer: a timeout, a server failure, or a name
/// that cannot be looked up. A name without records is not an error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LookupError(pub String);

impl fmt::Display for LookupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The DNS lookups the verifier needs. A trait so the verification can be
/// tested without a network.
pub trait Resolver: Send + Sync + 'static {
    /// The names of the PTR records of `address`, as given. Empty when it has
    /// none.
    fn reverse(
        &self,
        address: IpAddr,
    ) -> impl Future<Output = Result<Vec<String>, LookupError>> + Send;

    /// The addresses of `name`, lowercase and without a final dot, of
    /// `family`. Empty when it has none.
    fn forward(
        &self,
        name: &str,
        family: Family,
    ) -> impl Future<Output = Result<Vec<IpAddr>, LookupError>> + Send;
}

/// The host's resolver, from `/etc/resolv.conf`, without the hosts file.
#[derive(Clone)]
pub struct HickoryResolver(TokioResolver);

impl fmt::Debug for HickoryResolver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("HickoryResolver")
    }
}

impl HickoryResolver {
    /// Reads the system configuration. Each query gives up after
    /// [`LOOKUP_TIMEOUT`]; the verifier bounds the whole lookup the same way.
    pub fn from_system_conf() -> Result<Self, NetError> {
        let mut builder = TokioResolver::builder_tokio()?;
        let options = builder.options_mut();
        options.timeout = LOOKUP_TIMEOUT;
        // Only DNS can say who a crawler is.
        options.use_hosts_file = ResolveHosts::Never;
        Ok(Self(builder.build()?))
    }
}

impl Resolver for HickoryResolver {
    async fn reverse(&self, address: IpAddr) -> Result<Vec<String>, LookupError> {
        match self.0.reverse_lookup(Name::from(address)).await {
            Ok(lookup) => Ok(lookup
                .answers()
                .iter()
                .filter_map(|record| match &record.data {
                    RData::PTR(name) => Some(name.0.to_ascii()),
                    _ => None,
                })
                .collect()),
            Err(error) if error.is_no_records_found() => Ok(Vec::new()),
            Err(error) => Err(LookupError(error.to_string())),
        }
    }

    async fn forward(&self, name: &str, family: Family) -> Result<Vec<IpAddr>, LookupError> {
        // Fully qualified, so no search domain of the host is ever appended.
        let mut name = Name::from_ascii(name).map_err(|error| LookupError(error.to_string()))?;
        name.set_fqdn(true);
        let lookup = match family {
            Family::V4 => self.0.ipv4_lookup(name).await,
            Family::V6 => self.0.ipv6_lookup(name).await,
        };
        match lookup {
            Ok(lookup) => Ok(lookup
                .answers()
                .iter()
                .filter_map(|record| record.data.ip_addr())
                .collect()),
            Err(error) if error.is_no_records_found() => Ok(Vec::new()),
            Err(error) => Err(LookupError(error.to_string())),
        }
    }
}

/// How the check of one request came out, as logged in `verification`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verification {
    /// The peer is the crawler it claims to be.
    Verified,
    /// No PTR name of the peer is under the crawler's domain.
    NotCrawlerName,
    /// A PTR name is under the crawler's domain, but its forward lookup does
    /// not return the peer.
    ForwardMismatch,
    /// A lookup timed out or failed.
    LookupFailed,
    /// [`MAX_LOOKUPS_IN_FLIGHT`] verifications were running. Not cached.
    Busy,
    /// The `User-Agent` names no crawler, or both.
    NoCrawler,
    /// The request carries no peer address Edge can read.
    NoPeer,
}

impl Verification {
    #[must_use]
    pub fn is_verified(self) -> bool {
        self == Self::Verified
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::NotCrawlerName => "not_crawler_name",
            Self::ForwardMismatch => "forward_mismatch",
            Self::LookupFailed => "lookup_failed",
            Self::Busy => "lookups_busy",
            Self::NoCrawler => "no_crawler",
            Self::NoPeer => "no_peer",
        }
    }
}

/// The verifier's bounds; [`Default`] is the agreed one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VerifierLimits {
    pub positive_ttl: Duration,
    pub negative_ttl: Duration,
    pub max_cache_entries: u64,
    pub max_lookups_in_flight: usize,
    pub lookup_timeout: Duration,
}

impl Default for VerifierLimits {
    fn default() -> Self {
        Self {
            positive_ttl: POSITIVE_TTL,
            negative_ttl: NEGATIVE_TTL,
            max_cache_entries: MAX_CACHE_ENTRIES,
            max_lookups_in_flight: MAX_LOOKUPS_IN_FLIGHT,
            lookup_timeout: LOOKUP_TIMEOUT,
        }
    }
}

/// A positive verdict lives [`VerifierLimits::positive_ttl`], any other
/// [`VerifierLimits::negative_ttl`].
struct VerdictExpiry {
    positive: Duration,
    negative: Duration,
}

impl Expiry<(Crawler, IpAddr), Verification> for VerdictExpiry {
    fn expire_after_create(
        &self,
        _key: &(Crawler, IpAddr),
        verdict: &Verification,
        _created_at: Instant,
    ) -> Option<Duration> {
        Some(if verdict.is_verified() {
            self.positive
        } else {
            self.negative
        })
    }
}

/// Every verification was busy; carried through the cache, never stored.
#[derive(Debug)]
struct Busy;

/// Checks crawler claims against DNS, with a bounded cache and a bounded
/// number of lookups at once.
pub struct CrawlerVerifier<R> {
    resolver: Arc<R>,
    cache: Cache<(Crawler, IpAddr), Verification>,
    lookups: Arc<Semaphore>,
    lookup_timeout: Duration,
}

impl<R> fmt::Debug for CrawlerVerifier<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CrawlerVerifier")
            .field("cached", &self.cache.entry_count())
            .field("lookups_free", &self.lookups.available_permits())
            .finish_non_exhaustive()
    }
}

impl<R: Resolver> CrawlerVerifier<R> {
    #[must_use]
    pub fn new(resolver: R) -> Self {
        Self::with_limits(resolver, VerifierLimits::default())
    }

    #[must_use]
    pub fn with_limits(resolver: R, limits: VerifierLimits) -> Self {
        Self {
            resolver: Arc::new(resolver),
            cache: Cache::builder()
                .max_capacity(limits.max_cache_entries)
                .expire_after(VerdictExpiry {
                    positive: limits.positive_ttl,
                    negative: limits.negative_ttl,
                })
                .build(),
            lookups: Arc::new(Semaphore::new(limits.max_lookups_in_flight)),
            lookup_timeout: limits.lookup_timeout,
        }
    }

    /// Whether `peer` is `crawler`. Requests from the same address while it
    /// is being checked wait for that check instead of starting their own.
    pub async fn verify(&self, crawler: Crawler, peer: IpAddr) -> Verification {
        // An IPv4 peer on a dual-stack listener may come as ::ffff:a.b.c.d.
        let peer = peer.to_canonical();
        let check = async {
            let Ok(_lookup) = self.lookups.clone().try_acquire_owned() else {
                return Err(Busy);
            };
            Ok(self.check(crawler, peer).await)
        };
        self.cache
            .try_get_with((crawler, peer), check)
            .await
            .unwrap_or(Verification::Busy)
    }

    /// The reverse lookup, then a forward lookup of each name under the
    /// crawler's domain until one returns `peer`.
    async fn check(&self, crawler: Crawler, peer: IpAddr) -> Verification {
        let names = match self.bounded(self.resolver.reverse(peer)).await {
            Ok(names) => names,
            Err(_) => return Verification::LookupFailed,
        };
        let mut verdict = Verification::NotCrawlerName;
        for name in names
            .iter()
            .take(MAX_PTR_NAMES)
            .filter(|name| crawler.owns(name))
            .map(|name| normalize(name))
        {
            match self
                .bounded(self.resolver.forward(&name, Family::of(peer)))
                .await
            {
                Ok(addresses)
                    if addresses
                        .iter()
                        .any(|address| address.to_canonical() == peer) =>
                {
                    return Verification::Verified;
                }
                Ok(_) => verdict = Verification::ForwardMismatch,
                Err(_) => verdict = Verification::LookupFailed,
            }
        }
        verdict
    }

    async fn bounded<T>(
        &self,
        lookup: impl Future<Output = Result<T, LookupError>>,
    ) -> Result<T, LookupError> {
        tokio::time::timeout(self.lookup_timeout, lookup)
            .await
            .unwrap_or_else(|_| Err(LookupError("timed out".to_owned())))
    }

    /// Verdicts cached now, for tests. Counts lag until pending cache work ran.
    pub async fn cached(&self) -> u64 {
        self.cache.run_pending_tasks().await;
        self.cache.entry_count()
    }
}

/// What may be logged of a peer: the address of a verified crawler, which is
/// public, and only the network (/24, or /48 for IPv6) of anyone else.
#[must_use]
pub fn loggable_peer(peer: IpAddr, verified: bool) -> String {
    if verified {
        return peer.to_string();
    }
    let prefix = match peer {
        IpAddr::V4(_) => 24,
        IpAddr::V6(_) => 48,
    };
    IpNet::new(peer, prefix)
        .map(|network| network.trunc().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use tokio::sync::Notify;

    use super::*;

    pub(crate) const GOOGLEBOT_UA: &str =
        "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)";
    pub(crate) const BINGBOT_UA: &str =
        "Mozilla/5.0 (compatible; bingbot/2.0; +http://www.bing.com/bingbot.htm)";

    /// Answers from tables; an address or name it does not know has no
    /// records. Counts lookups, and can hold every lookup until released.
    #[derive(Default)]
    pub(crate) struct FakeResolver {
        pub reverse: Mutex<HashMap<IpAddr, Result<Vec<String>, LookupError>>>,
        pub forward: Mutex<HashMap<String, Vec<IpAddr>>>,
        pub lookups: AtomicUsize,
        pub gate: Option<Arc<Notify>>,
        pub slow: Option<Duration>,
    }

    impl FakeResolver {
        /// `address` is a crawler host `name` that resolves back to it.
        pub(crate) fn crawler(self, address: &str, name: &str) -> Self {
            let address: IpAddr = address.parse().expect("ip");
            self.reverse
                .lock()
                .expect("reverse")
                .insert(address, Ok(vec![format!("{name}.")]));
            self.forward
                .lock()
                .expect("forward")
                .insert(name.to_owned(), vec![address]);
            self
        }

        fn lookups(&self) -> usize {
            self.lookups.load(Ordering::SeqCst)
        }

        async fn wait(&self) {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            if let Some(slow) = self.slow {
                tokio::time::sleep(slow).await;
            }
        }
    }

    impl Resolver for FakeResolver {
        async fn reverse(&self, address: IpAddr) -> Result<Vec<String>, LookupError> {
            self.wait().await;
            self.reverse
                .lock()
                .expect("reverse")
                .get(&address)
                .cloned()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        async fn forward(&self, name: &str, family: Family) -> Result<Vec<IpAddr>, LookupError> {
            self.wait().await;
            Ok(self
                .forward
                .lock()
                .expect("forward")
                .get(name)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|address| Family::of(*address) == family)
                .collect())
        }
    }

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("ip")
    }

    #[test]
    fn the_user_agent_names_one_crawler_as_a_whole_word() {
        for (user_agent, crawler) in [
            (GOOGLEBOT_UA, Some(Crawler::Googlebot)),
            (BINGBOT_UA, Some(Crawler::Bingbot)),
            ("Googlebot-Image/1.0", Some(Crawler::Googlebot)),
            (
                "Mozilla/5.0 (Linux; Android 6.0.1; Nexus 5X Build/MMB29P) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/131.0.6778.69 Mobile Safari/537.36 \
                 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)",
                Some(Crawler::Googlebot),
            ),
            ("GOOGLEBOT", Some(Crawler::Googlebot)),
            (
                "Mozilla/5.0 (compatible; BingBot/2.0)",
                Some(Crawler::Bingbot),
            ),
            ("notgooglebot/1.0", None),
            ("googlebotx", None),
            ("google_bot", None),
            ("googlebot_2", None),
            ("Googlebot and bingbot", None),
            ("Mozilla/5.0 (compatible; Google-InspectionTool/1.0;)", None),
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64)", None),
            ("", None),
        ] {
            assert_eq!(
                Crawler::from_user_agent(user_agent),
                crawler,
                "{user_agent}"
            );
        }
    }

    #[test]
    fn only_hosts_under_the_crawler_domain_count_at_a_label_boundary() {
        for (name, owned) in [
            ("crawl-66-249-66-1.googlebot.com", true),
            ("crawl-66-249-66-1.googlebot.com.", true),
            ("CRAWL-66-249-66-1.GoogleBot.com.", true),
            ("geo-crawl-35-247-243-240.geo.googlebot.com", true),
            ("googlebot.com", false),
            (".googlebot.com", false),
            ("a..googlebot.com", false),
            ("evilgooglebot.com", false),
            ("crawl.googlebot.com.evil.example", false),
            ("crawl-66-249-66-1.google.com", false),
            ("rate-limited-proxy-66-249-90-77.google.com", false),
            ("1.2.3.4.bc.googleusercontent.com", false),
            ("msnbot-157-55-39-1.search.msn.com", false),
            // One label "x.googlebot" under com, as hickory writes it.
            ("x\\.googlebot.com.", false),
            ("crawl 1.googlebot.com", false),
        ] {
            assert_eq!(Crawler::Googlebot.owns(name), owned, "{name}");
        }
        assert!(Crawler::Bingbot.owns("msnbot-157-55-39-1.search.msn.com."));
        assert!(!Crawler::Bingbot.owns("search.msn.com"));
        assert!(!Crawler::Bingbot.owns("evil-search.msn.com.example"));
        assert!(!Crawler::Bingbot.owns("crawl-66-249-66-1.googlebot.com"));
        assert!(!Crawler::Bingbot.owns("x.notsearch.msn.com"));
        // One label "x.search" under msn.com.
        assert!(!Crawler::Bingbot.owns("a.x\\.search.msn.com."));
    }

    #[tokio::test]
    async fn a_peer_is_verified_when_its_name_resolves_back_to_it() {
        let verifier = CrawlerVerifier::new(
            FakeResolver::default()
                .crawler("66.249.66.1", "crawl-66-249-66-1.googlebot.com")
                .crawler(
                    "2001:4860:4801:10::1",
                    "crawl-2001-4860-4801-10--1.googlebot.com",
                )
                .crawler("157.55.39.1", "msnbot-157-55-39-1.search.msn.com"),
        );

        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("66.249.66.1")).await,
            Verification::Verified
        );
        assert_eq!(
            verifier
                .verify(Crawler::Googlebot, ip("2001:4860:4801:10::1"))
                .await,
            Verification::Verified,
            "AAAA for an IPv6 peer"
        );
        assert_eq!(
            verifier
                .verify(Crawler::Googlebot, ip("::ffff:66.249.66.1"))
                .await,
            Verification::Verified,
            "an IPv4-mapped peer is its IPv4 address"
        );
        assert_eq!(
            verifier.verify(Crawler::Bingbot, ip("157.55.39.1")).await,
            Verification::Verified
        );
        // A Bing address does not pass as Googlebot, nor the other way.
        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("157.55.39.1")).await,
            Verification::NotCrawlerName
        );
        assert_eq!(
            verifier.verify(Crawler::Bingbot, ip("66.249.66.1")).await,
            Verification::NotCrawlerName
        );
    }

    #[tokio::test]
    async fn a_crawler_name_in_a_reverse_zone_the_attacker_owns_is_refused() {
        let resolver = FakeResolver::default();
        // The attacker's reverse zone names a real Googlebot host, whose
        // forward zone Google owns and answers with Google's address.
        resolver.reverse.lock().expect("reverse").insert(
            ip("203.0.113.7"),
            Ok(vec!["crawl-66-249-66-1.googlebot.com.".to_owned()]),
        );
        resolver.forward.lock().expect("forward").insert(
            "crawl-66-249-66-1.googlebot.com".to_owned(),
            vec![ip("66.249.66.1")],
        );
        // A name that only looks like Google's is never looked up forward.
        resolver.reverse.lock().expect("reverse").insert(
            ip("203.0.113.8"),
            Ok(vec!["crawl.evilgooglebot.com.".to_owned()]),
        );
        resolver.forward.lock().expect("forward").insert(
            "crawl.evilgooglebot.com".to_owned(),
            vec![ip("203.0.113.8")],
        );
        let verifier = CrawlerVerifier::new(resolver);

        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("203.0.113.7")).await,
            Verification::ForwardMismatch
        );
        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("203.0.113.8")).await,
            Verification::NotCrawlerName
        );
        assert_eq!(verifier.resolver.lookups(), 3, "2 + 1, no forward for evil");
        assert_eq!(
            verifier
                .verify(Crawler::Googlebot, ip("198.51.100.1"))
                .await,
            Verification::NotCrawlerName,
            "no PTR record"
        );
    }

    #[tokio::test]
    async fn the_forward_lookup_takes_the_ptr_name_in_lowercase_without_the_final_dot() {
        let resolver =
            FakeResolver::default().crawler("66.249.66.1", "crawl-66-249-66-1.googlebot.com");
        resolver.reverse.lock().expect("reverse").insert(
            ip("66.249.66.1"),
            Ok(vec!["CRAWL-66-249-66-1.GoogleBot.COM.".to_owned()]),
        );
        let verifier = CrawlerVerifier::new(resolver);
        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("66.249.66.1")).await,
            Verification::Verified
        );
    }

    #[tokio::test]
    async fn only_the_first_names_of_a_reverse_zone_are_looked_at() {
        let resolver = FakeResolver::default();
        let names = (0..10)
            .map(|n| format!("crawl-{n}.googlebot.com."))
            .collect::<Vec<_>>();
        resolver
            .reverse
            .lock()
            .expect("reverse")
            .insert(ip("203.0.113.9"), Ok(names));
        resolver
            .forward
            .lock()
            .expect("forward")
            .insert("crawl-9.googlebot.com".to_owned(), vec![ip("203.0.113.9")]);
        let verifier = CrawlerVerifier::new(resolver);

        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("203.0.113.9")).await,
            Verification::ForwardMismatch
        );
        assert_eq!(verifier.resolver.lookups(), 1 + MAX_PTR_NAMES);
    }

    #[tokio::test]
    async fn failed_and_slow_lookups_fail_closed_and_are_cached() {
        let resolver = FakeResolver::default();
        resolver
            .reverse
            .lock()
            .expect("reverse")
            .insert(ip("203.0.113.10"), Err(LookupError("SERVFAIL".to_owned())));
        let verifier = CrawlerVerifier::new(resolver);
        assert_eq!(
            verifier
                .verify(Crawler::Googlebot, ip("203.0.113.10"))
                .await,
            Verification::LookupFailed
        );
        assert_eq!(
            verifier
                .verify(Crawler::Googlebot, ip("203.0.113.10"))
                .await,
            Verification::LookupFailed
        );
        assert_eq!(verifier.resolver.lookups(), 1, "the failure was cached");

        let slow = CrawlerVerifier::with_limits(
            FakeResolver {
                slow: Some(Duration::from_millis(500)),
                ..FakeResolver::default()
            }
            .crawler("66.249.66.1", "crawl-66-249-66-1.googlebot.com"),
            VerifierLimits {
                lookup_timeout: Duration::from_millis(50),
                ..VerifierLimits::default()
            },
        );
        let started = Instant::now();
        assert_eq!(
            slow.verify(Crawler::Googlebot, ip("66.249.66.1")).await,
            Verification::LookupFailed
        );
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    #[tokio::test]
    async fn verdicts_are_cached_positive_and_negative_for_their_own_time() {
        let verifier = CrawlerVerifier::with_limits(
            FakeResolver::default().crawler("66.249.66.1", "crawl-66-249-66-1.googlebot.com"),
            VerifierLimits {
                positive_ttl: Duration::from_millis(600),
                negative_ttl: Duration::from_millis(200),
                ..VerifierLimits::default()
            },
        );
        let good = ip("66.249.66.1");
        let bad = ip("203.0.113.11");
        for _ in 0..3 {
            assert!(
                verifier
                    .verify(Crawler::Googlebot, good)
                    .await
                    .is_verified()
            );
            assert!(!verifier.verify(Crawler::Googlebot, bad).await.is_verified());
        }
        // 2 for the crawler, 1 for the other address.
        assert_eq!(verifier.resolver.lookups(), 3);

        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            verifier
                .verify(Crawler::Googlebot, good)
                .await
                .is_verified()
        );
        assert!(!verifier.verify(Crawler::Googlebot, bad).await.is_verified());
        assert_eq!(verifier.resolver.lookups(), 4, "only the negative expired");

        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            verifier
                .verify(Crawler::Googlebot, good)
                .await
                .is_verified()
        );
        assert_eq!(verifier.resolver.lookups(), 6, "the positive expired too");
    }

    #[test]
    fn the_agreed_bounds_are_the_defaults() {
        let limits = VerifierLimits::default();
        assert_eq!(limits.positive_ttl, Duration::from_secs(6 * 3600));
        assert_eq!(limits.negative_ttl, Duration::from_secs(3600));
        assert_eq!(limits.max_cache_entries, 10_000);
        assert_eq!(limits.max_lookups_in_flight, 16);
        assert_eq!(limits.lookup_timeout, Duration::from_secs(2));
    }

    #[tokio::test]
    async fn the_cache_keeps_at_most_its_capacity() {
        let verifier = CrawlerVerifier::with_limits(
            FakeResolver::default(),
            VerifierLimits {
                max_cache_entries: 50,
                ..VerifierLimits::default()
            },
        );
        for n in 0..500_u32 {
            let address = IpAddr::from(std::net::Ipv4Addr::from(0xCB00_7100 + n));
            verifier.verify(Crawler::Googlebot, address).await;
        }
        assert!(verifier.cached().await <= 50);
    }

    #[tokio::test]
    async fn over_the_lookup_bound_a_request_is_refused_and_not_cached() {
        let gate = Arc::new(Notify::new());
        let verifier = Arc::new(CrawlerVerifier::with_limits(
            FakeResolver {
                gate: Some(gate.clone()),
                ..FakeResolver::default()
            }
            .crawler("66.249.66.1", "crawl-66-249-66-1.googlebot.com"),
            VerifierLimits {
                max_lookups_in_flight: 2,
                ..VerifierLimits::default()
            },
        ));
        let running = (1..=2)
            .map(|n| {
                let verifier = verifier.clone();
                tokio::spawn(async move {
                    verifier
                        .verify(Crawler::Googlebot, ip(&format!("203.0.113.{n}")))
                        .await
                })
            })
            .collect::<Vec<_>>();
        while verifier.resolver.lookups() < 2 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("66.249.66.1")).await,
            Verification::Busy
        );
        assert_eq!(verifier.resolver.lookups(), 2, "no lookup over the bound");

        gate.notify_waiters();
        for task in running {
            assert_eq!(task.await.expect("task"), Verification::NotCrawlerName);
        }
        // Busy was not cached: the crawler is checked now.
        let checked = {
            let verifier = verifier.clone();
            tokio::spawn(
                async move { verifier.verify(Crawler::Googlebot, ip("66.249.66.1")).await },
            )
        };
        while !checked.is_finished() {
            gate.notify_waiters();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(checked.await.expect("task"), Verification::Verified);
        assert_eq!(verifier.resolver.lookups(), 4);
    }

    #[tokio::test]
    async fn requests_from_one_address_share_one_check() {
        let gate = Arc::new(Notify::new());
        let verifier = Arc::new(CrawlerVerifier::new(FakeResolver {
            gate: Some(gate.clone()),
            ..FakeResolver::default()
        }));
        let checks = (0..20)
            .map(|_| {
                let verifier = verifier.clone();
                tokio::spawn(async move {
                    verifier
                        .verify(Crawler::Googlebot, ip("203.0.113.12"))
                        .await
                })
            })
            .collect::<Vec<_>>();
        while verifier.resolver.lookups() < 1 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        gate.notify_waiters();
        for check in checks {
            assert_eq!(check.await.expect("task"), Verification::NotCrawlerName);
        }
        assert_eq!(verifier.resolver.lookups(), 1);
    }

    /// The real resolver against public DNS: the Googlebot address of
    /// Google's own verification example, and addresses that are not.
    #[tokio::test]
    #[ignore = "needs the host's DNS resolver and internet access"]
    async fn real_dns_verifies_googlebot_and_nothing_else() {
        let verifier =
            CrawlerVerifier::new(HickoryResolver::from_system_conf().expect("resolv.conf"));
        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("66.249.66.1")).await,
            Verification::Verified
        );
        assert_eq!(
            verifier.verify(Crawler::Bingbot, ip("66.249.66.1")).await,
            Verification::NotCrawlerName
        );
        // dns.google: Google, but not Googlebot.
        assert_eq!(
            verifier.verify(Crawler::Googlebot, ip("8.8.8.8")).await,
            Verification::NotCrawlerName
        );
    }

    #[test]
    fn unverified_peers_are_logged_by_network_only() {
        assert_eq!(loggable_peer(ip("203.0.113.77"), false), "203.0.113.0/24");
        assert_eq!(
            loggable_peer(ip("2001:db8:1:2::7"), false),
            "2001:db8:1::/48"
        );
        assert_eq!(loggable_peer(ip("66.249.66.1"), true), "66.249.66.1");
    }
}
