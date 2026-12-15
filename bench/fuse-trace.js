#!/usr/bin/env node
// Summarizes a guest kernel trace of the `fuse_request_send` / `fuse_request_end` tracepoints
// (tracefs text format) per FUSE opcode: how many requests, how many failed (and with which
// errno), their mean and total latency, and how long at least one request was in flight.
//
//   node bench/fuse-trace.js TRACE [--json]
//
// Written by `bench/npm-install.sh --trace`; see bench/fs.md. No dependencies.
"use strict";
const fs = require("fs");

const [file, flag] = process.argv.slice(2);
if (!file) {
  console.error("usage: fuse-trace.js TRACE [--json]");
  process.exit(2);
}

const send = /\s(\d+\.\d+): fuse_request_send: connection \d+ req (\d+) opcode \d+ \((\w+)\)/;
const end = /\s(\d+\.\d+): fuse_request_end: connection \d+ req (\d+) len \d+ error (-?\d+)/;
const pending = new Map();
const ops = new Map();
let first = Infinity, last = 0, inFlight = 0, busySince = 0, busy = 0, lost = 0;

for (const line of fs.readFileSync(file, "utf8").split("\n")) {
  if (line.includes("LOST")) lost++;
  let m = send.exec(line);
  if (m) {
    const t = Number(m[1]);
    first = Math.min(first, t);
    if (inFlight++ === 0) busySince = t;
    pending.set(m[2], { op: m[3], t });
    continue;
  }
  m = end.exec(line);
  if (!m) continue;
  const t = Number(m[1]), req = pending.get(m[2]);
  if (!req) continue;
  pending.delete(m[2]);
  last = Math.max(last, t);
  if (--inFlight === 0) busy += t - busySince;
  const s = ops.get(req.op) || { count: 0, total_us: 0, errors: {} };
  s.count++;
  s.total_us += (t - req.t) * 1e6;
  const err = Number(m[3]);
  if (err) s.errors[err] = (s.errors[err] || 0) + 1;
  ops.set(req.op, s);
}

const rows = [...ops].map(([op, s]) => ({
  op, count: s.count, mean_us: +(s.total_us / s.count).toFixed(1),
  total_ms: +(s.total_us / 1000).toFixed(1), errors: s.errors,
})).sort((a, b) => b.total_ms - a.total_ms);
const requests = rows.reduce((n, r) => n + r.count, 0);
const summary = {
  requests, span_ms: +((last - first) * 1000).toFixed(1), busy_ms: +(busy * 1000).toFixed(1),
  unmatched: pending.size, lost_events: lost, ops: rows,
};
if (flag === "--json") {
  console.log(JSON.stringify(summary));
} else {
  console.log(`${requests} requests over ${summary.span_ms} ms; at least one in flight for ${summary.busy_ms} ms` +
    (pending.size || lost ? ` (unmatched ${pending.size}, lost-event markers ${lost})` : ""));
  console.log("opcode".padEnd(22) + "count".padStart(8) + "mean µs".padStart(10) + "total ms".padStart(11) + "  errors");
  for (const r of rows) {
    const errors = Object.entries(r.errors).map(([e, n]) => `${e}×${n}`).join(" ");
    console.log(r.op.padEnd(22) + String(r.count).padStart(8) + String(r.mean_us).padStart(10) +
      String(r.total_ms).padStart(11) + "  " + errors);
  }
}
