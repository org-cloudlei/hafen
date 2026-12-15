//! Runs the unit tests of the network benchmark's scenario logic (`benches/net/scenario.rs`):
//! the benchmark itself is a `harness = false` target, which cannot run tests.

#[path = "../benches/net/scenario.rs"]
#[allow(dead_code, reason = "the tests use only part of the module")]
mod scenario;

use std::time::Duration;

use scenario::{Direction, Path, Scenario, gbit_per_s, round_order, scenarios, split};

#[test]
fn scenario_ids_name_path_direction_and_streams() {
    let ids: Vec<String> = scenarios(&Path::ALL, &[Direction::H2g], &[1, 4])
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        ids,
        [
            "tcp-dnat-h2g-1x",
            "tcp-dnat-h2g-4x",
            "tcp-direct-h2g-1x",
            "tcp-direct-h2g-4x",
            "vsock-h2g-1x",
            "vsock-h2g-4x",
        ]
    );
    let g2h = Scenario {
        path: Path::Vsock,
        direction: Direction::G2h,
        streams: 8,
    };
    assert_eq!(g2h.to_string(), "vsock-g2h-8x");
}

#[test]
fn rounds_rotate_the_start() {
    let all = scenarios(&[Path::Dnat], &Direction::ALL, &[1]);
    assert_eq!(round_order(&all, 0), all);
    assert_eq!(round_order(&all, 1), [all[1], all[0]]);
    assert_eq!(round_order(&all, 2), all);
    assert_eq!(round_order(&[], 3), []);
}

#[test]
fn split_covers_every_byte() {
    assert_eq!(split(10, 4), [3, 3, 2, 2]);
    assert_eq!(split(8, 4), [2, 2, 2, 2]);
    assert_eq!(split(5, 1), [5]);
    assert_eq!(split(5, 0), [5], "0 streams count as 1");
    assert_eq!(split(1 << 30, 3).iter().sum::<u64>(), 1 << 30);
}

#[test]
fn gbit_per_s_uses_decimal_units() {
    // 1 GiB in one second: 8.589934592 Gbit/s.
    let rate = gbit_per_s(1 << 30, Duration::from_secs(1));
    assert!((rate - 8.589_934_592).abs() < 1e-9, "{rate}");
    assert!((gbit_per_s(5_000_000_000, Duration::from_secs(1)) - 40.0).abs() < 1e-9);
    assert!(gbit_per_s(1, Duration::ZERO).is_infinite());
}
