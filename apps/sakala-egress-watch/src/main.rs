//! Counts the outbound connections workload containers open on a runtime node
//! and writes the counts for the agent. See `docs/EGRESS_WATCH.md`.

mod bridges;
mod event;
mod kernel;
mod reader;
mod service;
mod window;

use std::path::PathBuf;

use anyhow::{Context, ensure};
use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tracing::info;
use tracing_subscriber::EnvFilter;

use crate::{bridges::Bridges, service::Settings};

const LOG_LEVEL: &str = "SAKALA_EGRESS_WATCH_LOG_LEVEL";

/// Counts outbound connections per container address on a Sakala runtime node.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    /// The `conntrack` program of conntrack-tools.
    #[arg(
        long,
        env = "SAKALA_EGRESS_WATCH_CONNTRACK",
        default_value = "/usr/sbin/conntrack"
    )]
    conntrack: PathBuf,

    /// The summary the agent reads. Its directory must exist.
    #[arg(
        long,
        env = "SAKALA_EGRESS_WATCH_OUTPUT",
        default_value = "/run/sakala-egress-watch/summary.json"
    )]
    output: PathBuf,

    /// Kernel buffer for events that were not read yet, in bytes.
    ///
    /// Events get their time when they are read, so the largest buffer must
    /// drain well within the margin the agent keeps before it names an owner.
    #[arg(
        long,
        env = "SAKALA_EGRESS_WATCH_BUFFER_BYTES",
        default_value_t = 8 * 1_024 * 1_024,
        value_parser = clap::value_parser!(u32).range(262_144..=33_554_432)
    )]
    buffer_bytes: u32,

    #[arg(long, env = LOG_LEVEL, default_value = "info")]
    log_level: String,
}

/// One thread is enough: `conntrack` itself is the busier process.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let filter = EnvFilter::try_new(&cli.log_level)
        .with_context(|| format!("invalid {LOG_LEVEL} filter: {}", cli.log_level))?;
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .try_init()
        .map_err(|error| anyhow::anyhow!("failed to initialize tracing subscriber: {error}"))?;
    for path in [&cli.conntrack, &cli.output] {
        ensure!(
            path.is_absolute(),
            "{} must be an absolute path",
            path.display()
        );
    }

    let mut terminate = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("failed to listen for SIGINT")?;
    info!(
        conntrack = %cli.conntrack.display(),
        output = %cli.output.display(),
        buffer_bytes = cli.buffer_bytes,
        "starting sakala-egress-watch"
    );
    service::run(
        Settings {
            conntrack: cli.conntrack,
            output: cli.output,
            buffer_bytes: cli.buffer_bytes,
            window: service::WINDOW,
        },
        Bridges::of_this_node(),
        async {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        },
    )
    .await;
    info!("sakala-egress-watch stopped");
    Ok(())
}
