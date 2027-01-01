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

test('IVSHMEM latency uses microseconds across old and new builds', () => {
  const names = ['min', 'avg', 'p50', 'p95', 'p99', 'max'].map(
    (label) => `ivshmem-latency/roundtrip/${label}`,
  );
  const other = 'ivshmem-latency/roundtrip/other';
  const old = names.map((name) => ({name, unit: 'ns', value: 3500}));
  const current = names.map((name) => ({name, unit: 'us', value: 3.5}));
  const [source] = normalizeHistory({
    axvisor: [
      {date: '2026-11-01', metrics: [...old, {name: other, unit: 'ns', value: 3500}]},
      {date: '2026-11-02', metrics: current},
    ],
  });
  for (const name of names) {
    const series = source.seriesById.get(name);
    assert.equal(series.unit, 'us');
    assert.deepEqual(series.values, [3.5, 3.5]);
    assert.equal(compareSeries(series, 1).status, 'stable');
  }
  assert.equal(source.seriesById.get(other).unit, 'ns');
  assert.deepEqual(source.seriesById.get(other).values, [3500, null]);
  assert.equal(old[0].value, 3500);
});

test('only the legacy RR load duration joins the new microsecond series', () => {
  const legacy = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns';
  const current = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_us';
  const calls = 'component-bench/component_minus_inline_median_ns_per_call';
  const other = 'wakeup/thread/default/p50';
  const old = {name: legacy, unit: 'ns', value: 196583};
  const latest = {name: current, unit: 'μs', value: 170.001};
  const [source] = normalizeHistory({
    arceos: [
      {date: '2026-11-01', metrics: [
        old,
        {name: calls, unit: 'ns', value: -4.902},
        {name: other, unit: 'ns', value: 196583},
      ]},
      {date: '2026-11-02', metrics: [latest]},
      {date: '2026-11-03', metrics: [latest, old]},
      {date: '2026-11-04', metrics: [old, latest]},
    ],
  });
  assert.equal(source.seriesById.has(legacy), false);
  const load = source.seriesById.get(current);
  assert.equal(load.unit, 'μs');
  assert.equal(load.direction, 'lower');
  assert.deepEqual(load.values, [196.583, 170.001, 170.001, 170.001]);
  assert.equal(compareSeries(load, 1).status, 'improved');
  assert.equal(source.seriesById.get(calls).unit, 'ns');
  assert.equal(source.seriesById.get(calls).values[0], -4.902);
  assert.equal(source.seriesById.get(other).unit, 'ns');
  assert.equal(source.seriesById.get(other).values[0], 196583);
  assert.deepEqual(old, {name: legacy, unit: 'ns', value: 196583});
});

test('five components each keep three separate μs charts alongside the three calls', () => {
  const calls = [
    ['component_minus_inline_median_ns_per_call', -4.902],
    ['direct_minus_inline_median_ns_per_call', -3.675],
    ['extra_abstraction_median_ns_per_call', -1.227],
  ].map(([label, value]) => ({name: `component-bench/${label}`, unit: 'ns', value}));
  const dynamicNames = [
    ['ax_sched_rr_dynamic_load_median_us', 10],
    ['ax_sched_rr_dynamic_init_median_us', 0.002],
    ['ax_sched_rr_dynamic_load_to_ready_median_us', 196.583],
    ['ax_timer_list_dynamic_load_median_us', 20.01],
    ['ax_timer_list_dynamic_init_median_us', 0.003],
    ['ax_timer_list_dynamic_load_to_ready_median_us', 20.013],
    ['ax_memory_set_dynamic_load_median_us', 30.004],
    ['ax_memory_set_dynamic_init_median_us', 1.124],
    ['ax_memory_set_dynamic_load_to_ready_median_us', 31.128],
    ['ax_io_dynamic_load_median_us', 55.005],
    ['ax_io_dynamic_init_median_us', 1.002],
    ['ax_io_dynamic_load_to_ready_median_us', 56.008],
    ['ax_cpumask_dynamic_load_median_us', 70.01],
    ['ax_cpumask_dynamic_init_median_us', 1.5],
    ['ax_cpumask_dynamic_load_to_ready_median_us', 71.49],
  ];
  const dynamic = dynamicNames.map(([label, value]) => ({
    name: `component-bench/${label}`,
    unit: 'μs',
    value,
  }));
  const metrics = [...calls, ...dynamic];
  const [source] = normalizeHistory({
    arceos: [
      {date: '2026-11-01', metrics: [
        {name: 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns', unit: 'ns', value: 1234},
      ]},
      {date: '2026-11-02', metrics},
    ],
  });
  assert.equal(source.title, 'ArceOS');
  assert.equal(source.cases[0].groups.length, 18);
  assert.equal(new Set(source.cases[0].groups.map((group) => group.title)).size, 18);
  for (const {name, unit, value} of metrics) {
    const series = source.seriesById.get(name);
    assert.equal(series.direction, 'lower');
    assert.equal(series.unit, unit);
    const legacyValue =
      name === 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_us' ? 1.234 : null;
    assert.deepEqual(series.values, [legacyValue, value]);
    assert.notEqual(series.title, series.label);
  }
});

test('invalid units and durations do not set a baseline for new component phases', () => {
  const load = 'component-bench/ax_timer_list_dynamic_load_median_us';
  const init = 'component-bench/ax_memory_set_dynamic_init_median_us';
  const total = 'component-bench/ax_memory_set_dynamic_load_to_ready_median_us';
  const ioLoad = 'component-bench/ax_io_dynamic_load_median_us';
  const ioInit = 'component-bench/ax_io_dynamic_init_median_us';
  const cpumaskInit = 'component-bench/ax_cpumask_dynamic_init_median_us';
  const [source] = normalizeHistory({
    arceos: [
      {date: '2026-11-01', metrics: [
        {name: load, unit: 'us', value: 1},
        {name: init, unit: 'ns', value: 1},
        {name: total, unit: '\u00b5s', value: 1},
        {name: ioLoad, unit: 'us', value: 1},
        {name: ioInit, unit: 'μs', value: -1},
        {name: cpumaskInit, unit: '\u00b5s', value: 1},
      ]},
      {date: '2026-11-02', metrics: [
        {name: load, unit: 'μs', value: 0},
        {name: init, unit: 'μs', value: -1},
        {name: total, unit: 'μs', value: 0},
        {name: ioLoad, unit: 'μs', value: 0},
        {name: ioInit, unit: 'μs', value: 1},
        {name: cpumaskInit, unit: 'μs', value: 2},
      ]},
      {date: '2026-11-03', metrics: [
        {name: init, unit: 'μs', value: 0},
        {name: ioInit, unit: 'μs', value: 0},
      ]},
    ],
  });
  assert.equal(source.series.length, 3);
  assert.equal(source.seriesById.has(ioLoad), false);
  assert.deepEqual(source.seriesById.get(init).values, [null, null, 0]);
  assert.deepEqual(source.seriesById.get(ioInit).values, [null, 1, 0]);
  assert.deepEqual(source.seriesById.get(cpumaskInit).values, [null, 2, null]);
});

test('inconsistent units and simulated loads cannot seed an RR baseline', () => {
  const legacy = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns';
  const current = 'component-bench/ax_sched_rr_dynamic_load_to_ready_median_us';
  const [source] = normalizeHistory({
    arceos: [
      {date: '2026-11-01', metrics: [{name: legacy, unit: 'μs', value: 123}]},
      {date: '2026-11-02', metrics: [{name: current, unit: 'ns', value: 123000}]},
      {date: '2026-11-03', metrics: [
        {name: 'component-bench/component_load_to_ready_median_ns', unit: 'ns', value: 742},
      ]},
      {date: '2026-11-04', metrics: [{name: current, unit: 'μs', value: 196.583}]},
    ],
  });
  assert.equal(source.seriesById.has(legacy), false);
  assert.equal(source.seriesById.has('component-bench/component_load_to_ready_median_ns'), false);
  const load = source.seriesById.get(current);
  assert.deepEqual(load.values, [null, null, null, 196.583]);
  assert.equal(compareSeries(load, 3).status, 'new');
});

test('memory charts compare PSS and its reduction in opposite directions', () => {
  const [source] = normalizeHistory({
    arceos: [
      {
        date: '2026-10-26',
        metrics: [
          {name: 'runtime-memory/pss/linux', unit: 'MiB', value: 100},
          {name: 'runtime-memory/pss/arceos', unit: 'MiB', value: 80},
          {name: 'runtime-memory/reduction', unit: '%', value: 20},
        ],
      },
      {
        date: '2026-10-27',
        metrics: [
          {name: 'runtime-memory/pss/linux', unit: 'MiB', value: 120},
          {name: 'runtime-memory/pss/arceos', unit: 'MiB', value: 72},
          {name: 'runtime-memory/reduction', unit: '%', value: 40},
        ],
      },
    ],
  });
  assert.equal(source.title, 'ArceOS');
  const [memory] = source.cases;
  assert.deepEqual(memory.groups.map(({title, unit}) => [title, unit]), [
    ['稳态 PSS · Linux', 'MiB'],
    ['稳态 PSS · ArceOS', 'MiB'],
    ['ArceOS 相对 Linux 的 PSS 降幅', '%'],
  ]);
  const comparisons = source.series.map((series) => compareSeries(series, 1));
  assert.deepEqual(comparisons.map(({current, status}) => [current, status]), [
    [120, 'regressed'],
    [72, 'improved'],
    [40, 'improved'],
  ]);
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
  assert.equal(sourceTitle('starry'), 'Starry');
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

test('Starry Linux metrics pair within one build and never become cases or series', () => {
  const [source] = normalizeHistory({
    starry: [
      {
        date: '2026-11-01',
        revision: 'aaaaaaa',
        metrics: [
          {name: 'demo-pair/throughput', unit: 'MB/s', value: 125},
          {name: 'demo-pair/elapsed', unit: 'ms', value: 10},
        ],
      },
      {
        date: '2026-11-02',
        revision: 'bbbbbbb',
        metrics: [
          {name: 'demo-pair/elapsed', unit: 'ms', value: 15},
          {name: 'linux/demo-pair/throughput', unit: 'MB/s', value: 250},
          {name: 'linux/demo-pair/orphan', unit: 'ms', value: 99},
        ],
      },
      {
        date: '2026-11-03',
        revision: 'ccccccc',
        metrics: [
          {name: 'demo-pair/throughput', unit: 'MB/s', value: 500},
          {name: 'linux/demo-pair/throughput', unit: 'MB/s', value: 1000},
          {name: 'demo-pair/elapsed', unit: 'ms', value: 20},
          {name: 'linux/demo-pair/elapsed', unit: 'ms', value: 40},
        ],
      },
    ],
  });

  assert.deepEqual(source.cases.map((item) => item.id), ['demo-pair']);
  assert.deepEqual(source.series.map((item) => item.id), [
    'demo-pair/throughput',
    'demo-pair/elapsed',
  ]);
  assert.equal(source.seriesById.has('linux/demo-pair/throughput'), false);
  assert.equal(source.seriesById.has('linux/demo-pair/orphan'), false);
  assert.deepEqual(source.builds.map((build) => build.metricCount), [2, 1, 2]);

  const throughput = source.seriesById.get('demo-pair/throughput');
  assert.equal(throughput.unit, 'Gbps');
  assert.equal(throughput.linux.id, 'linux/demo-pair/throughput');
  assert.equal(throughput.linux.unit, 'Gbps');
  assert.deepEqual(throughput.linux.values, [null, null, 8]);

  const elapsed = source.seriesById.get('demo-pair/elapsed');
  assert.deepEqual(elapsed.linux.values, [null, null, 40]);
});
