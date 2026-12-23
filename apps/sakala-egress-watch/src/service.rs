//! Ties the event reader, the counters, and the summary file together.

use std::{
    future,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use sakala_agent_protocol::EgressSummary;
use tempfile::NamedTempFile;
use time::OffsetDateTime;
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep_until};
use tracing::{info, warn};

use crate::{
    bridges::Bridges,
    event::{Lines, parse},
    kernel,
    reader::EventReader,
    window::{Quality, Windows},
};

/// Length of the shorter window, and how often the summary is written.
pub const WINDOW: Duration = Duration::from_secs(60);

/// How often the bridges and the count of lost events are read. The count of a
/// child that died is lost since the last read, so this is also the most a
/// loss count can miss.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);

/// How long to wait before starting `conntrack` again. The wait doubles while
/// it keeps ending at once and starts over after a run of [`STABLE_RUN`].
const FIRST_RESTART_DELAY: Duration = Duration::from_secs(1);
const LAST_RESTART_DELAY: Duration = Duration::from_secs(30);
const STABLE_RUN: Duration = Duration::from_secs(60);

/// How far the wall clock may go back before the counts are thrown away. The
/// agent compares `first_seen_at` with the start times Docker records. After a
/// step back, a container started now looks older than connections that were
/// opened before it existed. A step forward only makes the agent more careful.
const MAX_CLOCK_SETBACK: time::Duration = time::Duration::milliseconds(500);

/// World-readable: the agent runs as another user.
const SUMMARY_MODE: u32 = 0o644;

pub struct Settings {
    pub conntrack: PathBuf,
    pub output: PathBuf,
    pub buffer_bytes: u32,
    pub window: Duration,
}

/// Runs until `shutdown` completes. A missing or dying `conntrack` never ends
/// it; the summary then says how little was observed.
pub async fn run(settings: Settings, bridges: Bridges, shutdown: impl Future<Output = ()>) {
    let mut watch = Watch::new(settings, bridges);
    watch.observe_refused().await;
    tokio::pin!(shutdown);
    let start = Instant::now();
    let mut windows = interval_at(start + watch.settings.window, watch.settings.window);
    windows.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut samples = interval_at(start + SAMPLE_INTERVAL, SAMPLE_INTERVAL);
    samples.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        // In this order, so a flood of events cannot hold up the rest.
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            _ = windows.tick() => watch.end_window().await,
            _ = samples.tick() => watch.sample(),
            () = sleep_until(watch.start_at), if watch.reader.is_none() => watch.start_reader(),
            open = read_events(&mut watch.reader, &mut watch.lines, &mut watch.counts) => {
                if !open {
                    watch.reader_ended().await;
                }
            }
        }
    }
}

/// Reads one block of events. `false` when the child closed its output.
async fn read_events(
    reader: &mut Option<EventReader>,
    lines: &mut Lines,
    counts: &mut Counts,
) -> bool {
    let Some(reader) = reader else {
        return future::pending().await;
    };
    let block = match reader.read().await {
        Ok([]) => return false,
        Ok(block) => block,
        Err(error) => {
            warn!(%error, "conntrack output could not be read");
            return false;
        }
    };
    let now = OffsetDateTime::now_utc();
    lines.feed(block, |line| counts.record(line, now));
    true
}

struct Counts {
    windows: Windows,
    bridges: Bridges,
    /// Lines that were not understood. Each may have been a connection.
    unreadable: u64,
}

impl Counts {
    fn record(&mut self, line: Option<&str>, now: OffsetDateTime) {
        match line.and_then(parse) {
            Some(event) if self.bridges.is_outbound(&event) => self.windows.record(&event, now),
            Some(_) => {}
            None => self.unreadable += 1,
        }
    }
}

/// A kernel counter that only grows, read as the growth since the last read.
#[derive(Default)]
struct Growth {
    last: Option<u64>,
    grown: u64,
}

impl Growth {
    /// A counter that went back was reset, so all of it is new.
    fn observe(&mut self, value: Option<u64>) {
        let Some(value) = value else { return };
        if let Some(last) = self.last {
            self.grown += value.checked_sub(last).unwrap_or(value);
        }
        self.last = Some(value);
    }

    /// The growth so far, `None` when the counter was never readable.
    fn take(&mut self) -> Option<u64> {
        self.last.map(|_| std::mem::take(&mut self.grown))
    }
}

/// The wall clock, compared with the monotonic one.
#[derive(Clone, Copy)]
struct Clock {
    monotonic: Instant,
    wall: OffsetDateTime,
}

impl Clock {
    fn now() -> Self {
        Self {
            monotonic: Instant::now(),
            wall: OffsetDateTime::now_utc(),
        }
    }

    /// How much later `now` is than expected, negative when the wall clock was
    /// set back.
    fn gained(&self, now: &Self) -> time::Duration {
        now.wall - (self.wall + now.monotonic.duration_since(self.monotonic))
    }
}

struct Watch {
    settings: Settings,
    reader: Option<EventReader>,
    lines: Lines,
    counts: Counts,
    /// When the reader is started next, while there is none.
    start_at: Instant,
    restart_delay: Duration,
    reader_started: Instant,
    /// Since when events arrive, `None` while they do not.
    observing_since: Option<Instant>,
    observed: Duration,
    lost: Growth,
    refused: Growth,
    clock: Clock,
    output_failing: bool,
}

impl Watch {
    fn new(settings: Settings, mut bridges: Bridges) -> Self {
        bridges.refresh();
        let clock = Clock::now();
        Self {
            settings,
            reader: None,
            lines: Lines::default(),
            counts: Counts {
                windows: Windows::new(clock.wall),
                bridges,
                unreadable: 0,
            },
            start_at: clock.monotonic,
            restart_delay: FIRST_RESTART_DELAY,
            reader_started: clock.monotonic,
            observing_since: None,
            observed: Duration::ZERO,
            lost: Growth::default(),
            refused: Growth::default(),
            clock,
            output_failing: false,
        }
    }

    fn start_reader(&mut self) {
        self.reader_started = Instant::now();
        match EventReader::start(&self.settings.conntrack, self.settings.buffer_bytes) {
            Ok(reader) => {
                info!("conntrack started");
                self.reader = Some(reader);
                self.lines = Lines::default();
                // A new socket counts from zero.
                self.lost.last = Some(0);
                self.observing_since = kernel::events_enabled().then_some(self.reader_started);
                if self.observing_since.is_none() {
                    warn!(
                        "net.netfilter.nf_conntrack_events is 0: the kernel reports no connection"
                    );
                }
            }
            Err(error) => {
                warn!(%error, path = %self.settings.conntrack.display(), "conntrack could not be started");
                self.schedule_restart();
            }
        }
    }

    async fn reader_ended(&mut self) {
        self.stop_observing();
        if let Some(reader) = self.reader.take() {
            let status = reader.finish().await;
            warn!(
                %status,
                restart_in_seconds = self.next_delay().as_secs(),
                "conntrack ended; connections are not counted until it runs again"
            );
        }
        self.schedule_restart();
    }

    fn next_delay(&self) -> Duration {
        if self.reader_started.elapsed() >= STABLE_RUN {
            FIRST_RESTART_DELAY
        } else {
            self.restart_delay
        }
    }

    fn schedule_restart(&mut self) {
        let delay = self.next_delay();
        self.start_at = Instant::now() + delay;
        self.restart_delay = (delay * 2).min(LAST_RESTART_DELAY);
    }

    fn stop_observing(&mut self) {
        if let Some(since) = self.observing_since.take() {
            self.observed += since.elapsed();
        }
    }

    fn sample(&mut self) {
        self.counts.bridges.refresh();
        if let Some(process) = self.reader.as_ref().and_then(EventReader::process) {
            self.lost.observe(kernel::lost_events(process));
        }
        if self.reader.is_some() {
            match (kernel::events_enabled(), self.observing_since) {
                (false, Some(_)) => self.stop_observing(),
                (true, None) => self.observing_since = Some(Instant::now()),
                _ => {}
            }
        }
    }

    async fn observe_refused(&mut self) {
        let refused = kernel::refused_connections(&self.settings.conntrack).await;
        self.refused.observe(refused);
    }

    async fn end_window(&mut self) {
        self.sample();
        self.observe_refused().await;
        let observing = self.observing_since.is_some();
        self.stop_observing();
        self.observing_since = observing.then(Instant::now);
        let quality = Quality {
            observed: std::mem::take(&mut self.observed),
            lost_events: self
                .lost
                .take()
                .map(|lost| lost + std::mem::take(&mut self.counts.unreadable)),
            refused_new_conns: self.refused.take(),
            conntrack_entries: kernel::conntrack_entries(),
            conntrack_max: kernel::conntrack_max(),
        };

        let clock = Clock::now();
        let gained = self.clock.gained(&clock);
        if gained < -MAX_CLOCK_SETBACK {
            warn!("the clock of the node was set back; the counts so far are discarded");
            self.counts.windows = Windows::new(clock.wall);
            self.clock = clock;
            return;
        }
        if gained.is_positive() {
            self.clock = clock;
        }
        let summary = self.counts.windows.seal(clock.wall, quality);
        if let Some(lost) = summary.last_minute.lost_events.filter(|lost| *lost > 0) {
            warn!(
                lost_events = lost,
                "connection events were lost; the counts are too low"
            );
        }
        let written = write_summary(&self.settings.output, &summary);
        match (&written, self.output_failing) {
            (Err(error), false) => {
                warn!(%error, path = %self.settings.output.display(), "the summary could not be written");
            }
            (Ok(()), true) => info!("the summary is written again"),
            _ => {}
        }
        self.output_failing = written.is_err();
    }
}

/// Replaces the summary in one step, so a reader sees the old one or the new
/// one. It lives on a tmpfs, so there is nothing to flush.
fn write_summary(path: &Path, summary: &EgressSummary) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temporary = NamedTempFile::new_in(directory)?;
    temporary.write_all(&serde_json::to_vec(summary)?)?;
    temporary
        .as_file()
        .set_permissions(PermissionsExt::from_mode(SUMMARY_MODE))?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    const EVENTS: &str = "\
[NEW] tcp 6 120 SYN_SENT src=10.78.0.2 dst=198.51.100.7 sport=1 dport=22 [UNREPLIED] src=198.51.100.7 dst=192.0.2.1 sport=22 dport=1
[NEW] tcp 6 120 SYN_SENT src=10.78.0.2 dst=198.51.100.8 sport=1 dport=22 [UNREPLIED] src=198.51.100.8 dst=192.0.2.1 sport=22 dport=1
[NEW] tcp 6 120 SYN_SENT src=203.0.113.4 dst=192.0.2.1 sport=1 dport=443 [UNREPLIED] src=10.78.0.9 dst=203.0.113.4 sport=443 dport=1
";

    struct Node {
        directory: TempDir,
    }

    impl Node {
        fn new(script: &str) -> Self {
            let node = Self {
                directory: tempfile::tempdir().expect("directory"),
            };
            node.install(script);
            node
        }

        fn install(&self, script: &str) {
            let path = self.path("conntrack");
            let staged = self.path("conntrack.new");
            let script =
                format!("#!/bin/sh\n[ \"$1\" = -S ] && exec echo cpu=0 drop=3\n{script}\n");
            fs::write(&staged, script).expect("script");
            fs::set_permissions(&staged, PermissionsExt::from_mode(0o755)).expect("mode");
            fs::rename(staged, path).expect("rename");
        }

        fn path(&self, name: &str) -> PathBuf {
            self.directory.path().join(name)
        }

        fn settings(&self, window: Duration) -> Settings {
            Settings {
                conntrack: self.path("conntrack"),
                output: self.path("summary.json"),
                buffer_bytes: 1_024,
                window,
            }
        }

        async fn run_for(&self, window: Duration, length: Duration) -> Option<EgressSummary> {
            run(
                self.settings(window),
                Bridges::fixed(&["10.78.0.1/24"]),
                tokio::time::sleep(length),
            )
            .await;
            let summary = fs::read(self.path("summary.json")).ok()?;
            Some(serde_json::from_slice(&summary).expect("a whole summary"))
        }
    }

    #[tokio::test]
    async fn events_become_a_summary_any_user_can_read_without_a_destination() {
        let node = Node::new(&format!("cat <<'END'\n{EVENTS}END\nexec sleep 30"));

        let summary = node
            .run_for(Duration::from_millis(1_200), Duration::from_millis(1_800))
            .await
            .expect("summary");

        assert_eq!(summary.sources.len(), 1);
        let source = &summary.sources[0];
        assert_eq!(source.address.to_string(), "10.78.0.2");
        assert_eq!(source.last_minute.counts.new_conns, 2);
        assert_eq!(source.last_minute.counts.distinct_dst_ips, 2);
        assert_eq!(summary.last_minute.observed_seconds, 1);
        assert_eq!(summary.refused_new_conns, Some(0), "three before the start");
        let mode = fs::metadata(node.path("summary.json"))
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, SUMMARY_MODE);
        let text = fs::read_to_string(node.path("summary.json")).expect("text");
        for address in ["198.51.100.7", "198.51.100.8", "203.0.113.4", "192.0.2.1"] {
            assert!(!text.contains(address), "{address} in {text}");
        }
        let left = fs::read_dir(node.directory.path())
            .expect("directory")
            .count();
        assert_eq!(left, 2, "no temporary file stays behind");
    }

    #[tokio::test]
    async fn a_child_that_dies_is_started_again() {
        let node = Node::new("echo started >> \"$0.log\"; exit 1");

        let summary = node
            .run_for(Duration::from_millis(1_500), Duration::from_millis(1_700))
            .await
            .expect("a summary even though nothing was observed");

        assert_eq!(summary.sources, Vec::new());
        assert_eq!(summary.last_minute.observed_seconds, 0);
        let starts = fs::read_to_string(node.path("conntrack.log")).expect("log");
        assert_eq!(starts.lines().count(), 2, "at once and after a second");
    }

    #[tokio::test]
    async fn a_missing_conntrack_still_writes_that_nothing_was_observed() {
        let node = Node::new("");
        fs::remove_file(node.path("conntrack")).expect("remove");

        let summary = node
            .run_for(Duration::from_millis(300), Duration::from_millis(500))
            .await
            .expect("summary");

        assert_eq!(summary.last_minute.observed_seconds, 0);
        assert_eq!(summary.sources, Vec::new());
    }

    #[tokio::test]
    async fn lines_that_are_not_events_count_as_lost() {
        let node = Node::new("echo garbage; echo more; exec sleep 30");

        let summary = node
            .run_for(Duration::from_millis(500), Duration::from_millis(700))
            .await
            .expect("summary");

        assert_eq!(summary.last_minute.lost_events, Some(2));
    }

    #[test]
    fn growth_survives_a_reset_and_an_unreadable_counter() {
        let mut growth = Growth::default();
        growth.observe(None);
        assert_eq!(growth.take(), None);
        growth.observe(Some(100));
        assert_eq!(growth.take(), Some(0), "the first value is the start");
        growth.observe(Some(107));
        growth.observe(None);
        growth.observe(Some(110));
        assert_eq!(growth.take(), Some(10));
        growth.observe(Some(4));
        assert_eq!(growth.take(), Some(4));
    }

    #[tokio::test]
    async fn counts_from_before_a_clock_set_back_are_discarded() {
        let node = Node::new("");
        let mut watch = Watch::new(node.settings(WINDOW), Bridges::fixed(&["10.78.0.1/24"]));
        let summary_exists = || node.path("summary.json").exists();
        let now = Clock::now();
        let line = EVENTS.lines().next();

        watch.counts.record(line, now.wall);
        watch.clock.wall = now.wall + Duration::from_secs(3_600);
        watch.end_window().await;
        assert!(!summary_exists(), "an hour back");

        watch.end_window().await;
        let summary = fs::read(node.path("summary.json")).expect("summary");
        let summary = serde_json::from_slice::<EgressSummary>(&summary).expect("json");
        assert_eq!(summary.sources, Vec::new(), "the old counts are gone");
    }

    #[tokio::test]
    async fn a_clock_set_forward_costs_nothing_and_becomes_the_new_reference() {
        let node = Node::new("");
        let mut watch = Watch::new(node.settings(WINDOW), Bridges::fixed(&["10.78.0.1/24"]));
        let now = Clock::now();

        watch.counts.record(EVENTS.lines().next(), now.wall);
        watch.clock.wall = now.wall - Duration::from_secs(3_600);
        watch.end_window().await;

        assert!(node.path("summary.json").exists());
        assert!(watch.clock.wall >= now.wall);
    }

    #[test]
    fn a_child_that_keeps_dying_is_started_less_and_less_often() {
        let node = Node::new("");
        let mut watch = Watch::new(node.settings(WINDOW), Bridges::fixed(&[]));
        let delays = (0..7)
            .map(|_| {
                let delay = watch.next_delay().as_secs();
                watch.schedule_restart();
                delay
            })
            .collect::<Vec<_>>();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
    }
}
