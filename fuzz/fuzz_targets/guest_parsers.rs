//! The text parsers of `hafen-init` (PID 1): the kernel command line, `/proc/self/mountinfo`
//! (unmount order at shutdown), cgroup files, `/proc/uptime`, a process's `stat`, `status` and
//! `cmdline` (`docker top`; a container names its processes), interface names, netlink replies
//! of `nf_tables`, and the boot-time data mount. Their inputs come from the kernel, which a
//! container can influence (mount points, interface names), so none of them may panic.
//!
//! Input: one selector byte, then the file content.

#![no_main]

use hafen_init::boot::BootOptions;
use hafen_init::control::parse_proc_uptime;
use hafen_init::mounts::{data_mount, unmount_order};
use hafen_init::network::uplink_interface;
use hafen_init::{cgroups, nftables, procs};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&selector, content)) = data.split_first() else {
        return;
    };
    if selector % 8 == 0 {
        let _ = nftables::parse_replies(content);
        return;
    }
    let text = String::from_utf8_lossy(content);
    match selector % 8 {
        1 => {
            let (options, invalid) = BootOptions::parse(&text);
            for disk in [&options.data_disk, &options.selftest_disk]
                .into_iter()
                .flatten()
            {
                assert!(disk.starts_with("/dev/"), "accepted device {disk:?}");
            }
            let _ = invalid.iter().map(ToString::to_string).count();
            let _ = data_mount(options.data_disk.as_deref());
        }
        2 => {
            let order = unmount_order(&text);
            if let Some(i) = order.iter().position(|t| t == "/var/lib") {
                assert_eq!(i, order.len() - 1, "the data mount goes last");
            }
        }
        3 => {
            let _ = cgroups::parse_populated(&text);
            let _ = cgroups::parse_procs(&text);
        }
        4 => {
            let _ = parse_proc_uptime(&text);
        }
        5 => {
            let _ = uplink_interface(text.lines());
        }
        7 => {
            if let Some(mut process) = procs::parse_stat(&text) {
                procs::apply_status(&mut process, &text);
            }
            let (args, _) = procs::parse_cmdline(content);
            let len: usize = args.iter().map(|arg| arg.len()).sum();
            assert!(
                len <= 3 * hafen_guest_api::MAX_PROCESS_ARGS_LEN,
                "arguments are bounded"
            );
        }
        _ => {
            let _ = cgroups::is_container_group(&text);
        }
    }
});
