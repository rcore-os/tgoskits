import test from 'node:test';
import assert from 'node:assert/strict';

import {
  buildIndex,
  buildLabel,
  findBuild,
  normalizeHistory,
  sourceTitle,
} from './history.js';

const raw = {
  axvisor: [
    {
      date: '2026-09-21',
      revision: 'bbbbbbbbbbbb',
      metrics: [
        {name: 'task-switch/avg_cycles/index-1', unit: 'cycles', value: 1707},
        {name: 'vcpu-perf/blocks_per_second', unit: 'blocks/s', value: 2},
      ],
    },
    {
      date: '2026-09-20',
      revision: 'aaaaaaaaaaaa',
      metrics: [
        {name: 'ivc-bench/send/256KiB', unit: 'MB/s', value: 1},
        {name: 'vcpu-perf/blocks_per_second', unit: 'blocks/s', value: 1},
      ],
    },
  ],
  starry: [
    {
      date: '2026-10-27',
      revision: 'cccccccccccc',
      run_id: '123',
      metrics: [
        {name: 'sysbench/cpu-1', unit: 'events/s', value: 10},
        {name: 'uvc/avg_fps', unit: 'frames/s', value: 5},
        {name: 'uvc/avg_throughput_mib_s', unit: 'MiB/s', value: 0.5},
        {name: 'broken/value', unit: 'ns', value: '12'},
        {name: '', unit: 'ns', value: 1},
        {name: 'missing/value'},
        null,
      ],
    },
  ],
  empty: [],
};

test('normalizeHistory sorts builds and keeps one entry per source', () => {
  const sources = normalizeHistory(raw);
  assert.deepEqual(sources.map((source) => source.id), ['axvisor', 'starry']);
  assert.equal(sources[0].title, 'AxVisor');
  assert.equal(sources[1].title, 'StarryOS');
  assert.deepEqual(sources[0].builds.map((build) => build.date), ['2026-09-20', '2026-09-21']);
  assert.deepEqual(sources[0].builds.map((build) => build.index), [1, 2]);
  assert.equal(sources[0].builds[1].id, '2026-09-21~bbbbbbb');
  assert.equal(sources[0].builds[1].shortRevision, 'bbbbbbb');
  assert.equal(sources[0].builds[1].metricCount, 2);
});

test('series values align with builds and keep gaps as null', () => {
  const [axvisor] = normalizeHistory(raw);
  const vcpu = axvisor.seriesById.get('vcpu-perf/blocks_per_second');
  assert.deepEqual(vcpu.values, [1, 2]);
  const ivc = axvisor.seriesById.get('ivc-bench/send/256KiB');
  assert.deepEqual(ivc.values, [1, null]);
  const taskSwitch = axvisor.seriesById.get('task-switch/avg_cycles/index-1');
  assert.deepEqual(taskSwitch.values, [null, 1707]);
  assert.equal(vcpu.direction, 'higher');
  assert.equal(taskSwitch.direction, 'lower');
  assert.equal(taskSwitch.title, 'index-1');
});

test('series order follows the newest build and cases follow the catalog', () => {
  const [axvisor] = normalizeHistory(raw);
  assert.deepEqual(axvisor.series.map((series) => series.id), [
    'task-switch/avg_cycles/index-1',
    'vcpu-perf/blocks_per_second',
    'ivc-bench/send/256KiB',
  ]);
  assert.deepEqual(axvisor.cases.map((item) => item.id), [
    'ivc-bench',
    'vcpu-perf',
    'task-switch',
  ]);
  const [ivc] = axvisor.cases;
  assert.deepEqual(ivc.groups.map((group) => group.id), ['ivc-bench/send|MB/s']);
  assert.equal(ivc.groups[0].title, '发送');
  assert.deepEqual(ivc.seriesIds, ['ivc-bench/send/256KiB']);
});

test('one unit per chart group splits a case into separate groups', () => {
  const [, starry] = normalizeHistory(raw);
  const uvc = starry.cases.find((item) => item.id === 'uvc');
  assert.deepEqual(uvc.groups.map((group) => group.id), [
    'uvc|frames/s',
    'uvc|MiB/s',
  ]);
  assert.equal(uvc.groups[0].title, 'UVC 采集');
});

test('invalid metrics are dropped and run ids must be numeric', () => {
  const [, starry] = normalizeHistory(raw);
  assert.deepEqual(starry.series.map((series) => series.id), [
    'sysbench/cpu-1',
    'uvc/avg_fps',
    'uvc/avg_throughput_mib_s',
  ]);
  assert.equal(starry.builds[0].runId, '123');
  assert.equal(starry.builds[0].metricCount, 3);

  const [axvisor] = normalizeHistory(raw);
  assert.equal(axvisor.builds[0].runId, null);
});

test('a legacy top-level array is read as AxVisor history', () => {
  const sources = normalizeHistory([
    {date: '2026-09-16', revision: 'legacy', metrics: [{name: 'vcpu-perf/x', unit: 'blocks/s', value: 1}]},
  ]);
  assert.deepEqual(sources.map((source) => source.id), ['axvisor']);
  assert.equal(sources[0].builds[0].revision, 'legacy');
});

test('unusable history payloads are rejected or skipped', () => {
  assert.throws(() => normalizeHistory('nope'), /source history object/);
  assert.throws(() => normalizeHistory(null), /source history object/);
  assert.deepEqual(normalizeHistory({}), []);
  assert.deepEqual(normalizeHistory({axvisor: 'nope', starry: []}), []);
  assert.deepEqual(normalizeHistory({axvisor: [null, {date: '2026-09-20'}]}), []);
});

test('build ids stay unique when short revisions collide', () => {
  const [source] = normalizeHistory({
    starry: [
      {date: '2026-10-27', revision: 'abcdef1234', metrics: [{name: 'a/b', unit: 'ns', value: 1}]},
      {date: '2026-10-27', revision: 'abcdef1567', metrics: [{name: 'a/b', unit: 'ns', value: 2}]},
    ],
  });
  assert.deepEqual(source.builds.map((build) => build.id), [
    '2026-10-27~abcdef1',
    '2026-10-27~abcdef1-2',
  ]);
});

test('build helpers resolve ids and labels', () => {
  const [axvisor] = normalizeHistory(raw);
  assert.equal(findBuild(axvisor, '2026-09-20~aaaaaaa').index, 1);
  assert.equal(findBuild(axvisor, 'missing'), null);
  assert.equal(findBuild(axvisor, null), null);
  assert.equal(buildIndex(axvisor, '2026-09-21~bbbbbbb'), 1);
  assert.equal(buildIndex(axvisor, 'missing'), -1);
  assert.equal(buildLabel(axvisor.builds[1]), '#2 · 2026-09-21 · bbbbbbb');
  assert.equal(sourceTitle('starry'), 'StarryOS');
  assert.equal(sourceTitle('other'), 'other');
});
