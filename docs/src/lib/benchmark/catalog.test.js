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
  assert.equal(groupTitle('ivshmem-roundtrip', 'linux-send'), 'Linux 发送');
  assert.equal(groupTitle('ivshmem-roundtrip', 'linux-receive'), 'Linux 接收');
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
  const ids = ['wakeup', 'zeta', 'ivshmem-roundtrip', 'alpha', 'sysbench'];
  assert.deepEqual([...ids].sort(compareCaseIds), [
    'ivshmem-roundtrip',
    'sysbench',
    'wakeup',
    'alpha',
    'zeta',
  ]);
  // A historical id keeps the position of the case that replaced it, and two
  // ids that share one position fall back to their own id.
  assert.deepEqual(['ivshmem-bench', 'vcpu-perf', 'ivc-bench'].sort(compareCaseIds), [
    'ivc-bench',
    'ivshmem-bench',
    'vcpu-perf',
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

test('component-bench maps its OrangePi 5 Plus board check', () => {
  const definition = caseDefinition('component-bench');
  assert.equal(definition.category, 'cpu');
  assert.equal(definition.source, 'apps/arceos/component-bench');

  const arceosChecks = [
    {
      id: 'arceos-board',
      name: 'Board',
      runner: 'board',
      suites: [{kind: 'arceos-board', board: 'orangepi-5-plus'}],
    },
    {
      id: 'other-board',
      name: 'Other board',
      runner: 'board',
      suites: [{kind: 'arceos-board', board: 'aka-00-sg2002'}],
    },
  ];
  assert.deepEqual(
    matchChecks(definition.suite, arceosChecks).map((check) => check.id),
    ['arceos-board'],
  );

  const provenance = describeProvenance('component-bench', arceosChecks);
  assert.deepEqual(provenance.checks.map((check) => check.id), ['arceos-board']);
  assert.deepEqual(provenance.environments.map((environment) => environment.id), [
    'board:orangepi-5-plus',
  ]);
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
  const roundtrip = describeProvenance('ivshmem-roundtrip', checks);
  assert.deepEqual(roundtrip.environments.map((env) => env.id), ['board:orangepi-5-plus']);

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
  assert.equal(caseOrigin('ivshmem-roundtrip'), 'custom');
  assert.equal(caseOrigin('ivc-bench'), 'custom');
  assert.equal(caseOrigin('task-switch'), 'custom');
  assert.equal(caseOrigin('brand-new'), '');
});

test('the roundtrip case is the one catalog entry of the shared-memory benchmark', () => {
  const definition = caseDefinition('ivshmem-roundtrip');
  assert.equal(definition.title, '客户机共享内存通信');
  assert.equal(definition.category, 'virtualization');
  assert.equal(definition.origin, 'custom');
  // The suite and the source directory are the ones of the check that runs.
  assert.deepEqual(definition.suite, {
    kind: 'axvisor-board',
    board: 'orangepi-5-plus-ivshmem-benchmark',
  });
  assert.equal(definition.source, 'benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark');
  // The two directions the report writes, and bandwidth is higher-is-better.
  assert.equal(groupTitle('ivshmem-roundtrip', 'linux-send'), 'Linux 发送');
  assert.equal(groupTitle('ivshmem-roundtrip', 'linux-receive'), 'Linux 接收');
  assert.equal(directionOf('MiB/s'), 'higher');
  // The virtualization category lists this benchmark once.
  const shared = Object.entries(CASES).filter(
    ([, entry]) => entry.suite?.board === 'orangepi-5-plus-ivshmem-benchmark',
  );
  assert.deepEqual(shared.map(([caseId]) => caseId), ['ivshmem-roundtrip']);

  const provenance = describeProvenance('ivshmem-roundtrip', checks);
  assert.deepEqual(provenance.checks.map((check) => check.id), [
    'test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark',
  ]);
  assert.equal(provenance.source, 'benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark');
});

test('the historical ids keep their metadata without becoming catalog entries', () => {
  for (const caseId of ['ivc-bench', 'ivshmem-bench']) {
    // Neither id is a catalog entry, so neither takes part in the manifest
    // reconciliation and neither is listed as a case that still runs.
    assert.equal(caseId in CASES, false, caseId);
    assert.ok(caseDefinition(caseId), caseId);
    assert.equal(caseTitle(caseId), 'IVSHMEM 通道带宽');
    assert.equal(caseCategory(caseId), 'virtualization');
    assert.equal(caseOrigin(caseId), 'custom');
    assert.equal(groupTitle(caseId, 'send'), '发送');
    assert.equal(groupTitle(caseId, 'receive'), '接收');
    // Stored history keeps rendering, so a historical id is never hidden.
    assert.equal(caseDefinition(caseId).disabled ?? false, false, caseId);
    // It claims neither a manifest check nor a source directory: the
    // definition carries no suite and no source at all.
    assert.equal(caseDefinition(caseId).suite, undefined, caseId);
    assert.equal(caseDefinition(caseId).source, undefined, caseId);
    assert.deepEqual(
      describeProvenance(caseId, checks),
      {checks: [], environments: [], source: null},
      caseId,
    );
  }
});

test('a reference line is never read from another case', () => {
  for (const direction of ['send', 'receive']) {
    for (const size of ['256KiB', '512KiB', '1MiB', '10MiB']) {
      // Every historical id keeps the line stored under its own keys.
      assert.equal(comparisonsFor(`ivc-bench/${direction}/${size}`).length, 1);
      assert.equal(comparisonsFor(`ivshmem-bench/${direction}/${size}`).length, 1);
      // The roundtrip case keeps its own line, under its own keys only.
      assert.deepEqual(
        comparisonsFor(`ivshmem-roundtrip/linux-${direction}/${size}`).map((entry) => entry.id),
        ['rust-shyper-history'],
      );
    }
  }
  // A key of another case never resolves: the group path of the roundtrip
  // case, its direction without the `linux-` segment, an unknown block size
  // and a group path without a size all hold no line.
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip'), []);
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip/send/256KiB'), []);
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip/linux-send/2MiB'), []);
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip/linux-send'), []);
});

test('the roundtrip charts draw the eight rust-shyper rates in MiB/s', () => {
  // The eight rates of the report, in Gbps, under the exact keys they answer.
  const report = {
    'linux-send': {'256KiB': 3.251, '512KiB': 3.252, '1MiB': 3.248, '10MiB': 3.226},
    'linux-receive': {'256KiB': 7.657, '512KiB': 7.672, '1MiB': 7.666, '10MiB': 7.631},
  };
  for (const [group, sizes] of Object.entries(report)) {
    for (const [size, gbps] of Object.entries(sizes)) {
      const key = `ivshmem-roundtrip/${group}/${size}`;
      const lines = comparisonsFor(key);
      assert.equal(lines.length, 1, key);
      const [line] = lines;
      assert.equal(line.id, 'rust-shyper-history');
      assert.equal(line.title, 'rust-shyper（历史参考）');
      // The unit of the roundtrip charts, computed from the report rate and
      // left unrounded: a gigabit is 10^9 bits, a byte is 8 bits and a
      // mebibyte is 2^20 bytes.
      assert.equal(line.value, (gbps * 1e9) / 8 / 2 ** 20, key);
      // Only the fields a chart draws as a reference line.
      assert.deepEqual(Object.keys(line).sort(), [
        'id',
        'max',
        'min',
        'note',
        'source',
        'title',
        'value',
      ]);
      assert.equal(line.min, null);
      assert.equal(line.max, null);
      // The line says it is a historical reference read from the records the
      // repository already holds, not a measurement of this round, and that
      // it was converted to the unit of the chart.
      assert.equal(
        line.source,
        '仓库既有 rust-shyper 对照记录（openEuler Embedded 24.03 LTS + GVM），非本轮测试',
      );
      assert.ok(line.note.includes('历史参考'), line.note);
      assert.ok(line.note.includes('MiB/s'), line.note);
      // The direction of the report the group was matched with.
      assert.ok(
        line.note.includes(group === 'linux-send' ? '共享内存平均写速率' : '共享内存平均读速率'),
        line.note,
      );
      // The match is by group and block size only, and the note claims
      // neither an aligned direction nor a known hardware difference.
      assert.ok(line.note.includes('按历史发送/接收分组和块大小匹配，不代表同条件测试'), line.note);
      assert.equal(line.note.includes('方向与块大小对齐'), false, line.note);
      assert.equal(line.note.includes('硬件不同'), false, line.note);
    }
  }
});

test('the historical ids keep their published rates and labels', () => {
  const published = {
    send: {'256KiB': 3.251, '512KiB': 3.252, '1MiB': 3.248, '10MiB': 3.226},
    receive: {'256KiB': 7.657, '512KiB': 7.672, '1MiB': 7.666, '10MiB': 7.631},
  };
  for (const caseId of ['ivc-bench', 'ivshmem-bench']) {
    for (const [direction, sizes] of Object.entries(published)) {
      for (const [size, gbps] of Object.entries(sizes)) {
        const key = `${caseId}/${direction}/${size}`;
        const lines = comparisonsFor(key);
        assert.equal(lines.length, 1, key);
        const [line] = lines;
        assert.equal(line.id, 'rust-shyper');
        assert.equal(line.title, 'rust-shyper');
        assert.equal(line.value, gbps, key);
        assert.equal(
          line.note,
          direction === 'send' ? '共享内存平均写速率' : '共享内存平均读速率',
        );
      }
    }
  }
});
