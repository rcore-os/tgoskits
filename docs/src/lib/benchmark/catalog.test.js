import test from 'node:test';
import assert from 'node:assert/strict';

import {
  CASES,
  COMPARISONS,
  UNIT_CONVERSIONS,
  aggregatesSeries,
  caseCategory,
  caseDefinition,
  caseOrigin,
  caseTitle,
  compareCaseIds,
  comparisonsFor,
  describeProvenance,
  directionOf,
  groupDetails,
  groupTitle,
  groupTitleParts,
  matchChecks,
  seriesLabel,
} from './catalog.js';

const checks = [
  {
    id: 'starry-performance-block-io-x86-64',
    name: 'Starry performance · block I/O',
    runner: 'qcs',
    suites: [{kind: 'starry-app-qemu', arch: 'x86_64', cases: ['block-io-bench']}],
  },
  {
    id: 'starry-performance-block-rw-orangepi-5-plus',
    name: 'Starry performance · OrangePi block I/O',
    runner: 'board',
    suites: [{kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['block-rw-bench']}],
  },
  {
    id: 'test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark',
    name: 'Board OrangePi 5 Plus · IVSHMEM Linux-Zephyr roundtrip',
    runner: 'board',
    suites: [{kind: 'axvisor-board', board: 'orangepi-5-plus-ivshmem-benchmark'}],
  },
  {
    id: 'test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf',
    name: 'Board OrangePi 5 Plus · Single ArceOS guest performance',
    runner: 'board',
    suites: [{kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf', board: 'orangepi-5-plus'}],
  },
];

test('directionOf maps throughput units to higher and latency units to lower', () => {
  for (const unit of ['MB/s', 'MiB/s', 'Mbps', 'blocks/s', 'events/s', 'frames/s', 'inferences/s', '×', 'ops/s']) {
    assert.equal(directionOf(unit), 'higher', unit);
  }
  for (const unit of ['ns', 'us', 'ms', 's', 'cycles']) {
    assert.equal(directionOf(unit), 'lower', unit);
  }
  assert.equal(directionOf('ops'), 'neutral');
  assert.equal(directionOf(''), 'neutral');
});

test('groupTitle prefers catalog titles and falls back to the metric path', () => {
  assert.equal(groupTitle('ivshmem-bench', 'send'), '发送');
  assert.equal(groupTitle('ivshmem-bench', 'receive'), '接收');
  assert.equal(groupTitle('wakeup', 'thread_futex_same_cpu/other'), '线程 futex · 同核 · 其他调度');
  assert.equal(groupTitle('wakeup', 'sched_yield_handoff/fifo'), 'sched_yield · 交接 · FIFO');
  assert.equal(groupTitle('block-rw', 'page'), 'page');
  assert.equal(groupTitle('unknown-case', 'a/b'), 'a');
  assert.equal(groupTitle('vcpu-perf', ''), 'vCPU 整数运算吞吐');
  assert.equal(groupTitle('unknown-case', ''), 'unknown-case');
});

test('groupTitleParts separates the group name from its profile details', () => {
  assert.deepEqual(
    groupTitleParts('block-rw', 'page/fsync-false-boundary-partial-request-512-max-transfer-512'),
    {
      title: 'page',
      details: ['fsync=false', 'boundary=partial', 'request=512', 'max-transfer=512'],
    },
  );
  assert.deepEqual(groupTitleParts('network-throughput', 'T01'), {title: 'T01', details: []});
  assert.deepEqual(groupTitleParts('unknown-case', 'a/b'), {title: 'a', details: ['b']});
  assert.deepEqual(groupTitleParts('vcpu-perf', ''), {title: 'vCPU 整数运算吞吐', details: []});
  assert.deepEqual(groupDetails('block-rw', 'multitask/other-profile'), ['other-profile']);
});

test('seriesLabel translates known metric suffixes only', () => {
  assert.equal(seriesLabel('write_mib_s'), '写入');
  assert.equal(seriesLabel('p99'), 'p99');
  assert.equal(seriesLabel('256KiB'), '256KiB');
});

test('case metadata falls back to derived values for unknown cases', () => {
  assert.equal(caseTitle('sysbench'), 'sysbench CPU');
  assert.equal(caseCategory('sysbench'), 'cpu');
  assert.equal(caseTitle('brand-new'), 'brand-new');
  assert.equal(caseCategory('brand-new'), 'other');
});

test('the catalog only marks the repeated-sample case and the hidden case', () => {
  // One metric per chart is the default, so no case carries a split flag.
  for (const [caseId, definition] of Object.entries(CASES)) {
    assert.equal('splitSeries' in definition, false, caseId);
  }
  // Repeated samples of one load: one mean line with its band.
  assert.equal(aggregatesSeries('task-switch'), true);
  for (const caseId of Object.keys(CASES)) {
    if (caseId === 'task-switch') continue;
    assert.equal(aggregatesSeries(caseId), false, caseId);
  }
  assert.equal(aggregatesSeries('brand-new'), false);

  // A disabled case stays in the catalog but never reaches the page.
  assert.equal(caseDefinition('tennis-yolo').disabled, true);
  assert.equal(caseTitle('tennis-yolo'), 'YOLOv8 TPU 推理');
  for (const caseId of Object.keys(CASES)) {
    if (caseId === 'tennis-yolo') continue;
    assert.equal(caseDefinition(caseId).disabled ?? false, false, caseId);
  }
  assert.equal(caseDefinition('brand-new'), null);
});

test('compareCaseIds keeps catalog order and sorts unknown cases', () => {
  const ids = ['wakeup', 'zeta', 'ivshmem-bench', 'alpha', 'sysbench'];
  assert.deepEqual([...ids].sort(compareCaseIds), [
    'ivshmem-bench',
    'sysbench',
    'wakeup',
    'alpha',
    'zeta',
  ]);
});

test('matchChecks requires every suite field to match', () => {
  assert.deepEqual(
    matchChecks({kind: 'starry-app-qemu', cases: ['block-io-bench']}, checks).map((c) => c.id),
    ['starry-performance-block-io-x86-64'],
  );
  assert.deepEqual(
    matchChecks({kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf'}, checks).map((c) => c.id),
    ['test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf'],
  );
  assert.deepEqual(matchChecks({kind: 'starry-app-qemu', cases: ['sysbench']}, checks), []);
  assert.deepEqual(matchChecks(null, checks), []);
  assert.deepEqual(matchChecks({kind: 'starry-app-qemu'}, []), []);
});

test('describeProvenance reports checks, environments and source directory', () => {
  const blockIo = describeProvenance('block-io', checks);
  assert.deepEqual(blockIo.checks.map((check) => check.id), ['starry-performance-block-io-x86-64']);
  assert.deepEqual(blockIo.environments, [
    {id: 'qemu:x86_64', kind: 'qemu', arch: 'x86_64', board: null, label: 'QEMU · x86_64'},
  ]);
  assert.equal(blockIo.source, 'benchmarks/starry/block-io-bench');

  const blockRw = describeProvenance('block-rw', checks);
  assert.deepEqual(blockRw.environments.map((env) => env.id), ['board:orangepi-5-plus']);
  assert.equal(blockRw.environments[0].label, '板卡 · OrangePi 5 Plus（aarch64）');

  // A board-specific suite name still resolves to the physical board.
  const ivc = describeProvenance('ivshmem-bench', checks);
  assert.deepEqual(ivc.environments.map((env) => env.id), ['board:orangepi-5-plus']);

  const unknown = describeProvenance('brand-new', checks);
  assert.deepEqual(unknown, {checks: [], environments: [], source: null});
  assert.deepEqual(describeProvenance('block-io', null).checks, []);
});

test('a published rate in MB/s is shown as Gbps', () => {
  assert.deepEqual(UNIT_CONVERSIONS['MB/s'], {unit: 'Gbps', factor: 1 / 125});
  assert.equal(directionOf('Gbps'), 'higher');
});

test('comparisonsFor returns the other systems that measured a parameter', () => {
  const ivc = comparisonsFor('ivc-bench/send/256KiB');
  assert.deepEqual(ivc.map((entry) => entry.id), ['rust-shyper']);
  assert.equal(ivc[0].title, 'rust-shyper');
  assert.equal(ivc[0].value, 3.251);
  assert.ok(ivc[0].source.length > 0);

  // The aggregated chart of the task-switch rounds is keyed by its group path.
  assert.deepEqual(
    comparisonsFor('task-switch/avg_cycles').map((entry) => entry.value),
    [256],
  );
  // Every block size of both directions has a reference value.
  for (const direction of ['send', 'receive']) {
    for (const size of ['256KiB', '512KiB', '1MiB', '10MiB']) {
      assert.equal(comparisonsFor(`ivc-bench/${direction}/${size}`).length, 1);
    }
  }

  assert.deepEqual(comparisonsFor('sysbench/cpu-1'), []);
  assert.deepEqual(comparisonsFor(''), []);
  assert.deepEqual(comparisonsFor(undefined), []);
  assert.ok(COMPARISONS.length > 0);
});

test('every catalog case says whether it is a common suite or our own', () => {
  for (const [caseId, definition] of Object.entries(CASES)) {
    assert.ok(
      definition.origin === 'suite' || definition.origin === 'custom',
      `${caseId} has no origin`,
    );
  }
  assert.equal(caseOrigin('sysbench'), 'suite');
  assert.equal(caseOrigin('hackbench'), 'suite');
  assert.equal(caseOrigin('netstress'), 'suite');
  assert.equal(caseOrigin('iperf3'), 'suite');
  assert.equal(caseOrigin('ivc-bench'), 'custom');
  assert.equal(caseOrigin('task-switch'), 'custom');
  assert.equal(caseOrigin('brand-new'), '');
});

test('a renamed case id keeps its labels without becoming a catalog entry', () => {
  // Only the current id is a catalog entry, so the manifest keeps one check.
  assert.ok(!('ivc-bench' in CASES));
  assert.equal(caseDefinition('ivc-bench'), caseDefinition('ivshmem-bench'));
  assert.equal(caseTitle('ivc-bench'), 'IVSHMEM 通道带宽');
  assert.equal(groupTitle('ivc-bench', 'send'), '发送');
  assert.equal(groupTitle('ivc-bench', 'receive'), '接收');
  assert.equal(caseCategory('ivc-bench'), 'virtualization');
  assert.equal(caseOrigin('ivc-bench'), 'custom');
  // A legacy id keeps the catalog position of the case it was renamed to.
  assert.ok(compareCaseIds('ivc-bench', 'vcpu-perf') < 0);
});

test('a renamed metric key resolves to the current reference line', () => {
  assert.deepEqual(
    comparisonsFor('ivshmem-bench/send/256KiB').map((entry) => entry.value),
    [3.251],
  );
  // Stored history still asks with the legacy key and reads the same line.
  assert.deepEqual(
    comparisonsFor('ivc-bench/send/256KiB').map((entry) => entry.value),
    [3.251],
  );
});
