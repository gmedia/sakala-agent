//! What the kernel says about lost events and its connection table, read from
//! `/proc` of the watcher's own network namespace. Everything here is optional:
//! a value that cannot be read is unknown, never an error.

use std::{collections::HashSet, fs, path::Path};

const NETLINK_SOCKETS: &str = "/proc/net/netlink";
const CONNTRACK_STATISTICS: &str = "/proc/net/stat/nf_conntrack";
const CONNTRACK_COUNT: &str = "/proc/sys/net/netfilter/nf_conntrack_count";
const CONNTRACK_MAX: &str = "/proc/sys/net/netfilter/nf_conntrack_max";
const CONNTRACK_EVENTS: &str = "/proc/sys/net/netfilter/nf_conntrack_events";

/// `NETLINK_NETFILTER` in `linux/netlink.h`.
const NETLINK_NETFILTER: u64 = 12;

/// How many messages the kernel threw away because the buffer of a netfilter
/// socket of `process` was full. `conntrack` subscribes to new connections
/// only, so each message is one connection.
///
/// The sockets are found through the open files of the process. Their netlink
/// port does not name it: `conntrack` opens two, and only the first gets the
/// process ID as its port.
#[must_use]
pub fn lost_events(process: u32) -> Option<u64> {
    socket_drops(&read(NETLINK_SOCKETS)?, &socket_inodes(process)?)
}

fn socket_inodes(process: u32) -> Option<HashSet<u64>> {
    Some(
        fs::read_dir(format!("/proc/{process}/fd"))
            .ok()?
            .filter_map(|file| {
                let target = fs::read_link(file.ok()?.path()).ok()?;
                let inode = target.to_str()?.strip_prefix("socket:[")?;
                inode.strip_suffix(']')?.parse().ok()
            })
            .collect(),
    )
}

/// Packets dropped so far because their connection could not be followed.
#[must_use]
pub fn refused_connections() -> Option<u64> {
    dropped_by_conntrack(&read(CONNTRACK_STATISTICS)?)
}

#[must_use]
pub fn conntrack_entries() -> Option<u64> {
    read_number(CONNTRACK_COUNT)
}

#[must_use]
pub fn conntrack_max() -> Option<u64> {
    read_number(CONNTRACK_MAX)
}

/// Whether the kernel sends connection events at all. A node can turn them off
/// with a sysctl, and `conntrack` then waits forever without an error.
#[must_use]
pub fn events_enabled() -> bool {
    read_number(CONNTRACK_EVENTS) != Some(0)
}

fn read(path: &str) -> Option<String> {
    fs::read_to_string(Path::new(path)).ok()
}

fn read_number(path: &str) -> Option<u64> {
    read(path)?.trim().parse().ok()
}

/// Splits a table with a header row into rows of the named columns.
fn columns<'a>(
    table: &'a str,
    names: &[&str],
) -> Option<impl Iterator<Item = Vec<&'a str>> + use<'a>> {
    let mut lines = table.lines();
    let header = lines.next()?.split_ascii_whitespace().collect::<Vec<_>>();
    let positions = names
        .iter()
        .map(|name| header.iter().position(|column| column == name))
        .collect::<Option<Vec<_>>>()?;
    Some(lines.filter_map(move |line| {
        let values = line.split_ascii_whitespace().collect::<Vec<_>>();
        positions
            .iter()
            .map(|position| values.get(*position).copied())
            .collect()
    }))
}

/// `None` when none of the sockets is a netfilter socket.
fn socket_drops(table: &str, sockets: &HashSet<u64>) -> Option<u64> {
    let drops = columns(table, &["Eth", "Inode", "Drops"])?
        .filter(|row| {
            row[0].parse() == Ok(NETLINK_NETFILTER)
                && row[1].parse().is_ok_and(|inode| sockets.contains(&inode))
        })
        .map(|row| row[2].parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    (!drops.is_empty()).then(|| drops.iter().sum())
}

/// One row per CPU, in hexadecimal.
fn dropped_by_conntrack(table: &str) -> Option<u64> {
    columns(table, &["drop"])?
        .map(|row| u64::from_str_radix(row[0], 16).ok())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOCKETS: &str = "\
sk               Eth Pid        Groups   Rmem     Wmem     Dump  Locks    Drops    Inode
0000000000000000 0   4711       00000000 0        0        0     2        9        101
0000000000000000 12  0          00000000 0        0        0     2        0        102
0000000000000000 12  4711       00000000 0        0        0     2        0        103
0000000000000000 12  2586410297 00000001 213504   0        0     2        1234     104
0000000000000000 12  2586410298 00000001 213504   0        0     2        77       105
";

    const STATISTICS: &str = "\
entries  clashres found new invalid ignore delete chainlength insert insert_failed drop early_drop icmp_error  expect_new expect_create expect_delete search_restart
0000000a  00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 0000000f 00000002 00000000  00000000 00000000 00000000 00000000
0000000a  00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000000 00000010 00000000 00000000  00000000 00000000 00000000 00000000
";

    #[test]
    fn the_drops_of_the_readers_own_netfilter_sockets_are_found() {
        let drops = |inodes: &[u64]| socket_drops(SOCKETS, &inodes.iter().copied().collect());

        assert_eq!(drops(&[101, 103, 104]), Some(1234));
        assert_eq!(drops(&[103]), Some(0));
        assert_eq!(drops(&[101]), None, "a socket of another protocol");
        assert_eq!(drops(&[]), None);
        assert_eq!(socket_drops("", &HashSet::from([104])), None);
        assert_eq!(socket_drops("sk Eth\n0 12\n", &HashSet::from([104])), None);
    }

    #[test]
    fn the_sockets_of_a_process_are_read_from_its_open_files() {
        let _socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("socket");

        assert!(
            !socket_inodes(std::process::id())
                .expect("own files")
                .is_empty()
        );
        assert_eq!(socket_inodes(u32::MAX), None);
    }

    #[test]
    fn refused_connections_are_summed_over_every_cpu() {
        assert_eq!(dropped_by_conntrack(STATISTICS), Some(31));
        assert_eq!(dropped_by_conntrack("entries drop\n0 zz\n"), None);
        assert_eq!(dropped_by_conntrack("entries found\n0 1\n"), None);
    }
}
