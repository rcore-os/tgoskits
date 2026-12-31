import test from 'node:test';
import assert from 'node:assert/strict';

import {
  ALERT_HISTORY_WINDOW,
  ALERT_RANGES,
  ALERT_STATUSES,
  alertDates,
  alertHistory,
  collectAlerts,
  countAlerts,
  groupAlertsByDate,
  latestAlertDate,
  summarizeAlerts,
} from './alerts.js';
import {normalizeHistory} from './history.js';

const DATES = Array.from({length: 13}, (_, index) => `2026-10-${String(index + 1).padStart(2, '0')}`);

function builds(count, metrics) {
  return DATES.slice(0, count).map((date, index) => ({
    date,
    revision: `rev${String(index).padStart(4, '0')}`,
    metrics: metrics(index),
  }));
}

/**
 * Two sources whose alerts are known by construction. Every metric holds a
 * flat history except at the build that is meant to alert, so the baseline of
 * that build is the flat value.
 */
function history() {
  const axvisor = builds(12, (index) => [
    // Regressed at 2026-10-12: 60 against a baseline of 100, higher is better.
    {name: 'vcpu-perf/score', unit: 'events/s', value: index === 11 ? 60 : 100},
    // Regressed at 2026-10-03: 50 against a baseline of 100.
    {name: 'ivc-bench/send', unit: 'MB/s', value: index === 2 ? 50 : 100},
  ]);
  const starry = builds(13, (index) => [
    // Improved at 2026-10-12: +6% on a higher-is-better metric.
    {name: 'sysbench/cpu-1', unit: 'events/s', value: index === 11 ? 106 : 100},
    // Watch at 2026-10-12: +6% on a lower-is-better metric.
    {name: 'wakeup/futex/p50', unit: 'ns', value: index === 11 ? 1060 : 1000},
    // Exactly +5%, which is not "more than 5%": never an alert.
    {name: 'block-io/read', unit: 'ns', value: index === 11 ? 1050 : 1000},
    // Regressed at 2026-10-13: 200 against a baseline of 100.
    {name: 'hackbench/elapsed', unit: 'ms', value: index === 12 ? 200 : 100},
    // Retired: the newest builds do not measure it at all.
    ...(index < 6 ? [{name: 'iperf3/throughput', unit: 'Mbps', value: 500}] : []),
  ]);
  return normalizeHistory({axvisor, starry});
}

const keys = (items) => items.map((item) => item.key);

test('latestAlertDate and alertDates read every source', () => {
  const sources = history();
  // Starry has one build more than AxVisor, so its date is the newest one.
  assert.equal(latestAlertDate(sources), '2026-10-13');
  assert.equal(latestAlertDate([]), '');

  const dates = alertDates(sources);
  assert.equal(dates.length, 13);
  assert.equal(dates[0], '2026-10-13');
  assert.equal(dates.at(-1), '2026-10-01');
  assert.deepEqual(alertDates([]), []);
});

test('collectAlerts defaults to the newest build date of all sources', () => {
  const sources = history();
  const items = collectAlerts(sources);
  assert.deepEqual(keys(items), ['starry/hackbench/elapsed@2026-10-13~rev0012']);
  assert.equal(items[0].status, 'regressed');
  assert.equal(items[0].sourceTitle, 'Starry');
  assert.equal(items[0].caseId, 'hackbench');
  assert.equal(items[0].caseTitle, 'LTP hackbench');
  assert.equal(items[0].groupId, 'hackbench|ms');
  assert.equal(items[0].buildIndex, 13);
  assert.equal(items[0].date, '2026-10-13');
  assert.equal(items[0].shortRevision, 'rev0012');
  assert.equal(items[0].current, 200);
  assert.equal(items[0].baseline, 100);
  assert.equal(items[0].delta, 1);
  assert.equal(items[0].magnitude, 1);
});

test('collectAlerts lists the three severities, worst first, then by size', () => {
  const items = collectAlerts(history(), {range: 'all'});
  assert.deepEqual(keys(items), [
    'starry/hackbench/elapsed@2026-10-13~rev0012',
    'axvisor/ivc-bench/send@2026-10-03~rev0002',
    'axvisor/vcpu-perf/score@2026-10-12~rev0011',
    'starry/wakeup/futex/p50@2026-10-12~rev0011',
    'starry/sysbench/cpu-1@2026-10-12~rev0011',
  ]);
  assert.deepEqual(items.map((item) => item.status), [
    'regressed',
    'regressed',
    'regressed',
    'watch',
    'improved',
  ]);
  // Inside one severity the largest change comes first.
  assert.deepEqual(
    items.filter((item) => item.status === 'regressed').map((item) => item.magnitude),
    [1, 0.5, 0.4],
  );
  // Exactly 5% and every metric without a change stay out of the list.
  assert.equal(keys(items).some((key) => key.includes('block-io')), false);
  assert.equal(keys(items).some((key) => key.includes('iperf3')), false);
});

test('collectAlerts honours the ranges and a single date', () => {
  const sources = history();
  const count = (options) => collectAlerts(sources, options).length;
  // The newest day alone, the last seven days, the last thirty and everything.
  assert.equal(count({range: 'latest'}), 1);
  assert.equal(count({range: '7d'}), 4);
  assert.equal(count({range: '30d'}), 5);
  assert.equal(count({range: 'all'}), 5);
  // A date wins over the range, and a day without alerts lists nothing.
  assert.equal(count({date: '2026-10-12'}), 3);
  assert.equal(count({date: '2026-10-13', range: 'all'}), 1);
  assert.equal(count({date: '2026-10-01'}), 0);
  assert.deepEqual(collectAlerts([]), []);
});

test('groupAlertsByDate lists the newest date first', () => {
  const groups = groupAlertsByDate(collectAlerts(history(), {range: 'all'}));
  assert.deepEqual(groups.map((group) => group.date), ['2026-10-13', '2026-10-12', '2026-10-03']);
  assert.deepEqual(groups.map((group) => group.items.length), [1, 3, 1]);
  assert.deepEqual(groups[1].counts, {regressed: 1, watch: 1, improved: 1});
  // The order inside a group is the order of the flat list.
  assert.deepEqual(keys(groups[1].items), [
    'axvisor/vcpu-perf/score@2026-10-12~rev0011',
    'starry/wakeup/futex/p50@2026-10-12~rev0011',
    'starry/sysbench/cpu-1@2026-10-12~rev0011',
  ]);
  assert.deepEqual(groupAlertsByDate([]), []);
});

test('summarizeAlerts counts severities in total and per source', () => {
  const items = collectAlerts(history(), {range: 'all'});
  assert.deepEqual(countAlerts(items), {regressed: 3, watch: 1, improved: 1});

  const summary = summarizeAlerts(items);
  assert.equal(summary.total, 5);
  assert.deepEqual(summary.counts, {regressed: 3, watch: 1, improved: 1});
  assert.deepEqual(summary.sources, [
    {id: 'axvisor', title: 'AxVisor', counts: {regressed: 2, watch: 0, improved: 0}},
    {id: 'starry', title: 'Starry', counts: {regressed: 1, watch: 1, improved: 1}},
  ]);

  const empty = summarizeAlerts([]);
  assert.equal(empty.total, 0);
  assert.deepEqual(empty.counts, {regressed: 0, watch: 0, improved: 0});
  assert.deepEqual(empty.sources, []);
});

test('alertHistory walks the last ten builds up to the alerting one', () => {
  const sources = history();
  const [alert] = collectAlerts(sources);
  const rows = alertHistory(alert);
  assert.equal(rows.length, ALERT_HISTORY_WINDOW);
  assert.equal(rows[0].position, 3);
  assert.equal(rows[0].date, '2026-10-04');
  assert.equal(rows.at(-1).position, 12);
  assert.equal(rows.at(-1).date, '2026-10-13');
  assert.equal(rows.at(-1).buildIndex, 13);
  // Every row carries its own baseline, computed up to its own build.
  assert.equal(rows[0].value, 100);
  assert.equal(rows[0].baseline, 100);
  assert.equal(rows[0].status, 'stable');
  assert.equal(rows.at(-1).value, 200);
  assert.equal(rows.at(-1).baseline, 100);
  assert.equal(rows.at(-1).status, 'regressed');

  // A shorter window ends at the same build.
  assert.deepEqual(alertHistory(alert, 3).map((row) => row.position), [10, 11, 12]);
});

test('paired Linux measurements never create independent alerts', () => {
  const starry = builds(3, (index) => [
    {name: 'demo/elapsed', unit: 'ms', value: index === 2 ? 200 : 100},
    {name: 'linux/demo/elapsed', unit: 'ms', value: index === 2 ? 900 : 100},
    {name: 'demo/flat', unit: 'ms', value: 100},
    {name: 'linux/demo/flat', unit: 'ms', value: index === 2 ? 2000 : 100},
  ]);
  const sources = normalizeHistory({starry});
  const items = collectAlerts(sources, {range: 'all'});

  assert.deepEqual(keys(items), ['starry/demo/elapsed@2026-10-03~rev0002']);
  assert.equal(sources[0].series.length, 2);
  assert.equal(sources[0].seriesById.has('linux/demo/elapsed'), false);
  assert.deepEqual(sources[0].seriesById.get('demo/flat').linux.values, [100, 100, 2000]);
});
