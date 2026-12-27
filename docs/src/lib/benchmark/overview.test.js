import test from 'node:test';
import assert from 'node:assert/strict';

import {normalizeHistory} from './history.js';
import {caseTrend, summarizeCategories, summarizeSources} from './overview.js';

function entries(count, metricsAt) {
  const list = [];
  for (let index = 0; index < count; index += 1) {
    list.push({
      date: `2026-10-${String(index + 1).padStart(2, '0')}`,
      revision: `rev${String(index).padStart(4, '0')}`,
      metrics: metricsAt(index),
    });
  }
  return list;
}

/** AxVisor regresses on its last build, StarryOS improves on its last build. */
function history() {
  return normalizeHistory({
    axvisor: entries(8, (index) => [
      {name: 'ivc/send/256KiB', unit: 'MB/s', value: index === 7 ? 80 : 100},
      {name: 'ivc/receive/256KiB', unit: 'MB/s', value: 100},
    ]),
    starry: entries(4, (index) => [
      {name: 'sysbench/cpu-1', unit: 'events/s', value: index === 3 ? 120 : 100},
    ]),
  });
}

test('summarizeSources summarizes the latest build of every source', () => {
  const board = summarizeSources(history());
  assert.deepEqual(board.sources.map((entry) => entry.id), ['axvisor', 'starry']);

  const axvisor = board.sources[0];
  assert.equal(axvisor.title, 'AxVisor');
  assert.equal(axvisor.builds, 8);
  assert.equal(axvisor.firstDate, '2026-10-01');
  assert.equal(axvisor.currentBuild.index, 8);
  assert.equal(axvisor.summary.counts.regressed, 1);
  assert.equal(axvisor.summary.counts.stable, 1);
  assert.equal(axvisor.summary.status, 'regressed');

  const starry = board.sources[1];
  assert.equal(starry.currentBuild.index, 4);
  assert.equal(starry.summary.status, 'improved');
  assert.equal(starry.summary.score, 1.2);
});

test('summarizeSources groups cases by source and keeps the source page order', () => {
  const sources = normalizeHistory({
    // The history lists StarryOS first and it is the worse source here.
    starry: entries(4, (index) => [
      {name: 'sysbench/cpu-1', unit: 'events/s', value: index === 3 ? 60 : 100},
    ]),
    axvisor: entries(4, () => [
      {name: 'zzz/second/y', unit: 'ns', value: 10},
      {name: 'aaa/first/x', unit: 'ns', value: 10},
    ]),
  });
  const board = summarizeSources(sources);

  assert.deepEqual(board.sources.map((entry) => entry.id), ['axvisor', 'starry']);
  assert.deepEqual(
    board.cases.map((row) => `${row.sourceId}/${row.caseId}`),
    ['axvisor/aaa', 'axvisor/zzz', 'starry/sysbench'],
  );
  // Grouping wins over severity: the worst case is still listed last.
  assert.ok(board.cases.at(-1).score < board.cases[0].score);
});

test('summarizeSources summarizes one case of the latest build', () => {
  const board = summarizeSources(history());
  const [worst] = board.cases;

  assert.equal(worst.title, 'ivc');
  assert.equal(worst.metrics, 2);
  assert.equal(worst.total, 2);
  assert.equal(worst.counts.regressed, 1);
  assert.equal(worst.counts.stable, 1);
  assert.equal(worst.status, 'regressed');
  assert.ok(worst.score < 1);
});

test('a case the latest build did not measure is left out of the overview', () => {
  const sources = normalizeHistory({
    starry: [
      ...entries(3, () => [
        {name: 'sysbench/cpu-1', unit: 'events/s', value: 100},
        {name: 'retired/case/x', unit: 'ns', value: 5},
      ]),
      {date: '2026-10-04', revision: 'rev0003', metrics: [{name: 'sysbench/cpu-1', unit: 'events/s', value: 100}]},
    ],
  });
  const board = summarizeSources(sources);

  // The retired case has no measured metric, so neither the overview nor the
  // source page lists it.
  assert.deepEqual(board.cases.map((row) => row.caseId), ['sysbench']);
  assert.deepEqual(summarizeCategories(sources).map((entry) => entry.category), ['cpu']);
});

test('caseTrend compares every build of the window against its own baseline', () => {
  const [axvisor] = history();
  const benchmarkCase = axvisor.cases[0];
  const trend = caseTrend(axvisor, benchmarkCase);

  assert.equal(trend.length, 8);
  // Nothing is in front of the first build, so it has no baseline and no
  // score; every later build before the regression scores 1.
  assert.equal(trend[0], null);
  for (const score of trend.slice(1, 7)) assert.ok(Math.abs(score - 1) < 1e-9);
  assert.ok(Math.abs(trend[7] - Math.sqrt(0.8)) < 1e-9);

  assert.equal(caseTrend(axvisor, benchmarkCase, 3).length, 3);
  assert.equal(summarizeSources(history(), {window: 3}).cases[0].trend.length, 3);
});

test('summarizeCategories aggregates every source per category', () => {
  const sources = normalizeHistory({
    axvisor: entries(4, () => [
      {name: 'ivc/send/256KiB', unit: 'MB/s', value: 100},
      {name: 'sysbench/cpu-2', unit: 'events/s', value: 100},
    ]),
    starry: entries(4, (index) => [
      {name: 'sysbench/cpu-1', unit: 'events/s', value: index === 3 ? 60 : 100},
    ]),
  });
  const categories = summarizeCategories(sources);

  // Catalog order, and only the categories that have metrics. `ivc` is not a
  // catalog case, so it falls into 其他.
  assert.deepEqual(categories.map((entry) => entry.category), ['cpu', 'other']);

  const [cpu, other] = categories;
  assert.equal(cpu.title, 'CPU');
  assert.equal(cpu.cases, 2);
  assert.equal(cpu.metrics, 2);
  assert.deepEqual(cpu.sources, ['axvisor', 'starry']);
  assert.equal(cpu.status, 'regressed');
  assert.ok(Math.abs(cpu.score - Math.sqrt(0.6)) < 1e-9);

  assert.equal(other.title, '其他');
  assert.equal(other.metrics, 1);
  assert.deepEqual(other.sources, ['axvisor']);
  assert.equal(other.status, 'stable');
});
