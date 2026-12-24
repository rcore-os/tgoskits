import test from 'node:test';
import assert from 'node:assert/strict';

import {
  directionHint,
  formatNumber,
  formatPercent,
  formatTick,
  formatUnit,
  formatValue,
  niceScale,
} from './format.js';

test('formatNumber groups thousands and keeps the requested precision', () => {
  assert.equal(formatNumber(2269.89), '2,269.89');
  assert.equal(formatNumber(1707), '1,707');
  assert.equal(formatNumber(0.123456, 3), '0.123');
  assert.equal(formatNumber(1.23456789), '1.23');
  assert.equal(formatNumber(null), '—');
  assert.equal(formatNumber(Number.NaN), '—');
  assert.equal(formatNumber(Infinity), '—');
});

test('formatValue renders a speed-up ratio as a multiplier', () => {
  assert.equal(formatValue(1.429, '×'), '1.429×');
  assert.equal(formatValue(0.549, '×'), '0.549×');
  assert.equal(formatValue(2269.89, 'MB/s'), '2,269.89');
  assert.equal(formatValue(null, 'ns'), '—');
});

test('microsecond values preserve all three nanosecond digits', () => {
  assert.equal(formatValue(196.583, 'μs'), '196.583');
  assert.equal(formatValue(0.001, 'μs'), '0.001');
  assert.equal(formatValue(196, 'μs'), '196.000');
  assert.equal(formatTick(196.583, 'μs'), '196.583');
  assert.equal(formatUnit('μs'), '\u03bcs');
  assert.equal(formatValue(196.583, 'us'), '196.58');
  assert.equal(formatValue(196.583, 'ns'), '196.58');
});

test('formatTick compacts axis labels', () => {
  assert.equal(formatTick(950), '950');
  assert.equal(formatTick(1700), '1.7k');
  assert.equal(formatTick(1550000), '1.55M');
  assert.equal(formatTick(2.5e9), '2.5G');
  assert.equal(formatTick(0.05), '0.05');
  assert.equal(formatTick(-1700), '-1.7k');
  assert.equal(formatTick(null), '');
});

test('formatPercent signs the change and uses a real minus sign', () => {
  assert.equal(formatPercent(0.034), '+3.4%');
  assert.equal(formatPercent(-0.034), '−3.4%');
  assert.equal(formatPercent(0), '0%');
  assert.equal(formatPercent(0.0004), '0%');
  assert.equal(formatPercent(1.2, 0), '+120%');
  assert.equal(formatPercent(null), '—');
});

test('unit and direction labels describe how to read a chart', () => {
  assert.equal(formatUnit('×'), '加速比（倍）');
  assert.equal(formatUnit('ns'), 'ns');
  assert.equal(directionHint('higher'), '↑ 越高越好');
  assert.equal(directionHint('lower'), '↓ 越低越好');
  assert.equal(directionHint('neutral'), '');
});

test('niceScale rounds the range out to readable ticks', () => {
  const cycles = niceScale(1703, 1713);
  assert.ok(cycles.min <= 1703 && cycles.max >= 1713);
  assert.equal(cycles.ticks[0], cycles.min);
  assert.equal(cycles.ticks[cycles.ticks.length - 1], cycles.max);
  assert.ok(cycles.ticks.length >= 3 && cycles.ticks.length <= 8);
  assert.deepEqual(cycles.ticks, [1702.5, 1705, 1707.5, 1710, 1712.5, 1715]);

  // Values that land exactly on a tick must not gain a tick from float noise.
  assert.deepEqual(niceScale(0.05, 0.07).ticks, [0.05, 0.055, 0.06, 0.065, 0.07]);
  assert.deepEqual(niceScale(0, 100).ticks, [0, 25, 50, 75, 100]);

  const flat = niceScale(5, 5);
  assert.ok(flat.min < 5 && flat.max > 5);
  assert.deepEqual(niceScale(Number.NaN, 1).ticks, [0, 1]);
  assert.deepEqual(niceScale(10, 1).ticks, niceScale(1, 10).ticks);
});
