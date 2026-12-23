//! Opens new UDP flows at a fixed rate, to measure `sakala-egress-watch`.
//!
//! Every packet goes to 198.18.0.0/15, the range RFC 2544 reserves for
//! benchmarks, which no public host uses. Route it to a namespace of your own
//! first, as `scripts/smoke-egress-watch.sh` does.
//!
//! ```text
//! flood <flows per second> <seconds>
//! ```

use std::{
    env,
    net::{Ipv4Addr, UdpSocket},
    thread,
    time::{Duration, Instant},
};

const BENCHMARK_RANGE: u32 = 0xc612_0000;
const BENCHMARK_ADDRESSES: u32 = 1 << 17;

fn main() {
    let mut arguments = env::args().skip(1).map(|value| value.parse::<u32>());
    let (Some(Ok(rate)), Some(Ok(seconds))) = (arguments.next(), arguments.next()) else {
        eprintln!("usage: flood <flows per second> <seconds>");
        std::process::exit(2);
    };
    let socket = UdpSocket::bind("0.0.0.0:0").expect("a UDP socket");
    let started = Instant::now();
    let tick = Duration::from_millis(5);
    let per_tick = (rate / 200).max(1);
    let (mut sent, mut failed) = (0_u32, 0_u32);
    let mut next = started;
    while started.elapsed() < Duration::from_secs(seconds.into()) {
        for _ in 0..per_tick {
            // Another address each time, in an order that looks random.
            let address = sent.wrapping_mul(2_654_435_761) % BENCHMARK_ADDRESSES;
            let port = u16::try_from(sent % 60_000 + 1).expect("below 65536");
            let target = Ipv4Addr::from_bits(BENCHMARK_RANGE + address);
            failed += u32::from(socket.send_to(b"x", (target, port)).is_err());
            sent += 1;
        }
        // Without catching up: a pause must not turn into a burst.
        next = (next + tick).max(Instant::now());
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    println!(
        "sent {sent} flows in {:.1} s, {failed} failed",
        started.elapsed().as_secs_f64()
    );
}
