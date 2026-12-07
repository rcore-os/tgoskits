import test from 'node:test';
import assert from 'node:assert/strict';

import {compareSeries} from './compare.js';
import {normalizeHistory} from './history.js';
import {
  MAX_CHART_LINES,
  STATUS_FILTERS,
  aggregateSeries,
  baselineLabel,
  chartLines,
  matchesStatus,
  referenceThresholdText,
  resolveView,
  selectSeries,
} from './view.js';

function history(count = 12) {
  const entries = [];
  for (let index = 0; index < count; index += 1) {
    entries.push({
      date: `2026-10-${String(index + 1).padStart(2, '0')}`,
      revision: `rev${String(index).padStart(4, '0')}`,
      metrics: [
        {name: 'sysbench/cpu-1', unit: 'events/s', value: 100 + index},
        {name: 'wakeup/futex/other/p50', unit: 'ns', value: 1000 - index},
        {name: index < 6 ? 'old/case/x' : 'new/case/y', unit: 'ns', value: index},
      ],
    });
  }
  return normalizeHistory({starry: entries});
}

function comparisonsFor(view) {
  return new Map(
    view.source.series.map((series) => [
      series.id,
      compareSeries(series, view.currentIndex, view.referenceIndices),
    ]),
  );
}

const emptyState = {
  source: '',
  build: '',
  base: 'auto',
  window: '10',
  view: 'charts',
  status: 'all',
  query: '',
  retired: false,
  cases: [],
  envs: [],
};

test('resolveView falls back to the first source and its newest build', () => {
  const sources = history();
  const view = resolveView(emptyState, sources);
  assert.equal(view.source.id, 'starry');
  assert.equal(view.currentIndex, 11);
  assert.equal(view.currentBuild.id, '2026-10-12~rev0011');
  assert.equal(view.baseMode, 'auto');
  assert.deepEqual(view.referenceIndices, [6, 7, 8, 9, 10]);
  assert.equal(view.windowSize, 10);
  assert.equal(view.windowStart, 2);
  assert.equal(view.windowEnd, 11);
  assert.equal(view.windowBuilds.length, 10);
  assert.equal(view.view, 'charts');
  assert.equal(view.status, 'all');
  assert.equal(view.retired, false);
});

test('resolveView ignores stale or unknown state', () => {
  const sources = history();
  const view = resolveView(
    {...emptyState, source: 'axvisor', build: 'nope', base: 'nope', window: '7', view: 'grid', status: 'bad'},
    sources,
  );
  assert.equal(view.source.id, 'starry');
  assert.equal(view.currentIndex, 11);
  assert.equal(view.baseMode, 'auto');
  assert.equal(view.windowSize, 10);
  assert.equal(view.view, 'charts');
  assert.equal(view.status, 'all');
  assert.equal(resolveView(emptyState, []), null);
});

test('resolveView honours an explicit build and baseline', () => {
  const sources = history();
  const older = resolveView({...emptyState, build: '2026-10-06~rev0005'}, sources);
  assert.equal(older.currentIndex, 5);
  assert.deepEqual(older.referenceIndices, [0, 1, 2, 3, 4]);
  assert.equal(older.windowStart, 0);
  assert.equal(older.windowEnd, 5);

  const previous = resolveView({...emptyState, build: '2026-10-06~rev0005', base: 'prev'}, sources);
  assert.equal(previous.baseMode, 'prev');
  assert.deepEqual(previous.referenceIndices, [4]);

  const explicit = resolveView(
    {...emptyState, build: '2026-10-06~rev0005', base: '2026-10-02~rev0001'},
    sources,
  );
  assert.equal(explicit.baseMode, 'build');
  assert.equal(explicit.baseIndex, 1);
  assert.deepEqual(explicit.referenceIndices, [1]);

  // A baseline that is the current build, or no longer exists, is not usable.
  const same = resolveView({...emptyState, build: '2026-10-06~rev0005', base: '2026-10-06~rev0005'}, sources);
  assert.equal(same.baseMode, 'auto');
  const missing = resolveView({...emptyState, base: 'gone'}, sources);
  assert.equal(missing.baseMode, 'auto');
});

test('resolveView accepts the window sizes the page offers', () => {
  const sources = history();
  assert.equal(resolveView({...emptyState, window: '30'}, sources).windowStart, 0);
  assert.equal(resolveView({...emptyState, window: '0'}, sources).windowStart, 0);
  assert.equal(resolveView({...emptyState, window: '0'}, sources).windowEnd, 11);
  assert.equal(MAX_CHART_LINES, 8);
  assert.ok(STATUS_FILTERS.includes('changed'));
});

test('baselineLabel names the baseline the page compares against', () => {
  const sources = history();
  assert.equal(baselineLabel(resolveView(emptyState, sources)), '最近 5 次构建的中位数');
  assert.equal(baselineLabel(resolveView({...emptyState, base: 'prev'}, sources)), '上一次构建');
  assert.equal(
    baselineLabel(resolveView({...emptyState, base: '2026-10-02~rev0001'}, sources)),
    '#2 · 2026-10-02 · rev0001',
  );
  assert.equal(baselineLabel(resolveView({...emptyState, build: '2026-10-01~rev0000'}, sources)), '没有可用的基线构建');
});

test('matchesStatus implements the status filter', () => {
  for (const status of ['improved', 'watch', 'regressed', 'stable', 'new', 'absent', 'neutral']) {
    assert.equal(matchesStatus(status, 'all'), true, status);
    assert.equal(matchesStatus(status, status), true, status);
  }
  assert.equal(matchesStatus('regressed', 'changed'), true);
  assert.equal(matchesStatus('watch', 'changed'), true);
  assert.equal(matchesStatus('improved', 'changed'), true);
  assert.equal(matchesStatus('stable', 'changed'), false);
  assert.equal(matchesStatus('new', 'changed'), false);
});

test('selectSeries hides metrics the current build did not measure', () => {
  const view = resolveView(emptyState, history());
  const comparisons = comparisonsFor(view);
  const visible = selectSeries(view.source.cases.find((item) => item.id === 'new'), comparisons);
  assert.deepEqual(visible.map((entry) => entry.group.id), ['new/case|ns']);
  assert.deepEqual(visible[0].items.map((item) => item.seriesId), ['new/case/y']);
  assert.equal(visible[0].items[0].status, 'regressed');

  const old = view.source.cases.find((item) => item.id === 'old');
  assert.deepEqual(selectSeries(old, comparisons), []);
  const retired = selectSeries(old, comparisons, {retired: true});
  assert.deepEqual(retired[0].items.map((item) => item.status), ['absent']);
});

test('selectSeries applies status and search filters', () => {
  const view = resolveView(emptyState, history());
  const comparisons = comparisonsFor(view);
  const sysbench = view.source.cases.find((item) => item.id === 'sysbench');
  const wakeup = view.source.cases.find((item) => item.id === 'wakeup');

  assert.deepEqual(selectSeries(sysbench, comparisons, {status: 'regressed'}), []);
  assert.equal(selectSeries(sysbench, comparisons, {status: 'stable'})[0].items.length, 1);
  assert.deepEqual(selectSeries(wakeup, comparisons, {status: 'changed'}), []);

  assert.equal(selectSeries(sysbench, comparisons, {query: 'CPU'})[0].items.length, 1);
  assert.equal(selectSeries(sysbench, comparisons, {query: 'p50'}).length, 0);
  assert.equal(selectSeries(wakeup, comparisons, {query: 'P50'})[0].items.length, 1);
});

test('aggregateSeries reduces many series to mean and range per build', () => {
  const series = [
    {values: [1, 2, null]},
    {values: [3, null, 5]},
  ];
  assert.deepEqual(aggregateSeries(series), {
    mean: [2, 2, 5],
    min: [1, 2, 5],
    max: [3, 2, 5],
  });
  assert.deepEqual(aggregateSeries([]), {mean: [], min: [], max: []});
});

test('referenceThresholdText explains the thresholds', () => {
  assert.equal(referenceThresholdText(), '基线区间外 5% 以内视为持平，劣化超过 10% 标为退化');
});

test('chartLines keeps colour slots and hidden flags stable', () => {
  const items = [
    {seriesId: 'one', series: {title: 'One', values: [1, 2]}, baseline: 1},
    {seriesId: 'two', series: {title: 'Two', values: [3, 4]}, baseline: 3},
    {seriesId: 'three', series: {title: 'Three', values: [5, 6]}, baseline: 5},
  ];

  const all = chartLines(items, new Set(), ['a', 'b', 'c']);
  assert.deepEqual(all.map((line) => line.color), ['a', 'b', 'c']);
  assert.deepEqual(all.map((line) => line.hidden), [false, false, false]);
  assert.deepEqual(all[1], {
    id: 'two',
    title: 'Two',
    color: 'b',
    values: [3, 4],
    baseline: 3,
    hidden: false,
  });

  // Hiding a series keeps the colours of the others and still lists it.
  const withHidden = chartLines(items, new Set(['two']), ['a', 'b', 'c']);
  assert.deepEqual(withHidden.map((line) => line.color), ['a', 'b', 'c']);
  assert.deepEqual(withHidden.map((line) => line.hidden), [false, true, false]);
  assert.deepEqual(
    withHidden.filter((line) => !line.hidden).map((line) => line.id),
    ['one', 'three'],
  );

  assert.deepEqual(
    chartLines(items, new Set(), ['a', 'b']).map((line) => line.color),
    ['a', 'b', 'a'],
  );
  assert.deepEqual(chartLines([], new Set(), ['a']), []);
});
