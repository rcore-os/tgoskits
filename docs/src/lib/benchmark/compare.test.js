import test from 'node:test';
import assert from 'node:assert/strict';

import {
  BASELINE_WINDOW,
  THRESHOLDS,
  baselineOf,
  compareSeries,
  summarizeComparisons,
  windowBounds,
} from './compare.js';

const higher = (values) => ({id: 'm', direction: 'higher', values});
const lower = (values) => ({id: 'm', direction: 'lower', values});

function range(start, end) {
  const values = [];
  for (let value = start; value <= end; value += 1) values.push(value);
  return values;
}

test('baselineOf averages the ten valid points that end at the index', () => {
  assert.equal(BASELINE_WINDOW, 10);
  assert.equal(THRESHOLDS.stable, 0.05);
  assert.equal(THRESHOLDS.regression, 0.1);

  // Ten points 1..10 without the maximum and the minimum: the mean of 2..9.
  assert.equal(baselineOf(range(1, 10), 9), 5.5);
  // A longer series still uses only the ten points that end at `endIndex`.
  assert.equal(baselineOf(range(1, 20), 9), 5.5);
  // The last ten points 11..20 without 11 and 20: the mean of 12..19.
  assert.equal(baselineOf(range(1, 20), 19), 15.5);
});

test('baselineOf uses every valid point when there are fewer than ten', () => {
  assert.equal(baselineOf([10, 20, 30], 2), 20);
  assert.equal(baselineOf([10, 20, 30, 40], 3), 25);
  // One or two points carry no outlier, so they are averaged as they are.
  assert.equal(baselineOf([7], 0), 7);
  assert.equal(baselineOf([7, 9], 1), 8);
  // One maximum and one minimum are dropped, even when they repeat.
  assert.equal(baselineOf([1, 1, 10, 10], 3), 5.5);
});

test('baselineOf skips nulls without shrinking the window', () => {
  assert.equal(baselineOf([5, null, 5, null, 9, 1], 5), 5);
  // A gap in front of ten valid points still leaves a full window.
  assert.equal(baselineOf([null, ...range(1, 10)], 10), 5.5);
  assert.equal(baselineOf([null, null, 4, 6], 3), 5);
});

test('baselineOf ignores everything after the index', () => {
  // The page can pick a historic build as the current one.
  assert.equal(baselineOf([100, 100, 100, 1000], 2), 100);
  assert.equal(baselineOf([1, 2, 3, 4], 1), 1.5);
  assert.equal(baselineOf(range(1, 20), 4), 3);
});

test('baselineOf has no value without a valid point', () => {
  assert.equal(baselineOf([null, null], 1), null);
  assert.equal(baselineOf([], 0), null);
  assert.equal(baselineOf([1, 2], -1), null);
  assert.equal(baselineOf([1, 2], 1.5), null);
  assert.equal(baselineOf(null, 0), null);
});

test('baselineOf accepts an explicit window size', () => {
  assert.equal(baselineOf(range(1, 5), 4, 3), 4);
  assert.equal(baselineOf(range(1, 5), 4, 0), 3);
});

test('a higher-is-better series is judged against its own baseline', () => {
  const stable = compareSeries(higher([100, 100, 100, 103]), 3);
  assert.equal(stable.status, 'stable');
  assert.equal(stable.delta, 0.03);
  assert.equal(stable.baseline, 100);

  assert.equal(compareSeries(higher([100, 100, 100, 106]), 3).status, 'improved');
  assert.equal(compareSeries(higher([100, 100, 100, 94]), 3).status, 'watch');
  assert.equal(compareSeries(higher([100, 100, 100, 88]), 3).status, 'regressed');
  // The thresholds are strict: exactly 5% is still stable, and exactly 10%
  // is a watch rather than a regression.
  assert.equal(compareSeries(higher([100, 100, 100, 105]), 3).status, 'stable');
  assert.equal(compareSeries(higher([100, 100, 100, 90]), 3).status, 'watch');
});

test('a lower-is-better series inverts the direction', () => {
  assert.equal(compareSeries(lower([100, 100, 100, 97]), 3).status, 'stable');
  assert.equal(compareSeries(lower([100, 100, 100, 90]), 3).status, 'improved');
  assert.equal(compareSeries(lower([100, 100, 100, 106]), 3).status, 'watch');
  assert.equal(compareSeries(lower([100, 100, 100, 112]), 3).status, 'regressed');
});

test('the baseline window resists one outlier', () => {
  // Nine steady points in front of a collapse: dropping the highest and the
  // lowest of them leaves the baseline at the steady level.
  const collapse = compareSeries(higher([100, 100, 100, 100, 100, 100, 100, 100, 100, 60]), 9);
  assert.equal(collapse.baseline, 100);
  assert.equal(collapse.status, 'regressed');

  // One spike in the history does not move the baseline either.
  const spike = compareSeries(higher([100, 100, 500, 100, 100, 100, 100, 100, 100, 100]), 9);
  assert.equal(spike.baseline, 100);
  assert.equal(spike.status, 'stable');
});

test('series without a baseline or a current value get their own status', () => {
  const absent = compareSeries(higher([1, 2, null]), 2);
  assert.equal(absent.status, 'absent');
  assert.equal(absent.current, null);
  assert.equal(absent.baseline, 1.5);
  assert.equal(absent.lastSeenIndex, 1);

  const unknown = compareSeries({id: 'm', direction: 'neutral', values: [1, 2, 3]}, 2);
  assert.equal(unknown.status, 'neutral');
  // The baseline is the two points in front of the current build, 1.5.
  assert.equal(unknown.baseline, 1.5);
  assert.equal(unknown.delta, 1);

  const zero = compareSeries(higher([0, 0, 5]), 2);
  assert.equal(zero.status, 'stable');
  assert.equal(zero.delta, null);

  assert.equal(compareSeries(higher([1, 2, 3]), -1).status, 'absent');
  assert.equal(compareSeries(higher([1, 2, 3]), 7).status, 'absent');
});

test('the baseline holds only the observations before the current build', () => {
  // Points 10 and 20 in front of the current 30 are averaged as they are,
  // which is 15 and not the mean of all three points.
  const series = compareSeries(higher([10, 20, 30]), 2);
  assert.equal(series.baseline, 15);
  assert.equal(series.delta, 1);
  assert.equal(series.status, 'improved');
});

test('a metric without earlier observations is new', () => {
  // Nothing in front of the current build means nothing to compare against.
  const single = compareSeries(higher([5]), 0);
  assert.equal(single.current, 5);
  assert.equal(single.baseline, null);
  assert.equal(single.delta, null);
  assert.equal(single.status, 'new');

  // A gap in front of the first measurement is history, not a baseline.
  assert.equal(compareSeries(higher([null, null, 7]), 2).status, 'new');
  // One earlier point is enough for a baseline.
  assert.equal(compareSeries(higher([10, 20]), 1).baseline, 10);
  assert.notEqual(compareSeries(higher([1, 2, 3]), 2).status, 'new');
});

test('a new metric stays out of the composite index', () => {
  const summary = summarizeComparisons([
    compareSeries(higher([5]), 0),
    compareSeries(higher([10, 20]), 1),
  ]);
  assert.equal(summary.counts.new, 1);
  assert.equal(summary.counts.improved, 1);
  assert.equal(summary.comparable, 1);
  assert.equal(summary.score, 2);

  // A new metric is left out even when a row carries numbers for it.
  const only = summarizeComparisons([
    {status: 'new', direction: 'higher', current: 5, baseline: 5, delta: 0},
  ]);
  assert.equal(only.comparable, 0);
  assert.equal(only.score, null);
  assert.equal(only.status, 'neutral');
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

test('windowBounds ends the window at the current build', () => {
  assert.deepEqual(windowBounds(20, 10, 27), {start: 11, end: 20});
  assert.deepEqual(windowBounds(2, 10, 27), {start: 0, end: 2});
  // Every build up to the current one, and nothing after it.
  assert.deepEqual(windowBounds(5, 0, 27), {start: 0, end: 5});
  assert.deepEqual(windowBounds(26, 10, 27), {start: 17, end: 26});
  assert.deepEqual(windowBounds(-1, 10, 27), {start: 0, end: 26});
  assert.deepEqual(windowBounds(30, 10, 27), {start: 0, end: 26});
  assert.deepEqual(windowBounds(0, 10, 0), {start: 0, end: -1});
});
