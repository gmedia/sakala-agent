use std::sync::Arc;

use anyhow::Context;
use sakala_agent_runtime::TokioProcessRunner;
use sakala_edge::{
    caddy::{COMMAND_TIMEOUT, CaddyControl},
    config,
    files::EdgeFiles,
    hold::{
        HoldIndex,
        crawler::{
            CrawlerVerifier, HickoryResolver, MAX_CACHE_ENTRIES, MAX_LOOKUPS_IN_FLIGHT,
            NEGATIVE_TTL, POSITIVE_TTL,
        },
        registry::{HttpBackend, Registry},
        server::HoldListener,
    },
    source::RouteSource,
    sync::EdgeSync,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = config::load()?;
    init_telemetry(&config.log_level)?;

    let source = RouteSource::new(&config.api_url, config.token.clone())
        .context("failed to build the HTTP client")?;
    info!(
        url = %source.url(),
        state_dir = %config.state_dir.display(),
        custom_domains_file = %config.custom_domains_file.display(),
        custom_domain_forbidden_zones = %config.policy.forbidden_zones,
        domain_suffixes = %config.policy.domain_suffixes,
        upstream_networks = %config.policy.upstreams,
        poll_interval_seconds = config.timing.poll_interval.as_secs(),
        "starting sakala-edge"
    );
    let caddy = CaddyControl::new(
        Arc::new(TokioProcessRunner::new(COMMAND_TIMEOUT)),
        config.validate_command,
        config.reload_command,
    );
    let mut sync = EdgeSync::new(
        source,
        config.policy,
        caddy,
        EdgeFiles::new(config.state_dir).with_custom_domains_path(config.custom_domains_file),
        config.timing,
    );

    let shutdown = CancellationToken::new();
    let mut hold_worker = None;
    if let Some(hold) = config.hold {
        info!(
            socket = %hold.socket.display(),
            wake_url = hold.wake_url.as_ref().map(tracing::field::display),
            timeout_seconds = hold.limits.timeout.as_secs(),
            max_per_project = hold.limits.max_per_project,
            max_total = hold.limits.max_total,
            crawlers = hold.crawlers,
            "holding navigations to waking projects"
        );
        if hold.wake_url.is_none() {
            warn!(
                "{} is not set: navigations are held until the nodes answer, but nothing wakes the project",
                config::HOLD_WAKE_URL
            );
        }
        // Bound before the first sync renders routes that point at it.
        let listener = HoldListener::bind(&hold.socket).with_context(|| {
            format!(
                "failed to listen on the hold socket {}",
                hold.socket.display()
            )
        })?;
        let (index, served) = watch::channel(HoldIndex::default());
        sync = sync.with_hold(hold.render(), index);
        let mut backend =
            HttpBackend::new(hold.wake_url).context("failed to build the hold HTTP client")?;
        if hold.crawlers {
            let resolver = HickoryResolver::from_system_conf()
                .context("failed to read the host's DNS configuration for crawler checks")?;
            info!(
                positive_cache_seconds = POSITIVE_TTL.as_secs(),
                negative_cache_seconds = NEGATIVE_TTL.as_secs(),
                max_cache_entries = MAX_CACHE_ENTRIES,
                max_lookups_in_flight = MAX_LOOKUPS_IN_FLIGHT,
                "holding Googlebot and bingbot requests that pass reverse and forward DNS"
            );
            backend = backend.with_crawlers(CrawlerVerifier::new(resolver));
        }
        let registry = Registry::new(backend, hold.limits, shutdown.clone());
        hold_worker = Some(tokio::spawn(listener.serve(
            registry,
            served,
            shutdown.clone(),
        )));
    }
    let worker = tokio::spawn(sync.run(shutdown.clone()));
    wait_for_shutdown_signal().await?;
    info!("shutdown signal received");
    shutdown.cancel();
    worker.await.context("route sync task failed")?;
    if let Some(hold_worker) = hold_worker {
        hold_worker.await.context("hold handler task failed")?;
    }
    Ok(())
}

/// systemd stops the service with SIGTERM; a terminal sends SIGINT.
async fn wait_for_shutdown_signal() -> anyhow::Result<()> {
    let mut terminate = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    tokio::select! {
        result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl+C"),
        _ = terminate.recv() => Ok(()),
    }
}

fn init_telemetry(log_level: &str) -> anyhow::Result<()> {
    let filter = EnvFilter::try_new(log_level)
        .with_context(|| format!("invalid {} filter: {log_level}", config::LOG_LEVEL))?;
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize tracing subscriber: {error}"))
}
