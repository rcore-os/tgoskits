/**
 * Static description of the benchmark cases the dashboard knows about.
 *
 * Metric names come from `tools/ci/ci_perf_report.py`; the first path
 * segment of a metric name is the case id used here. A case that is not listed
 * still renders with a derived title, so a new benchmark shows up without a
 * catalog entry — the entry only adds a readable name, a category and the
 * link back to the check and the source directory that produce it.
 *
 * `CASES` describes what the manifest still runs. `HISTORICAL_CASES` describes
 * the ids stored history still uses for benchmarks that no longer run: they
 * keep their read-only metadata, but they are not catalog entries, so they
 * never take part in the manifest reconciliation and never claim a check.
 *
 * How the series of a case are drawn:
 *
 * - One metric per chart. As soon as a path and unit hold more than one series,
 *   every series gets a chart of its own, so a chart only ever compares the
 *   same metric across systems. A path that holds a single series keeps its
 *   chart, its id and its title. The split id is `path|unit|label`, which lets
 *   results of another source line up with it later.
 * - `aggregate`: the series are repeated samples of the same load, so they stay
 *   in one chart drawn as a mean line with its minimum–maximum band. This is
 *   the only exception to the rule above.
 * - `disabled`: the check no longer runs, so none of its metrics enter the
 *   normalized data and no page, overview or CSV export shows the case. The
 *   entry stays to record why the case is gone.
 */

export const CATEGORIES = {
  virtualization: '虚拟化',
  scheduling: '调度与延迟',
  cpu: 'CPU',
  memory: '内存',
  storage: '文件系统与块设备',
  network: '网络',
  media: '多媒体与 AI',
  other: '其他',
};

export const BOARDS = {
  'orangepi-5-plus': {title: 'OrangePi 5 Plus', arch: 'aarch64'},
  'aka-00-sg2002': {title: 'AKA-00 SG2002', arch: 'riscv64'},
};

/**
 * `suite` mirrors the `[[check.suite]]` fields of
 * `.github/ci/checks/benchmarks.toml`; `source` is the repository directory
 * that holds the benchmark. `plugins/benchmark` keeps both in sync with the
 * manifest.
 */
export const CASES = {
  'ivshmem-roundtrip': {
    title: '客户机共享内存通信',
    origin: 'custom',
    description:
      'AxVisor 上 Linux 与 Zephyr 客户机经 IVSHMEM 共享内存往返通信的带宽，按 Linux 发送与接收方向、数据块大小分别记录，单位 MiB/s。',
    category: 'virtualization',
    suite: {
      kind: 'axvisor-board',
      board: 'orangepi-5-plus',
      cases: [
        'board-orangepi-5-plus/ivshmem-benchmark',
        'board-orangepi-5-plus/ivshmem-latency',
      ],
    },
    source: 'tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark',
    // The report writes the two directions of the roundtrip as
    // `ivshmem-roundtrip/linux-send/<size>` and `.../linux-receive/<size>`.
    groups: {'linux-send': 'Linux 发送', 'linux-receive': 'Linux 接收'},
  },
  'ivshmem-latency': {
    title: '客户机共享内存通信延迟',
    origin: 'custom',
    description:
      'AxVisor 上 Linux 与 Zephyr 客户机经 IVSHMEM 共享内存往返一次 48 字节探针消息的延迟。两侧打开连接后都关闭门铃通知，一次往返只读写共享内存，按最小值、平均值与分位数分别记录，单位 µs（统计行以微秒给出三位小数）。',
    category: 'virtualization',
    suite: {
      kind: 'axvisor-board',
      board: 'orangepi-5-plus',
      cases: [
        'board-orangepi-5-plus/ivshmem-benchmark',
        'board-orangepi-5-plus/ivshmem-latency',
      ],
    },
    source: 'tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency',
    // The report writes the percentiles as
    // `ivshmem-latency/roundtrip/<label>`; a microsecond batch reports unit
    // `us`, while a log written before the switch keeps its original `ns`.
    groups: {roundtrip: '往返'},
  },
  'vcpu-perf': {
    title: 'vCPU 整数运算吞吐',
    origin: 'custom',
    description: 'AxVisor 中 ArceOS 客户机的 vCPU 整数运算吞吐量。',
    category: 'virtualization',
    suite: {kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf'},
    source: 'tests/benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf',
  },
  'task-switch-pmu': {
    title: '进程上下文切换开销（真实 PMU）',
    origin: 'custom',
    description:
      'AxVisor 正式 axvm task_switch 系统 ktest：在 OrangePi 5 Plus 的 CPU 0x400 上以 FIFO(80) 执行 30 轮、每轮 10000000 次切换，读取真实 PMU 周期并聚合展示每次切换的平均值；无物理 GPIO 和设备直通。原 GPIO 口径保留为 task-switch 手工诊断历史记录。',
    category: 'virtualization',
    suite: {kind: 'ktest-board', package: 'axvm', test: 'task_switch'},
    source: 'tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch',
    groups: {avg_cycles: '每次切换平均 CPU 周期'},
    // index-0..29 are 30 rounds of the same measurement, not 30 metrics.
    aggregate: true,
  },
  'component-bench': {
    title: '组件调用与动态加载延迟',
    origin: 'custom',
    description:
      'ArceOS 单核环境下的组件调用延迟对比（ns）。ax-sched-rr、ax-timer-list、ax-memory-set、ax-io 和 ax-cpumask 各加载 31 轮（合计 155 次），分别统计 ELF 装载、初始化与首次功能验证、加载至就绪的耗时中位数（μs），不含磁盘读取和卸载。',
    category: 'cpu',
    suite: {kind: 'arceos-app-board', board: 'orangepi-5-plus'},
    source: 'tests/benchmarks/arceos/component-bench',
  },
  sysbench: {
    title: 'sysbench CPU',
    origin: 'suite',
    description: 'sysbench 在不同线程数下的 CPU 事件吞吐量。',
    category: 'cpu',
    suite: {kind: 'starry-app-qemu', cases: ['sysbench']},
    source: 'tests/benchmarks/starry/sysbench',
  },
  'compile-sim': {
    title: '并行编译依赖图模拟',
    origin: 'custom',
    description: '模拟多进程编译依赖图，比较不同并行度下的构建耗时与加速比。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/compile-sim-bench']},
    source: 'tests/benchmarks/starry/qemu/compile-sim-bench',
  },
  hackbench: {
    title: 'LTP hackbench',
    origin: 'suite',
    description: '调度器、进程/线程与管道 IPC 工作负载的耗时与多核加速比。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/ltp-hackbench']},
    source: 'tests/benchmarks/starry/qemu/ltp-hackbench',
    groups: {process: '进程', thread: '线程'},
  },
  wakeup: {
    title: '线程唤醒延迟',
    origin: 'custom',
    description: 'futex、定时器与调度让出在不同调度策略下的线程唤醒延迟分位数。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['wakeup-latency-bench']},
    source: 'tests/benchmarks/starry/wakeup-latency-bench',
    groupParts: {
      thread_futex_same_cpu: '线程 futex · 同核',
      thread_futex_cross_cpu: '线程 futex · 跨核',
      process_futex_cross_cpu: '进程 futex · 跨核',
      absolute_timer_same_cpu: '绝对定时器 · 同核',
      clock_pair: '时钟对',
      getpid: 'getpid',
      futex_wait_mismatch: 'futex 等待不匹配',
      futex_wake_empty: 'futex 唤醒空队列',
      sched_yield_no_peer: 'sched_yield · 无同伴',
      sched_yield_handoff: 'sched_yield · 交接',
      other: '其他调度',
      fifo: 'FIFO',
    },
  },
  'block-io': {
    title: '块设备读写吞吐',
    origin: 'custom',
    description: 'Starry 文件系统块设备的读写、fsync 与一致性重写吞吐量。',
    category: 'storage',
    suite: {kind: 'starry-app-qemu', cases: ['block-io-bench']},
    source: 'tests/benchmarks/starry/block-io-bench',
  },
  'block-rw': {
    title: '块读写吞吐（按 I/O 粒度）',
    origin: 'custom',
    description: 'Starry 在不同 I/O 模型、请求边界与多任务并发下的块读写性能。',
    category: 'storage',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['block-rw-bench']},
    source: 'tests/benchmarks/starry/block-rw-bench',
  },
  netstress: {
    title: 'LTP netstress',
    origin: 'suite',
    description: '回环 TCP/UDP 请求响应、连接建立与大块传输的耗时。',
    category: 'network',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/ltp-netstress']},
    source: 'tests/benchmarks/starry/qemu/ltp-netstress',
  },
  'network-throughput': {
    title: 'HTTP 流式吞吐',
    origin: 'custom',
    description: 'OrangePi 5 Plus 上 Starry 到 ostool-server 的 HTTP 流式吞吐量，按用例与方向记录。',
    category: 'network',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['network-throughput']},
    source: 'tests/benchmarks/starry/network-throughput',
  },
  iperf3: {
    title: 'iperf3（历史）',
    origin: 'suite',
    description: '早期 iperf3 TCP 吞吐量记录，已由 network-throughput 取代。',
    category: 'network',
    retired: true,
  },
  uvc: {
    title: 'UVC 视频采集',
    origin: 'custom',
    description: 'UVC 摄像头采集的平均帧率与数据吞吐量。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['orangepi-5-plus-uvc']},
    source: 'tests/benchmarks/starry/orangepi-5-plus-uvc',
  },
  'uvc-rknn': {
    title: 'UVC 采集 + RKNN 推理',
    origin: 'custom',
    description: 'UVC 采集、解码与 RKNN 推理流水线的帧率、吞吐量与分阶段延迟。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['orangepi-5-plus-uvc-rknn']},
    source: 'tests/benchmarks/starry/orangepi-5-plus-uvc-rknn',
  },
  'tennis-yolo': {
    title: 'YOLOv8 TPU 推理',
    origin: 'custom',
    description: 'SG2002 TPU 固定图片推理的分阶段耗时。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'aka-00-sg2002', cases: ['aka00-tennis-yolo']},
    source: 'tests/benchmarks/starry/aka00-tennis-yolo',
    // The manifest keeps this check commented out until its toolchain download
    // is fixed, so the case is hidden instead of shown with stale numbers.
    disabled: true,
  },
  'runtime-memory': {
    title: '运行时内存占用',
    origin: 'custom',
    description:
      '在相同工作负载下，比较 Linux 和 ArceOS 对应的 QEMU 宿主进程稳态 PSS，以及 ArceOS 相对 Linux 的 PSS 降幅。',
    category: 'memory',
    suite: {kind: 'arceos-benchmark-qemu', arch: 'aarch64', cases: ['runtime-memory']},
    source: 'tests/benchmarks/arceos/runtime-memory',
    groups: {pss: '稳态 PSS', '': 'ArceOS 相对 Linux 的 PSS 降幅'},
  },
};

/**
 * Cases the manifest no longer produces, kept so the history already stored
 * for them keeps rendering with dedicated metadata, group titles and ids.
 *
 * An entry here is read-only history. It is not a catalog entry, so it takes
 * no part in the manifest reconciliation; it carries neither `suite` nor
 * `source`, so it never claims the provenance of the check that replaced it;
 * and every id keeps its own case, group and series ids, so nothing is merged
 * into another case — not even into the entry that replaced it.
 *
 * `ivc-bench` and `ivshmem-bench` are the same one-way benchmark before and
 * after its rename, so both keep the same historical metadata; they stay two
 * definitions because their stored ids, groups and series never merge.
 */
const HISTORICAL_CASES = {
  'task-switch': {
    title: '进程上下文切换开销（GPIO 手工诊断）',
    origin: 'custom',
    description:
      '原 AxVisor 物理 GPIO 与设备直通口径下的进程切换平均 CPU 周期，按 30 轮采样组记录，保留作手工诊断历史记录。',
    category: 'virtualization',
    aggregate: true,
  },
  'ivc-bench': {
    title: 'IVSHMEM 通道带宽',
    origin: 'custom',
    description: 'AxVisor IVSHMEM 通道在 Zephyr 与 Starry 客户机之间收发数据的带宽，按数据块大小分别记录。',
    category: 'virtualization',
    groups: {send: '发送', receive: '接收'},
  },
  'ivshmem-bench': {
    title: 'IVSHMEM 通道带宽',
    origin: 'custom',
    description: 'AxVisor IVSHMEM 通道在 Zephyr 与 Starry 客户机之间收发数据的带宽，按数据块大小分别记录。',
    category: 'virtualization',
    groups: {send: '发送', receive: '接收'},
  },
};

const HIGHER_IS_BETTER = new Set([
  'MB/s',
  'MiB/s',
  'Mbps',
  'Gbps',
  '×',
  'blocks/s',
  'ops/s',
  'events/s',
  'frames/s',
  'inferences/s',
  'x1000',
  '%',
]);

const LOWER_IS_BETTER = new Set(['ns', 'us', 'μs', 'ms', 's', 'cycles', 'MiB']);

/**
 * Units the page shows instead of the published one, with the factor that
 * converts a value. `1 Gbps = 125 MB/s`, so a rate published in MB/s reads
 * as Gbps on the page; a speed-up published as `x1000` (the ratio times
 * 1000) reads as the ratio itself; and the vCPU workload publishes blocks per
 * second, where one block is 256 rounds of three xor-shift operations, so it
 * reads as operations per second. Charts, tables, alerts and exports all use
 * the converted unit.
 */
export const UNIT_CONVERSIONS = {
  'MB/s': {unit: 'Gbps', factor: 1 / 125},
  x1000: {unit: '×', factor: 1 / 1000},
  'blocks/s': {unit: 'ops/s', factor: 768},
};

/**
 * Measurements of other systems, drawn as a horizontal reference line in the
 * chart of the same parameter.
 *
 * A key is a series id when the chart shows one metric, and a group path when
 * the chart aggregates several series (the rounds of a repeated sample). The
 * value is in the unit the page shows for that chart, and `note` says what
 * the number is.
 *
 * The rust-shyper numbers come from its test report: ten groups of
 * 100,000,000 process switches (the mean of the ten maxima is 256 cycles) and
 * shared-memory writes and reads for the four block sizes. Its "write" is
 * mapped to our `send` and its "read" to our `receive`; flip the two if the
 * benchmark measures the other direction.
 *
 * The eight shared-memory rates are written down once, in the Gbps the page
 * shows for the one-way benchmark that published them, and every key reads
 * that one table. A historical id keeps the value, the unit and the label it
 * was published with; the roundtrip case measures MiB/s, so its own keys hold
 * the same rate converted to that unit. Each id keeps its own keys, because a
 * key never resolves to the entries of another case.
 */

/** The block sizes of the shared-memory report, in report order. */
const SHARED_MEMORY_SIZES = ['256KiB', '512KiB', '1MiB', '10MiB'];

/**
 * The eight shared-memory rates of the rust-shyper report, in Gbps: the unit
 * the page shows for the one-way benchmark that published them. This table is
 * the only place the rates are written down.
 */
const SHARED_MEMORY_GBPS = {
  send: {'256KiB': 3.251, '512KiB': 3.252, '1MiB': 3.248, '10MiB': 3.226},
  receive: {'256KiB': 7.657, '512KiB': 7.672, '1MiB': 7.666, '10MiB': 7.631},
};

/** What the report calls each direction of the shared-memory measurement. */
const SHARED_MEMORY_LABELS = {send: '共享内存平均写速率', receive: '共享内存平均读速率'};

/**
 * A report rate in MiB/s, the unit of the roundtrip charts: a gigabit is 10^9
 * bits, a byte is 8 bits and a mebibyte is 2^20 bytes. The value stays
 * unrounded, so only the chart rounds it for display.
 */
function gbpsToMiBPerSecond(gbps) {
  return (gbps * 1e9) / 8 / 2 ** 20;
}

/**
 * The eight shared-memory entries of one case, keyed by the exact series id
 * the page draws. `directionPrefix` is the group segment that case writes its
 * directions with, `toChartUnit` converts the stored rate to the unit of its
 * charts and `noteOf` labels the direction.
 */
function sharedMemoryEntries(caseId, directionPrefix, toChartUnit, noteOf) {
  const entries = {};
  for (const direction of ['send', 'receive']) {
    for (const size of SHARED_MEMORY_SIZES) {
      entries[`${caseId}/${directionPrefix}${direction}/${size}`] = {
        value: toChartUnit(SHARED_MEMORY_GBPS[direction][size]),
        note: noteOf(direction),
      };
    }
  }
  return entries;
}

/** The label the historical ids were published with. */
const publishedNote = (direction) => SHARED_MEMORY_LABELS[direction];

/**
 * The label of the roundtrip keys: the same rate, converted to the unit of
 * the roundtrip charts and drawn as a reference only.
 */
const historyNote = (direction) =>
  `rust-shyper 历史参考：${SHARED_MEMORY_LABELS[direction]}，` +
  '按 Gbps×10⁹/8/2²⁰ 换算为 MiB/s；按历史发送/接收分组和块大小匹配，不代表同条件测试';

export const COMPARISONS = [
  {
    id: 'rust-shyper',
    title: 'rust-shyper',
    source: 'openEuler Embedded 24.03 LTS + GVM（ArceOS 0.1.0 / Zephyr 2.7.99）',
    entries: {
      // The report lists the ten maxima (287, 283, 265, 246, 254, 243, 237,
      // 253, 247, 249), so the reference is drawn as mean, minimum and
      // maximum, like the rounds of AxVisor.
      // This reference belongs only to the historical GPIO path; the PMU
      // case uses a different group key and must not inherit it.
      'task-switch/avg_cycles': {
        value: 256,
        min: 237,
        max: 287,
        note: '10 组最大切换开销的均值、最小值与最大值',
      },
      // The historical ids keep the Gbps value and the label they were
      // published with; only the roundtrip keys convert the unit.
      ...sharedMemoryEntries('ivc-bench', '', (gbps) => gbps, publishedNote),
      ...sharedMemoryEntries('ivshmem-bench', '', (gbps) => gbps, publishedNote),
    },
  },
  {
    // The roundtrip charts show MiB/s, so the same eight rates are drawn
    // there converted to that unit, under the exact keys of that case.
    id: 'rust-shyper-history',
    title: 'rust-shyper（历史参考）',
    source: '仓库既有 rust-shyper 对照记录（openEuler Embedded 24.03 LTS + GVM），非本轮测试',
    entries: sharedMemoryEntries(
      'ivshmem-roundtrip',
      'linux-',
      gbpsToMiBPerSecond,
      historyNote,
    ),
  },
];

/** Reference lines of other systems for one chart, in the chart's unit. */
export function comparisonsFor(key) {
  if (typeof key !== 'string' || key === '') return [];
  return COMPARISONS.filter((system) => key in system.entries).map((system) => ({
    id: system.id,
    title: system.title,
    source: system.source,
    value: system.entries[key].value,
    min: system.entries[key].min ?? null,
    max: system.entries[key].max ?? null,
    note: system.entries[key].note ?? '',
  }));
}

const SERIES_LABELS = {
  component_minus_inline_median_ns_per_call: '组件调用相对内联',
  direct_minus_inline_median_ns_per_call: '直接调用相对内联',
  extra_abstraction_median_ns_per_call: '组件调用相对直接调用',
  ax_sched_rr_dynamic_load_median_us: 'ax-sched-rr · ELF 装载',
  ax_sched_rr_dynamic_init_median_us: 'ax-sched-rr · 初始化与验证',
  ax_sched_rr_dynamic_load_to_ready_median_us: 'ax-sched-rr · 加载至就绪',
  ax_timer_list_dynamic_load_median_us: 'ax-timer-list · ELF 装载',
  ax_timer_list_dynamic_init_median_us: 'ax-timer-list · 初始化与验证',
  ax_timer_list_dynamic_load_to_ready_median_us: 'ax-timer-list · 加载至就绪',
  ax_memory_set_dynamic_load_median_us: 'ax-memory-set · ELF 装载',
  ax_memory_set_dynamic_init_median_us: 'ax-memory-set · 初始化与验证',
  ax_memory_set_dynamic_load_to_ready_median_us: 'ax-memory-set · 加载至就绪',
  ax_io_dynamic_load_median_us: 'ax-io · ELF 装载',
  ax_io_dynamic_init_median_us: 'ax-io · 初始化与验证',
  ax_io_dynamic_load_to_ready_median_us: 'ax-io · 加载至就绪',
  ax_cpumask_dynamic_load_median_us: 'ax-cpumask · ELF 装载',
  ax_cpumask_dynamic_init_median_us: 'ax-cpumask · 初始化与验证',
  ax_cpumask_dynamic_load_to_ready_median_us: 'ax-cpumask · 加载至就绪',
  linux: 'Linux',
  arceos: 'ArceOS',
  reduction: 'PSS 降幅',
  blocks_per_second: '整数运算吞吐',
  write_mib_s: '写入',
  read_mib_s: '读取',
  elapsed: '耗时',
  speedup: '加速比',
  tx: '发送',
  rx: '接收',
  avg_fps: '平均帧率',
  avg_throughput_mib_s: '平均吞吐',
  capture_fps: '采集帧率',
  infer_fps: '推理帧率',
  throughput_mib_s: '吞吐量',
  decode_ms_p50: '解码延迟 p50',
  infer_ms_p50: '推理延迟 p50',
  decode_us_p50: '解码延迟 p50',
  resize_us_p50: '缩放延迟 p50',
  preprocess_us_p50: '预处理延迟 p50',
  forward_us_p50: '推理延迟 p50',
  postprocess_us_p50: '后处理延迟 p50',
  total_us_p50: '总延迟 p50',
};

const CASE_ORDER = Object.keys(CASES);

/**
 * The read-only definition of a case: the catalog entry the manifest still
 * produces, or the historical entry of an id stored history still uses.
 */
function definitionOf(caseId) {
  return CASES[caseId] ?? HISTORICAL_CASES[caseId] ?? null;
}

/** Which direction of change means "better" for a unit. */
export function directionOf(unit) {
  if (HIGHER_IS_BETTER.has(unit)) return 'higher';
  if (LOWER_IS_BETTER.has(unit)) return 'lower';
  return 'neutral';
}

export function caseDefinition(caseId) {
  return definitionOf(caseId);
}

/** Whether the series of a case are repeated samples drawn as one band. */
export function aggregatesSeries(caseId) {
  return definitionOf(caseId)?.aggregate === true;
}

export function caseTitle(caseId) {
  return definitionOf(caseId)?.title ?? caseId;
}

/** Labels of the origin of a case, shown next to its title. */
export const ORIGIN_LABELS = {suite: '通用', custom: '自研'};

/**
 * Whether a case is a common benchmark suite or a measurement AxVisor,
 * Starry or ArceOS implemented itself. A case the catalog does not know has
 * none.
 */
export function caseOrigin(caseId) {
  return definitionOf(caseId)?.origin ?? '';
}

export function caseDescription(caseId) {
  return definitionOf(caseId)?.description ?? '该图表展示此性能测例的 nightly 测量结果。';
}

export function caseCategory(caseId) {
  return definitionOf(caseId)?.category ?? 'other';
}

export function categoryTitle(category) {
  return CATEGORIES[category] ?? CATEGORIES.other;
}

/**
 * Where a historical id sorts: the catalog position of the case that replaced
 * it, so the navigation keeps listing it where readers already expect it.
 *
 * The anchor orders the navigation and nothing else. It never resolves an id
 * to another definition, so groups, series, reference lines and provenance
 * stay with the id itself.
 */
const SORT_ANCHORS = {
  'task-switch': 'task-switch-pmu',
  'ivc-bench': 'ivshmem-roundtrip',
  'ivshmem-bench': 'ivshmem-roundtrip',
};

/**
 * Stable case order: catalog order first, then every other case alphabetically.
 * A historical id keeps the position of the case that replaced it; two ids
 * that share one position fall back to their own id, so their order is stable.
 */
export function compareCaseIds(left, right) {
  const leftIndex = CASE_ORDER.indexOf(SORT_ANCHORS[left] ?? left);
  const rightIndex = CASE_ORDER.indexOf(SORT_ANCHORS[right] ?? right);
  if (leftIndex !== -1 && rightIndex !== -1) {
    return leftIndex - rightIndex || left.localeCompare(right, 'en');
  }
  if (leftIndex !== -1) return -1;
  if (rightIndex !== -1) return 1;
  return left.localeCompare(right, 'en');
}

const PROFILE_KEYS = ['fsync', 'boundary', 'request', 'max-transfer'];

/**
 * Read one path segment as a list of `key=value` details. A profile such as
 * `fsync-false-boundary-partial-request-512-max-transfer-512` becomes
 * `fsync=false`, `boundary=partial`, `request=512` and `max-transfer=512`; a
 * segment without a known key stays as it is.
 */
function detailLabels(segment) {
  const found = [];
  for (const key of PROFILE_KEYS) {
    const marker = `${key}-`;
    let from = 0;
    for (;;) {
      const at = segment.indexOf(marker, from);
      if (at === -1) break;
      found.push({key, at, start: at + marker.length});
      from = at + marker.length;
    }
  }
  if (found.length === 0) return [segment];
  found.sort((left, right) => left.at - right.at);
  return found.map((entry, index) => {
    const end = index + 1 < found.length ? found[index + 1].at - 1 : segment.length;
    return `${entry.key}=${segment.slice(entry.start, end)}`;
  });
}

/**
 * Split a group path into its name and the details that qualify it, so a long
 * profile such as
 * `page/fsync-false-boundary-partial-request-512-max-transfer-512` reads as
 * the name `page` plus `fsync=false`, `boundary=partial`, `request=512` and
 * `max-transfer=512`. `subPath` is the metric path between the case id and
 * the series label, for example `thread_futex_same_cpu/other`.
 */
export function groupTitleParts(caseId, subPath) {
  const definition = definitionOf(caseId);
  const direct = definition?.groups?.[subPath];
  if (direct) return {title: direct, details: []};
  if (!subPath) return {title: caseTitle(caseId), details: []};
  const parts = definition?.groupParts;
  const names = [];
  const details = [];
  subPath.split('/').forEach((segment, index) => {
    const mapped = parts?.[segment];
    if (mapped) names.push(mapped);
    else if (index === 0) names.push(segment);
    else details.push(...detailLabels(segment));
  });
  return {title: names.join(' · '), details};
}

export function groupTitle(caseId, subPath) {
  return groupTitleParts(caseId, subPath).title;
}

export function groupDetails(caseId, subPath) {
  return groupTitleParts(caseId, subPath).details;
}

export function seriesLabel(label) {
  return SERIES_LABELS[label] ?? label;
}

function sameValue(left, right) {
  if (Array.isArray(left) || Array.isArray(right)) {
    return JSON.stringify(left) === JSON.stringify(right);
  }
  return left === right;
}

/** Every manifest check whose suite matches all fields of `suite`. */
export function matchChecks(suite, checks) {
  if (!suite) return [];
  return checks.filter((check) =>
    check.suites.some((candidate) =>
      Object.entries(suite).every(([key, value]) => sameValue(candidate[key], value)),
    ),
  );
}

function environmentOf(suite) {
  const onBoard = String(suite.kind ?? '').includes('board');
  const board = onBoard && suite.board ? suite.board : null;
  const known = board ? BOARDS[board] : null;
  const arch = suite.arch ?? known?.arch ?? null;
  if (board) {
    const title = known?.title ?? board;
    return {
      id: `board:${board}`,
      kind: 'board',
      arch,
      board,
      label: `板卡 · ${title}${arch ? `（${arch}）` : ''}`,
    };
  }
  return {
    id: `qemu:${arch ?? 'unknown'}`,
    kind: 'qemu',
    arch,
    board: null,
    label: arch ? `QEMU · ${arch}` : 'QEMU',
  };
}

/**
 * Where a case runs: the manifest checks that produce it, the environments
 * those checks use and the repository directory that holds the benchmark.
 */
export function describeProvenance(caseId, checks) {
  // Manifest provenance stays on the catalog: the check that produced a
  // historical id is gone, so such an id claims no check and no source
  // directory, not even the ones of the case that replaced it.
  const definition = CASES[caseId];
  const matched = matchChecks(definition?.suite, checks ?? []);
  const environments = new Map();
  for (const check of matched) {
    for (const suite of check.suites) {
      const environment = environmentOf(suite);
      if (!environments.has(environment.id)) environments.set(environment.id, environment);
    }
  }
  return {
    checks: matched.map((check) => ({id: check.id, name: check.name, runner: check.runner})),
    environments: [...environments.values()],
    source: definition?.source ?? null,
  };
}
