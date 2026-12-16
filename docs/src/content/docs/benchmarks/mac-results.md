---
title: Mac performance measurements
description: Measured startup, memory, networking and bind-mount performance on the development Mac, with the conditions and targets for each test.
---

These are development measurements from **15 December 2026** on a
[MacBook Pro with an Apple M5 Pro and 64 GB of memory](https://github.com/org-cloudlei/hafen/blob/main/bench/hardware.md).
The tests used different revisions and loads. They predate the combined BuildKit
changes. Each section links to its protocol, hardware details and limitations.

## File sharing

A real `npm ci` installed the same 394 packages and produced the same files on
each side. The median of ten runs after warm-up showed the cost of writing many
small files to the shared directory.

| Location of `node_modules` | Median | Relative to native |
|---|---:|---:|
| Native Mac directory | 1,568 ms | 1.00× |
| Container on a bind mount | 7,848 ms | 5.01× |
| Container with a named volume | 2,213 ms | 1.41× |

The bind mount missed its **1.5×** target. For a dependency-heavy project, keep
the source on the Mac and use a [named volume for dependencies](../../reference/file-sharing/).
This workaround changes the storage path. It leaves the bind-mount target open
in [#43](https://github.com/org-cloudlei/hafen/issues/43). The Mac was busy during
the run. A separate 1 GiB sequential read with a cold guest cache reached
5.20 GB/s against a 2 GB/s target.

[File sharing measurements and reproduction](https://github.com/org-cloudlei/hafen/blob/main/bench/fs.md)

## Networking

With a larger bridge and veth MTU, the median upload across three alternating
boots increased from **20.58 to 79.21 Gbit/s**. The test sent one TCP stream to a
published container port through the guest IP. This path bypasses the Mac's
`localhost` forwarder.

| Guest IP, one stream | Before | After |
|---|---:|---:|
| Upload, median of boot medians | 20.58 Gbit/s | 79.21 Gbit/s |
| Download, median of boot medians | 71.89 Gbit/s | 70.98 Gbit/s |

The three upload medians after the change ranged from 42.38 to 84.36 Gbit/s.
Each exceeded the 40 Gbit/s target, although one individual sample fell to
29.65 Gbit/s. Download varied between boots.

[Network measurements and reproduction](https://github.com/org-cloudlei/hafen/blob/main/bench/network.md#published-port-upload-after-142)

## VM and daemon

The VM boot test used an earlier 900 KiB root disk and measured readiness of
the guest control channel. Starting a container or opening the app takes additional work.

| Measurement | Result | Target |
|---|---:|---:|
| VM cold start, 100 runs | 120.2 ms median, 123.9 ms p99 | ≤ 150 ms median |
| Resume from pause, 100 runs | 0.44 ms median | ≤ 100 ms |
| Restore from disk, 100 runs | 187.2 ms median | Separate deep-sleep path |
| Idle daemon, release build with VM | 3.4 MiB physical footprint | ≤ 15 MB |

In three 60-second idle runs per configuration, the space-efficient allocator
reduced the median daemon footprint from 9.8 to 3.4 MiB. This measures the host
process. Guest RAM and the desktop app have separate budgets.

[VM measurements](https://github.com/org-cloudlei/hafen/blob/main/bench/vm.md#update-105-boot-from-the-erofs-root-disk)
and [daemon memory measurements](https://github.com/org-cloudlei/hafen/blob/main/bench/memory.md)

## Desktop app

The integrated release app on macOS 27.3 rendered its first frame **571.4 ms**
after process launch on the first run and **130.7–133.1 ms** on the next four
runs. The startup probe used a disconnected socket. A repeatable cold launch
within 300 ms remains unverified in [#30](https://github.com/org-cloudlei/hafen/issues/30).

With a live VM, the app scrolled 100,000 lines at 119.6 fps smoothly and 119.4 fps
with random jumps. The window used 73.2 MB at idle and 68.6 MB in a second run
after settling with host shares disabled. Both were below 80 MB. Both recorded
some CPU time during the 60-second interval.

[App measurements and manual checks](https://github.com/org-cloudlei/hafen/blob/main/bench/app.md#integrated-app-on-macos-273)

See the [benchmark methodology](../methodology/) for controlled comparisons and the
[engine comparison](../../compatibility/mac-results/) for Docker compatibility.
