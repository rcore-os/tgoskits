use super::BenchOs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BenchmarkKind {
    Qemu,
    Board,
}

impl BenchmarkKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Qemu => "qemu",
            Self::Board => "board",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BenchmarkSpec {
    /// The script owns the host network namespace and starts QEMU inside it.
    QemuScript,
    ArceosTask,
    ArceosComponent(&'static str),
    ArceosRuntimeMemory,
    AxVisorIvshmem,
    AxVisorKtest {
        test: &'static str,
        config: &'static str,
        board_config: &'static str,
    },
    StarryQemu {
        default_arch: &'static str,
        default_qemu_config: Option<&'static str>,
        only_default_qemu_config: bool,
    },
    StarryBoard {
        default_board_config: Option<&'static str>,
        default_board_type: Option<&'static str>,
        only_default_board_config: bool,
    },
}

impl BenchmarkSpec {
    pub(crate) const fn kind(self) -> BenchmarkKind {
        match self {
            Self::QemuScript
            | Self::ArceosTask
            | Self::ArceosRuntimeMemory
            | Self::StarryQemu { .. } => BenchmarkKind::Qemu,
            Self::ArceosComponent(_)
            | Self::AxVisorIvshmem
            | Self::AxVisorKtest { .. }
            | Self::StarryBoard { .. } => BenchmarkKind::Board,
        }
    }

    pub(crate) const fn uses_private_qemu_service(self) -> bool {
        matches!(self, Self::ArceosTask | Self::StarryQemu { .. })
    }

    pub(crate) const fn paired_with_linux(self) -> bool {
        matches!(self, Self::StarryQemu { .. } | Self::StarryBoard { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BenchmarkEntry {
    pub(crate) os: BenchOs,
    pub(crate) name: &'static str,
    pub(crate) case_path: &'static str,
    pub(crate) spec: BenchmarkSpec,
}

impl BenchmarkEntry {
    pub(crate) const fn kind(&self) -> BenchmarkKind {
        self.spec.kind()
    }
}

const fn arceos(
    name: &'static str,
    case_path: &'static str,
    spec: BenchmarkSpec,
) -> BenchmarkEntry {
    BenchmarkEntry {
        os: BenchOs::Arceos,
        name,
        case_path,
        spec,
    }
}

const fn axvisor(
    name: &'static str,
    case_path: &'static str,
    spec: BenchmarkSpec,
) -> BenchmarkEntry {
    BenchmarkEntry {
        os: BenchOs::Axvisor,
        name,
        case_path,
        spec,
    }
}

const fn component(name: &'static str, mode: &'static str) -> BenchmarkEntry {
    arceos(
        name,
        "tests/benchmarks/arceos/component-bench",
        BenchmarkSpec::ArceosComponent(mode),
    )
}

const fn ktest(
    name: &'static str,
    case_path: &'static str,
    test: &'static str,
    config: &'static str,
    board_config: &'static str,
) -> BenchmarkEntry {
    axvisor(
        name,
        case_path,
        BenchmarkSpec::AxVisorKtest {
            test,
            config,
            board_config,
        },
    )
}

const fn qemu(
    name: &'static str,
    case_path: &'static str,
    default_arch: &'static str,
    default_qemu_config: Option<&'static str>,
    only_default_qemu_config: bool,
) -> BenchmarkEntry {
    BenchmarkEntry {
        os: BenchOs::Starry,
        name,
        case_path,
        spec: BenchmarkSpec::StarryQemu {
            default_arch,
            default_qemu_config,
            only_default_qemu_config,
        },
    }
}

const fn board(
    name: &'static str,
    case_path: &'static str,
    default_board_config: Option<&'static str>,
    default_board_type: Option<&'static str>,
    only_default_board_config: bool,
) -> BenchmarkEntry {
    BenchmarkEntry {
        os: BenchOs::Starry,
        name,
        case_path,
        spec: BenchmarkSpec::StarryBoard {
            default_board_config,
            default_board_type,
            only_default_board_config,
        },
    }
}

const OPI_CONFIG: Option<&'static str> = Some("board-orangepi-5-plus.toml");
const OPI_TYPE: Option<&'static str> = Some("OrangePi-5-Plus");
const X86_BENCH_CONFIG: Option<&'static str> = Some("qemu-x86_64-benchmark.toml");
const CONFIG_OVERRIDABLE: bool = false;
const CONFIG_DEFAULT_ONLY: bool = true;

// Single typed catalog shared by listing, selection, planning, and execution.
pub(crate) static BENCHMARKS: &[BenchmarkEntry] = &[
    arceos(
        "task",
        "tests/benchmarks/arceos/scheduler-latency-bench",
        BenchmarkSpec::ArceosTask,
    ),
    // Real on-board ArceOS microbenchmarks; these are not kernel ktests.
    component("component-load", "load"),
    component("component-call", "call"),
    arceos(
        "runtime-memory",
        "tests/benchmarks/arceos/runtime-memory",
        BenchmarkSpec::ArceosRuntimeMemory,
    ),
    axvisor(
        "ivshmem",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark",
        BenchmarkSpec::AxVisorIvshmem,
    ),
    // System-level ktests assemble a real VM and ArceOS guest and validate the
    // guest workload, so both stay in the performance manifest.
    ktest(
        "vcpu-perf",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf",
        "vcpu_perf",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/\
         build-aarch64-unknown-none-softfloat.toml",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/vcpu-perf/performance/\
         board-orangepi-5-plus.toml",
    ),
    // Formal task-switch uses the virtualized PMU-only configuration without
    // GPIO passthrough; the GPIO passthrough setup remains a manual diagnostic.
    ktest(
        "task-switch",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch",
        "task_switch",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/pmu/host.toml",
        "tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/pmu/run.toml",
    ),
    qemu(
        "block-io",
        "tests/benchmarks/starry/block-io-bench",
        "x86_64",
        None,
        CONFIG_OVERRIDABLE,
    ),
    qemu(
        "compile-sim",
        "tests/benchmarks/starry/qemu/compile-sim-bench",
        "x86_64",
        X86_BENCH_CONFIG,
        CONFIG_DEFAULT_ONLY,
    ),
    qemu(
        "loopback-latency",
        "tests/benchmarks/starry/qemu/loopback-latency",
        "x86_64",
        X86_BENCH_CONFIG,
        CONFIG_DEFAULT_ONLY,
    ),
    BenchmarkEntry {
        os: BenchOs::Starry,
        name: "virtio-net-mq",
        case_path: "tests/benchmarks/starry/qemu/virtio-net-mq",
        spec: BenchmarkSpec::QemuScript,
    },
    qemu(
        "ltp-hackbench",
        "tests/benchmarks/starry/qemu/ltp-hackbench",
        "x86_64",
        X86_BENCH_CONFIG,
        CONFIG_OVERRIDABLE,
    ),
    qemu(
        "ltp-netstress",
        "tests/benchmarks/starry/qemu/ltp-netstress",
        "x86_64",
        X86_BENCH_CONFIG,
        CONFIG_OVERRIDABLE,
    ),
    qemu(
        "wakeup-latency",
        "tests/benchmarks/starry/wakeup-latency-bench",
        "x86_64",
        None,
        CONFIG_OVERRIDABLE,
    ),
    qemu(
        "sysbench",
        "tests/benchmarks/starry/sysbench",
        "aarch64",
        Some("qemu-aarch64-matrix.toml"),
        CONFIG_DEFAULT_ONLY,
    ),
    board(
        "block-rw",
        "tests/benchmarks/starry/block-rw-bench",
        OPI_CONFIG,
        OPI_TYPE,
        CONFIG_OVERRIDABLE,
    ),
    board(
        "network-throughput",
        "tests/benchmarks/starry/network-throughput",
        OPI_CONFIG,
        OPI_TYPE,
        CONFIG_OVERRIDABLE,
    ),
    board(
        "uvc",
        "tests/benchmarks/starry/orangepi-5-plus-uvc",
        None,
        OPI_TYPE,
        CONFIG_OVERRIDABLE,
    ),
    board(
        "uvc-rknn",
        "tests/benchmarks/starry/orangepi-5-plus-uvc-rknn",
        Some("configs/board-orangepi-5-plus-bench.toml"),
        OPI_TYPE,
        CONFIG_DEFAULT_ONLY,
    ),
    // Manual board variants intentionally stay outside the active CI manifest.
    board(
        "aka00-tennis-yolo",
        "tests/benchmarks/starry/aka00-tennis-yolo",
        None,
        Some("AKA-00-SG2002"),
        CONFIG_OVERRIDABLE,
    ),
    board(
        "sysbench-board",
        "tests/benchmarks/starry/sysbench",
        None,
        OPI_TYPE,
        CONFIG_OVERRIDABLE,
    ),
];

pub(crate) fn for_os(os: BenchOs) -> impl Iterator<Item = &'static BenchmarkEntry> {
    BENCHMARKS.iter().filter(move |entry| match os {
        BenchOs::Linux => entry.spec.paired_with_linux(),
        _ => entry.os == os,
    })
}

pub(crate) fn find(os: BenchOs, name: &str) -> Option<&'static BenchmarkEntry> {
    for_os(os).find(|entry| entry.name == name)
}
