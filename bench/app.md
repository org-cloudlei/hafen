# Desktop app (GPUI spike): results

Results of the Phase 0 GPUI spike (#23, checks #24–#30) against the conditions in PLAN.md 8.3.
GPUI is pinned to `=0.3.0` (`gpui`, `gpui_platform`); everything below is from
`crates/hafen-app` and `crates/hafen-ui` on the baseline Mac (`hardware.md`), macOS 27.2.1,
2026-12-15.

```sh
cargo build --release -p hafen-app
target/release/hafen-app --startup-probe            # main → first frame, JSON
target/release/hafen-app --bench-scroll --seconds 8 # 100,000-line log, smooth and jump phases
cargo run -p hafen-app --features snapshots -- --snapshots target/app-renders [--socket PATH] [--act NAME]
cargo run -p hafen-ui --example status_item --features render-snapshots
```

## Measurements

The app was connected to a signed `hafend` from the same tree with a running VM (isolated
sockets, state, data disk and MAC file; containers `nginx:alpine` and an `alpine` ticker).
The Mac was busy with other builds (load average 9–13), so the frame times below are not from
an idle machine.

| What | Result | Condition |
|---|---|---|
| `main` → first frame, warm, 6 runs | 146.7–166.8 ms (median 160.6 ms) | cold start ≤ 300 ms |
| `main` → first frame, first launch after a fresh build | 335.9 ms (one sample, earlier build) | cold start ≤ 300 ms |
| Scroll 100,000 lines, smooth, 8 s | 119.8 fps, p50 8.33 ms, p95 11.0 ms, p99 12.1 ms, max 20.1 ms, 1 frame over 16.7 ms | ≥ 60 fps |
| Scroll 100,000 lines, random jumps, 8 s | 119.8 fps, p50 8.33 ms, p95 11.8 ms, p99 12.3 ms, max 21.5 ms, 1 frame over 16.7 ms | ≥ 60 fps |
| Idle, window open, connected, 60 s | 0.00 s CPU time added (`ps`), 0.0 % CPU, 4 idle wakeups in a 5 s `top` sample | 0 % CPU when idle |
| Idle memory (`footprint`) | `phys_footprint` 59 MB, peak 154 MB | idle RAM ≤ 80 MB |

Display: 120 Hz (refresh 8.33 ms), viewport 1180×761 points, scale 2. An earlier run of the
same benchmark on a quieter machine had p99 8.35 ms and no frame over the 60 Hz budget.

Notes:

- The startup probe measures from `main` to the first presented frame; process launch by
  `exec` comes on top (238–394 ms from `exec` to the first frame in five earlier runs). GPUI
  compiles its Metal shaders at start (`runtime_shaders`, see AGENTS.md), which is part of every
  launch. A cold start after a reboot or with an empty file cache was not measured (it needs
  host changes this spike does not make). The first-launch sample above exceeds 300 ms.
- The peak footprint is reached before the window settles (its cause was not profiled); the
  idle value is what the app keeps.
- The app never polls an idle daemon: it refreshes on daemon events, window activation and ⌘R,
  and once a second only while the VM is starting or stopping.

## Conditions (PLAN.md 8.3)

| Criterion | | Status | Evidence |
|---|---|---|---|
| VoiceOver operates sidebar, lists, buttons, tabs and logs | Must | automated only | AccessKit roles and labels on every control and every text a user must hear; `workspace::tests` read the tree (`debug_a11y_tree_json`) and activate controls through it. Not yet tried with VoiceOver itself. |
| Full keyboard navigation, visible focus | Must | met (automated) | Tab/⇧Tab, arrows, Home/End and ⌘↑/⌘↓ in the sidebar, lists and tabs, ⌘1/⌘2 for the pages (⌘3–⌘6 for the lab pages with `--lab`), Return/Space on buttons; tests drive them with simulated keystrokes (e.g. copying the example command with Tab, Tab, Return). Every focusable control draws a focus ring for keyboard focus (`focus_visible`). |
| Menu bar icon with menu | Must | met (native check) | The standalone check verified a visible AppKit status item, the original 18 pt template at both scales, tooltip updates and a native menu action reaching the app's channel. |
| Text input with IME, copy/paste, system shortcuts | Must | met (automated) | `text_input.rs` implements GPUI's input handler: marked text, composition inside text, UTF-16 ranges with emoji and CJK, grapheme backspace, macOS word movement, ⌘C/⌘X/⌘V/⌘A bindings. A real Japanese/Chinese input source was not tried. |
| Log view with 100,000 lines ≥ 60 fps | Must | met | Table above. |
| Embedded terminal (`alacritty_terminal`) | Must | met | Lab page with a local shell in a PTY; tests run a program and send input through the session. |
| Cold start ≤ 300 ms, idle RAM ≤ 80 MB | Must | RAM met; start-up met warm, not on a first launch | Table above. |
| Dark/light and accent color follow the system | Should | partly | Light/dark follows `WindowAppearance` live; the accent is Hafen's own teal, not the system accent. |
| Native app menu bar, window restoration, notifications | Should | partly | Native menus (Hafen with Services, Edit, View, Window). No window restoration or notifications yet. |
| Localization (Fluent) | Should | not started | |

## Live engine features

What the default app (without `--lab`) does against a real `hafend`, checked on the isolated VM
above and recorded with `--snapshots --act ticker` (offscreen renders of the app's own window):

- Engine state over gRPC (`GetInfo`), with "Connecting", "Engine not reachable" (reason and the
  start command) and reconnect with backoff (1, 2, 4, 8, 15 s).
- Container list (`ContainerService.List`), refreshed about 110 ms after a `docker` command
  through the event stream.
- Start, Stop and Restart of the selected container, with progress labels and errors as alerts.
- The selected container's log (`ContainerService.Logs`, last 1,000 entries, at most 5,000 kept,
  stdout and stderr marked), following new output and resubscribing after a stop/start or a
  restart.
- For an empty list with the VM running: a copyable
  `DOCKER_HOST=unix://… docker run -d --name hello -p 127.0.0.1:8080:80 nginx:alpine` with the
  Docker socket the daemon reports. Run as shown, `http://localhost:8080` answered 200 with
  nginx's welcome page.

## Menu bar and app icon

GPUI 0.3 has no status item API. Hafen uses `tray-icon` on the same AppKit event loop.
The menu bar combines the two original `design/app/HafenTemplate` PNGs into one template
image. AppKit selects the matching scale and tints the mask. Only the button opacity changes
with engine state. The Dock and Finder use the unmodified `design/app/Hafen.icns`.

The `status_item` example runs on the main thread in its own process. It inspects the installed
button and the menu passed to `tray-icon`, invokes Refresh through AppKit and checks the received
action ID. This is a functional check. Visual inspection in both appearances is still useful.
The signed bundle was launched twice against one test VM. The container stayed up when the app
quit and accepted an exec command after the app reopened.

## Manual steps left

These need a person at the Mac, or permissions the spike does not take:

1. VoiceOver (⌘F5): walk the sidebar, the container list, the detail tabs, the action buttons and
   the log; check that every item is announced with its role and label.
2. A Japanese or Chinese input source in the text input lab page (`--lab`): compose, convert,
   commit, and copy/paste with ⌘C/⌘V.
3. Check how the status icon looks on light and dark menu bars.
4. Measure a cold start after a reboot.
