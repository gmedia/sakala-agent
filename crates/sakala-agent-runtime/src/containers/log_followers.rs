//! The `docker logs --follow` task of each workload container, and where a
//! new one starts reading so no line is reported twice or skipped.
//!
//! A follower ends when its container stops: a sleep, a restart, a crash
//! that Docker's restart policy recovers, or a Docker daemon restart. The
//! runtime health worker attaches a new one to every running container that
//! has none (see `RuntimeExecutor::ensure_log_followers`). Every follower
//! reads with `--timestamps`, strips Docker's timestamp off each line, and
//! keeps the latest timestamp of the lines it passed on. A new follower of
//! the same container reads `--since` the next nanosecond. That watermark is
//! Docker's own timestamp on Docker's own lines, so on a host whose clock
//! only moves forward a restart between two followers neither repeats nor
//! skips a line.
//!
//! Known limits:
//! - A backward step of the host's wall clock at any time before the next
//!   follower starts, while the previous follower still runs or after it
//!   ended, makes Docker stamp the lines after the step earlier than lines
//!   already sent. The watermark keeps the latest timestamp, so the next
//!   follower skips the lines stamped before it. It never sends a line twice.
//!   Hosts that slew their clock (chrony, NTP) do not step; WSL 2 does, which
//!   the real-Docker smoke test detects and retries.
//! - Docker's `json-file` driver splits a line longer than 16 KiB into
//!   parts, and `--timestamps` leads each part with its own timestamp. With a
//!   `log_bounds.max_line_length` above 16 KiB, a reported line can then
//!   carry a Docker timestamp in the middle of its text. Lines are cut at
//!   `max_line_length` after that, so the 4 KiB the control plane sends
//!   today never shows it.
//! - Docker rotates a container's log (see [`super::log_limits`]). A follower
//!   that is more than one file behind, or that starts after more than the
//!   kept files were written, misses the lines in between.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use async_trait::async_trait;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::task::JoinHandle;

use crate::{ProcessOutputSink, ProcessStream, RuntimeError};

/// Where a new follower starts reading.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FollowFrom {
    /// New lines only (`--tail 0`). The deployment's cutover, which reported
    /// the startup lines itself, and startup recovery, which cannot know what
    /// the previous Agent process sent, start here.
    Now,
    /// Every line Docker recorded at or after this instant (`--since`).
    Since(OffsetDateTime),
}

/// Docker's timestamp of the last line a follower passed on, shared between
/// its task and the table.
pub(crate) type LastLine = Arc<Mutex<Option<OffsetDateTime>>>;

/// One follower this Agent process attached, running or ended.
struct Follower {
    handle: JoinHandle<()>,
    /// The first instant it read: its `--since`, or when it was attached for
    /// [`FollowFrom::Now`].
    read_from: OffsetDateTime,
    last_line: LastLine,
}

/// The followers of one Agent process, by container name, which a restart,
/// a wake, or a replica restore keeps. At most one runs per container.
pub(crate) struct LogFollowers {
    /// When this Agent process started. Lines before it belong to the
    /// previous process, which may have sent them.
    agent_started_at: OffsetDateTime,
    followers: Mutex<HashMap<String, Follower>>,
}

impl LogFollowers {
    pub(crate) fn new(agent_started_at: OffsetDateTime) -> Self {
        Self {
            agent_started_at,
            followers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn is_live(&self, container: &str) -> bool {
        self.lock()
            .get(container)
            .is_some_and(|follower| !follower.handle.is_finished())
    }

    /// Registers the follower `spawn` starts, unless one runs for the
    /// container already. `spawn` gets the cell its sink keeps the last line's
    /// timestamp in. Returns whether a follower was started.
    pub(crate) fn start(
        &self,
        container: &str,
        from: FollowFrom,
        spawn: impl FnOnce(LastLine) -> JoinHandle<()>,
    ) -> bool {
        let mut followers = self.lock();
        if followers
            .get(container)
            .is_some_and(|follower| !follower.handle.is_finished())
        {
            return false;
        }
        let last_line = LastLine::default();
        let handle = spawn(Arc::clone(&last_line));
        let read_from = match from {
            FollowFrom::Now => OffsetDateTime::now_utc(),
            FollowFrom::Since(since) => since,
        };
        followers.insert(
            container.to_owned(),
            Follower {
                handle,
                read_from,
                last_line,
            },
        );
        true
    }

    /// Where a new follower of `container` starts reading. See
    /// [`resume_point`].
    pub(crate) fn resume_point(&self, container: &str) -> OffsetDateTime {
        let followers = self.lock();
        let previous = followers.get(container).map(|follower| PreviousFollower {
            read_from: follower.read_from,
            last_line: *follower
                .last_line
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        });
        resume_point(previous, self.agent_started_at)
    }

    /// Drops what is known of ended followers whose container is gone, so the
    /// table stays as small as the set of containers.
    pub(crate) fn forget_except(&self, containers: &HashSet<&str>) {
        self.lock().retain(|container, follower| {
            !follower.handle.is_finished() || containers.contains(container.as_str())
        });
    }

    /// Every follower, for shutdown.
    pub(crate) fn take_all(&self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut *self.lock())
            .into_values()
            .map(|follower| follower.handle)
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Follower>> {
        self.followers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// What is known of the last follower of a container.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PreviousFollower {
    pub read_from: OffsetDateTime,
    /// Docker's timestamp of the last line it passed on, if any.
    pub last_line: Option<OffsetDateTime>,
}

/// Where a new follower starts reading so that it neither repeats a line
/// already sent nor skips one nobody sent:
///
/// - After the last line the previous follower of the container passed on,
///   whether the container ran on (as after a Docker daemon restart with
///   live restore) or started again (a wake, a restart, a replica restore, a
///   crash Docker recovered). Runs that came and went in between are read
///   too.
/// - Where the previous follower started reading, if it passed on nothing.
/// - From when this Agent process started, if it never followed the
///   container: nothing before, which startup recovery skips on purpose
///   (`--tail 0`) because the previous process may have sent it.
pub(crate) fn resume_point(
    previous: Option<PreviousFollower>,
    agent_started_at: OffsetDateTime,
) -> OffsetDateTime {
    match previous {
        Some(PreviousFollower {
            last_line: Some(last_line),
            ..
        }) => last_line + Duration::NANOSECOND,
        Some(PreviousFollower { read_from, .. }) => read_from,
        None => agent_started_at,
    }
}

/// `docker logs --since` takes Unix seconds with a fraction, which keeps the
/// nanoseconds Docker records lines with.
pub(crate) fn docker_since(at: OffsetDateTime) -> String {
    format!("{}.{:09}", at.unix_timestamp(), at.nanosecond())
}

/// Takes Docker's timestamp off each line of `docker logs --timestamps`,
/// keeps the latest one in `last_line`, and passes the line on. A line
/// without one is passed on whole.
///
/// Stdout and stderr are read side by side, so their lines can arrive out of
/// Docker's order; the watermark only ever moves forward, or a reattach would
/// read again what the later line already covered.
pub(crate) struct TimestampedLines<'a> {
    inner: &'a dyn ProcessOutputSink,
    last_line: &'a LastLine,
}

impl<'a> TimestampedLines<'a> {
    pub(crate) fn new(inner: &'a dyn ProcessOutputSink, last_line: &'a LastLine) -> Self {
        Self { inner, last_line }
    }
}

#[async_trait]
impl ProcessOutputSink for TimestampedLines<'_> {
    async fn line(&self, stream: ProcessStream, line: &str) -> Result<(), RuntimeError> {
        let Some((timestamp, rest)) = line
            .split_once(' ')
            .and_then(|(prefix, rest)| Some((OffsetDateTime::parse(prefix, &Rfc3339).ok()?, rest)))
        else {
            return self.inner.line(stream, line).await;
        };
        let result = self.inner.line(stream, rest).await;
        let mut last_line = self
            .last_line
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *last_line = Some(last_line.map_or(timestamp, |last| last.max(timestamp)));
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// 2026-12-05 03:00:00 UTC.
    const BASE_UNIX_SECONDS: i64 = 1_796_439_600;

    /// `seconds` after 2026-12-05 03:00:00 UTC, which may be negative.
    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(BASE_UNIX_SECONDS + seconds).expect("instant")
    }

    #[test]
    fn a_new_follower_reads_right_after_the_last_line_sent() {
        let last_line = at(0) + Duration::nanoseconds(250);

        assert_eq!(
            resume_point(
                Some(PreviousFollower {
                    read_from: at(-3600),
                    last_line: Some(last_line),
                }),
                at(-7200),
            ),
            last_line + Duration::NANOSECOND
        );
    }

    #[test]
    fn a_follower_that_sent_nothing_is_read_again_from_where_it_started() {
        assert_eq!(
            resume_point(
                Some(PreviousFollower {
                    read_from: at(-60),
                    last_line: None,
                }),
                at(-7200),
            ),
            at(-60)
        );
    }

    #[test]
    fn a_container_never_followed_is_read_from_when_this_agent_started() {
        assert_eq!(resume_point(None, at(-7200)), at(-7200));
    }

    #[test]
    fn since_keeps_the_nanoseconds_docker_records_lines_with() {
        assert_eq!(
            docker_since(at(0) + Duration::nanoseconds(42)),
            "1796439600.000000042"
        );
    }

    #[derive(Default)]
    struct Lines(Mutex<Vec<String>>);

    #[async_trait]
    impl ProcessOutputSink for Lines {
        async fn line(&self, _stream: ProcessStream, line: &str) -> Result<(), RuntimeError> {
            self.0.lock().expect("lines").push(line.to_owned());
            Ok(())
        }
    }

    #[tokio::test]
    async fn docker_timestamps_are_kept_and_taken_off_the_line() {
        let lines = Lines::default();
        let last_line = LastLine::default();
        let sink = TimestampedLines::new(&lines, &last_line);

        sink.line(
            ProcessStream::Stdout,
            "2026-12-05T03:00:00.123456789Z GET / 200 2026-01-01T00:00:00Z",
        )
        .await
        .expect("line");
        sink.line(ProcessStream::Stderr, "no timestamp here")
            .await
            .expect("line");

        assert_eq!(
            *lines.0.lock().expect("lines"),
            ["GET / 200 2026-01-01T00:00:00Z", "no timestamp here"]
        );
        assert_eq!(
            *last_line.lock().expect("last line"),
            Some(at(0) + Duration::nanoseconds(123_456_789))
        );
    }

    /// Stdout and stderr are read side by side, so a later line can arrive
    /// before an earlier one; the watermark keeps the latest.
    #[tokio::test]
    async fn the_watermark_never_moves_back_when_streams_arrive_out_of_order() {
        let lines = Lines::default();
        let last_line = LastLine::default();
        let sink = TimestampedLines::new(&lines, &last_line);

        sink.line(
            ProcessStream::Stderr,
            "2026-12-05T03:00:02.5Z later on stderr",
        )
        .await
        .expect("line");
        sink.line(
            ProcessStream::Stdout,
            "2026-12-05T03:00:01.25Z earlier on stdout",
        )
        .await
        .expect("line");

        assert_eq!(
            *last_line.lock().expect("last line"),
            Some(at(2) + Duration::milliseconds(500))
        );
        assert_eq!(
            lines.0.lock().expect("lines").len(),
            2,
            "both are passed on"
        );
    }

    #[tokio::test]
    async fn at_most_one_follower_runs_per_container() {
        let followers = LogFollowers::new(at(-7200));
        let (release, wait) = tokio::sync::oneshot::channel::<()>();
        let started = followers.start("web-1", FollowFrom::Now, |_| {
            tokio::spawn(async move {
                let _ = wait.await;
            })
        });
        let again = followers.start("web-1", FollowFrom::Now, |_| tokio::spawn(async {}));

        assert!(started);
        assert!(!again, "a live follower is never doubled");
        assert!(followers.is_live("web-1"));

        release.send(()).expect("follower waits");
        for handle in followers.take_all() {
            handle.await.expect("follower ends");
        }
        assert!(!followers.is_live("web-1"));
    }

    #[tokio::test]
    async fn an_ended_follower_is_forgotten_once_its_container_is_gone() {
        let agent_started = at(-7200);
        let followers = LogFollowers::new(agent_started);
        for container in ["gone", "kept"] {
            followers.start(container, FollowFrom::Since(at(-60)), |last_line| {
                tokio::spawn(async move {
                    *last_line.lock().expect("last line") = Some(at(-30));
                })
            });
        }
        while followers
            .lock()
            .values()
            .any(|follower| !follower.handle.is_finished())
        {
            tokio::task::yield_now().await;
        }

        followers.forget_except(&HashSet::from(["kept"]));

        assert_eq!(followers.lock().len(), 1);
        assert_eq!(
            followers.resume_point("kept"),
            at(-30) + Duration::NANOSECOND
        );
        assert_eq!(followers.resume_point("gone"), agent_started);
    }
}
