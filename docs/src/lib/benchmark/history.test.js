import test from 'node:test';
import assert from 'node:assert/strict';

import {compareSeries, summarizeComparisons} from './compare.js';
import {
  UNVERIFIED_IPERF3_NOTE,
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

test('same-day baselines and the default build follow run order, not revision order', () => {
  const date = '2026-10-27';
  const sources = normalizeHistory({
    starry: [
      {date, revision: 'aaaaaaa1', run_id: '10', metrics: [{name: 'sysbench/cpu-1', unit: 'ns', value: 120}]},
      {date, revision: 'fffffff2', run_id: '9', metrics: [{name: 'sysbench/cpu-1', unit: 'ns', value: 100}]},
    ],
  });
  const [source] = sources;
  const series = source.seriesById.get('sysbench/cpu-1');
  const early = compareSeries(series, buildIndex(source, `${date}~fffffff`));
  assert.equal(early.current, 100);
  assert.equal(early.baseline, null);
  assert.equal(early.status, 'new');
  assert.equal(summarizeComparisons([early]).comparable, 0);
  assert.deepEqual(source.builds.map(({revision}) => revision), ['fffffff2', 'aaaaaaa1']);

  const latest = resolveView({}, sources);
  assert.equal(latest.currentBuild.revision, 'aaaaaaa1');
  const late = compareSeries(series, latest.currentIndex);
  assert.equal(late.current, 120);
  assert.equal(late.baseline, 100);
});

test('history keeps date precedence and a separate compatibility order for unknown run IDs', () => {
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

test('series values align with builds and keep gaps as null', () => {
  const [axvisor] = normalizeHistory(raw);
  const vcpu = axvisor.seriesById.get('vcpu-perf/blocks_per_second');
  // One block is 768 xor-shift operations, so blocks/s reads as ops/s.
  assert.deepEqual(vcpu.values, [768, 1536]);
  assert.equal(vcpu.unit, 'ops/s');
  assert.equal(vcpu.direction, 'higher');
  const ivc = axvisor.seriesById.get('ivc-bench/send/256KiB');
  // 1 MB/s is shown as Gbps: 1 / 125.
  assert.deepEqual(ivc.values, [1 / 125, null]);
  assert.equal(ivc.unit, 'Gbps');
  assert.equal(ivc.direction, 'higher');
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
  assert.deepEqual(ivc.groups.map((group) => group.id), ['ivc-bench/send|Gbps']);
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
  assert.equal(uvc.groups[0].title, 'UVC 视频采集');
});

test('one metric name in different units stays in separate series and groups', () => {
  const name = 'virtio-net-peer/tx/throughput';
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-09-19',
        revision: 'mbps-rev',
        metrics: [{name, unit: 'Mbps', value: 512}],
      },
      {
        date: '2026-09-20',
        revision: 'gbps-rev',
        metrics: [
          {name, unit: 'Mbps', value: 495},
          {name, unit: 'Gbps', value: 0.495},
        ],
      },
    ],
  });
  const peer = source.cases.find((item) => item.id === 'virtio-net-peer');
  assert.deepEqual(
    peer.groups.map((group) => [group.id, group.unit]),
    [
      ['virtio-net-peer/tx|Mbps', 'Mbps'],
      ['virtio-net-peer/tx|Gbps', 'Gbps'],
    ],
  );
  const mbps = source.seriesById.get(`${name}|Mbps`);
  const gbps = source.seriesById.get(`${name}|Gbps`);
  assert.equal(mbps.unit, 'Mbps');
  assert.equal(gbps.unit, 'Gbps');
  assert.deepEqual(mbps.values, [512, 495]);
  assert.deepEqual(gbps.values, [null, 0.495]);
  assert.equal(source.builds[1].metricCount, 2);
  assert.equal(source.hasUnverifiedIperf3, false);
});

test('unverified virtio-net-iperf3 history is hidden and flagged on the source', () => {
  const unverified = {
    name: 'virtio-net-iperf3/forward/throughput',
    unit: 'Gbps',
    value: 0.111,
  };
  const verified = {
    name: 'virtio-net-iperf3/forward/throughput',
    unit: 'Gbps',
    value: 0.222,
    verified: true,
  };
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-09-19',
        revision: 'legacy',
        metrics: [
          unverified,
          {name: 'vcpu-perf/blocks_per_second', unit: 'blocks/s', value: 1},
        ],
      },
      {
        date: '2026-09-20',
        revision: 'verified',
        metrics: [verified],
      },
    ],
  });
  assert.equal(UNVERIFIED_IPERF3_NOTE, '历史 iperf3 结果缺少完整复核证据，未作为有效成绩展示。');
  assert.equal(source.hasUnverifiedIperf3, true);
  assert.deepEqual(
    source.seriesById.get('virtio-net-iperf3/forward/throughput').values,
    [null, 0.222],
  );
  // A metric outside the virtio-net-iperf3 prefix keeps working without the
  // verification flag.
  assert.equal(source.seriesById.has('vcpu-perf/blocks_per_second'), true);

  const [legacyOnly] = normalizeHistory({
    axvisor: [{date: '2026-09-19', revision: 'legacy', metrics: [unverified]}],
  });
  assert.equal(legacyOnly.hasUnverifiedIperf3, true);
  assert.equal(legacyOnly.builds[0].metricCount, 0);
  assert.equal(legacyOnly.cases.length, 0);
  assert.deepEqual(legacyOnly.series, []);

  const [verifiedOnly] = normalizeHistory({
    axvisor: [{date: '2026-09-20', revision: 'verified', metrics: [verified]}],
  });
  assert.equal(verifiedOnly.hasUnverifiedIperf3, false);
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

test('short-revision collision keys keep selecting the same builds after chronological reordering', () => {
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

test('a group with several series gives every series a chart of its own', () => {
  const [source] = normalizeHistory({
    starry: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'block-io/write', unit: 'MiB/s', value: 10},
          {name: 'block-io/fsync', unit: 'MiB/s', value: 20},
          {name: 'block-io/read', unit: 'MiB/s', value: 30},
        ],
      },
    ],
  });
  const blockIo = source.cases.find((item) => item.id === 'block-io');
  assert.deepEqual(blockIo.groups.map((group) => group.id), [
    'block-io|MiB/s|write',
    'block-io|MiB/s|fsync',
    'block-io|MiB/s|read',
  ]);
  assert.deepEqual(blockIo.groups.map((group) => group.title), [
    '块设备读写吞吐 · write',
    '块设备读写吞吐 · fsync',
    '块设备读写吞吐 · read',
  ]);
  assert.deepEqual(blockIo.groups.map((group) => group.seriesIds), [
    ['block-io/write'],
    ['block-io/fsync'],
    ['block-io/read'],
  ]);
  assert.deepEqual(blockIo.groups.map((group) => group.aggregate), [false, false, false]);
  // A series points at the group it is drawn in, so a jump lands on its chart.
  assert.equal(source.seriesById.get('block-io/fsync').groupId, 'block-io|MiB/s|fsync');
  assert.equal(source.seriesById.get('block-io/fsync').caseId, 'block-io');
});

test('a group with a single series keeps its id and its title', () => {
  const [source] = normalizeHistory({
    starry: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'uvc-rknn/decode_ms_p50', unit: 'ms', value: 4},
          {name: 'uvc-rknn/infer_ms_p50', unit: 'ms', value: 8},
          {name: 'uvc-rknn/capture_fps', unit: 'frames/s', value: 30},
        ],
      },
    ],
  });
  const rknn = source.cases.find((item) => item.id === 'uvc-rknn');
  // The two latency stages share a unit, so they are split; the frame rate is
  // alone in its group and stays exactly as it was.
  assert.deepEqual(rknn.groups.map((group) => group.id), [
    'uvc-rknn|ms|decode_ms_p50',
    'uvc-rknn|ms|infer_ms_p50',
    'uvc-rknn|frames/s',
  ]);
  assert.deepEqual(rknn.groups.map((group) => group.title), [
    'UVC 采集 + RKNN 推理 · 解码延迟 p50',
    'UVC 采集 + RKNN 推理 · 推理延迟 p50',
    'UVC 采集 + RKNN 推理',
  ]);
});

test('parameter steps of one metric are split into one chart per series', () => {
  const [source] = normalizeHistory({
    starry: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'sysbench/cpu-1', unit: 'events/s', value: 10},
          {name: 'sysbench/cpu-2', unit: 'events/s', value: 20},
          {name: 'wakeup/thread_futex_same_cpu/other/p50', unit: 'us', value: 3},
          {name: 'wakeup/thread_futex_same_cpu/other/p99', unit: 'us', value: 9},
          {name: 'hackbench/process/cpus-1', unit: 'ms', value: 100},
          {name: 'hackbench/process/cpus-4', unit: 'ms', value: 40},
        ],
      },
    ],
  });

  const sysbench = source.cases.find((item) => item.id === 'sysbench');
  assert.deepEqual(sysbench.groups.map((group) => group.id), [
    'sysbench|events/s|cpu-1',
    'sysbench|events/s|cpu-2',
  ]);
  assert.deepEqual(sysbench.groups.map((group) => group.title), [
    'sysbench CPU · cpu-1',
    'sysbench CPU · cpu-2',
  ]);

  const wakeup = source.cases.find((item) => item.id === 'wakeup');
  assert.deepEqual(wakeup.groups.map((group) => group.id), [
    'wakeup/thread_futex_same_cpu/other|us|p50',
    'wakeup/thread_futex_same_cpu/other|us|p99',
  ]);
  assert.deepEqual(wakeup.groups.map((group) => group.title), [
    '线程 futex · 同核 · 其他调度 · p50',
    '线程 futex · 同核 · 其他调度 · p99',
  ]);

  const hackbench = source.cases.find((item) => item.id === 'hackbench');
  assert.deepEqual(hackbench.groups.map((group) => group.id), [
    'hackbench/process|ms|cpus-1',
    'hackbench/process|ms|cpus-4',
  ]);
  assert.deepEqual(hackbench.groups.map((group) => group.title), [
    '进程 · cpus-1',
    '进程 · cpus-4',
  ]);
  assert.deepEqual(hackbench.groups.map((group) => group.seriesIds), [
    ['hackbench/process/cpus-1'],
    ['hackbench/process/cpus-4'],
  ]);
});

test('the block sizes of ivc-bench are split per direction and per size', () => {
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'ivc-bench/send/256KiB', unit: 'MB/s', value: 1},
          {name: 'ivc-bench/send/512KiB', unit: 'MB/s', value: 2},
          {name: 'ivc-bench/receive/256KiB', unit: 'MB/s', value: 3},
          {name: 'ivc-bench/receive/512KiB', unit: 'MB/s', value: 4},
        ],
      },
    ],
  });
  const ivc = source.cases.find((item) => item.id === 'ivc-bench');
  assert.deepEqual(ivc.groups.map((group) => group.id), [
    'ivc-bench/send|Gbps|256KiB',
    'ivc-bench/send|Gbps|512KiB',
    'ivc-bench/receive|Gbps|256KiB',
    'ivc-bench/receive|Gbps|512KiB',
  ]);
  assert.deepEqual(ivc.groups.map((group) => group.title), [
    '发送 · 256KiB',
    '发送 · 512KiB',
    '接收 · 256KiB',
    '接收 · 512KiB',
  ]);
  assert.deepEqual(ivc.groups.map((group) => group.aggregate), [false, false, false, false]);
});

test('repeated samples of one load stay in one aggregated group', () => {
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'task-switch/avg_cycles/index-0', unit: 'cycles', value: 100},
          {name: 'task-switch/avg_cycles/index-1', unit: 'cycles', value: 110},
          {name: 'ivc-bench/send/256KiB', unit: 'MB/s', value: 1},
          {name: 'ivc-bench/send/512KiB', unit: 'MB/s', value: 2},
        ],
      },
    ],
  });
  const taskSwitch = source.cases.find((item) => item.id === 'task-switch');
  assert.deepEqual(taskSwitch.groups.map((group) => group.id), ['task-switch/avg_cycles|cycles']);
  assert.equal(taskSwitch.groups[0].aggregate, true);
  assert.deepEqual(taskSwitch.groups[0].seriesIds, [
    'task-switch/avg_cycles/index-0',
    'task-switch/avg_cycles/index-1',
  ]);

  // Every other series of the same build still gets a chart of its own.
  const ivc = source.cases.find((item) => item.id === 'ivc-bench');
  assert.deepEqual(ivc.groups.map((group) => group.id), [
    'ivc-bench/send|Gbps|256KiB',
    'ivc-bench/send|Gbps|512KiB',
  ]);
  assert.deepEqual(ivc.groups.map((group) => group.aggregate), [false, false]);
});

test('a disabled case contributes no series, group or case', () => {
  const [source] = normalizeHistory({
    starry: [
      {
        date: '2026-10-27',
        revision: 'cccccccccccc',
        metrics: [
          {name: 'tennis-yolo/decode_us_p50', unit: 'us', value: 4},
          {name: 'tennis-yolo/total_us_p50', unit: 'us', value: 8},
          {name: 'sysbench/cpu-1', unit: 'events/s', value: 10},
        ],
      },
    ],
  });
  assert.deepEqual(source.cases.map((item) => item.id), ['sysbench']);
  assert.deepEqual(source.series.map((item) => item.id), ['sysbench/cpu-1']);
  assert.equal(source.seriesById.has('tennis-yolo/decode_us_p50'), false);
  assert.equal(source.seriesById.has('tennis-yolo/total_us_p50'), false);
  // The build itself only counts the metrics that survive.
  assert.equal(source.builds[0].metricCount, 1);
  assert.deepEqual(source.builds[0].names, ['sysbench/cpu-1']);
});

test('a legacy case id keeps its own case, group and series ids', () => {
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-09-20',
        revision: 'aaaaaaaaaaaa',
        metrics: [
          {name: 'ivc-bench/send/256KiB', unit: 'MB/s', value: 1},
          {name: 'ivshmem-bench/send/256KiB', unit: 'MB/s', value: 2},
        ],
      },
    ],
  });

  // The two ids stay two cases; nothing is merged and no id is rewritten.
  assert.deepEqual(source.cases.map((item) => item.id).sort(), [
    'ivc-bench',
    'ivshmem-bench',
  ]);
  // Both keep the position of the case that replaced them, ordered by id.
  assert.deepEqual(source.cases.map((item) => item.id), ['ivc-bench', 'ivshmem-bench']);
  assert.deepEqual(source.series.map((item) => item.id).sort(), [
    'ivc-bench/send/256KiB',
    'ivshmem-bench/send/256KiB',
  ]);
  const legacy = source.cases.find((item) => item.id === 'ivc-bench');
  assert.deepEqual(legacy.groups.map((group) => group.id), ['ivc-bench/send|Gbps']);
  assert.equal(legacy.groups[0].title, '发送');
  assert.equal(legacy.title, 'IVSHMEM 通道带宽');
});

test('the roundtrip case keeps its title, category and MiB/s unit', () => {
  // The eight metrics the report writes for one run of the board check.
  const metrics = [];
  for (const direction of ['linux-send', 'linux-receive']) {
    for (const size of ['256KiB', '512KiB', '1MiB', '10MiB']) {
      metrics.push({name: `ivshmem-roundtrip/${direction}/${size}`, unit: 'MiB/s', value: 1200});
    }
  }
  const [source] = normalizeHistory({
    axvisor: [
      {
        date: '2026-12-09',
        revision: 'dddddddddddd',
        metrics,
      },
    ],
  });

  const roundtrip = source.cases.find((item) => item.id === 'ivshmem-roundtrip');
  assert.equal(roundtrip.title, '客户机共享内存通信');
  assert.equal(roundtrip.category, 'virtualization');
  // Every block size of a direction is a chart of its own, titled by direction.
  assert.deepEqual(roundtrip.groups.map((group) => group.id), [
    'ivshmem-roundtrip/linux-send|MiB/s|256KiB',
    'ivshmem-roundtrip/linux-send|MiB/s|512KiB',
    'ivshmem-roundtrip/linux-send|MiB/s|1MiB',
    'ivshmem-roundtrip/linux-send|MiB/s|10MiB',
    'ivshmem-roundtrip/linux-receive|MiB/s|256KiB',
    'ivshmem-roundtrip/linux-receive|MiB/s|512KiB',
    'ivshmem-roundtrip/linux-receive|MiB/s|1MiB',
    'ivshmem-roundtrip/linux-receive|MiB/s|10MiB',
  ]);
  assert.deepEqual(roundtrip.groups.map((group) => group.title), [
    'Linux 发送 · 256KiB',
    'Linux 发送 · 512KiB',
    'Linux 发送 · 1MiB',
    'Linux 发送 · 10MiB',
    'Linux 接收 · 256KiB',
    'Linux 接收 · 512KiB',
    'Linux 接收 · 1MiB',
    'Linux 接收 · 10MiB',
  ]);
  // The published MiB/s is shown as it is: only MB/s reads as Gbps.
  for (const group of roundtrip.groups) {
    assert.equal(group.unit, 'MiB/s');
    assert.equal(group.direction, 'higher');
    assert.equal(group.aggregate, false);
  }
  const series = source.seriesById.get('ivshmem-roundtrip/linux-send/256KiB');
  assert.equal(series.unit, 'MiB/s');
  assert.deepEqual(series.values, [1200]);
});

test('the roundtrip case and the historical ids stay separate cases', () => {
  const [source] = normalizeHistory({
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

  // Three ids, three cases: nothing is merged and no id is rewritten.
  assert.deepEqual(source.cases.map((item) => item.id).sort(), [
    'ivc-bench',
    'ivshmem-bench',
    'ivshmem-roundtrip',
  ]);
  assert.deepEqual(source.series.map((item) => item.id).sort(), [
    'ivc-bench/send/256KiB',
    'ivshmem-bench/send/256KiB',
    'ivshmem-roundtrip/linux-send/256KiB',
  ]);
  // Every case keeps its own group and its own unit.
  assert.deepEqual(
    source.cases.map((item) => item.groups.map((group) => group.id)).sort(),
    [
      ['ivc-bench/send|Gbps'],
      ['ivshmem-bench/send|Gbps'],
      ['ivshmem-roundtrip/linux-send|MiB/s'],
    ].sort(),
  );
  assert.equal(source.seriesById.get('ivshmem-roundtrip/linux-send/256KiB').unit, 'MiB/s');
  assert.equal(source.seriesById.get('ivshmem-bench/send/256KiB').unit, 'Gbps');
  assert.equal(source.seriesById.get('ivc-bench/send/256KiB').unit, 'Gbps');
  assert.deepEqual(source.seriesById.get('ivshmem-bench/send/256KiB').values, [3.2 / 125]);
});
