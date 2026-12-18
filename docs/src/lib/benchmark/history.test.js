import test from 'node:test';
import assert from 'node:assert/strict';

import {compareSeries, summarizeComparisons} from './compare.js';
import {
  buildIndex,
  buildLabel,
  findBuild,
  normalizeHistory,
  sourceTitle,
} from './history.js';
import {resolveView} from './view.js';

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

test('normalizeHistory sorts builds, aligns gaps, converts units, and drops invalid metrics', () => {
  const sources = normalizeHistory(raw);
  assert.deepEqual(sources.map((source) => source.id), ['axvisor', 'starry']);
  const [axvisor, starry] = sources;

  assert.deepEqual(axvisor.builds.map((build) => build.date), ['2026-09-20', '2026-09-21']);
  assert.deepEqual(axvisor.builds.map((build) => build.index), [1, 2]);
  assert.equal(axvisor.builds[1].id, '2026-09-21~bbbbbbb');
  assert.equal(axvisor.builds[0].runId, null);

  // Unit conversions and null gap alignment across builds.
  const vcpu = axvisor.seriesById.get('vcpu-perf/blocks_per_second');
  assert.deepEqual(vcpu.values, [768, 1536]);
  assert.equal(vcpu.unit, 'ops/s');
  assert.equal(vcpu.direction, 'higher');

  const ivc = axvisor.seriesById.get('ivc-bench/send/256KiB');
  assert.deepEqual(ivc.values, [1 / 125, null]);
  assert.equal(ivc.unit, 'Gbps');

  const taskSwitch = axvisor.seriesById.get('task-switch/avg_cycles/index-1');
  assert.deepEqual(taskSwitch.values, [null, 1707]);
  assert.equal(taskSwitch.direction, 'lower');

  // Series order follows newest build; invalid metrics are dropped.
  assert.deepEqual(axvisor.series.map((series) => series.id), [
    'task-switch/avg_cycles/index-1',
    'vcpu-perf/blocks_per_second',
    'ivc-bench/send/256KiB',
  ]);
  assert.deepEqual(starry.series.map((series) => series.id), [
    'sysbench/cpu-1',
    'uvc/avg_fps',
    'uvc/avg_throughput_mib_s',
  ]);
  assert.equal(starry.builds[0].runId, '123');
  assert.equal(starry.builds[0].metricCount, 3);

  // Distinct units within a case split into separate chart groups.
  const uvc = starry.cases.find((item) => item.id === 'uvc');
  assert.deepEqual(uvc.groups.map((group) => group.id), ['uvc|frames/s', 'uvc|MiB/s']);
});

test('same-day baselines and the default build follow numeric run order, not revision order', () => {
  const date = '2026-10-27';
  const [source] = normalizeHistory({
    starry: [
      {date, revision: 'aaaaaaa1', run_id: '10', metrics: [{name: 'sysbench/cpu-1', unit: 'ns', value: 120}]},
      {date, revision: 'fffffff2', run_id: '9', metrics: [{name: 'sysbench/cpu-1', unit: 'ns', value: 100}]},
    ],
  });
  const series = source.seriesById.get('sysbench/cpu-1');
  const early = compareSeries(series, buildIndex(source, `${date}~fffffff`));
  assert.equal(early.current, 100);
  assert.equal(early.baseline, null);
  assert.equal(early.status, 'new');
  assert.equal(summarizeComparisons([early]).comparable, 0);
  assert.deepEqual(source.builds.map(({revision}) => revision), ['fffffff2', 'aaaaaaa1']);

  const latest = resolveView({}, [source]);
  assert.equal(latest.currentBuild.revision, 'aaaaaaa1');
  const late = compareSeries(series, latest.currentIndex);
  assert.equal(late.current, 120);
  assert.equal(late.baseline, 100);
});

test('history keeps date precedence and deterministic ordering for missing or huge run IDs', () => {
  const date = '2026-10-27';
  const [source] = normalizeHistory([
    {date, revision: 'aaaaaaa', run_id: '9007199254740993', metrics: []},
    {date, revision: 'bbbbbbb', run_id: '9007199254740992', metrics: []},
    {date, revision: 'ccccccc', run_id: 10, metrics: []},
    {date, revision: 'ddddddd', run_id: '00010', metrics: []},
    {date, revision: 'eeeeeee', run_id: Number.MAX_SAFE_INTEGER + 1, metrics: []},
    {date, revision: 'fffffff', metrics: []},
    {date, revision: 'fffffff1', run_id: '000', metrics: []},
    {date: '2026-10-28', revision: 'next', run_id: '1', metrics: []},
  ]);
  assert.deepEqual(source.builds.map(({revision, runId}) => [revision, runId]), [
    ['eeeeeee', null],
    ['fffffff', null],
    ['fffffff1', null],
    ['ccccccc', '10'],
    ['ddddddd', '10'],
    ['bbbbbbb', '9007199254740992'],
    ['aaaaaaa', '9007199254740993'],
    ['next', '1'],
  ]);
});

test('short-revision collision keys remain stable after chronological reordering', () => {
  const date = '2026-10-27';
  const sources = normalizeHistory({
    starry: [
      {date, revision: 'abcdef1234', run_id: '10', metrics: []},
      {date, revision: 'abcdef1567', run_id: '9', metrics: []},
    ],
  });
  assert.deepEqual(sources[0].builds.map(({id}) => id), [`${date}~abcdef1-2`, `${date}~abcdef1`]);
  assert.equal(resolveView({build: `${date}~abcdef1`}, sources).currentBuild.revision, 'abcdef1234');
  assert.equal(resolveView({build: `${date}~abcdef1-2`}, sources).currentBuild.revision, 'abcdef1567');
});

test('legacy array input and invalid payloads are handled cleanly', () => {
  const legacy = normalizeHistory([
    {date: '2026-09-16', revision: 'legacy', metrics: [{name: 'vcpu-perf/x', unit: 'blocks/s', value: 1}]},
  ]);
  assert.deepEqual(legacy.map((source) => source.id), ['axvisor']);
  assert.equal(legacy[0].builds[0].revision, 'legacy');

  assert.throws(() => normalizeHistory('nope'), /source history object/);
  assert.throws(() => normalizeHistory(null), /source history object/);
  assert.deepEqual(normalizeHistory({}), []);
  assert.deepEqual(normalizeHistory({axvisor: 'nope', starry: []}), []);
  assert.deepEqual(normalizeHistory({axvisor: [null, {date: '2026-09-20'}]}), []);
});

test('build lookup helpers resolve ids and display labels', () => {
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

test('multi-series groups split per series by default, while single-series and aggregated cases keep one group', () => {
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          // Multiple series in a normal case -> split into one chart each.
          {name: 'demo-split/a', unit: 'MiB/s', value: 10},
          {name: 'demo-split/b', unit: 'MiB/s', value: 20},
          // Single series in its unit -> keeps base group id without suffix.
          {name: 'demo-split/only-ms', unit: 'ms', value: 4},
          // Aggregated case (repeated samples) -> stays in one aggregated group.
          {name: 'task-switch/avg_cycles/index-0', unit: 'cycles', value: 100},
          {name: 'task-switch/avg_cycles/index-1', unit: 'cycles', value: 110},
        ],
      },
    ],
  });

  const split = source.cases.find((item) => item.id === 'demo-split');
  assert.deepEqual(split.groups.map((group) => group.id), [
    'demo-split|MiB/s|a',
    'demo-split|MiB/s|b',
    'demo-split|ms',
  ]);
  assert.deepEqual(split.groups.map((group) => group.aggregate), [false, false, false]);
  assert.equal(source.seriesById.get('demo-split/b').groupId, 'demo-split|MiB/s|b');

  const aggregated = source.cases.find((item) => item.id === 'task-switch');
  assert.deepEqual(aggregated.groups.map((group) => group.id), ['task-switch/avg_cycles|cycles']);
  assert.equal(aggregated.groups[0].aggregate, true);
  assert.deepEqual(aggregated.groups[0].seriesIds, [
    'task-switch/avg_cycles/index-0',
    'task-switch/avg_cycles/index-1',
  ]);
});

test('disabled cases are omitted and historical case ids remain distinct from replacement cases', () => {
  const [starry] = normalizeHistory({
    starry: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'tennis-yolo/decode_us_p50', unit: 'us', value: 4},
          {name: 'sysbench/cpu-1', unit: 'events/s', value: 10},
        ],
      },
    ],
  });
  assert.deepEqual(starry.cases.map((item) => item.id), ['sysbench']);
  assert.equal(starry.seriesById.has('tennis-yolo/decode_us_p50'), false);
  assert.equal(starry.builds[0].metricCount, 1);

  const [axvisor] = normalizeHistory({
    axvisor: [
      {
        date: '2026-12-09',
        revision: 'dddddddddddd',
        metrics: [
          {name: 'ivshmem-roundtrip/linux-send/256KiB', unit: 'MiB/s', value: 1200},
          {name: 'ivshmem-bench/send/256KiB', unit: 'MB/s', value: 3.2},
          {name: 'ivc-bench/send/256KiB', unit: 'MB/s', value: 3.1},
        ],
      },
    ],
  });
  assert.deepEqual(axvisor.cases.map((item) => item.id), [
    'ivc-bench',
    'ivshmem-bench',
    'ivshmem-roundtrip',
  ]);
  assert.equal(axvisor.seriesById.get('ivshmem-roundtrip/linux-send/256KiB').unit, 'MiB/s');
  assert.equal(axvisor.seriesById.get('ivshmem-bench/send/256KiB').unit, 'Gbps');
  assert.deepEqual(axvisor.seriesById.get('ivshmem-bench/send/256KiB').values, [3.2 / 125]);
});
