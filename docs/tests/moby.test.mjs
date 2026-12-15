import assert from 'node:assert/strict';
import test from 'node:test';
import { applicable, comparableRun, parseResults, passRate } from '../src/lib/moby.ts';

test('the chart label and rate use the same denominator, including blocked cases', () => {
  const counts = { pass: 6, fail: 1, blocked: 1, skip: 2, total: 10 };
  assert.equal(applicable(counts), 8);
  assert.equal(passRate(counts), 75);
  assert.equal(passRate({ pass: 0, fail: 0, blocked: 0, skip: 3, total: 3 }), null);
});

test('the trend excludes partial runs, different selections and other platforms', () => {
  const engine = { os: 'linux', arch: 'arm64' };
  const latest = {
    engine, moby: { tag: 'v1' }, totals: { total: 10 },
    areas: [{ area: 'images', total: 4 }, { area: 'containers', total: 6 }],
  };
  const run = {
    engine, moby: 'v1', totals: { total: 10 },
    areas: { containers: { total: 6 }, images: { total: 4 } },
  };
  assert.equal(comparableRun(run, latest), true);
  assert.equal(comparableRun({ ...run, totals: { total: 9 } }, latest), false);
  assert.equal(comparableRun({ ...run, moby: 'v2' }, latest), false);
  assert.equal(comparableRun({ ...run, engine: { ...engine, arch: 'amd64' } }, latest), false);
  const areas = { containers: { total: 5 }, images: { total: 5 } };
  assert.equal(comparableRun({ ...run, areas }, latest), false);
});

test('a repeated result or an omitted area cannot distort the chart', () => {
  const totals = { pass: 1, fail: 0, skip: 0, blocked: 0, total: 1 };
  const data = {
    schema: 1, date: '2026-12-15T12:00:00Z', duration_s: 1, hafen_commit: null,
    moby: { tag: 'v1', commit: 'abc' }, go: 'go1', runner: 'test',
    engine: { name: 'Hafen', version: 'test', api_version: '1.51', os: 'linux', arch: 'arm64' },
    setup: { stubbed: [], blocked: [] }, excluded: [], totals,
    areas: [{ area: 'images', ...totals }],
    tests: [{ package: 'integration/image', name: 'TestSave', area: 'images', status: 'pass', duration_s: 1 }],
  };
  assert.deepEqual(parseResults(data, 'run').totals, totals);
  const tests = [...data.tests, data.tests[0]];
  assert.throws(() => parseResults({ ...data, tests }, 'run'), /more than once/);
  const areas = data.areas.slice(1);
  assert.throws(() => parseResults({ ...data, areas }, 'run'), /missing or duplicate area/);
  const duplicate = [...data.areas, data.areas[0]];
  assert.throws(() => parseResults({ ...data, areas: duplicate }, 'run'), /missing or duplicate area/);
});
