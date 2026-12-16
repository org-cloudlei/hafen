// Moby compatibility data: the results files `cargo xtask moby run --publish` writes into
// src/data/moby/ (schema in xtask/src/moby/report.rs). Everything is validated at build time, so
// a malformed file fails `npm run build` (and CI) instead of rendering a wrong dashboard.

export const AREAS = ['containers', 'exec', 'images', 'networks', 'volumes', 'system'] as const;
export type Area = (typeof AREAS)[number];
export const STATUSES = ['pass', 'fail', 'skip', 'blocked'] as const;
export type Status = (typeof STATUSES)[number];

export interface Counts {
  pass: number;
  fail: number;
  skip: number;
  blocked: number;
  total: number;
}

export interface Engine {
  name: string;
  version: string;
  api_version: string;
  os: string;
  arch: string;
}

export interface TestResult {
  name: string;
  package: string;
  area: Area;
  status: Status;
  duration_s: number;
  message?: string;
}

export interface Results {
  schema: 1;
  date: string;
  duration_s: number;
  hafen_commit: string | null;
  moby: { tag: string; commit: string };
  go: string;
  runner: string;
  engine: Engine;
  setup: { stubbed: string[]; blocked: string[] };
  totals: Counts;
  areas: (Counts & { area: Area })[];
  excluded: { package: string; pattern: string; reason: string }[];
  tests: TestResult[];
}

export interface HistoryEntry {
  date: string;
  hafen_commit: string | null;
  moby: string;
  engine: Engine;
  stubbed: string[];
  totals: Counts;
  areas: Partial<Record<Area, Counts>>;
}

class DataError extends Error {}

function fail(where: string, what: string): never {
  throw new DataError(`moby dashboard data, ${where}: ${what}`);
}

function isObject(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null && !Array.isArray(v);
}

function str(v: unknown, where: string): string {
  if (typeof v !== 'string') fail(where, 'expected a string');
  return v;
}

function num(v: unknown, where: string): number {
  if (typeof v !== 'number' || !Number.isFinite(v) || v < 0) fail(where, 'expected a number ≥ 0');
  return v;
}

function strings(v: unknown, where: string): string[] {
  if (!Array.isArray(v)) fail(where, 'expected an array');
  return v.map((s, i) => str(s, `${where}[${i}]`));
}

function area(v: unknown, where: string): Area {
  if (!AREAS.includes(v as Area)) fail(where, `unknown area ${JSON.stringify(v)}`);
  return v as Area;
}

function date(v: unknown, where: string): string {
  const s = str(v, where);
  if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/.test(s)) fail(where, `not a UTC date: ${s}`);
  return s;
}

function counts(v: unknown, where: string): Counts {
  if (!isObject(v)) fail(where, 'expected counts');
  const c = {
    pass: num(v.pass, `${where}.pass`),
    fail: num(v.fail, `${where}.fail`),
    skip: num(v.skip, `${where}.skip`),
    blocked: num(v.blocked, `${where}.blocked`),
    total: num(v.total, `${where}.total`),
  };
  if (c.pass + c.fail + c.skip + c.blocked !== c.total) fail(where, 'counts do not add up to total');
  return c;
}

function engine(v: unknown, where: string): Engine {
  if (!isObject(v)) fail(where, 'expected an engine');
  return {
    name: str(v.name, `${where}.name`),
    version: str(v.version, `${where}.version`),
    api_version: str(v.api_version, `${where}.api_version`),
    os: str(v.os, `${where}.os`),
    arch: str(v.arch, `${where}.arch`),
  };
}

function commit(v: unknown, where: string): string | null {
  return v === null ? null : str(v, where);
}

/** Validates a results file; the totals and areas must match the tests. */
export function parseResults(raw: unknown, file: string): Results {
  if (!isObject(raw)) fail(file, 'expected an object');
  if (raw.schema !== 1) fail(file, `unsupported schema ${JSON.stringify(raw.schema)}`);
  if (!Array.isArray(raw.tests)) fail(file, 'tests: expected an array');
  if (!Array.isArray(raw.areas)) fail(file, 'areas: expected an array');
  if (!Array.isArray(raw.excluded)) fail(file, 'excluded: expected an array');
  if (!isObject(raw.moby) || !isObject(raw.setup)) fail(file, 'moby/setup missing');
  const tests = raw.tests.map((t, i): TestResult => {
    const where = `${file}: tests[${i}]`;
    if (!isObject(t)) fail(where, 'expected an object');
    if (!STATUSES.includes(t.status as Status)) fail(where, `unknown status ${JSON.stringify(t.status)}`);
    return {
      name: str(t.name, `${where}.name`),
      package: str(t.package, `${where}.package`),
      area: area(t.area, `${where}.area`),
      status: t.status as Status,
      duration_s: num(t.duration_s, `${where}.duration_s`),
      ...(t.message === undefined ? {} : { message: str(t.message, `${where}.message`) }),
    };
  });
  const results: Results = {
    schema: 1,
    date: date(raw.date, `${file}: date`),
    duration_s: num(raw.duration_s, `${file}: duration_s`),
    hafen_commit: commit(raw.hafen_commit, `${file}: hafen_commit`),
    moby: { tag: str(raw.moby.tag, `${file}: moby.tag`), commit: str(raw.moby.commit, `${file}: moby.commit`) },
    go: str(raw.go, `${file}: go`),
    runner: str(raw.runner, `${file}: runner`),
    engine: engine(raw.engine, `${file}: engine`),
    setup: {
      stubbed: strings(raw.setup.stubbed, `${file}: setup.stubbed`),
      blocked: strings(raw.setup.blocked, `${file}: setup.blocked`),
    },
    totals: counts(raw.totals, `${file}: totals`),
    areas: raw.areas.map((a, i) => {
      const where = `${file}: areas[${i}]`;
      if (!isObject(a)) fail(where, 'expected an object');
      return { area: area(a.area, `${where}.area`), ...counts(a, where) };
    }),
    excluded: raw.excluded.map((e, i) => {
      const where = `${file}: excluded[${i}]`;
      if (!isObject(e)) fail(where, 'expected an object');
      return {
        package: str(e.package, `${where}.package`),
        pattern: str(e.pattern, `${where}.pattern`),
        reason: str(e.reason, `${where}.reason`),
      };
    }),
    tests,
  };
  const recount = tally(tests);
  const identities = new Set(tests.map((t) => JSON.stringify([t.package, t.name])));
  if (identities.size !== tests.length) fail(file, 'a test appears more than once');
  const groups = new Set(results.areas.map((a) => a.area));
  if (groups.size !== results.areas.length || tests.some((t) => !groups.has(t.area))) {
    fail(file, 'missing or duplicate area totals');
  }
  for (const s of STATUSES) {
    if (recount[s] !== results.totals[s]) fail(file, `totals.${s} does not match the tests`);
  }
  for (const a of results.areas) {
    const c = tally(tests.filter((t) => t.area === a.area));
    if (STATUSES.some((s) => c[s] !== a[s])) fail(file, `areas: ${a.area} does not match the tests`);
  }
  return results;
}

/** Parses history.jsonl: one run per line, oldest first. */
export function parseHistory(text: string, file: string): HistoryEntry[] {
  return text
    .split('\n')
    .map((line, i) => ({ line: line.trim(), where: `${file}:${i + 1}` }))
    .filter(({ line }) => line !== '')
    .map(({ line, where }) => {
      let raw: unknown;
      try {
        raw = JSON.parse(line);
      } catch (e) {
        fail(where, `invalid JSON (${(e as Error).message})`);
      }
      if (!isObject(raw) || !isObject(raw.areas)) fail(where, 'expected a run');
      const areas: Partial<Record<Area, Counts>> = {};
      for (const [k, v] of Object.entries(raw.areas)) areas[area(k, `${where}: areas`)] = counts(v, `${where}: areas.${k}`);
      return {
        date: date(raw.date, `${where}: date`),
        hafen_commit: commit(raw.hafen_commit, `${where}: hafen_commit`),
        moby: str(raw.moby, `${where}: moby`),
        engine: engine(raw.engine, `${where}: engine`),
        stubbed: strings(raw.stubbed, `${where}: stubbed`),
        totals: counts(raw.totals, `${where}: totals`),
        areas,
      };
    });
}

export function tally(tests: { status: Status }[]): Counts {
  const c: Counts = { pass: 0, fail: 0, skip: 0, blocked: 0, total: tests.length };
  for (const t of tests) c[t.status] += 1;
  return c;
}

/** A partial run stays in the archive but cannot establish a trend for the full selection. */
export function comparableRun(entry: HistoryEntry, latest: Results): boolean {
  return entry.moby === latest.moby.tag &&
    entry.engine.os === latest.engine.os && entry.engine.arch === latest.engine.arch &&
    entry.totals.total === latest.totals.total &&
    AREAS.every((a) => entry.areas[a]?.total === latest.areas.find((c) => c.area === a)?.total);
}

export function applicable(c: Counts): number {
  return c.pass + c.fail + c.blocked;
}

/** Passed share of the tests that apply, in percent. Null when all were skipped. */
export function passRate(c: Counts): number | null {
  const count = applicable(c);
  return count === 0 ? null : (c.pass * 100) / count;
}

export function formatRate(rate: number | null): string {
  return rate === null ? '–' : `${rate.toFixed(1)} %`;
}

export function engineLabel(e: Engine): string {
  return e.name.includes(e.version) ? e.name : `${e.name} ${e.version}`;
}

/** Pair two complete runs by test identity. Changes to the selection would skew the delta. */
export function compareTests(before: Results, after: Results) {
  if (
    before.moby.commit !== after.moby.commit || before.engine.api_version !== after.engine.api_version ||
    before.engine.os !== after.engine.os || before.engine.arch !== after.engine.arch ||
    before.runner !== after.runner || before.go !== after.go ||
    JSON.stringify(before.setup) !== JSON.stringify(after.setup) ||
    JSON.stringify(before.excluded) !== JSON.stringify(after.excluded)
  ) {
    throw new Error('Moby comparison requires the same suite, platform and setup');
  }
  const key = (t: TestResult) => JSON.stringify([t.package, t.name]);
  const previous = new Map(before.tests.map(t => [key(t), t]));
  if (previous.size !== after.tests.length) throw new Error('Moby test selection changed');
  const gained: TestResult[] = [];
  const lost: TestResult[] = [];
  for (const test of after.tests) {
    const old = previous.get(key(test));
    if (!old || old.area !== test.area) throw new Error(`Moby selection changed for ${test.name}`);
    if (old.status === test.status) continue;
    if (old.status === 'pass' && test.status === 'fail') lost.push(test);
    else if (old.status === 'fail' && test.status === 'pass') gained.push(test);
    else throw new Error(`Moby skips or blocked cases changed for ${test.name}`);
  }
  return { gained, lost };
}
