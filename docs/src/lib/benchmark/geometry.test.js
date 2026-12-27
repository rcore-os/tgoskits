import test from 'node:test';
import assert from 'node:assert/strict';

import {chartAnchor, isFiniteNumber, linePath} from './geometry.js';

const xAt = (index) => index * 10;
const yAt = (value) => 100 - value;

test('isFiniteNumber accepts only real numbers', () => {
  assert.equal(isFiniteNumber(0), true);
  assert.equal(isFiniteNumber(-1.5), true);
  assert.equal(isFiniteNumber(null), false);
  assert.equal(isFiniteNumber(undefined), false);
  assert.equal(isFiniteNumber('1'), false);
  assert.equal(isFiniteNumber(Number.NaN), false);
  assert.equal(isFiniteNumber(Infinity), false);
});

test('linePath draws one subpath per run of values', () => {
  assert.equal(linePath([1, 2, 3], xAt, yAt), 'M0.0 99.0L10.0 98.0L20.0 97.0');
  assert.equal(linePath([1, null, 3], xAt, yAt), 'M0.0 99.0M20.0 97.0');
  assert.equal(linePath([null, null], xAt, yAt), '');
  assert.equal(linePath([], xAt, yAt), '');
});


test('chartAnchor produces a URL-safe id', () => {
  assert.equal(chartAnchor('ivc-bench/send|MB/s'), 'chart-ivc-bench-send-MB-s');
  assert.equal(chartAnchor('wakeup/thread_futex_same_cpu/other|ns'), 'chart-wakeup-thread-futex-same-cpu-other-ns');
});
