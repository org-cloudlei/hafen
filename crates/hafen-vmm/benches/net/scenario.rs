//! Scenarios and throughput arithmetic of the network benchmark: pure logic, unit-tested through
//! `tests/bench_net_scenario.rs` (a `harness = false` bench cannot run tests itself).

use std::fmt;
use std::time::Duration;

/// How the host reaches the guest's server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, clap::ValueEnum)]
pub(crate) enum Path {
    /// TCP over virtio-net (VZ NAT) to the published port: `hafen-init`'s nftables DNAT rule
    /// forwards it to the server. Closest to the future published-port path.
    Dnat,
    /// TCP over virtio-net (VZ NAT) straight to the server's port: the same path without DNAT.
    Direct,
    /// vsock (Virtualization.framework's socket device): the transport baseline.
    Vsock,
}

impl Path {
    pub(crate) const ALL: [Self; 3] = [Self::Dnat, Self::Direct, Self::Vsock];

    fn id(self) -> &'static str {
        match self {
            Self::Dnat => "tcp-dnat",
            Self::Direct => "tcp-direct",
            Self::Vsock => "vsock",
        }
    }
}

/// Which way the data flows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, clap::ValueEnum)]
pub(crate) enum Direction {
    /// Host to guest: the host sends, the guest's sink receives (a client uploading to a
    /// published port).
    H2g,
    /// Guest to host: the guest's source sends, the host receives (a client downloading).
    G2h,
}

impl Direction {
    pub(crate) const ALL: [Self; 2] = [Self::H2g, Self::G2h];

    fn id(self) -> &'static str {
        match self {
            Self::H2g => "h2g",
            Self::G2h => "g2h",
        }
    }
}

/// One measured combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Scenario {
    pub(crate) path: Path,
    pub(crate) direction: Direction,
    /// Parallel connections that share the bytes of one sample.
    pub(crate) streams: u32,
}

impl fmt::Display for Scenario {
    /// The scenario id in the result document, e.g. `tcp-dnat-h2g-4x`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}-{}-{}x",
            self.path.id(),
            self.direction.id(),
            self.streams
        )
    }
}

/// Every combination, in the order paths × directions × streams.
pub(crate) fn scenarios(
    paths: &[Path],
    directions: &[Direction],
    streams: &[u32],
) -> Vec<Scenario> {
    let mut out = Vec::new();
    for &path in paths {
        for &direction in directions {
            for &streams in streams {
                out.push(Scenario {
                    path,
                    direction,
                    streams,
                });
            }
        }
    }
    out
}

/// The scenarios of round `round` (0-based) of an interleaved run: all of them, starting one
/// further each round, so slow drift hits every scenario alike.
pub(crate) fn round_order(scenarios: &[Scenario], round: usize) -> Vec<Scenario> {
    if scenarios.is_empty() {
        return Vec::new();
    }
    let start = round % scenarios.len();
    scenarios[start..]
        .iter()
        .chain(&scenarios[..start])
        .copied()
        .collect()
}

/// Splits `bytes` over `streams` connections as evenly as possible (the first ones get the
/// remainder).
pub(crate) fn split(bytes: u64, streams: u32) -> Vec<u64> {
    let streams = u64::from(streams.max(1));
    let (share, rest) = (bytes / streams, bytes % streams);
    (0..streams).map(|i| share + u64::from(i < rest)).collect()
}

/// Throughput in Gbit/s (10⁹ bits per second) of `bytes` in `elapsed`.
#[expect(
    clippy::cast_precision_loss,
    reason = "byte counts stay far below 2^53"
)]
pub(crate) fn gbit_per_s(bytes: u64, elapsed: Duration) -> f64 {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return f64::INFINITY;
    }
    bytes as f64 * 8.0 / seconds / 1e9
}
