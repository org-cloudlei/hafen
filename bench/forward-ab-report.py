#!/usr/bin/env python3
"""Evaluation for bench/forward-ab.sh: guest probes, the switch check, per-boot rows, the verdict.

    forward-ab-report.py check --expect 0|1|any PROBE [CONSOLE_LOG]
        Exits 1 with a reason unless the probe's uplink has the expected threaded NAPI value and,
        for 0/1, the console log agrees (hafen-init logs "threaded NAPI on uplink <dev>" only when
        it enabled it). "any" checks only that an uplink was found.
    forward-ab-report.py boot [--floor G] NET_TXT BEFORE AFTER
        One tab-separated row: upload minimum, samples below the floor, uplink, threaded value,
        and per vCPU (a/b/...) NET_RX softirqs, busy % and softirq % between the two probes.
    forward-ab-report.py summary [--floor G] RESULTS_TSV WORK_DIR
        Per side: median of boot medians, all samples' minimum and count below the floor, guest
        CPU; then the verdict (see VERDICT below).
    forward-ab-report.py --self-test

A probe is the output of the guest command in forward-ab.sh: "uplink <dev>", "threaded <value>",
"softirq NET_RX: <per vCPU>" and the "cpuN ..." lines of /proc/stat.
"""

import argparse
import re
import statistics
import sys
import unittest
from pathlib import Path

# hafen-init logs this, then the interface, after enabling threaded NAPI
# (guest/hafen-init/src/uplink.rs).
ENABLED_LOG = "threaded NAPI on uplink"

# Thresholds of the verdict, in percent of the base's median.
LOSS = 5.0
GAIN = 5.0
# Boots per side before a verdict.
MIN_BOOTS = 3

VERDICT = f"""\
verdict rules: REJECT if the candidate's upload or download median is more than {LOSS:g} % below
the base's, or more of its samples fall below the floor. PROMISING if, in addition, it is ahead
on upload in every ABBA round and gains at least {GAIN:g} % on upload or has fewer samples below
the floor. Otherwise NO EFFECT. Fewer than {MIN_BOOTS} boots per side: INCONCLUSIVE (with 2,
noise alone puts the candidate ahead in every round one time in four)."""


class ProbeError(ValueError):
    pass


def parse_probe(text):
    """The probe as a dict: uplink, threaded, net_rx (list), cpus (list of tick lists)."""
    probe = {"uplink": "", "threaded": "", "net_rx": [], "cpus": []}
    for line in text.splitlines():
        fields = line.split()
        if not fields:
            continue
        if fields[0] == "uplink":
            probe["uplink"] = fields[1] if len(fields) > 1 else ""
        elif fields[0] == "threaded":
            probe["threaded"] = fields[1] if len(fields) > 1 else ""
        elif fields[:2] == ["softirq", "NET_RX:"]:
            probe["net_rx"] = [int(v) for v in fields[2:]]
        elif re.fullmatch(r"cpu\d+", fields[0]):
            probe["cpus"].append([int(v) for v in fields[1:]])
    return probe


def check(probe, expect, console=None):
    """None if the switch is as expected, else the reason."""
    if not probe["uplink"]:
        return "no uplink: the guest has no default route"
    if expect == "any":
        return None
    value = probe["threaded"]
    if value != expect:
        hint = {
            "missing": "the guest kernel has no threaded NAPI switch",
        }.get(value, "is the rootfs built from this tree (cargo xtask rootfs) and does the "
                     "daemon know HAFEN_EXPERIMENTAL_THREADED_NAPI?")
        return f"{probe['uplink']}: threaded is {value or 'unreadable'}, expected {expect} ({hint})"
    if console is not None:
        logged = [line for line in console.splitlines() if ENABLED_LOG + " " in line]
        if expect == "1" and not any(f"{ENABLED_LOG} {probe['uplink']} " in line for line in logged):
            return f"{probe['uplink']}: threaded is 1 but hafen-init did not log enabling it"
        if expect == "0" and logged:
            return f"hafen-init enabled threaded NAPI on a base boot: {logged[0].strip()}"
    return None


def samples(net_txt):
    """(uploads, downloads) of the measured samples, without the warm-up, and the medians."""
    ups, downs, median = [], [], None
    for line in net_txt.splitlines():
        fields = line.split()
        if len(fields) == 3 and fields[0].isdigit():
            ups.append(float(fields[1]))
            downs.append(float(fields[2]))
        elif len(fields) == 3 and fields[0] == "median":
            median = (float(fields[1]), float(fields[2]))
    if not ups or median is None:
        raise ProbeError("no samples in container-net.py's output")
    return ups, downs, median


def per_cpu(before, after):
    """Per vCPU between two probes: NET_RX softirqs, busy %, softirq %."""
    rx = [b - a for a, b in zip(before["net_rx"], after["net_rx"])]
    busy, soft = [], []
    for a, b in zip(before["cpus"], after["cpus"]):
        delta = [y - x for x, y in zip(a, b)]
        total = sum(delta[:8])  # user nice system idle iowait irq softirq steal
        if total <= 0:
            busy.append(0.0)
            soft.append(0.0)
            continue
        busy.append(100.0 * (total - delta[3] - delta[4]) / total)
        soft.append(100.0 * delta[6] / total)
    return rx, busy, soft


def joined(values, fmt="{:.0f}"):
    return "/".join(fmt.format(v) for v in values) or "-"


def boot_row(net_txt, before, after, floor):
    ups, _, _ = samples(net_txt)
    rx, busy, soft = per_cpu(before, after)
    below = sum(1 for u in ups if u < floor)
    return [f"{min(ups):.2f}", f"{below}/{len(ups)}", after["uplink"] or "-",
            after["threaded"] or "-", joined(rx, "{}"), joined(busy), joined(soft)]


def summary(rows, nets, floor):
    """The report lines. rows: dicts of the TSV; nets: boot index -> container-net.py output."""
    lines = []
    sides = {}
    for side in ("base", "candidate"):
        mine = [r for r in rows if r["side"] == side]
        if not mine:
            continue
        ups = [u for r in mine for u in samples(nets[r["boot"]])[0]]
        busy = [sum(float(v) for v in r["guest_busy_pct"].split("/"))
                for r in mine if r.get("guest_busy_pct", "-") != "-"]
        sides[side] = {
            "boots": len(mine),
            "up": statistics.median(float(r["upload_gbit"]) for r in mine),
            "down": statistics.median(float(r["download_gbit"]) for r in mine),
            "min": min(ups),
            "below": sum(1 for u in ups if u < floor),
            "n": len(ups),
            "cpu_ms": statistics.median(int(r["hafend_cpu_ms"]) for r in mine),
            "busy": statistics.median(busy) if busy else None,
        }
        s = sides[side]
        guest = f", guest busy {s['busy']:.0f} % of one vCPU" if s["busy"] is not None else ""
        lines.append(
            f"# {side}: median of {s['boots']} boot medians: upload {s['up']:.2f}, download "
            f"{s['down']:.2f} Gbit/s; upload min {s['min']:.2f}, {s['below']}/{s['n']} samples "
            f"below {floor:g}; hafend CPU {s['cpu_ms']:.0f} ms{guest}")
    base, cand = sides.get("base"), sides.get("candidate")
    if not base or not cand or min(base["boots"], cand["boots"]) < MIN_BOOTS:
        lines.append(f"# verdict: INCONCLUSIVE (fewer than {MIN_BOOTS} boots per side)")
        return lines
    up = 100.0 * (cand["up"] / base["up"] - 1)
    down = 100.0 * (cand["down"] / base["down"] - 1)
    by_round = {}
    for r in rows:
        by_round.setdefault((int(r["boot"]) + 1) // 2, {})[r["side"]] = float(r["upload_gbit"])
    rounds = [v for v in by_round.values() if len(v) == 2]
    ahead = sum(1 for v in rounds if v["candidate"] > v["base"])
    lines.append(f"# candidate vs base: upload {up:+.1f} %, download {down:+.1f} %, ahead on "
                 f"upload in {ahead}/{len(rounds)} rounds, below floor {base['below']} -> "
                 f"{cand['below']}")
    if up < -LOSS or down < -LOSS or cand["below"] > base["below"]:
        verdict = "REJECT"
    elif ahead == len(rounds) and (up >= GAIN or cand["below"] < base["below"]):
        verdict = "PROMISING"
    else:
        verdict = "NO EFFECT"
    lines.append(f"# verdict: {verdict}")
    return lines


def read_tsv(path):
    lines = [line.rstrip("\n").split("\t") for line in open(path) if line.strip()]
    header, body = lines[0], lines[1:]
    return [dict(zip(header, row)) for row in body]


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--self-test", action="store_true")
    sub = parser.add_subparsers(dest="command")
    c = sub.add_parser("check")
    c.add_argument("--expect", choices=["0", "1", "any"], required=True)
    c.add_argument("probe")
    c.add_argument("console", nargs="?")
    b = sub.add_parser("boot")
    b.add_argument("--floor", type=float, default=40.0)
    b.add_argument("net")
    b.add_argument("before")
    b.add_argument("after")
    s = sub.add_parser("summary")
    s.add_argument("--floor", type=float, default=40.0)
    s.add_argument("results")
    s.add_argument("work")
    args = parser.parse_args(argv)
    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(Tests)
        return 0 if unittest.TextTestRunner(verbosity=1).run(suite).wasSuccessful() else 1
    if args.command == "check":
        console = Path(args.console).read_text(errors="replace") if args.console else None
        reason = check(parse_probe(Path(args.probe).read_text()), args.expect, console)
        if reason:
            print(f"switch check failed: {reason}", file=sys.stderr)
            return 1
        return 0
    if args.command == "boot":
        row = boot_row(Path(args.net).read_text(), parse_probe(Path(args.before).read_text()),
                       parse_probe(Path(args.after).read_text()), args.floor)
        print("\t".join(row))
        return 0
    if args.command == "summary":
        rows = read_tsv(args.results)
        nets = {r["boot"]: (Path(args.work) / r["boot"] / "net.txt").read_text() for r in rows}
        print("\n".join(summary(rows, nets, args.floor)))
        print("\n".join("# " + line for line in VERDICT.splitlines()))
        return 0
    parser.print_help()
    return 2


PROBE_BEFORE = """uplink eth0
threaded 1
softirq NET_RX: 100 50
cpu0 10 0 10 70 0 0 10 0 0 0
cpu1 0 0 0 100 0 0 0 0 0 0
"""
PROBE_AFTER = """uplink eth0
threaded 1
softirq NET_RX: 1100 60
cpu0 20 0 60 80 0 0 40 0 0 0
cpu1 50 0 50 200 0 0 0 0 0 0
"""
NET = """sample   upload   download  (Gbit/s)
warmup     10.00      50.00
     1    45.00      60.00
     2    39.00      61.00
     3    50.00      59.00
median    45.00      60.00
"""
LOG = ("[ 1.2s] INFO hafen_init::uplink: threaded NAPI on uplink eth0 (hafen.uplink_napi) "
       "enabled=Now threads=[57, 58] cpus=0-1\n")


class Tests(unittest.TestCase):
    def test_probe(self):
        p = parse_probe(PROBE_BEFORE)
        self.assertEqual((p["uplink"], p["threaded"], p["net_rx"]), ("eth0", "1", [100, 50]))
        self.assertEqual(len(p["cpus"]), 2)

    def test_check(self):
        on, off = parse_probe(PROBE_BEFORE), parse_probe(PROBE_BEFORE.replace("threaded 1", "threaded 0"))
        self.assertIsNone(check(on, "1", LOG))
        self.assertIsNone(check(off, "0", "no such line\n"))
        self.assertIsNone(check(off, "any"))
        self.assertIn("expected 1", check(off, "1", LOG))
        self.assertIn("did not log", check(on, "1", ""))
        self.assertIn("base boot", check(off, "0", LOG))
        missing = parse_probe(PROBE_BEFORE.replace("threaded 1", "threaded missing"))
        self.assertIn("no threaded NAPI switch", check(missing, "1", LOG))
        self.assertIn("no uplink", check(parse_probe("uplink\nthreaded\n"), "any"))
        # A log line for another interface does not count.
        self.assertIn("did not log", check(on, "1", LOG.replace("eth0", "eth1")))

    def test_boot_row(self):
        row = boot_row(NET, parse_probe(PROBE_BEFORE), parse_probe(PROBE_AFTER), 40.0)
        # cpu0: total 100, idle 10 -> busy 90 %, softirq 30 %; cpu1: total 200, idle 100.
        self.assertEqual(row, ["39.00", "1/3", "eth0", "1", "1000/10", "90/50", "30/0"])

    def test_samples_need_output(self):
        with self.assertRaises(ProbeError):
            samples("sample upload download\n")

    def rows(self, base_ups, cand_ups, down=(60, 60)):
        rows, nets = [], {}
        index = 0
        for round_, (bu, cu) in enumerate(zip(base_ups, cand_ups), 1):
            order = [("base", bu, down[0]), ("candidate", cu, down[1])]
            if round_ % 2 == 0:
                order.reverse()
            for side, up, dn in order:
                index += 1
                rows.append({"side": side, "boot": str(index), "upload_gbit": str(up),
                             "download_gbit": str(dn), "hafend_cpu_ms": "100",
                             "guest_busy_pct": "90/40"})
                nets[str(index)] = (f"warmup 1 1\n 1 {up} {dn}\n 2 {up + 1} {dn}\n"
                                    f"median {up} {dn}\n")
        return rows, nets

    def test_verdicts(self):
        cases = [
            (([43, 41, 39], [55, 56, 57]), {}, "PROMISING"),
            (([43, 44, 45], [44, 43, 46]), {}, "NO EFFECT"),
            (([43, 44, 45], [38, 39, 40]), {}, "REJECT"),
            (([60, 60, 60], [70, 70, 70]), {"down": (60, 50)}, "REJECT"),
            (([60, 60], [70, 70]), {}, "INCONCLUSIVE"),
        ]
        for (base, cand), extra, verdict in cases:
            rows, nets = self.rows(base, cand, **extra)
            lines = summary(rows, nets, 40.0)
            self.assertIn(f"verdict: {verdict}", lines[-1], (base, cand, lines))


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
