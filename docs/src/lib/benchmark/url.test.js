import test from 'node:test';
import assert from 'node:assert/strict';

import {VIEW_DEFAULTS, readState, writeState} from './url.js';

test('readState returns the defaults for an empty query string', () => {
  assert.deepEqual(readState(''), {
    source: '',
    build: '',
    base: 'auto',
    window: '10',
    view: 'charts',
    status: 'all',
    query: '',
    retired: false,
    cases: '',
    envs: '',
  });
  assert.deepEqual(readState(undefined), readState(''));
});

test('readState parses every stored view option', () => {
  const state = readState(
    '?source=starry&build=2026-10-27~09ac82a&base=prev&window=30&view=table' +
      '&status=regressed&q=wakeup&retired=1&cases=wakeup,sysbench&envs=qemu:x86_64',
  );
  assert.deepEqual(state, {
    source: 'starry',
    build: '2026-10-27~09ac82a',
    base: 'prev',
    window: '30',
    view: 'table',
    status: 'regressed',
    query: 'wakeup',
    retired: true,
    cases: 'wakeup',
    envs: 'qemu:x86_64',
  });
});

test('readState keeps the first of a list and trims it', () => {
  assert.equal(readState('?cases=a,,b,%20c,a&envs=').cases, 'a');
  assert.equal(readState('?cases=a,,b,%20c,a&envs=').envs, '');
  assert.equal(readState('?cases=%20wakeup%20').cases, 'wakeup');
  assert.equal(readState('?cases=,b').cases, '');
});

test('writeState keeps only what differs from the resolved defaults', () => {
  const defaults = {source: 'axvisor', build: '2026-10-27~09ac82a'};
  const state = {
    source: 'axvisor',
    build: '2026-10-27~09ac82a',
    base: 'auto',
    window: '10',
    view: 'charts',
    status: 'all',
    query: '',
    retired: false,
    cases: '',
    envs: '',
  };
  // The source stays explicit so a shared link names the system it shows.
  assert.equal(writeState(state, defaults), 'source=axvisor');
  assert.equal(writeState({...state, build: '2026-10-20~39305d0'}, defaults), 'source=axvisor&build=2026-10-20~39305d0');
  assert.equal(
    writeState(
      {...state, source: 'starry', base: 'prev', window: '30', view: 'table', status: 'watch', query: 'p99', retired: true, cases: 'wakeup', envs: 'qemu:x86_64'},
      defaults,
    ),
    'source=starry&base=prev&window=30&view=table&status=watch&q=p99&retired=1&cases=wakeup&envs=qemu:x86_64',
  );
});

test('writeState escapes values that are not safe in a query string', () => {
  const state = {
    source: 'starry',
    build: '',
    base: 'auto',
    window: '10',
    view: 'charts',
    status: 'all',
    query: 'p99 & p95=1',
    retired: false,
    cases: 'a b',
    envs: '',
  };
  const query = writeState(state, {source: 'starry'});
  assert.equal(query, 'source=starry&q=p99%20%26%20p95%3D1&cases=a%20b');
  assert.deepEqual(readState(`?${query}`), state);
});

test('readState and writeState round-trip a view', () => {
  const state = {
    source: 'starry',
    build: '2026-10-20~39305d0',
    base: 'build',
    window: '0',
    view: 'table',
    status: 'changed',
    query: 'futex',
    retired: true,
    cases: 'wakeup',
    envs: 'qemu:aarch64',
  };
  assert.deepEqual(readState(`?${writeState(state, {})}`), state);
  assert.equal(VIEW_DEFAULTS.base, 'auto');
});
