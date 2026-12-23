//! Counts connections per container address over the last minute and the last
//! 10 minutes, in bounded memory.
//!
//! The current minute is counted live; the ones before it are kept sealed, at
//! most [`MINUTES`] of them. A source is remembered with at most
//! [`MAX_PAIRS_PER_MINUTE`] distinct destinations per minute, twice what counts
//! as a severe scan, and at most [`MAX_SOURCES`] sources per minute. Beyond that
//! only plain counters grow, and the summary says so.
//!
//! Destination addresses exist only in here, in memory, to count distinct ones.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::Ipv4Addr,
    time::Duration,
};

use sakala_agent_protocol::{
    EGRESS_SUMMARY_VERSION, EgressCounts, EgressCoverage, EgressPort, EgressProtocol, EgressSource,
    EgressSourceWindow, EgressSummary, MAX_TOP_DESTINATION_PORTS,
};
use time::OffsetDateTime;

use crate::event::Event;

/// Minutes in the longer window.
const MINUTES: usize = 10;

/// Distinct address, protocol, and port combinations remembered per source and
/// minute.
pub const MAX_PAIRS_PER_MINUTE: usize = 2_048;

/// Container addresses followed per minute.
pub const MAX_SOURCES: usize = 256;

/// Port and protocol packed into 32 bits: `port << 16 | protocol`. Portless
/// traffic has its own code, so a ping never counts as a port.
type PortKey = u32;

const PORTLESS: u32 = 0;
const TCP: u32 = 1;
const UDP: u32 = 2;
const OTHER: u32 = 3;
const PROTOCOL_BITS: u32 = 0xffff;

fn port_key(port: Option<(EgressProtocol, u16)>) -> PortKey {
    let Some((protocol, port)) = port else {
        return PORTLESS;
    };
    let protocol = match protocol {
        EgressProtocol::Tcp => TCP,
        EgressProtocol::Udp => UDP,
        EgressProtocol::Other => OTHER,
    };
    u32::from(port) << 16 | protocol
}

fn port_of(key: PortKey) -> Option<(EgressProtocol, u16)> {
    let protocol = match key & PROTOCOL_BITS {
        TCP => EgressProtocol::Tcp,
        UDP => EgressProtocol::Udp,
        OTHER => EgressProtocol::Other,
        _ => return None,
    };
    Some((protocol, u16::try_from(key >> 16).ok()?))
}

/// Address and [`PortKey`], ordered by address first.
type PairKey = u64;

fn pair_key(event: &Event) -> PairKey {
    u64::from(event.destination.to_bits()) << 32 | u64::from(port_key(event.port))
}

/// One source during the current minute.
struct LiveSource {
    first_seen_at: OffsetDateTime,
    new_conns: u64,
    pairs: HashSet<PairKey>,
    capped: bool,
    /// Connections per port. A minute never holds more than 32 bits of them.
    ports: HashMap<PortKey, u32>,
}

/// One source during a minute that ended.
struct SealedSource {
    first_seen_at: OffsetDateTime,
    new_conns: u64,
    pairs: Box<[PairKey]>,
    capped: bool,
    ports: Box<[(PortKey, u32)]>,
}

/// What the kernel and the event reader said about a minute.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Quality {
    pub observed: Duration,
    /// `None` when the number of lost events is unknown.
    pub lost_events: Option<u64>,
    pub refused_new_conns: Option<u64>,
    pub conntrack_entries: Option<u64>,
    pub conntrack_max: Option<u64>,
}

struct SealedMinute {
    started_at: OffsetDateTime,
    observed: Duration,
    lost_events: Option<u64>,
    sources: HashMap<Ipv4Addr, SealedSource>,
}

pub struct Windows {
    started_at: OffsetDateTime,
    live: HashMap<Ipv4Addr, LiveSource>,
    untracked_new_conns: u64,
    sealed: VecDeque<SealedMinute>,
}

impl Windows {
    #[must_use]
    pub fn new(now: OffsetDateTime) -> Self {
        Self {
            started_at: now,
            live: HashMap::new(),
            untracked_new_conns: 0,
            sealed: VecDeque::with_capacity(MINUTES),
        }
    }

    pub fn record(&mut self, event: &Event, now: OffsetDateTime) {
        if !self.live.contains_key(&event.source) && self.live.len() >= MAX_SOURCES {
            self.untracked_new_conns += 1;
            return;
        }
        let source = self.live.entry(event.source).or_insert_with(|| LiveSource {
            first_seen_at: now,
            new_conns: 0,
            pairs: HashSet::new(),
            capped: false,
            ports: HashMap::new(),
        });
        source.new_conns += 1;
        let pair = pair_key(event);
        if source.pairs.len() < MAX_PAIRS_PER_MINUTE {
            source.pairs.insert(pair);
        } else if !source.pairs.contains(&pair) {
            source.capped = true;
        }
        let port = port_key(event.port);
        if port != PORTLESS {
            if let Some(count) = source.ports.get_mut(&port) {
                *count = count.saturating_add(1);
            } else if source.ports.len() < MAX_PAIRS_PER_MINUTE {
                // A new port is a new pair as well, so `capped` is set before
                // a port is left out.
                source.ports.insert(port, 1);
            }
        }
    }

    /// Ends the current minute at `now` and describes it and the 10 minutes it
    /// closes.
    pub fn seal(&mut self, now: OffsetDateTime, quality: Quality) -> EgressSummary {
        if self.sealed.len() >= MINUTES {
            self.sealed.pop_front();
        }
        self.sealed.push_back(SealedMinute {
            started_at: std::mem::replace(&mut self.started_at, now),
            observed: quality.observed,
            lost_events: quality.lost_events,
            sources: std::mem::take(&mut self.live)
                .into_iter()
                .map(|(address, source)| (address, source.seal()))
                .collect(),
        });
        let minutes = self.sealed.make_contiguous();
        let last = minutes.last().map(std::slice::from_ref).unwrap_or_default();
        let mut sources = last
            .iter()
            .flat_map(|minute| minute.sources.keys())
            .filter_map(|address| {
                Some(EgressSource {
                    address: *address,
                    last_minute: source_window(last, *address)?,
                    last_10_minutes: source_window(minutes, *address)?,
                })
            })
            .collect::<Vec<_>>();
        sources.sort_by_key(|source| source.address);
        EgressSummary {
            version: EGRESS_SUMMARY_VERSION,
            last_minute: coverage(last, now),
            last_10_minutes: coverage(minutes, now),
            untracked_new_conns: std::mem::take(&mut self.untracked_new_conns),
            refused_new_conns: quality.refused_new_conns,
            conntrack_entries: quality.conntrack_entries,
            conntrack_max: quality.conntrack_max,
            sources,
        }
    }
}

impl LiveSource {
    fn seal(self) -> SealedSource {
        SealedSource {
            first_seen_at: self.first_seen_at,
            new_conns: self.new_conns,
            pairs: self.pairs.into_iter().collect(),
            capped: self.capped,
            ports: self.ports.into_iter().collect(),
        }
    }
}

fn coverage(minutes: &[SealedMinute], ended_at: OffsetDateTime) -> EgressCoverage {
    EgressCoverage {
        started_at: minutes.first().map_or(ended_at, |minute| minute.started_at),
        ended_at,
        observed_seconds: whole_seconds(minutes.iter().map(|minute| minute.observed).sum()),
        lost_events: minutes.iter().map(|minute| minute.lost_events).sum(),
    }
}

/// To the nearest second: the timer drifts by milliseconds, and a full minute
/// that reads as 59 would look like a gap.
fn whole_seconds(duration: Duration) -> u64 {
    (duration + Duration::from_millis(500)).as_secs()
}

/// `None` when the source opened nothing in these minutes.
fn source_window(minutes: &[SealedMinute], address: Ipv4Addr) -> Option<EgressSourceWindow> {
    let active = minutes
        .iter()
        .filter_map(|minute| minute.sources.get(&address))
        .collect::<Vec<_>>();
    let mut pairs = active
        .iter()
        .flat_map(|source| source.pairs.iter().copied())
        .collect::<Vec<PairKey>>();
    pairs.sort_unstable();
    pairs.dedup();
    let distinct_dst_ips = pairs.chunk_by(|a, b| a >> 32 == b >> 32).count() as u64;
    let distinct_dst_ports = pairs
        .iter()
        .map(|pair| (pair & u64::from(u32::MAX)) as PortKey)
        .filter(|port| *port != PORTLESS)
        .collect::<HashSet<_>>()
        .len() as u64;
    Some(EgressSourceWindow {
        first_seen_at: active.iter().map(|source| source.first_seen_at).min()?,
        counts: EgressCounts {
            new_conns: active.iter().map(|source| source.new_conns).sum(),
            distinct_dst_ips,
            distinct_dst_pairs: pairs.len() as u64,
            distinct_dst_ports,
            distinct_capped: active.iter().any(|source| source.capped),
            top_dst_ports: top_ports(&active),
        },
    })
}

fn top_ports(sources: &[&SealedSource]) -> Vec<EgressPort> {
    let mut totals = HashMap::<PortKey, u64>::new();
    for (port, count) in sources.iter().flat_map(|source| source.ports.iter()) {
        *totals.entry(*port).or_default() += u64::from(*count);
    }
    let mut totals = totals.into_iter().collect::<Vec<_>>();
    totals.sort_unstable_by(|(port_a, count_a), (port_b, count_b)| {
        count_b.cmp(count_a).then(port_a.cmp(port_b))
    });
    totals
        .into_iter()
        .filter_map(|(key, new_conns)| {
            let (protocol, port) = port_of(key)?;
            Some(EgressPort {
                protocol,
                port,
                new_conns,
            })
        })
        .take(MAX_TOP_DESTINATION_PORTS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: Ipv4Addr = Ipv4Addr::new(10, 78, 0, 2);

    fn at(second: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_798_000_000 + second).expect("time")
    }

    fn tcp(destination: u32, port: u16) -> Event {
        Event {
            source: APP,
            destination: Ipv4Addr::from_bits(0xc612_0000 + destination),
            port: Some((EgressProtocol::Tcp, port)),
        }
    }

    fn quality() -> Quality {
        Quality {
            observed: Duration::from_secs(60),
            lost_events: Some(0),
            ..Quality::default()
        }
    }

    fn only_source(summary: &EgressSummary) -> &EgressSource {
        assert_eq!(summary.sources.len(), 1);
        &summary.sources[0]
    }

    #[test]
    fn a_minute_a_few_milliseconds_short_is_whole_and_a_second_is_a_gap() {
        assert_eq!(whole_seconds(Duration::from_millis(59_993)), 60);
        assert_eq!(whole_seconds(Duration::from_millis(60_007)), 60);
        assert_eq!(whole_seconds(Duration::from_millis(58_990)), 59);
    }

    #[test]
    fn a_port_scan_shows_as_many_pairs_on_one_address() {
        let mut windows = Windows::new(at(0));
        for port in 1..=1_000 {
            windows.record(&tcp(7, port), at(5));
        }

        let summary = windows.seal(at(60), quality());
        let window = &only_source(&summary).last_minute;

        assert_eq!(window.first_seen_at, at(5));
        assert_eq!(window.counts.new_conns, 1_000);
        assert_eq!(window.counts.distinct_dst_ips, 1);
        assert_eq!(window.counts.distinct_dst_pairs, 1_000);
        assert_eq!(window.counts.distinct_dst_ports, 1_000);
        assert!(!window.counts.distinct_capped);
        assert_eq!(window.counts.top_dst_ports.len(), MAX_TOP_DESTINATION_PORTS);
    }

    #[test]
    fn junk_ports_cannot_hide_the_scanned_port() {
        let mut windows = Windows::new(at(0));
        for port in 0..256 {
            windows.record(&tcp(7, 10_000 + port), at(1));
        }
        for host in 0..1_700 {
            windows.record(&tcp(host, 22), at(1));
        }

        let summary = windows.seal(at(60), quality());
        let counts = &only_source(&summary).last_minute.counts;

        assert_eq!(counts.top_dst_ports[0].port, 22);
        assert_eq!(counts.top_dst_ports[0].new_conns, 1_700);
        assert!(!counts.distinct_capped);
    }

    #[test]
    fn a_port_left_out_is_never_silent() {
        let mut windows = Windows::new(at(0));
        for port in 0..MAX_PAIRS_PER_MINUTE as u16 {
            windows.record(&tcp(7, 10_000 + port), at(1));
        }
        windows.record(&tcp(7, 22), at(1));

        let summary = windows.seal(at(60), quality());
        assert!(only_source(&summary).last_minute.counts.distinct_capped);
    }

    #[test]
    fn an_app_reusing_one_destination_stays_at_one_pair() {
        let mut windows = Windows::new(at(0));
        for _ in 0..500 {
            windows.record(&tcp(7, 5432), at(1));
        }
        windows.record(
            &Event {
                port: None,
                ..tcp(8, 0)
            },
            at(1),
        );

        let summary = windows.seal(at(60), quality());
        let counts = &only_source(&summary).last_minute.counts;

        assert_eq!(counts.new_conns, 501);
        assert_eq!(counts.distinct_dst_ips, 2);
        assert_eq!(counts.distinct_dst_pairs, 2);
        assert_eq!(counts.distinct_dst_ports, 1, "a ping has no port");
        assert_eq!(
            counts.top_dst_ports,
            vec![EgressPort {
                protocol: EgressProtocol::Tcp,
                port: 5432,
                new_conns: 500
            }]
        );
    }

    #[test]
    fn the_same_port_of_two_protocols_is_two_pairs() {
        let mut windows = Windows::new(at(0));
        windows.record(&tcp(7, 53), at(1));
        windows.record(
            &Event {
                port: Some((EgressProtocol::Udp, 53)),
                ..tcp(7, 53)
            },
            at(1),
        );

        let summary = windows.seal(at(60), quality());
        let counts = &only_source(&summary).last_minute.counts;

        assert_eq!(counts.distinct_dst_pairs, 2);
        assert_eq!(counts.distinct_dst_ips, 1);
        assert_eq!(counts.distinct_dst_ports, 2);
    }

    #[test]
    fn ten_minutes_count_a_repeated_destination_once_and_forget_the_eleventh() {
        let mut windows = Windows::new(at(0));
        let mut summary = None;
        for minute in 0_u32..12 {
            let now = at(i64::from(minute) * 60);
            windows.record(&tcp(1, 443), now);
            windows.record(&tcp(100 + minute, 443), now);
            summary = Some(windows.seal(now + Duration::from_secs(60), quality()));
        }
        let summary = summary.expect("summary");
        let source = only_source(&summary);

        assert_eq!(source.last_minute.counts.distinct_dst_ips, 2);
        assert_eq!(source.last_10_minutes.counts.new_conns, 20);
        assert_eq!(source.last_10_minutes.counts.distinct_dst_ips, 11);
        assert_eq!(source.last_10_minutes.first_seen_at, at(120));
        assert_eq!(summary.last_10_minutes.started_at, at(120));
        assert_eq!(summary.last_10_minutes.ended_at, at(720));
        assert_eq!(summary.last_10_minutes.observed_seconds, 600);
    }

    #[test]
    fn a_source_silent_in_the_last_minute_is_left_out() {
        let mut windows = Windows::new(at(0));
        windows.record(&tcp(1, 443), at(0));
        windows.seal(at(60), quality());

        assert_eq!(windows.seal(at(120), quality()).sources, Vec::new());
    }

    #[test]
    fn beyond_the_pair_limit_connections_still_count() {
        let mut windows = Windows::new(at(0));
        let limit = u32::try_from(MAX_PAIRS_PER_MINUTE).expect("small");
        for destination in 0..limit {
            windows.record(&tcp(destination, 22), at(1));
        }
        windows.record(&tcp(0, 22), at(1));
        let summary = windows.seal(at(60), quality());
        assert!(!only_source(&summary).last_minute.counts.distinct_capped);

        for destination in 0..limit * 5 {
            windows.record(&tcp(destination, 22), at(61));
        }
        assert_eq!(windows.live[&APP].pairs.len(), MAX_PAIRS_PER_MINUTE);
        let summary = windows.seal(at(120), quality());
        let counts = &only_source(&summary).last_minute.counts;

        assert_eq!(counts.new_conns, u64::from(limit) * 5);
        assert_eq!(counts.distinct_dst_pairs, u64::from(limit));
        assert!(counts.distinct_capped);
        assert_eq!(counts.top_dst_ports[0].new_conns, u64::from(limit) * 5);
    }

    #[test]
    fn sources_beyond_the_limit_are_counted_as_untracked() {
        let mut windows = Windows::new(at(0));
        for source in 0..=u32::try_from(MAX_SOURCES).expect("small") {
            windows.record(
                &Event {
                    source: Ipv4Addr::from_bits(APP.to_bits() + source),
                    ..tcp(1, 443)
                },
                at(1),
            );
        }
        let summary = windows.seal(at(60), quality());

        assert_eq!(summary.sources.len(), MAX_SOURCES);
        assert_eq!(summary.untracked_new_conns, 1);
        assert_eq!(windows.seal(at(120), quality()).untracked_new_conns, 0);
    }

    #[test]
    fn a_minute_with_unknown_loss_makes_ten_minutes_unknown() {
        let mut windows = Windows::new(at(0));
        let lost = |lost_events| Quality {
            lost_events,
            observed: Duration::from_millis(30_400),
            ..Quality::default()
        };
        windows.seal(at(60), lost(Some(3)));
        let summary = windows.seal(at(120), lost(Some(4)));
        assert_eq!(summary.last_minute.lost_events, Some(4));
        assert_eq!(summary.last_minute.observed_seconds, 30);
        assert_eq!(summary.last_10_minutes.lost_events, Some(7));

        let summary = windows.seal(at(180), lost(None));
        assert_eq!(summary.last_10_minutes.lost_events, None);
    }

    /// Memory and time at the limits: every followed source at both of its
    /// limits in every minute. Run it alone, optimized, for the numbers in
    /// docs/EGRESS_WATCH.md:
    ///
    /// ```text
    /// cargo test --release -p sakala-egress-watch the_worst_case -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "a measurement, slow without optimization"]
    fn the_worst_case_stays_bounded() {
        let sources = u32::try_from(MAX_SOURCES).expect("small") + 44;
        let destinations = u32::try_from(MAX_PAIRS_PER_MINUTE).expect("small") + 52;
        let mut windows = Windows::new(at(0));
        for minute in 0_u32..11 {
            let now = at(i64::from(minute) * 60);
            for source in 0..sources {
                for destination in 0..destinations {
                    windows.record(
                        &Event {
                            source: Ipv4Addr::from_bits(APP.to_bits() + source),
                            ..tcp(
                                minute * 5_000 + destination,
                                (minute * 3_000 + destination) as u16 + 1,
                            )
                        },
                        now,
                    );
                }
            }
            let started = std::time::Instant::now();
            let summary = windows.seal(now + Duration::from_secs(60), quality());
            let sealing = started.elapsed();

            assert_eq!(summary.sources.len(), MAX_SOURCES);
            assert!(windows.sealed.len() <= MINUTES);
            println!(
                "minute {minute}: sealed in {sealing:?}, summary of {} bytes",
                serde_json::to_vec(&summary).expect("json").len()
            );
        }
        let status = std::fs::read_to_string("/proc/self/status").expect("status");
        println!(
            "{:?}",
            status.lines().find(|line| line.starts_with("VmHWM"))
        );
    }
}
