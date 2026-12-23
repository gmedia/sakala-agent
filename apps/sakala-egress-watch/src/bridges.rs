//! Which addresses belong to workload containers.
//!
//! As in the egress firewall of `sakala-deployment`, every Docker bridge
//! network counts, that is every interface named `br-<id>`. The watcher has no
//! access to Docker, so it cannot tell the router's network apart; the agent
//! leaves out what is not a project.

use std::{
    io,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use ipnet::Ipv4Net;
use nix::ifaddrs::getifaddrs;
use tracing::warn;

use crate::event::Event;

/// Docker names the interface of a bridge network `br-<12 characters of ID>`.
const BRIDGE_PREFIX: &str = "br-";

/// Least time between two reads caused by an unknown address.
const MIN_REREAD_INTERVAL: Duration = Duration::from_secs(1);

/// One bridge: the node's own address on it, with the prefix of its network.
type Bridge = Ipv4Net;

pub struct Bridges {
    read: Box<dyn Fn() -> io::Result<Vec<Bridge>>>,
    bridges: Vec<Bridge>,
    read_at: Option<Instant>,
}

impl Bridges {
    /// The bridges of this node, not read yet.
    #[must_use]
    pub fn of_this_node() -> Self {
        Self {
            read: Box::new(read),
            bridges: Vec::new(),
            read_at: None,
        }
    }

    /// Reads the interfaces again. A failed read keeps what was known.
    pub fn refresh(&mut self) {
        self.read_at = Some(Instant::now());
        match (self.read)() {
            Ok(bridges) => self.bridges = bridges,
            Err(error) => warn!(%error, "the bridge addresses could not be read"),
        }
    }

    /// Whether a container opened this connection to something off its own
    /// network. A private source on no known bridge may be on a network created
    /// a moment ago, so it causes a read, at most one per second.
    pub fn is_outbound(&mut self, event: &Event) -> bool {
        if self.find(event.source).is_none()
            && event.source.is_private()
            && self
                .read_at
                .is_none_or(|read_at| read_at.elapsed() >= MIN_REREAD_INTERVAL)
        {
            self.refresh();
        }
        self.find(event.source)
            .is_some_and(|bridge| leaves(bridge, event))
    }

    fn find(&self, address: Ipv4Addr) -> Option<Bridge> {
        self.bridges
            .iter()
            .copied()
            .find(|bridge| bridge.contains(&address))
    }
}

/// The node's own address on the bridge opens connections to containers, not
/// for them. Containers of one network, such as the router and an app, talk to
/// each other all the time; only the node itself is a destination of interest
/// there.
fn leaves(bridge: Bridge, event: &Event) -> bool {
    event.source != bridge.addr()
        && (!bridge.contains(&event.destination) || event.destination == bridge.addr())
}

fn read() -> io::Result<Vec<Bridge>> {
    Ok(getifaddrs()?
        .filter(|interface| interface.interface_name.starts_with(BRIDGE_PREFIX))
        .filter_map(|interface| {
            let address = interface.address?.as_sockaddr_in()?.ip();
            let netmask = interface.netmask?.as_sockaddr_in()?.ip();
            Ipv4Net::with_netmask(address, netmask).ok()
        })
        .collect())
}

#[cfg(test)]
impl Bridges {
    /// Bridges that are never read from the machine running the test.
    pub fn fixed(bridges: &[&str]) -> Self {
        let bridges = bridges
            .iter()
            .map(|bridge| bridge.parse().expect("bridge"))
            .collect::<Vec<_>>();
        Self {
            read: Box::new(move || Ok(bridges.clone())),
            ..Self::of_this_node()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use super::*;

    fn outbound(source: [u8; 4], destination: [u8; 4]) -> bool {
        Bridges::fixed(&["10.78.0.1/24", "10.78.1.1/24"]).is_outbound(&Event {
            source: source.into(),
            destination: destination.into(),
            port: None,
        })
    }

    #[test]
    fn a_container_reaching_out_counts() {
        assert!(outbound([10, 78, 0, 2], [198, 51, 100, 7]));
        assert!(outbound([10, 78, 0, 2], [10, 78, 1, 2]), "another project");
        assert!(outbound([10, 78, 0, 2], [172, 17, 0, 1]), "the node");
        assert!(outbound([10, 78, 0, 2], [10, 78, 0, 1]), "its own gateway");
    }

    #[test]
    fn traffic_inside_a_network_or_from_elsewhere_does_not() {
        assert!(!outbound([10, 78, 0, 2], [10, 78, 0, 3]), "same network");
        assert!(!outbound([10, 78, 0, 1], [10, 78, 0, 2]), "from the node");
        assert!(!outbound([203, 0, 113, 5], [192, 0, 2, 1]), "a visitor");
        assert!(!outbound([192, 0, 2, 1], [198, 51, 100, 7]), "the node");
    }

    #[test]
    fn a_network_created_a_moment_ago_is_found_but_not_read_for_every_event() {
        let reads = Rc::new(Cell::new(0));
        let mut bridges = Bridges {
            read: Box::new({
                let reads = Rc::clone(&reads);
                move || {
                    reads.set(reads.get() + 1);
                    Ok(vec!["10.78.0.1/24".parse().expect("bridge")])
                }
            }),
            ..Bridges::of_this_node()
        };
        let event = |source: [u8; 4]| Event {
            source: source.into(),
            destination: [198, 51, 100, 7].into(),
            port: None,
        };

        assert!(!bridges.is_outbound(&event([203, 0, 113, 5])));
        assert_eq!(reads.get(), 0, "a public source is no container");
        assert!(bridges.is_outbound(&event([10, 78, 0, 2])));
        assert!(!bridges.is_outbound(&event([10, 99, 0, 2])));
        assert!(!bridges.is_outbound(&event([10, 99, 0, 3])));
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn the_interfaces_of_this_machine_can_be_read() {
        read().expect("getifaddrs works without privileges");
    }
}
