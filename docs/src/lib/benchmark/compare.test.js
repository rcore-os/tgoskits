import test from 'node:test';
import assert from 'node:assert/strict';

import {
  THRESHOLDS,
  compareSeries,
  referenceIndices,
  summarizeComparisons,
  summarizeReference,
  windowBounds,
} from './compare.js';

const higher = (values) => ({id: 'm', direction: 'higher', values});
const lower = (values) => ({id: 'm', direction: 'lower', values});

test('referenceIndices selects the builds that form the baseline', () => {
  assert.deepEqual(referenceIndices('auto', 7), [2, 3, 4, 5, 6]);
  assert.deepEqual(referenceIndices('auto', 2), [0, 1]);
  assert.deepEqual(referenceIndices('auto', 0), []);
  assert.deepEqual(referenceIndices('auto', -1), []);
  assert.deepEqual(referenceIndices('prev', 7), [6]);
  assert.deepEqual(referenceIndices('prev', 0), []);
  assert.deepEqual(referenceIndices('build', 7, 3), [3]);
  assert.deepEqual(referenceIndices('build', 7, 7), []);
  assert.deepEqual(referenceIndices('build', 7, null), []);
  assert.equal(THRESHOLDS.referenceBuilds, 5);
});

test('summarizeReference reports median and range of the reference values', () => {
  assert.deepEqual(summarizeReference([]), {count: 0, median: null, min: null, max: null});
  assert.deepEqual(summarizeReference([3, 1, 2]), {count: 3, median: 2, min: 1, max: 3});
  assert.deepEqual(summarizeReference([1, 2, 3, 4]), {count: 4, median: 2.5, min: 1, max: 4});
  assert.deepEqual(summarizeReference([null, 5, undefined]), {count: 1, median: 5, min: 5, max: 5});
});

test('a higher-is-better series is judged against the reference range', () => {
  const stable = compareSeries(higher([100, 100, 100, 103]), 3, [0, 1, 2]);
  assert.equal(stable.status, 'stable');
  assert.equal(stable.delta, 0.03);
  assert.equal(stable.baseline, 100);

  assert.equal(compareSeries(higher([100, 100, 100, 106]), 3, [0, 1, 2]).status, 'improved');
  assert.equal(compareSeries(higher([100, 100, 100, 94]), 3, [0, 1, 2]).status, 'watch');
  assert.equal(compareSeries(higher([100, 100, 100, 88]), 3, [0, 1, 2]).status, 'regressed');

  // A wide reference range absorbs noise that a single median would flag.
  assert.equal(compareSeries(higher([90, 100, 110, 92]), 3, [0, 1, 2]).status, 'stable');
  assert.equal(compareSeries(higher([90, 100, 110, 84]), 3, [0, 1, 2]).status, 'watch');
  assert.equal(compareSeries(higher([90, 100, 110, 78]), 3, [0, 1, 2]).status, 'regressed');
  assert.equal(compareSeries(higher([90, 100, 110, 118]), 3, [0, 1, 2]).status, 'improved');
});

test('a lower-is-better series inverts the direction', () => {
  assert.equal(compareSeries(lower([100, 100, 100, 97]), 3, [0, 1, 2]).status, 'stable');
  assert.equal(compareSeries(lower([100, 100, 100, 90]), 3, [0, 1, 2]).status, 'improved');
  assert.equal(compareSeries(lower([100, 100, 100, 106]), 3, [0, 1, 2]).status, 'watch');
  assert.equal(compareSeries(lower([100, 100, 100, 112]), 3, [0, 1, 2]).status, 'regressed');
});

test('series without a baseline or a current value get their own status', () => {
  const fresh = compareSeries(higher([1, 2, 3]), 0, []);
  assert.equal(fresh.status, 'new');
  assert.equal(fresh.delta, null);
  assert.equal(fresh.baseline, null);

  const absent = compareSeries(higher([1, 2, null]), 2, [0, 1]);
  assert.equal(absent.status, 'absent');
  assert.equal(absent.current, null);
  assert.equal(absent.baseline, 1.5);
  assert.equal(absent.lastSeenIndex, 1);

  const unknown = compareSeries({id: 'm', direction: 'neutral', values: [1, 2, 3]}, 2, [0, 1]);
  assert.equal(unknown.status, 'neutral');
  assert.equal(unknown.delta, 1);

  const zero = compareSeries(higher([0, 0, 5]), 2, [0, 1]);
  assert.equal(zero.status, 'stable');
  assert.equal(zero.delta, null);

  assert.equal(compareSeries(higher([1, 2, 3]), -1, [0, 1]).status, 'absent');
});

test('summarizeComparisons counts statuses and averages direction-adjusted ratios', () => {
  const summary = summarizeComparisons([
    {status: 'improved', direction: 'higher', current: 110, baseline: 100, delta: 0.1},
    {status: 'regressed', direction: 'lower', current: 120, baseline: 100, delta: 0.2},
    {status: 'new', direction: 'higher', current: 5, baseline: null, delta: null},
    {status: 'neutral', direction: 'neutral', current: 7, baseline: 5, delta: 0.4},
  ]);
  assert.equal(summary.counts.improved, 1);
  assert.equal(summary.counts.regressed, 1);
  assert.equal(summary.counts.new, 1);
  assert.equal(summary.counts.neutral, 1);
  assert.equal(summary.counts.stable, 0);
  assert.equal(summary.comparable, 2);
  // sqrt(1.1 * (100 / 120)) — the slower latency offsets most of the gain.
  assert.ok(Math.abs(summary.score - Math.sqrt(1.1 / 1.2)) < 1e-12);
  assert.equal(summary.status, 'stable');

  assert.equal(summarizeComparisons([]).score, null);
  assert.equal(summarizeComparisons([]).status, 'neutral');
  assert.equal(summarizeComparisons([{status: 'absent', direction: 'higher', current: null, baseline: 1, delta: null}]).score, null);
});

test('the composite index is classified with the series thresholds', () => {
  const summary = (ratio) =>
    summarizeComparisons([
      {status: 'stable', direction: 'higher', current: 100 * ratio, baseline: 100, delta: ratio - 1},
    ]);
  assert.equal(summary(1.02).status, 'stable');
  assert.equal(summary(1.08).status, 'improved');
  assert.equal(summary(0.92).status, 'watch');
  assert.equal(summary(0.85).status, 'regressed');
  // A latency that got slower lowers the index the same way.
  assert.equal(
    summarizeComparisons([
      {status: 'regressed', direction: 'lower', current: 125, baseline: 100, delta: 0.25},
    ]).status,
    'regressed',
  );
});

test('windowBounds keeps the current build and its reference inside the chart', () => {
  assert.deepEqual(windowBounds(20, [15, 16, 17, 18, 19], 10, 27), {start: 11, end: 20});
  assert.deepEqual(windowBounds(2, [0, 1], 10, 27), {start: 0, end: 2});
  // A later explicit baseline stretches the window so both stay visible.
  assert.deepEqual(windowBounds(5, [20], 10, 27), {start: 5, end: 20});
  assert.deepEqual(windowBounds(20, [15, 16, 17, 18, 19], 0, 27), {start: 0, end: 26});
  assert.deepEqual(windowBounds(26, [], 10, 27), {start: 17, end: 26});
  assert.deepEqual(windowBounds(-1, [], 10, 27), {start: 0, end: 26});
  assert.deepEqual(windowBounds(0, [], 10, 0), {start: 0, end: -1});
});
