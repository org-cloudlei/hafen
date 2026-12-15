//! Runs the unit tests of the VM benchmark's console parser (`benches/vm/parse.rs`): the
//! benchmark itself is a `harness = false` target, which cannot run tests.

#[path = "../benches/vm/parse.rs"]
mod parse;

use std::time::Duration;

use parse::{ConsoleTimes, console_times};

const LOG: &str = "\
[    0.051693] random: crng init done
[    0.058468] Freeing unused kernel memory: 2688K
[    0.058514] Run /init as init process
   0.000021833s  INFO hafen_init::pid1: hafen-init starting version=\"0.0.0\"
   0.015417708s DEBUG hafen_init::pid1: mounted target=\"/sys/fs/cgroup\" fstype=\"cgroup2\"
   0.015464792s  INFO hafen_init::pid1: control channel listening port=1024
   0.016114375s DEBUG hafen_init::pid1: control connection accepted
";

#[test]
fn reads_kernel_and_init_milestones() {
    assert_eq!(
        console_times(LOG),
        ConsoleTimes {
            run_init: Some(Duration::from_micros(58_514)),
            init_listening: Some(Duration::from_nanos(15_464_792)),
        }
    );
}

#[test]
fn reads_run_init_from_the_root_disk() {
    let log = "[    0.020000] VFS: Mounted root (erofs filesystem) readonly on device 254:0.\n\
               [    0.021500] Run /sbin/init as init process\n";
    assert_eq!(
        console_times(log).run_init,
        Some(Duration::from_micros(21_500))
    );
}

#[test]
fn missing_or_garbled_lines_give_none() {
    assert_eq!(console_times(""), ConsoleTimes::default());
    let garbled = "[ x.y ] Run /init as init process\nnot-a-time control channel listening\n";
    assert_eq!(console_times(garbled), ConsoleTimes::default());
}

#[test]
fn first_occurrence_wins() {
    let log =
        "[    1.000000] Run /init as init process\n[    2.000000] Run /init as init process\n";
    assert_eq!(console_times(log).run_init, Some(Duration::from_secs(1)));
}
