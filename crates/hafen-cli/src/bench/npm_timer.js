// Container side of the `hafen bench` npm-ci scenario (bench/methodology.md): times one
// `npm <args>` from spawning npm until it exits, with Node's monotonic clock, and prints one line
// of JSON. The same timer as bench/npm-install.sh, in nanoseconds.
const { spawnSync } = require("child_process");
const t0 = process.hrtime.bigint();
const r = spawnSync("npm", process.argv.slice(1), { stdio: ["ignore", "ignore", "inherit"] });
const ns = process.hrtime.bigint() - t0;
console.log(JSON.stringify({ ns: Number(ns), status: r.status, signal: r.signal }));
process.exit(r.status === null ? 1 : r.status);
