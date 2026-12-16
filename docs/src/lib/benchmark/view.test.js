import test from 'node:test';
import assert from 'node:assert/strict';

import {compareSeries} from './compare.js';
import {normalizeHistory} from './history.js';
import {
  MAX_CHART_LINES,
  STATUS_FILTERS,
  aggregateSeries,
  baselineLabel,
  caseCategories,
  casesOfCategory,
  chartLines,
  matchesCategory,
  matchesStatus,
  navCases,
  resolveView,
  selectSeries,
  thresholdText,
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
    view.source.series.map((series) => [series.id, compareSeries(series, view.currentIndex)]),
  );
}

const emptyState = {
  source: '',
  build: '',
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
  assert.equal(view.windowSize, 10);
  assert.equal(view.windowStart, 2);
  assert.equal(view.windowEnd, 11);
  assert.equal(view.windowBuilds.length, 10);
  assert.equal(view.view, 'charts');
  assert.equal(view.status, 'all');
  assert.equal(view.retired, false);
  // The baseline is computed per series, so the view carries no baseline state.
  assert.equal('baseMode' in view, false);
  assert.equal('referenceIndices' in view, false);
});

test('resolveView ignores stale or unknown state', () => {
  const sources = history();
  const view = resolveView(
    {...emptyState, source: 'axvisor', build: 'nope', window: '7', view: 'grid', status: 'bad'},
    sources,
  );
  assert.equal(view.source.id, 'starry');
  assert.equal(view.currentIndex, 11);
  assert.equal(view.windowSize, 10);
  assert.equal(view.view, 'charts');
  assert.equal(view.status, 'all');
  assert.equal(resolveView(emptyState, []), null);
});

test('resolveView honours an explicit build and ends the window there', () => {
  const sources = history();
  const older = resolveView({...emptyState, build: '2026-10-06~rev0005'}, sources);
  assert.equal(older.currentIndex, 5);
  assert.equal(older.windowStart, 0);
  assert.equal(older.windowEnd, 5);
  assert.equal(older.windowBuilds.at(-1).id, '2026-10-06~rev0005');

  // Builds after the current one never enter the window.
  const middle = resolveView({...emptyState, build: '2026-10-08~rev0007', window: '0'}, sources);
  assert.equal(middle.currentIndex, 7);
  assert.equal(middle.windowStart, 0);
  assert.equal(middle.windowEnd, 7);
  assert.equal(middle.windowBuilds.length, 8);
});

test('resolveView accepts the window sizes the page offers', () => {
  const sources = history();
  assert.equal(resolveView({...emptyState, window: '30'}, sources).windowStart, 0);
  assert.equal(resolveView({...emptyState, window: '0'}, sources).windowStart, 0);
  assert.equal(resolveView({...emptyState, window: '0'}, sources).windowEnd, 11);
  assert.equal(MAX_CHART_LINES, 8);
  assert.ok(STATUS_FILTERS.includes('changed'));
});

test('baselineLabel and thresholdText state the rules the page uses', () => {
  assert.equal(baselineLabel(), '当前构建之前最近 10 个有效数据点去掉一个最大值和一个最小值后的平均');
  assert.equal(
    thresholdText(),
    '劣化超过 10% 标为退化，超过 5% 标为关注，改善超过 5% 标为改善，其余视为持平',
  );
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
  // The five valid points 6..10 in front of the current build, without 6 and
  // 10, give a baseline of 8, so the latest value 11 is far above it for a
  // lower-is-better metric.
  assert.equal(visible[0].items[0].baseline, 8);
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

  // The ten points 101..110 in front of the current build, without 101 and
  // 110, give 105.5, which the latest value 111 beats by 5.2%: improved.
  assert.equal(comparisons.get('sysbench/cpu-1').baseline, 105.5);
  assert.equal(comparisons.get('sysbench/cpu-1').status, 'improved');
  assert.deepEqual(selectSeries(sysbench, comparisons, {status: 'regressed'}), []);
  assert.equal(selectSeries(sysbench, comparisons, {status: 'improved'})[0].items.length, 1);
  assert.deepEqual(selectSeries(wakeup, comparisons, {status: 'changed'}), []);

  assert.equal(selectSeries(sysbench, comparisons, {query: 'CPU'})[0].items.length, 1);
  assert.equal(selectSeries(sysbench, comparisons, {query: 'p50'}).length, 0);
  assert.equal(selectSeries(wakeup, comparisons, {query: 'P50'})[0].items.length, 1);
});

test('caseCategories lists the categories the current build measures', () => {
  const options = [
    {id: 'wakeup', category: 'scheduling', present: true},
    {id: 'hackbench', category: 'scheduling', present: true},
    {id: 'sysbench', category: 'cpu', present: true},
    {id: 'block-io', category: 'storage', present: false},
    {id: 'ivc-bench', category: 'virtualization', present: true},
    {id: 'mystery', category: 'zzz-unknown', present: true},
  ];
  // Catalog order first, unknown categories last; a category without a
  // measured case is left out.
  assert.deepEqual(caseCategories(options), [
    {id: 'virtualization', title: '虚拟化', count: 1},
    {id: 'scheduling', title: '调度与延迟', count: 2},
    {id: 'cpu', title: 'CPU', count: 1},
    {id: 'zzz-unknown', title: '其他', count: 1},
  ]);
  assert.deepEqual(caseCategories([]), []);
  assert.deepEqual(caseCategories([{id: 'old', category: 'cpu', present: false}]), []);
});

test('caseCategories keeps the selected category when the build has no data', () => {
  const options = [
    {id: 'wakeup', category: 'scheduling', present: true},
    {id: 'block-io', category: 'storage', present: false},
  ];
  // Picking a historic build must not drop the category the page is filtered
  // to; it stays listed with a count of zero so the tree can say so.
  assert.deepEqual(caseCategories(options, {selected: 'storage'}), [
    {id: 'scheduling', title: '调度与延迟', count: 1},
    {id: 'storage', title: '文件系统与块设备', count: 0},
  ]);
  // A selected category the source never had is listed as well.
  assert.deepEqual(caseCategories(options, {selected: 'network'}), [
    {id: 'scheduling', title: '调度与延迟', count: 1},
    {id: 'network', title: '网络', count: 0},
  ]);
  assert.deepEqual(caseCategories(options, {selected: 'scheduling'}), [
    {id: 'scheduling', title: '调度与延迟', count: 1},
  ]);
  assert.deepEqual(caseCategories(options, {selected: ''}), caseCategories(options));
});

test('navCases hides cases the current build did not measure', () => {
  const options = [
    {id: 'wakeup', category: 'scheduling', present: true},
    {id: 'iperf3', category: 'network', present: false},
    {id: 'block-io', category: 'storage', present: false},
  ];
  // A retired case would only lead to an empty page, so it is left out.
  assert.deepEqual(navCases(options, '').map((option) => option.id), ['wakeup']);
  // Including retired metrics lists them again, exactly like the filter does.
  assert.deepEqual(
    navCases(options, '', {retired: true}).map((option) => option.id),
    ['wakeup', 'iperf3', 'block-io'],
  );
  // The selected case always stays, so the tree still shows where the page is.
  assert.deepEqual(
    navCases(options, '', {selected: 'iperf3'}).map((option) => option.id),
    ['wakeup', 'iperf3'],
  );
  assert.deepEqual(navCases(options, 'storage'), []);
  assert.deepEqual(
    navCases(options, 'storage', {selected: 'block-io'}).map((option) => option.id),
    ['block-io'],
  );
});

test('matchesCategory and casesOfCategory filter by the selected category', () => {
  const options = [
    {id: 'wakeup', category: 'scheduling'},
    {id: 'sysbench', category: 'cpu'},
  ];
  assert.equal(matchesCategory('cpu', ''), true);
  assert.equal(matchesCategory('cpu', 'cpu'), true);
  assert.equal(matchesCategory('cpu', 'network'), false);
  assert.deepEqual(casesOfCategory(options, '').map((option) => option.id), ['wakeup', 'sysbench']);
  assert.deepEqual(casesOfCategory(options, 'cpu').map((option) => option.id), ['sysbench']);
  assert.deepEqual(casesOfCategory(options, 'network'), []);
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

test('chartLines keeps colour slots, directions and hidden flags stable', () => {
  const items = [
    {seriesId: 'one', series: {title: 'One', values: [1, 2]}, direction: 'higher', baseline: 1},
    {seriesId: 'two', series: {title: 'Two', values: [3, 4]}, direction: 'lower', baseline: 3},
    {seriesId: 'three', series: {title: 'Three', values: [5, 6]}, direction: 'neutral', baseline: 5},
  ];

  const all = chartLines(items, new Set(), ['a', 'b', 'c']);
  assert.deepEqual(all.map((line) => line.color), ['a', 'b', 'c']);
  assert.deepEqual(all.map((line) => line.hidden), [false, false, false]);
  assert.deepEqual(all[1], {
    id: 'two',
    title: 'Two',
    color: 'b',
    values: [3, 4],
    direction: 'lower',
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
