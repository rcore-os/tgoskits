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
    suites: [{kind: 'axvisor-board', board: 'orangepi-5-plus', cases: ['board-orangepi-5-plus/ivshmem-benchmark']}],
  },
  {
    id: 'test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf',
    name: 'Board OrangePi 5 Plus · Single ArceOS guest performance',
    runner: 'board',
    suites: [{kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf', board: 'orangepi-5-plus'}],
  },
  {
    id: 'test-axvisor-self-hosted-board-orangepi-5-plus-industrial-tiered',
    name: 'Board OrangePi 5 Plus · KVM vs AxVisor industrial tiered',
    runner: 'board',
    suites: [{
      kind: 'axvisor-board',
      board: 'orangepi-5-plus',
      cases: ['board-orangepi-5-plus/industrial-tiered'],
    }],
  },
];

test('directionOf maps throughput units to higher, latency units to lower, and unknown to neutral', () => {
  for (const unit of ['MB/s', 'MiB/s', 'Mbps', 'Gbps', 'blocks/s', 'events/s', 'TPS', 'frames/s', 'inferences/s', '×', 'ops/s', '%']) {
    assert.equal(directionOf(unit), 'higher', unit);
  }
  for (const unit of ['ns', 'us', 'μs', 'ms', 's', 'cycles', 'MiB']) {
    assert.equal(directionOf(unit), 'lower', unit);
  }
  assert.equal(directionOf('ops'), 'neutral');
  assert.equal(directionOf(''), 'neutral');
});

test('groupTitle and groupTitleParts prefer catalog titles, parse profile details, and fall back', () => {
  assert.equal(groupTitle('ivshmem-roundtrip', 'linux-send'), 'Linux 发送');
  assert.equal(groupTitle('unknown-case', 'a/b'), 'a');
  assert.equal(groupTitle('vcpu-perf', ''), 'vCPU 整数运算吞吐');
  assert.equal(groupTitle('industrial-tiered', ''), 'KVM vs AxVisor 工业分级实时闭环');
  assert.equal(groupTitle('unknown-case', ''), 'unknown-case');

  assert.deepEqual(
    groupTitleParts('block-rw', 'page/fsync-false-boundary-partial-request-512-max-transfer-512'),
    {
      title: 'page',
      details: ['fsync=false', 'boundary=partial', 'request=512', 'max-transfer=512'],
    },
  );
  assert.deepEqual(groupTitleParts('unknown-case', 'a/b'), {title: 'a', details: ['b']});
  assert.deepEqual(groupDetails('block-rw', 'multitask/other-profile'), ['other-profile']);
});

test('seriesLabel translates known suffixes and preserves unknown labels', () => {
  assert.equal(seriesLabel('write_mib_s'), '写入');
  assert.equal(seriesLabel('closed-transactions'), '工业控制闭环吞吐量');
  assert.equal(seriesLabel('p99'), 'p99');
  assert.equal(seriesLabel('256KiB'), '256KiB');
});

test('industrial-tiered exposes one unversioned TPS metric', () => {
  const definition = caseDefinition('industrial-tiered');
  assert.equal(definition.title, 'KVM vs AxVisor 工业分级实时闭环');
  assert.equal(definition.origin, 'custom');
  assert.equal(definition.category, 'virtualization');
  assert.equal(definition.groups, undefined);
  assert.deepEqual(definition.suite, {
    kind: 'axvisor-board',
    board: 'orangepi-5-plus',
    cases: ['board-orangepi-5-plus/industrial-tiered'],
  });
  assert.equal(definition.source, 'tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered');
  assert.deepEqual(
    Object.keys(CASES).filter((caseId) => caseId.startsWith('industrial-')),
    ['industrial-tiered'],
  );
});

test('case metadata and flags fall back cleanly for unknown cases', () => {
  assert.equal(caseTitle('sysbench'), 'sysbench CPU');
  assert.equal(caseCategory('sysbench'), 'cpu');
  assert.equal(caseTitle('brand-new'), 'brand-new');
  assert.equal(caseCategory('brand-new'), 'other');
  assert.equal(caseDefinition('brand-new'), null);
  assert.equal(aggregatesSeries('task-switch'), true);
  assert.equal(aggregatesSeries('brand-new'), false);
  assert.equal(caseOrigin('brand-new'), '');

  for (const [caseId, definition] of Object.entries(CASES)) {
    assert.equal('splitSeries' in definition, false, caseId);
    assert.ok(
      definition.origin === 'suite' || definition.origin === 'custom',
      `${caseId} has no origin`,
    );
  }
});

test('compareCaseIds keeps catalog order, historical positioning, and alphabetical fallback', () => {
  const ids = ['wakeup', 'zeta', 'ivshmem-roundtrip', 'alpha', 'sysbench'];
  assert.deepEqual([...ids].sort(compareCaseIds), [
    'ivshmem-roundtrip',
    'sysbench',
    'wakeup',
    'alpha',
    'zeta',
  ]);
  assert.deepEqual(['ivshmem-bench', 'vcpu-perf', 'ivc-bench'].sort(compareCaseIds), [
    'ivc-bench',
    'ivshmem-bench',
    'vcpu-perf',
  ]);
});

test('matchChecks requires every declared suite field to match', () => {
  assert.deepEqual(
    matchChecks({kind: 'starry-app-qemu', cases: ['block-io-bench']}, checks).map((c) => c.id),
    ['starry-performance-block-io-x86-64'],
  );
  assert.deepEqual(
    matchChecks({kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf'}, checks).map((c) => c.id),
    ['test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf'],
  );
  assert.deepEqual(
    matchChecks(
      {
        kind: 'axvisor-board',
        board: 'orangepi-5-plus',
        cases: ['board-orangepi-5-plus/industrial-tiered'],
      },
      checks,
    ).map((c) => c.id),
    ['test-axvisor-self-hosted-board-orangepi-5-plus-industrial-tiered'],
  );
  assert.deepEqual(matchChecks({kind: 'starry-app-qemu', cases: ['sysbench']}, checks), []);
  assert.deepEqual(matchChecks(null, checks), []);
  assert.deepEqual(matchChecks({kind: 'starry-app-qemu'}, []), []);
});

test('component-bench maps its OrangePi 5 Plus board check', () => {
  const definition = caseDefinition('component-bench');
  assert.equal(definition.category, 'cpu');
  assert.equal(definition.source, 'apps/arceos/component-bench');
  for (const module of ['ax-sched-rr', 'ax-timer-list', 'ax-memory-set', 'ax-io', 'ax-cpumask']) {
    assert.ok(definition.description.includes(module), module);
  }
  assert.equal(definition.description.includes('ax-net'), false);
  assert.ok(definition.description.includes('155'), definition.description);
  assert.equal(definition.description.includes('124'), false);
  assert.equal(seriesLabel('ax_io_dynamic_load_median_us'), 'ax-io · ELF 装载');
  assert.equal(seriesLabel('ax_io_dynamic_init_median_us'), 'ax-io · 初始化与验证');
  assert.equal(seriesLabel('ax_io_dynamic_load_to_ready_median_us'), 'ax-io · 加载至就绪');
  assert.equal(seriesLabel('ax_cpumask_dynamic_load_median_us'), 'ax-cpumask · ELF 装载');
  assert.equal(seriesLabel('ax_cpumask_dynamic_init_median_us'), 'ax-cpumask · 初始化与验证');
  assert.equal(
    seriesLabel('ax_cpumask_dynamic_load_to_ready_median_us'),
    'ax-cpumask · 加载至就绪',
  );

  const arceosChecks = [
    {
      id: 'arceos-board',
      name: 'Board',
      runner: 'board',
      suites: [{kind: 'arceos-app-board', board: 'orangepi-5-plus'}],
    },
    {
      id: 'other-board',
      name: 'Other board',
      runner: 'board',
      suites: [{kind: 'arceos-app-board', board: 'aka-00-sg2002'}],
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

test('describeProvenance resolves checks, physical environments, and source directory', () => {
  const blockIo = describeProvenance('block-io', checks);
  assert.deepEqual(blockIo.checks.map((check) => check.id), ['starry-performance-block-io-x86-64']);
  assert.deepEqual(blockIo.environments, [
    {id: 'qemu:x86_64', kind: 'qemu', arch: 'x86_64', board: null, label: 'QEMU · x86_64'},
  ]);
  assert.equal(blockIo.source, 'tests/benchmarks/starry/block-io-bench');

  // Board-specific suite names map to the canonical physical board environment.
  assert.deepEqual(
    describeProvenance('ivshmem-roundtrip', checks).checks.map((check) => check.id),
    ['test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem-benchmark'],
  );
  assert.deepEqual(
    describeProvenance('ivshmem-roundtrip', checks).environments.map((env) => env.id),
    ['board:orangepi-5-plus'],
  );
  const industrial = describeProvenance('industrial-tiered', checks);
  assert.deepEqual(industrial.checks.map((check) => check.id), [
    'test-axvisor-self-hosted-board-orangepi-5-plus-industrial-tiered',
  ]);
  assert.deepEqual(industrial.environments.map((env) => env.id), ['board:orangepi-5-plus']);
  assert.equal(industrial.source, 'tests/benchmarks/axvisor/board-orangepi-5-plus/industrial-tiered');
  assert.deepEqual(describeProvenance('brand-new', checks), {checks: [], environments: [], source: null});
  assert.deepEqual(describeProvenance('block-io', null).checks, []);
});

test('historical ids keep metadata for stored history without claiming live suites', () => {
  for (const caseId of ['ivc-bench', 'ivshmem-bench']) {
    assert.equal(caseId in CASES, false, caseId);
    const definition = caseDefinition(caseId);
    assert.ok(definition, caseId);
    assert.equal(definition.disabled ?? false, false, caseId);
    assert.equal(definition.suite, undefined, caseId);
    assert.equal(definition.source, undefined, caseId);
    assert.deepEqual(
      describeProvenance(caseId, checks),
      {checks: [], environments: [], source: null},
      caseId,
    );
  }
});

test('comparisonsFor matches only exact parameter keys and converts unit scales', () => {
  assert.deepEqual(UNIT_CONVERSIONS['MB/s'], {unit: 'Gbps', factor: 1 / 125});
  assert.ok(COMPARISONS.length > 0);

  const ivc = comparisonsFor('ivc-bench/send/256KiB');
  assert.equal(ivc.length, 1);
  assert.ok(Number.isFinite(ivc[0].value) && ivc[0].source.length > 0);

  const roundtrip = comparisonsFor('ivshmem-roundtrip/linux-send/256KiB');
  assert.equal(roundtrip.length, 1);
  assert.equal(roundtrip[0].id, 'rust-shyper-history');
  // Converted from Gbps to MiB/s relative to the historical baseline value.
  assert.equal(roundtrip[0].value, (ivc[0].value * 1e9) / 8 / 2 ** 20);

  // Reference lines never bleed across cases, groups, or missing block sizes.
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip'), []);
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip/send/256KiB'), []);
  assert.deepEqual(comparisonsFor('ivshmem-roundtrip/linux-send/2MiB'), []);
  assert.deepEqual(comparisonsFor('sysbench/cpu-1'), []);
  assert.deepEqual(comparisonsFor(''), []);
  assert.deepEqual(comparisonsFor(undefined), []);
});
