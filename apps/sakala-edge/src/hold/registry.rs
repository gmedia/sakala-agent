//! Admits holds within the caps, and runs one wake loop and one node check
//! loop per project while it has holds.
//!
//! A crawler request is first verified ([`super::crawler`]); one that does
//! not pass is released at once without a wake and never counts toward a
//! cap. A verified one is admitted like a navigation, with one more cap.
//!
//! Admission, in this order:
//! 1. a project that is cooling down is released without a wake;
//! 2. when every hold slot is taken, the request is released, but the project
//!    is still asked to wake, at most once per [`WAKE_REPEAT`];
//! 3. when the project's slots are taken, the request is released;
//! 4. when a crawler request finds [`MAX_CRAWLER_HOLDS_PER_PROJECT`] crawler
//!    requests of the project held, it is released.
//!
//! A hold lasts at most the hold timeout from when the handler got the
//! request, the time its verification took included.
//!
//! The first hold of a project starts its loops: a wake at once and then every
//! [`WAKE_REPEAT`], and a check of every node every [`PROBE_INTERVAL`]. The
//! project is ready once no node answers with the waking page. Every hold
//! ends with ready, its own timeout, a refused wake, or shutdown, and the
//! handler answers 204 whatever the reason. A timeout or a refused wake
//! starts a [`COOLDOWN`].

use std::{
    collections::HashMap,
    fmt,
    future::Future,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::{
    sync::watch,
    time::{Instant, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use super::{
    COOLDOWN, HoldKind, HoldLimits, HoldTarget, MAX_CRAWLER_HOLDS_PER_PROJECT, Outcome,
    PROBE_INTERVAL, WAKE_REPEAT, WakeUrlTemplate,
    crawler::{Crawler, CrawlerVerifier, HickoryResolver, Resolver, Verification, loggable_peer},
    probe::Prober,
    wake::{WakeAnswer, Waker},
};

/// What the registry needs from the outside: a wake request and a node check.
/// A trait so the registry's timing can be tested on a paused clock.
pub trait HoldBackend: Send + Sync + 'static {
    /// Whether a wake URL is configured. Without one, projects are held and
    /// checked but never woken.
    fn wakes(&self) -> bool;
    fn wake(&self, project_id: Uuid, label: &str) -> impl Future<Output = WakeAnswer> + Send;
    /// Whether any of `upstreams` still answers `host` with the waking page.
    fn any_waking(&self, host: &str, upstreams: &[SocketAddr])
    -> impl Future<Output = bool> + Send;
    /// Whether crawler requests are verified and held. Without it, the
    /// handler takes every request for a navigation.
    fn holds_crawlers(&self) -> bool;
    /// Whether `peer` is `crawler`.
    fn verify_crawler(
        &self,
        crawler: Crawler,
        peer: IpAddr,
    ) -> impl Future<Output = Verification> + Send;
}

/// The real backend: the public wake endpoint, `HEAD` checks of the nodes,
/// and, when crawlers are held, DNS verification through `R`.
pub struct HttpBackend<R = HickoryResolver> {
    waker: Option<Waker>,
    prober: Prober,
    crawlers: Option<CrawlerVerifier<R>>,
}

impl<R> fmt::Debug for HttpBackend<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpBackend")
            .field("waker", &self.waker)
            .field("crawlers", &self.crawlers)
            .finish_non_exhaustive()
    }
}

impl HttpBackend {
    /// A backend that holds navigations only.
    pub fn new(wake_url: Option<WakeUrlTemplate>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            waker: wake_url.map(Waker::new).transpose()?,
            prober: Prober::new()?,
            crawlers: None,
        })
    }
}

impl<R> HttpBackend<R> {
    /// The same backend, holding crawlers `verifier` verified as well.
    #[must_use]
    pub fn with_crawlers<S: Resolver>(self, verifier: CrawlerVerifier<S>) -> HttpBackend<S> {
        HttpBackend {
            waker: self.waker,
            prober: self.prober,
            crawlers: Some(verifier),
        }
    }
}

impl<R: Resolver> HoldBackend for HttpBackend<R> {
    fn wakes(&self) -> bool {
        self.waker.is_some()
    }

    async fn wake(&self, project_id: Uuid, label: &str) -> WakeAnswer {
        match &self.waker {
            Some(waker) => waker.wake(project_id, label).await,
            None => WakeAnswer::Accepted,
        }
    }

    async fn any_waking(&self, host: &str, upstreams: &[SocketAddr]) -> bool {
        self.prober.any_waking(host, upstreams).await
    }

    fn holds_crawlers(&self) -> bool {
        self.crawlers.is_some()
    }

    async fn verify_crawler(&self, crawler: Crawler, peer: IpAddr) -> Verification {
        match &self.crawlers {
            Some(verifier) => verifier.verify(crawler, peer).await,
            // Never asked: the handler only reads the kind when crawlers are
            // held. Fails closed all the same.
            None => Verification::NoCrawler,
        }
    }
}

/// Where a project with holds stands. Holds wait for anything but `Waiting`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Waiting,
    Ready,
    CannotWake,
}

struct Project {
    holds: usize,
    /// Of [`Self::holds`], the verified crawler requests.
    crawler_holds: usize,
    phase: watch::Sender<Phase>,
    /// Stops the project's loops once it has no hold left.
    stop: CancellationToken,
}

#[derive(Default)]
struct State {
    total: usize,
    projects: HashMap<Uuid, Project>,
    /// Until when each project is not held.
    cooldowns: HashMap<Uuid, Instant>,
    /// When each project was last asked to wake, by its wake loop or from
    /// over the total cap, for the last [`WAKE_REPEAT`]. A new wake loop, or
    /// a wake from over the cap, waits until that is [`WAKE_REPEAT`] ago, so a
    /// client that opens and drops navigations over and over cannot make Edge
    /// ask more often than the loop of one project would.
    last_wakes: HashMap<Uuid, Instant>,
}

struct Inner<B> {
    backend: B,
    limits: HoldLimits,
    shutdown: CancellationToken,
    state: Mutex<State>,
    /// A wake URL that cannot be used is logged as a warning once, not per
    /// project.
    unusable_warned: AtomicBool,
}

impl<B> Inner<B> {
    fn state(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding the lock; a poisoned lock still holds
        // consistent counters.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn cool_down(&self, project_id: Uuid) {
        self.state()
            .cooldowns
            .insert(project_id, Instant::now() + COOLDOWN);
    }

    /// Whether `answer` releases every hold of the project, which then cools
    /// down.
    fn releases(&self, project_id: Uuid, answer: WakeAnswer) -> bool {
        match answer {
            WakeAnswer::Accepted | WakeAnswer::Retry => false,
            WakeAnswer::Refused => {
                self.cool_down(project_id);
                true
            }
            WakeAnswer::Unusable(status) => {
                if !self.unusable_warned.swap(true, Ordering::Relaxed) {
                    warn!(
                        %project_id,
                        status = status.as_u16(),
                        "the wake URL refused Edge; check SAKALA_EDGE_HOLD_WAKE_URL and what is in front of the API"
                    );
                }
                self.cool_down(project_id);
                true
            }
        }
    }

    fn release(&self, project_id: Uuid, crawler: bool) {
        let mut state = self.state();
        state.total = state.total.saturating_sub(1);
        let empty = state.projects.get_mut(&project_id).is_some_and(|project| {
            project.holds = project.holds.saturating_sub(1);
            if crawler {
                project.crawler_holds = project.crawler_holds.saturating_sub(1);
            }
            project.holds == 0
        });
        if empty && let Some(project) = state.projects.remove(&project_id) {
            project.stop.cancel();
        }
    }
}

/// Writes the one `hold released` line of a hold when it ends, also when
/// Caddy hangs up first and the request future is dropped mid-hold, which
/// is logged as [`Outcome::Cancelled`]. A crawler request also logs the
/// crawler, whether it was verified and how, and its peer: the address when
/// verified, only its network otherwise.
struct ReleaseLog<'a> {
    project_id: Option<Uuid>,
    host: &'a str,
    kind: HoldKind,
    verification: Option<Verification>,
    started: Instant,
    outcome: Option<Outcome>,
}

impl Drop for ReleaseLog<'_> {
    fn drop(&mut self) {
        let (crawler, peer) = match self.kind {
            HoldKind::Navigation => (None, None),
            HoldKind::Crawler { crawler, peer } => (crawler, peer),
        };
        let verified = self.verification.map(Verification::is_verified);
        info!(
            project_id = self.project_id.map(tracing::field::display),
            host = self.host,
            kind = self.kind.as_str(),
            crawler = crawler.map(Crawler::as_str),
            verified,
            verification = self.verification.map(Verification::as_str),
            peer = peer.map(|peer| loggable_peer(peer, verified == Some(true))),
            outcome = self.outcome.unwrap_or(Outcome::Cancelled).as_str(),
            waited_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "hold released"
        );
    }
}

/// One admitted hold. Dropping it frees its slot, also when Caddy hangs up
/// first and the request future is dropped.
struct HoldGuard<B> {
    inner: Arc<Inner<B>>,
    project_id: Uuid,
    crawler: bool,
}

impl<B> Drop for HoldGuard<B> {
    fn drop(&mut self) {
        self.inner.release(self.project_id, self.crawler);
    }
}

enum Admission<B> {
    Released(Outcome),
    Held(HoldGuard<B>, watch::Receiver<Phase>),
}

pub struct Registry<B> {
    inner: Arc<Inner<B>>,
}

impl<B> Clone for Registry<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B: HoldBackend> Registry<B> {
    /// Every hold is released with [`Outcome::Shutdown`] once `shutdown` is
    /// cancelled.
    #[must_use]
    pub fn new(backend: B, limits: HoldLimits, shutdown: CancellationToken) -> Self {
        Self {
            inner: Arc::new(Inner {
                backend,
                limits,
                shutdown,
                state: Mutex::new(State::default()),
                unusable_warned: AtomicBool::new(false),
            }),
        }
    }

    #[must_use]
    pub fn limits(&self) -> HoldLimits {
        self.inner.limits
    }

    #[must_use]
    pub fn backend(&self) -> &B {
        &self.inner.backend
    }

    /// Holds now, for monitoring and tests.
    #[must_use]
    pub fn held(&self) -> usize {
        self.inner.state().total
    }

    /// Holds one navigation to `host` until its project is ready or the hold
    /// ends otherwise, and logs one line with the outcome. `target` is the
    /// host's entry in the served table, `None` for an unknown host.
    pub async fn hold(&self, host: &str, target: Option<&HoldTarget>) -> Outcome {
        self.hold_as(host, target, HoldKind::Navigation).await
    }

    /// [`Self::hold`] for a request of `kind`. A crawler request of a known
    /// host is verified first, and released at once unless it passes.
    pub async fn hold_as(
        &self,
        host: &str,
        target: Option<&HoldTarget>,
        kind: HoldKind,
    ) -> Outcome {
        let started = Instant::now();
        let mut log = ReleaseLog {
            project_id: target.map(|target| target.project_id),
            host,
            kind,
            verification: None,
            started,
            outcome: None,
        };
        let deadline = started + self.inner.limits.timeout;
        let outcome = match target {
            None => Outcome::UnknownHost,
            Some(target) => {
                let verified = match kind {
                    HoldKind::Navigation => true,
                    HoldKind::Crawler { crawler, peer } => {
                        // A check that outlives the hold fails closed, so a
                        // slow resolver never admits a hold that is already
                        // over and starts a cooldown for nothing.
                        let verification =
                            tokio::time::timeout_at(deadline, self.verify(crawler, peer))
                                .await
                                .unwrap_or(Verification::LookupFailed);
                        log.verification = Some(verification);
                        verification.is_verified()
                    }
                };
                if verified {
                    let crawler = matches!(kind, HoldKind::Crawler { .. });
                    match self.admit(host, target, crawler) {
                        Admission::Released(outcome) => outcome,
                        Admission::Held(guard, phase) => self.wait(guard, phase, deadline).await,
                    }
                } else {
                    Outcome::CrawlerUnverified
                }
            }
        };
        log.outcome = Some(outcome);
        outcome
    }

    async fn verify(&self, crawler: Option<Crawler>, peer: Option<IpAddr>) -> Verification {
        match (crawler, peer) {
            (None, _) => Verification::NoCrawler,
            (_, None) => Verification::NoPeer,
            (Some(crawler), Some(peer)) => self.inner.backend.verify_crawler(crawler, peer).await,
        }
    }

    fn admit(&self, host: &str, target: &HoldTarget, crawler: bool) -> Admission<B> {
        let inner = &self.inner;
        let project_id = target.project_id;
        let label = match (inner.backend.wakes(), &target.label) {
            (true, None) => return Admission::Released(Outcome::NoWakeTarget),
            (true, Some(label)) => Some(label.clone()),
            (false, _) => None,
        };
        let mut state = inner.state();
        let now = Instant::now();
        state.cooldowns.retain(|_, until| *until > now);
        state
            .last_wakes
            .retain(|_, at| now.duration_since(*at) < WAKE_REPEAT);
        if state.cooldowns.contains_key(&project_id) {
            return Admission::Released(Outcome::Cooldown);
        }
        if state.total >= inner.limits.max_total {
            if let Some(label) = label
                && !state.projects.contains_key(&project_id)
                && !state.last_wakes.contains_key(&project_id)
            {
                state.last_wakes.insert(project_id, now);
                self.spawn_lone_wake(project_id, label);
            }
            return Admission::Released(Outcome::OverTotalCap);
        }
        // The first wake of a new loop: now, or once the last one is
        // WAKE_REPEAT ago.
        let first_wake = state
            .last_wakes
            .get(&project_id)
            .map_or(now, |at| *at + WAKE_REPEAT);
        let project = state
            .projects
            .entry(project_id)
            .or_insert_with(|| self.start_project(host, target, label, first_wake));
        if project.holds >= inner.limits.max_per_project {
            return Admission::Released(Outcome::OverProjectCap);
        }
        if crawler && project.crawler_holds >= MAX_CRAWLER_HOLDS_PER_PROJECT {
            return Admission::Released(Outcome::OverCrawlerCap);
        }
        project.holds += 1;
        if crawler {
            project.crawler_holds += 1;
        }
        let phase = project.phase.subscribe();
        state.total += 1;
        Admission::Held(
            HoldGuard {
                inner: inner.clone(),
                project_id,
                crawler,
            },
            phase,
        )
    }

    async fn wait(
        &self,
        guard: HoldGuard<B>,
        mut phase: watch::Receiver<Phase>,
        deadline: Instant,
    ) -> Outcome {
        let project_id = guard.project_id;
        let outcome = tokio::select! {
            biased;
            () = self.inner.shutdown.cancelled() => Outcome::Shutdown,
            result = phase.wait_for(|phase| *phase != Phase::Waiting) => {
                match result.map(|phase| *phase) {
                    Ok(Phase::Ready) => Outcome::Ready,
                    Ok(Phase::CannotWake) => Outcome::CannotWake,
                    // The project's sender lives as long as this hold's slot.
                    Ok(Phase::Waiting) | Err(_) => Outcome::Shutdown,
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                self.inner.cool_down(project_id);
                Outcome::Timeout
            }
        };
        drop(guard);
        outcome
    }

    /// The entry of a project's first hold, with its loops started.
    fn start_project(
        &self,
        host: &str,
        target: &HoldTarget,
        label: Option<String>,
        first_wake: Instant,
    ) -> Project {
        let (phase, _) = watch::channel(Phase::Waiting);
        let stop = self.inner.shutdown.child_token();
        if let Some(label) = label {
            tokio::spawn(wake_loop(
                self.inner.clone(),
                target.project_id,
                label,
                first_wake,
                phase.clone(),
                stop.clone(),
            ));
        }
        tokio::spawn(probe_loop(
            self.inner.clone(),
            host.to_owned(),
            target.upstreams.clone(),
            phase.clone(),
            stop.clone(),
        ));
        Project {
            holds: 0,
            crawler_holds: 0,
            phase,
            stop,
        }
    }

    /// One wake for a project released over the total cap.
    fn spawn_lone_wake(&self, project_id: Uuid, label: String) {
        let inner = self.inner.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = inner.shutdown.cancelled() => {}
                answer = inner.backend.wake(project_id, &label) => {
                    inner.releases(project_id, answer);
                }
            }
        });
    }
}

/// Asks the project to wake at `first_wake` and every [`WAKE_REPEAT`] after,
/// until it has no hold left. A refused wake releases every hold.
async fn wake_loop<B: HoldBackend>(
    inner: Arc<Inner<B>>,
    project_id: Uuid,
    label: String,
    first_wake: Instant,
    phase: watch::Sender<Phase>,
    stop: CancellationToken,
) {
    let mut repeats = tokio::time::interval_at(first_wake, WAKE_REPEAT);
    repeats.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let answer = tokio::select! {
            () = stop.cancelled() => return,
            answer = async {
                repeats.tick().await;
                inner.state().last_wakes.insert(project_id, Instant::now());
                inner.backend.wake(project_id, &label).await
            } => answer,
        };
        if inner.releases(project_id, answer) {
            phase.send_replace(Phase::CannotWake);
            stop.cancel();
            return;
        }
    }
}

/// Checks the nodes every [`PROBE_INTERVAL`], the first time at once, until
/// none answers with the waking page.
async fn probe_loop<B: HoldBackend>(
    inner: Arc<Inner<B>>,
    host: String,
    upstreams: Vec<SocketAddr>,
    phase: watch::Sender<Phase>,
    stop: CancellationToken,
) {
    let mut probes = tokio::time::interval(PROBE_INTERVAL);
    probes.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let waking = tokio::select! {
            () = stop.cancelled() => return,
            waking = async {
                probes.tick().await;
                inner.backend.any_waking(&host, &upstreams).await
            } => waking,
        };
        if !waking {
            phase.send_replace(Phase::Ready);
            stop.cancel();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::atomic::AtomicUsize, time::Duration};

    use tokio::task::JoinHandle;

    use super::*;

    const HOST: &str = "blog.sakala.app";

    /// Answers wakes from a queue, then `Accepted`; the nodes answer with the
    /// waking page while `waking` is set. Verifies the crawler peers in
    /// `crawlers`, taking `verify_delay` for each.
    #[derive(Default)]
    struct FakeBackend {
        no_wake_url: bool,
        answers: Mutex<VecDeque<WakeAnswer>>,
        wake_calls: AtomicUsize,
        waking: AtomicBool,
        crawlers: Vec<IpAddr>,
        verify_delay: Duration,
        verify_calls: AtomicUsize,
    }

    impl FakeBackend {
        fn sleeping() -> Self {
            Self {
                waking: AtomicBool::new(true),
                ..Self::default()
            }
        }

        fn answering(answers: &[WakeAnswer]) -> Self {
            Self {
                answers: Mutex::new(answers.iter().copied().collect()),
                ..Self::sleeping()
            }
        }

        fn wakes(&self) -> usize {
            self.wake_calls.load(Ordering::SeqCst)
        }

        fn wake_up(&self) {
            self.waking.store(false, Ordering::SeqCst);
        }
    }

    impl HoldBackend for FakeBackend {
        fn wakes(&self) -> bool {
            !self.no_wake_url
        }

        async fn wake(&self, _project_id: Uuid, _label: &str) -> WakeAnswer {
            self.wake_calls.fetch_add(1, Ordering::SeqCst);
            self.answers
                .lock()
                .expect("answers")
                .pop_front()
                .unwrap_or(WakeAnswer::Accepted)
        }

        async fn any_waking(&self, _host: &str, _upstreams: &[SocketAddr]) -> bool {
            self.waking.load(Ordering::SeqCst)
        }

        fn holds_crawlers(&self) -> bool {
            true
        }

        async fn verify_crawler(&self, _crawler: Crawler, peer: IpAddr) -> Verification {
            self.verify_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.verify_delay).await;
            if self.crawlers.contains(&peer) {
                Verification::Verified
            } else {
                Verification::NotCrawlerName
            }
        }
    }

    const CRAWLER_PEER: &str = "66.249.66.1";

    fn crawler_backend() -> FakeBackend {
        FakeBackend {
            crawlers: vec![CRAWLER_PEER.parse().expect("ip")],
            ..FakeBackend::sleeping()
        }
    }

    fn crawler(peer: &str) -> HoldKind {
        HoldKind::Crawler {
            crawler: Some(Crawler::Googlebot),
            peer: Some(peer.parse().expect("ip")),
        }
    }

    fn spawn_crawler(
        registry: &Registry<FakeBackend>,
        project: u128,
        peer: &'static str,
    ) -> JoinHandle<Outcome> {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .hold_as(HOST, Some(&target(project)), crawler(peer))
                .await
        })
    }

    #[tokio::test(start_paused = true)]
    async fn an_unverified_crawler_is_released_at_once_without_a_wake() {
        let registry = registry(crawler_backend(), HoldLimits::default());
        let started = Instant::now();

        for kind in [
            crawler("203.0.113.7"),
            HoldKind::Crawler {
                crawler: None,
                peer: Some(CRAWLER_PEER.parse().expect("ip")),
            },
            HoldKind::Crawler {
                crawler: Some(Crawler::Bingbot),
                peer: None,
            },
        ] {
            assert_eq!(
                registry.hold_as(HOST, Some(&target(1)), kind).await,
                Outcome::CrawlerUnverified,
                "{kind:?}"
            );
        }
        settle().await;
        assert_eq!(started.elapsed(), Duration::from_millis(1));
        assert_eq!(registry.backend().wakes(), 0);
        assert_eq!(registry.held(), 0);
        assert!(registry.inner.state().projects.is_empty());
        // Only the request with both a crawler and a peer was looked up.
        assert_eq!(registry.backend().verify_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_host_is_not_verified() {
        let registry = registry(crawler_backend(), HoldLimits::default());
        assert_eq!(
            registry.hold_as(HOST, None, crawler(CRAWLER_PEER)).await,
            Outcome::UnknownHost
        );
        assert_eq!(registry.backend().verify_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_verified_crawler_is_held_and_wakes_the_project_like_a_navigation() {
        let registry = registry(crawler_backend(), HoldLimits::default());
        let held = spawn_crawler(&registry, 1, CRAWLER_PEER);
        let navigation = spawn_hold(&registry, 1);
        settle().await;
        assert_eq!(registry.held(), 2);
        assert_eq!(registry.backend().wakes(), 1, "one wake loop for both");

        registry.backend().wake_up();
        assert_eq!(outcome(held).await, Outcome::Ready);
        assert_eq!(outcome(navigation).await, Outcome::Ready);
        assert_eq!(registry.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn crawler_holds_have_their_own_cap_inside_the_project_cap() {
        let registry = registry(
            crawler_backend(),
            HoldLimits {
                max_per_project: MAX_CRAWLER_HOLDS_PER_PROJECT + 2,
                ..HoldLimits::default()
            },
        );
        let crawlers = (0..MAX_CRAWLER_HOLDS_PER_PROJECT)
            .map(|_| spawn_crawler(&registry, 1, CRAWLER_PEER))
            .collect::<Vec<_>>();
        settle().await;
        assert_eq!(
            registry
                .hold_as(HOST, Some(&target(1)), crawler(CRAWLER_PEER))
                .await,
            Outcome::OverCrawlerCap
        );
        // Another project has its own crawler slots.
        let other = spawn_crawler(&registry, 2, CRAWLER_PEER);
        // Navigations take the project slots that are left.
        let navigations = [spawn_hold(&registry, 1), spawn_hold(&registry, 1)];
        settle().await;
        assert_eq!(registry.held(), MAX_CRAWLER_HOLDS_PER_PROJECT + 3);
        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::OverProjectCap
        );

        // A crawler slot is free again once a crawler hold ends.
        crawlers[0].abort();
        settle().await;
        let again = spawn_crawler(&registry, 1, CRAWLER_PEER);
        settle().await;
        assert_eq!(registry.held(), MAX_CRAWLER_HOLDS_PER_PROJECT + 3);

        registry.backend().wake_up();
        for handle in crawlers
            .into_iter()
            .skip(1)
            .chain([other, again])
            .chain(navigations)
        {
            assert_eq!(outcome(handle).await, Outcome::Ready);
        }
        assert_eq!(registry.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_verification_that_outlives_the_hold_fails_closed_without_a_cooldown() {
        let registry = registry(
            FakeBackend {
                verify_delay: HoldLimits::default().timeout + Duration::from_secs(5),
                ..crawler_backend()
            },
            HoldLimits::default(),
        );
        let started = Instant::now();

        assert_eq!(
            registry
                .hold_as(HOST, Some(&target(1)), crawler(CRAWLER_PEER))
                .await,
            Outcome::CrawlerUnverified
        );
        assert_eq!(started.elapsed(), HoldLimits::default().timeout);
        assert_eq!(registry.backend().wakes(), 0);
        // No cooldown: a navigation is held right after.
        let navigation = spawn_hold(&registry, 1);
        settle().await;
        assert_eq!(registry.held(), 1);
        registry.backend().wake_up();
        assert_eq!(outcome(navigation).await, Outcome::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn a_crawler_hold_ends_at_the_timeout_counted_from_the_request() {
        let registry = registry(
            FakeBackend {
                verify_delay: Duration::from_secs(2),
                ..crawler_backend()
            },
            HoldLimits::default(),
        );
        let started = Instant::now();

        assert_eq!(
            registry
                .hold_as(HOST, Some(&target(1)), crawler(CRAWLER_PEER))
                .await,
            Outcome::Timeout
        );
        assert_eq!(started.elapsed(), HoldLimits::default().timeout);
        // The cooldown holds for crawlers too.
        assert_eq!(
            registry
                .hold_as(HOST, Some(&target(1)), crawler(CRAWLER_PEER))
                .await,
            Outcome::Cooldown
        );
    }

    fn target(project: u128) -> HoldTarget {
        HoldTarget {
            project_id: Uuid::from_u128(project),
            label: Some(format!("project-{project}")),
            upstreams: vec!["10.0.0.1:8180".parse().expect("address")],
        }
    }

    fn registry(backend: FakeBackend, limits: HoldLimits) -> Registry<FakeBackend> {
        Registry::new(backend, limits, CancellationToken::new())
    }

    fn spawn_hold(registry: &Registry<FakeBackend>, project: u128) -> JoinHandle<Outcome> {
        let registry = registry.clone();
        tokio::spawn(async move { registry.hold(HOST, Some(&target(project))).await })
    }

    /// Lets spawned holds reach their wait without moving the clock far.
    async fn settle() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn outcome(handle: JoinHandle<Outcome>) -> Outcome {
        handle.await.expect("hold task")
    }

    #[tokio::test(start_paused = true)]
    async fn caps_release_over_the_project_and_the_total_limit() {
        let registry = registry(
            FakeBackend::sleeping(),
            HoldLimits {
                max_per_project: 2,
                max_total: 3,
                ..HoldLimits::default()
            },
        );
        let held = [spawn_hold(&registry, 1), spawn_hold(&registry, 1)];
        settle().await;
        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::OverProjectCap
        );
        let held_b = spawn_hold(&registry, 2);
        settle().await;
        assert_eq!(registry.held(), 3);
        assert_eq!(
            registry.hold(HOST, Some(&target(2))).await,
            Outcome::OverTotalCap
        );

        registry.backend().wake_up();
        for handle in held.into_iter().chain([held_b]) {
            assert_eq!(outcome(handle).await, Outcome::Ready);
        }
        assert_eq!(registry.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn over_the_total_cap_a_project_is_still_woken_once_per_interval() {
        let registry = registry(
            FakeBackend::sleeping(),
            HoldLimits {
                max_per_project: 1,
                max_total: 1,
                ..HoldLimits::default()
            },
        );
        let _held = spawn_hold(&registry, 1);
        settle().await;
        let wakes = registry.backend().wakes();

        assert_eq!(
            registry.hold(HOST, Some(&target(2))).await,
            Outcome::OverTotalCap
        );
        assert_eq!(
            registry.hold(HOST, Some(&target(2))).await,
            Outcome::OverTotalCap
        );
        settle().await;
        assert_eq!(registry.backend().wakes(), wakes + 1, "deduplicated");

        tokio::time::sleep(WAKE_REPEAT).await;
        let wakes = registry.backend().wakes();
        assert_eq!(
            registry.hold(HOST, Some(&target(2))).await,
            Outcome::OverTotalCap
        );
        settle().await;
        assert_eq!(registry.backend().wakes(), wakes + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_hold_that_runs_out_starts_the_cooldown() {
        let registry = registry(FakeBackend::sleeping(), HoldLimits::default());
        let started = Instant::now();

        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::Timeout
        );
        assert_eq!(started.elapsed(), HoldLimits::default().timeout);
        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::Cooldown
        );
        // Another project is not affected.
        let other = spawn_hold(&registry, 2);
        settle().await;
        assert_eq!(registry.held(), 1);

        tokio::time::sleep(COOLDOWN).await;
        assert_eq!(outcome(other).await, Outcome::Timeout);
        let again = spawn_hold(&registry, 1);
        settle().await;
        assert_eq!(registry.held(), 1, "held again after the cooldown");
        registry.backend().wake_up();
        assert_eq!(outcome(again).await, Outcome::Ready);
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_wake_releases_every_hold_and_cools_down() {
        let registry = registry(
            FakeBackend::answering(&[WakeAnswer::Refused]),
            HoldLimits::default(),
        );
        let first = spawn_hold(&registry, 1);
        let second = spawn_hold(&registry, 1);

        assert_eq!(outcome(first).await, Outcome::CannotWake);
        assert_eq!(outcome(second).await, Outcome::CannotWake);
        assert_eq!(registry.backend().wakes(), 1);
        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::Cooldown
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_url_answering_404_releases_and_cools_down() {
        let registry = registry(
            FakeBackend::answering(&[WakeAnswer::Unusable(reqwest::StatusCode::NOT_FOUND)]),
            HoldLimits::default(),
        );

        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::CannotWake
        );
        assert!(registry.inner.unusable_warned.load(Ordering::Relaxed));
        assert_eq!(
            registry.hold(HOST, Some(&target(1))).await,
            Outcome::Cooldown
        );
    }

    #[tokio::test(start_paused = true)]
    async fn holds_of_a_project_share_one_wake_loop_that_repeats() {
        let registry = registry(
            FakeBackend::answering(&[WakeAnswer::Retry, WakeAnswer::Accepted]),
            HoldLimits {
                timeout: Duration::from_secs(40),
                ..HoldLimits::default()
            },
        );
        let holds = [
            spawn_hold(&registry, 1),
            spawn_hold(&registry, 1),
            spawn_hold(&registry, 1),
        ];
        settle().await;
        assert_eq!(registry.backend().wakes(), 1);

        for handle in holds {
            assert_eq!(outcome(handle).await, Outcome::Timeout);
        }
        // At 0, 15, and 30 seconds, for three holds.
        assert_eq!(registry.backend().wakes(), 3);
        tokio::time::sleep(WAKE_REPEAT).await;
        assert_eq!(
            registry.backend().wakes(),
            3,
            "the loop stopped with the holds"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn holds_dropped_and_sent_again_never_wake_more_often_than_one_loop() {
        let registry = registry(FakeBackend::sleeping(), HoldLimits::default());
        for _ in 0..5 {
            let hold = spawn_hold(&registry, 1);
            settle().await;
            hold.abort();
            let _ = hold.await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(registry.held(), 0);
        assert_eq!(registry.backend().wakes(), 1, "one wake in the first 15 s");

        // A hold that stays gets the next wake once the last is 15 s ago.
        let hold = spawn_hold(&registry, 1);
        settle().await;
        assert_eq!(registry.backend().wakes(), 1);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(registry.backend().wakes(), 2);
        hold.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_check_without_the_marker_releases_at_once() {
        let backend = FakeBackend::default();
        let registry = registry(backend, HoldLimits::default());
        let started = Instant::now();

        assert_eq!(registry.hold(HOST, Some(&target(1))).await, Outcome::Ready);
        assert!(
            started.elapsed() < PROBE_INTERVAL,
            "{:?}",
            started.elapsed()
        );
        assert_eq!(registry.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_hold_is_released_when_the_project_wakes() {
        let registry = registry(FakeBackend::sleeping(), HoldLimits::default());
        let hold = spawn_hold(&registry, 1);
        tokio::time::sleep(Duration::from_secs(7)).await;
        registry.backend().wake_up();
        let woke = Instant::now();

        assert_eq!(outcome(hold).await, Outcome::Ready);
        assert!(woke.elapsed() <= PROBE_INTERVAL, "{:?}", woke.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_releases_every_hold() {
        let shutdown = CancellationToken::new();
        let registry = Registry::new(
            FakeBackend::sleeping(),
            HoldLimits::default(),
            shutdown.clone(),
        );
        let holds = [spawn_hold(&registry, 1), spawn_hold(&registry, 2)];
        settle().await;

        shutdown.cancel();
        for handle in holds {
            assert_eq!(outcome(handle).await, Outcome::Shutdown);
        }
        assert_eq!(registry.held(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_hosts_and_projects_without_a_label_are_not_held() {
        let registry = registry(FakeBackend::sleeping(), HoldLimits::default());
        assert_eq!(registry.hold(HOST, None).await, Outcome::UnknownHost);
        let unlabelled = HoldTarget {
            label: None,
            ..target(1)
        };
        assert_eq!(
            registry.hold(HOST, Some(&unlabelled)).await,
            Outcome::NoWakeTarget
        );
        assert_eq!(registry.backend().wakes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_wake_url_projects_are_held_but_not_woken() {
        let registry = registry(
            FakeBackend {
                no_wake_url: true,
                ..FakeBackend::sleeping()
            },
            HoldLimits::default(),
        );
        let unlabelled = HoldTarget {
            label: None,
            ..target(1)
        };
        let hold = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.hold(HOST, Some(&unlabelled)).await })
        };
        tokio::time::sleep(Duration::from_secs(3)).await;
        registry.backend().wake_up();

        assert_eq!(outcome(hold).await, Outcome::Ready);
        assert_eq!(registry.backend().wakes(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_request_frees_its_slot() {
        let registry = registry(FakeBackend::sleeping(), HoldLimits::default());
        let hold = spawn_hold(&registry, 1);
        settle().await;
        assert_eq!(registry.held(), 1);

        hold.abort();
        let _ = hold.await;
        assert_eq!(registry.held(), 0);
        assert!(registry.inner.state().projects.is_empty());
    }
}
