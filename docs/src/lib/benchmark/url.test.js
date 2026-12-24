import test from 'node:test';
import assert from 'node:assert/strict';

import {PAGES, VIEW_DEFAULTS, readState, writeState} from './url.js';

test('readState returns the defaults for an empty query string', () => {
  assert.deepEqual(readState(''), {
    source: '',
    build: '',
    window: '10',
    view: 'charts',
    status: 'all',
    query: '',
    retired: false,
    cases: '',
    envs: '',
    cat: '',
    page: '',
  });
  assert.deepEqual(readState(undefined), readState(''));
});

test('readState parses every stored view option', () => {
  const state = readState(
    '?source=starry&build=2026-10-27~09ac82a&window=30&view=table' +
      '&status=regressed&q=wakeup&retired=1&cases=wakeup,sysbench&envs=qemu:x86_64',
  );
  assert.deepEqual(state, {
    source: 'starry',
    build: '2026-10-27~09ac82a',
    window: '30',
    view: 'table',
    status: 'regressed',
    query: 'wakeup',
    retired: true,
    cases: 'wakeup',
    envs: 'qemu:x86_64',
    cat: '',
    page: '',
  });
});

test('readState and writeState carry the alert page', () => {
  assert.equal(readState('?page=alerts').page, 'alerts');
  assert.equal(readState('?page=alerts&source=starry').source, 'starry');
  // An unknown page falls back to the source view instead of a broken one.
  assert.equal(readState('?page=nope').page, '');
  assert.equal(readState('?page=').page, '');
  assert.equal(VIEW_DEFAULTS.page, '');
  assert.deepEqual(PAGES, ['', 'alerts']);

  const base = {...readState('?source=starry')};
  assert.equal(writeState({...readState(''), page: 'alerts'}, {}), 'page=alerts');
  assert.equal(writeState({...base, page: ''}, {}), 'source=starry');
  assert.deepEqual(readState(`?${writeState({...base, page: 'alerts'}, {})}`), {
    ...base,
    page: 'alerts',
  });
});

test('readState and writeState carry the category filter', () => {
  assert.equal(readState('?source=starry&cat=scheduling').cat, 'scheduling');
  // A link that lists several categories keeps the first one.
  assert.equal(readState('?cat=scheduling,,network').cat, 'scheduling');
  assert.equal(readState('?cat=%20network%20').cat, 'network');
  assert.equal(readState('?cat=').cat, '');
  assert.equal(VIEW_DEFAULTS.cat, '');

  const base = {...readState('?source=starry')};
  assert.equal(writeState(base, {}), 'source=starry');
  assert.equal(writeState({...base, cat: 'network'}, {}), 'source=starry&cat=network');
  assert.deepEqual(readState(`?${writeState({...base, cat: 'network'}, {})}`), {...base, cat: 'network'});
});

test('readState drops the baseline parameter of an old link', () => {
  const state = readState('?source=starry&base=prev');
  assert.equal('base' in state, false);
  assert.equal(state.source, 'starry');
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
    window: '10',
    view: 'charts',
    status: 'all',
    query: '',
    retired: false,
    cases: '',
    envs: '',
    cat: '',
  };
  // The source stays explicit so a shared link names the system it shows.
  assert.equal(writeState(state, defaults), 'source=axvisor');
  assert.equal(writeState({...state, build: '2026-10-20~39305d0'}, defaults), 'source=axvisor&build=2026-10-20~39305d0');
  assert.equal(
    writeState(
      {...state, source: 'starry', window: '30', view: 'table', status: 'watch', query: 'p99', retired: true, cases: 'wakeup', envs: 'qemu:x86_64'},
      defaults,
    ),
    'source=starry&window=30&view=table&status=watch&q=p99&retired=1&cases=wakeup&envs=qemu:x86_64',
  );
  assert.equal(
    writeState({...state, cat: 'scheduling'}, defaults),
    'source=axvisor&cat=scheduling',
  );
});

test('writeState escapes values that are not safe in a query string', () => {
  const state = {
    source: 'starry',
    build: '',
    window: '10',
    view: 'charts',
    status: 'all',
    query: 'p99 & p95=1',
    retired: false,
    cases: 'a b',
    envs: '',
    cat: '',
    page: '',
  };
  const query = writeState(state, {source: 'starry'});
  assert.equal(query, 'source=starry&q=p99%20%26%20p95%3D1&cases=a%20b');
  assert.deepEqual(readState(`?${query}`), state);
});

test('readState and writeState round-trip a view', () => {
  const state = {
    source: 'starry',
    build: '2026-10-20~39305d0',
    window: '0',
    view: 'table',
    status: 'changed',
    query: 'futex',
    retired: true,
    cases: 'wakeup',
    envs: 'qemu:aarch64',
    cat: 'scheduling',
    page: '',
  };
  assert.deepEqual(readState(`?${writeState(state, {})}`), state);
  assert.equal('base' in VIEW_DEFAULTS, false);
});
