//! Reads the lines of `conntrack -E -e NEW`, such as
//!
//! ```text
//!     [NEW] tcp      6 120 SYN_SENT src=10.78.0.2 dst=198.51.100.7 sport=40652 dport=80 [UNREPLIED] src=198.51.100.7 dst=192.0.2.1 sport=80 dport=40652
//! ```
//!
//! The first `src` and `dst` are the original direction: who opened the
//! connection, before NAT. The second pair is the reply the kernel expects,
//! where `dst` is already the node's own address.

use std::{collections::HashMap, net::Ipv4Addr, str};

use sakala_agent_protocol::EgressProtocol;

/// No line `conntrack` prints comes near this. A longer one is skipped, so a
/// stream without line breaks cannot grow the buffer.
const MAX_LINE_BYTES: usize = 4_096;

const NEW_MARK: &str = "[NEW]";

/// A new connection in its original direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Event {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    /// `None` for a protocol without ports, such as ICMP.
    pub port: Option<(EgressProtocol, u16)>,
}

/// `None` when the line is not a new IPv4 connection.
#[must_use]
pub fn parse(line: &str) -> Option<Event> {
    let mut words = line
        .split_ascii_whitespace()
        .skip_while(|word| *word != NEW_MARK)
        .skip(1);
    let protocol = match words.next()? {
        "tcp" => EgressProtocol::Tcp,
        "udp" => EgressProtocol::Udp,
        _ => EgressProtocol::Other,
    };
    let mut original = HashMap::<&str, &str>::with_capacity(4);
    for (key, value) in words.filter_map(|word| word.split_once('=')) {
        // The second `src` starts the reply direction.
        if key == "src" && original.contains_key(key) {
            break;
        }
        original.insert(key, value);
    }
    Some(Event {
        source: original.get("src")?.parse().ok()?,
        destination: original.get("dst")?.parse().ok()?,
        port: match original.get("dport") {
            Some(port) => Some((protocol, port.parse().ok()?)),
            None => None,
        },
    })
}

/// Cuts a byte stream into lines, across reads, without ever holding more than
/// [`MAX_LINE_BYTES`] of an unfinished one.
#[derive(Default)]
pub struct Lines {
    unfinished: Vec<u8>,
    skipping: bool,
}

impl Lines {
    /// Calls `line` for each line `bytes` completes: `None` for one that is not
    /// text or too long.
    pub fn feed(&mut self, bytes: &[u8], mut line: impl FnMut(Option<&str>)) {
        let mut rest = bytes;
        while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
            let (head, tail) = rest.split_at(end);
            rest = &tail[1..];
            if self.skipping || self.unfinished.len() + head.len() > MAX_LINE_BYTES {
                line(None);
            } else if self.unfinished.is_empty() {
                line(str::from_utf8(head).ok());
            } else {
                self.unfinished.extend_from_slice(head);
                line(str::from_utf8(&self.unfinished).ok());
            }
            self.unfinished.clear();
            self.skipping = false;
        }
        if self.skipping || self.unfinished.len() + rest.len() > MAX_LINE_BYTES {
            self.skipping = true;
            self.unfinished.clear();
        } else {
            self.unfinished.extend_from_slice(rest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from conntrack-tools 1.4.8 on Linux 6.18; every address is a
    /// documentation or test address.
    const CAPTURED: &str = include_str!("../tests/fixtures/conntrack-new.txt");

    fn event(
        source: [u8; 4],
        destination: [u8; 4],
        port: Option<(EgressProtocol, u16)>,
    ) -> Option<Event> {
        Some(Event {
            source: source.into(),
            destination: destination.into(),
            port,
        })
    }

    #[test]
    fn captured_lines_give_the_side_that_opened_the_connection() {
        let app = [10, 78, 0, 2];
        let events = CAPTURED.lines().map(parse).collect::<Vec<_>>();

        assert_eq!(
            events,
            vec![
                event(app, [198, 51, 100, 7], Some((EgressProtocol::Tcp, 80))),
                event(app, [198, 51, 100, 7], Some((EgressProtocol::Tcp, 81))),
                event(app, [10, 78, 0, 1], Some((EgressProtocol::Tcp, 22))),
                event(app, [203, 0, 113, 9], Some((EgressProtocol::Udp, 5353))),
                event(app, [198, 51, 100, 53], Some((EgressProtocol::Udp, 53))),
                event(app, [10, 78, 0, 3], Some((EgressProtocol::Tcp, 8000))),
                event(app, [198, 51, 100, 8], None),
            ]
        );
    }

    #[test]
    fn a_timestamp_and_a_protocol_known_by_number_are_accepted() {
        assert_eq!(
            parse(
                "[1798032300.429452]\t    [NEW] unknown  47 600 src=10.78.0.2 dst=203.0.113.1 [UNREPLIED] src=203.0.113.1 dst=192.0.2.1"
            ),
            event([10, 78, 0, 2], [203, 0, 113, 1], None)
        );
    }

    #[test]
    fn anything_else_is_not_an_event() {
        for line in [
            "",
            "[NEW]",
            "[NEW] tcp 6 120 SYN_SENT",
            "[NEW] tcp 6 120 SYN_SENT src=10.78.0.2",
            "[NEW] tcp 6 120 SYN_SENT src=10.78.0.2 dst=198.51.100.7 sport=1 dport=70000",
            "[NEW] tcp 6 120 SYN_SENT src=nonsense dst=198.51.100.7 sport=1 dport=80",
            "[NEW] tcp 6 120 SYN_SENT src=2001:db8::2 dst=2001:db8::7 sport=1 dport=80",
            "[DESTROY] tcp 6 src=10.78.0.2 dst=198.51.100.7 sport=1 dport=80",
        ] {
            assert_eq!(parse(line), None, "{line:?}");
        }
    }

    fn lines(chunks: &[&[u8]]) -> Vec<Option<String>> {
        let mut splitter = Lines::default();
        let mut seen = Vec::new();
        for chunk in chunks {
            splitter.feed(chunk, |line| seen.push(line.map(str::to_owned)));
            assert!(splitter.unfinished.len() <= MAX_LINE_BYTES);
        }
        seen
    }

    #[test]
    fn lines_are_joined_across_reads() {
        assert_eq!(
            lines(&[b"one\ntw", b"o", b"\n\nthree\nunfinished"]),
            vec![
                Some("one".to_owned()),
                Some("two".to_owned()),
                Some(String::new()),
                Some("three".to_owned()),
            ]
        );
    }

    #[test]
    fn an_endless_line_is_dropped_and_the_next_one_is_read() {
        let endless = vec![b'x'; MAX_LINE_BYTES];

        assert_eq!(
            lines(&[&endless, &endless, &endless, b"x\nnext\n", b"\xff\n"]),
            vec![None, Some("next".to_owned()), None]
        );
    }
}
