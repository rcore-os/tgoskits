/**
 * Static description of the benchmark cases the dashboard knows about.
 *
 * Metric names come from `scripts/test/ci_perf_report.py`; the first path
 * segment of a metric name is the case id used here. A case that is not listed
 * still renders with a derived title, so a new benchmark shows up without a
 * catalog entry — the entry only adds a readable name, a category and the
 * link back to the check and the source directory that produce it.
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
  'ivc-bench': {
    title: 'AXIVC 通道带宽',
    description: 'AxVisor IVC 通道在 Zephyr 与 StarryOS 客户机之间收发数据的带宽，按数据块大小分别记录。',
    category: 'virtualization',
    suite: {kind: 'axvisor-board', board: 'orangepi-5-plus-ivc-benchmark'},
    source: 'benchmarks/axvisor/board-orangepi-5-plus/ivc-benchmark',
    groups: {send: '发送', receive: '接收'},
  },
  'vcpu-perf': {
    title: 'vCPU 工作吞吐',
    description: 'AxVisor 中 ArceOS 客户机的 vCPU 工作吞吐量。',
    category: 'virtualization',
    suite: {kind: 'ktest-board', package: 'axvm', test: 'vcpu_perf'},
    source: 'benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf',
  },
  'task-switch': {
    title: '任务切换开销',
    description: 'AxVisor 任务切换的平均 CPU 周期，按采样组分别记录。',
    category: 'virtualization',
    suite: {kind: 'ktest-board', package: 'axvm', test: 'task_switch'},
    source: 'benchmarks/axvisor/board-orangepi-5-plus/task-switch',
    // index-0..29 are 30 rounds of the same measurement, not 30 metrics.
    aggregate: true,
  },
  sysbench: {
    title: 'sysbench CPU 矩阵',
    description: 'sysbench 在不同线程数下的 CPU 事件吞吐量。',
    category: 'cpu',
    suite: {kind: 'starry-app-qemu', cases: ['sysbench']},
    source: 'benchmarks/starry/sysbench',
  },
  'compile-sim': {
    title: '编译模拟',
    description: '模拟多进程编译依赖图，比较不同并行度下的构建耗时与加速比。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/compile-sim-bench']},
    source: 'benchmarks/starry/qemu/compile-sim-bench',
  },
  hackbench: {
    title: 'LTP hackbench',
    description: '调度器、进程/线程与管道 IPC 工作负载的耗时与多核加速比。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/ltp-hackbench']},
    source: 'benchmarks/starry/qemu/ltp-hackbench',
    groups: {process: '进程', thread: '线程'},
  },
  wakeup: {
    title: '唤醒延迟',
    description: 'futex、定时器与调度让出在不同调度策略下的唤醒延迟分位数。',
    category: 'scheduling',
    suite: {kind: 'starry-app-qemu', cases: ['wakeup-latency-bench']},
    source: 'benchmarks/starry/wakeup-latency-bench',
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
    title: '块设备 I/O',
    description: 'StarryOS 文件系统块设备的读写、fsync 与一致性重写吞吐量。',
    category: 'storage',
    suite: {kind: 'starry-app-qemu', cases: ['block-io-bench']},
    source: 'benchmarks/starry/block-io-bench',
  },
  'block-rw': {
    title: '块读写',
    description: 'StarryOS 在不同 I/O 模型、请求边界与多任务并发下的块读写性能。',
    category: 'storage',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['block-rw-bench']},
    source: 'benchmarks/starry/block-rw-bench',
  },
  netstress: {
    title: 'LTP netstress',
    description: '回环 TCP/UDP 请求响应、连接建立与大块传输的耗时。',
    category: 'network',
    suite: {kind: 'starry-app-qemu', cases: ['qemu/ltp-netstress']},
    source: 'benchmarks/starry/qemu/ltp-netstress',
  },
  'network-throughput': {
    title: 'HTTP 网络吞吐',
    description: 'OrangePi 5 Plus 上 StarryOS 到 ostool-server 的 HTTP 流式吞吐量，按用例与方向记录。',
    category: 'network',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['network-throughput']},
    source: 'benchmarks/starry/network-throughput',
  },
  iperf3: {
    title: 'iperf3（历史）',
    description: '早期 iperf3 TCP 吞吐量记录，已由 network-throughput 取代。',
    category: 'network',
    retired: true,
  },
  uvc: {
    title: 'UVC 采集',
    description: 'UVC 摄像头采集的平均帧率与数据吞吐量。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['orangepi-5-plus-uvc']},
    source: 'benchmarks/starry/orangepi-5-plus-uvc',
  },
  'uvc-rknn': {
    title: 'UVC + RKNN 推理',
    description: 'UVC 采集、解码与 RKNN 推理流水线的帧率、吞吐量与分阶段延迟。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'orangepi-5-plus', cases: ['orangepi-5-plus-uvc-rknn']},
    source: 'benchmarks/starry/orangepi-5-plus-uvc-rknn',
  },
  'tennis-yolo': {
    title: 'TPU YOLO 推理',
    description: 'SG2002 TPU 固定图片推理的分阶段耗时。',
    category: 'media',
    suite: {kind: 'starry-app-board', board: 'aka-00-sg2002', cases: ['aka00-tennis-yolo']},
    source: 'benchmarks/starry/aka00-tennis-yolo',
    // The manifest keeps this check commented out until its toolchain download
    // is fixed, so the case is hidden instead of shown with stale numbers.
    disabled: true,
  },
};

const HIGHER_IS_BETTER = new Set([
  'MB/s',
  'MiB/s',
  'Mbps',
  'blocks/s',
  'events/s',
  'frames/s',
  'inferences/s',
  'x1000',
]);

const LOWER_IS_BETTER = new Set(['ns', 'us', 'ms', 's', 'cycles']);

const SERIES_LABELS = {
  blocks_per_second: '块吞吐',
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

/** Which direction of change means "better" for a unit. */
export function directionOf(unit) {
  if (HIGHER_IS_BETTER.has(unit)) return 'higher';
  if (LOWER_IS_BETTER.has(unit)) return 'lower';
  return 'neutral';
}

export function caseDefinition(caseId) {
  return CASES[caseId] ?? null;
}

/** Whether the series of a case are repeated samples drawn as one band. */
export function aggregatesSeries(caseId) {
  return CASES[caseId]?.aggregate === true;
}

export function caseTitle(caseId) {
  return CASES[caseId]?.title ?? caseId;
}

export function caseDescription(caseId) {
  return CASES[caseId]?.description ?? '该图表展示此性能测例的 nightly 测量结果。';
}

export function caseCategory(caseId) {
  return CASES[caseId]?.category ?? 'other';
}

export function categoryTitle(category) {
  return CATEGORIES[category] ?? CATEGORIES.other;
}

/** Stable case order: catalog order first, unknown cases alphabetically. */
export function compareCaseIds(left, right) {
  const leftIndex = CASE_ORDER.indexOf(left);
  const rightIndex = CASE_ORDER.indexOf(right);
  if (leftIndex !== -1 && rightIndex !== -1) return leftIndex - rightIndex;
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
  const definition = CASES[caseId];
  if (!subPath) return {title: caseTitle(caseId), details: []};
  const direct = definition?.groups?.[subPath];
  if (direct) return {title: direct, details: []};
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

function baseBoard(board) {
  if (BOARDS[board]) return board;
  return Object.keys(BOARDS).find((known) => board.startsWith(`${known}-`)) ?? board;
}

function environmentOf(suite) {
  const onBoard = String(suite.kind ?? '').includes('board');
  const board = onBoard && suite.board ? baseBoard(suite.board) : null;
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
