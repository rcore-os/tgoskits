---
sidebar_position: 2
sidebar_label: "命令索引"
---

# 命令索引

共享构建与运行能力由 `tools/axbuild` 提供，通过 `cargo xtask` 统一入口调用；性能基准的用例选择和调度由 `tg-xtask` 负责，再调用 axbuild 的显式执行能力。本文是**完整的命令参考**：列出每个 `cargo xtask` 顶层命令及其全部子命令、参数和用法示例，并提供到详细原理文档的链接。

## 1. 调用方式

默认调用方式为 `cargo xtask <cmd>`，经 `tg-xtask` 包转发到 `axbuild::run()`：

```text
cargo xtask <cmd>  →  cargo run -p tg-xtask -- <cmd>  →  axbuild::run()
```

`cargo xtask benchmark` 是例外：`tg-xtask` 先解析 `--os`、`--test`、`--list` 和 `--plan`，再把单一用例交给显式执行器，不由 axbuild 自行搜索或拼接性能命令。

`.cargo/config.toml` 中预配置了以下别名，使命令更简洁：

| 完整命令 | 别名 |
|----------|------|
| `cargo xtask arceos ...` | `cargo arceos ...` |
| `cargo xtask starry ...` | `cargo starry ...` |
| `cargo xtask axvisor ...` | `cargo axvisor ...` |
| `cargo xtask board ...` | `cargo board ...` |

两种写法等价：

```bash
cargo xtask arceos qemu --package arceos-httpserver
cargo arceos qemu --package arceos-httpserver   # 同上
```

## 2. 顶层命令

`cargo xtask` 的顶层命令（与 `tg-xtask --help` 输出一致），按职能分组：

| 命令 | 说明 | 详细文档 |
|------|------|----------|
| **代码质量检查** | | |
| `cargo xtask test qemu`、`test board`、`test check` | 按系统与目标发现、运行、校验 | [测试基础设施](./test_infra) |
| `cargo xtask test` | workspace std 白名单测试 | [Std 白名单测试](./test) |
| `cargo xtask cross-test` | 通过 qemu-user 运行静态链接的 workspace crate 测试 | 本节 |
| `cargo xtask ktest` | 在 QEMU 或板卡运行 harness=false 内核 axtest | [内核测试](./ktest) |
| `cargo xtask clippy` | workspace clippy（feature × target 矩阵） | [Clippy 检查](./clippy) |
| `cargo xtask sync-lint` | 可疑 `Relaxed` 原子序和第三方锁适配检查 | [Sync Lint](./sync_lint) |
| `cargo xtask app qemu`、`app board`、`app check` | 按 OS 和目标发现、准备、运行应用 | [应用与测试](./test_infra) |
| `cargo xtask ci check` | 校验产品目录、自动路由与运行环境 | 本节 |
| `cargo xtask ci test` | 本地执行 `.github/ci/checks` 清单中的 CI 检查 | 本节 |
| **性能基准** | | |
| `cargo xtask benchmark` | 统一选择并执行 ArceOS、AxVisor、StarryOS 与 Linux 性能基准 | [基准验证](../ci/testing/benchmarks) |
| **辅助工具** | | |
| `cargo xtask board` | 远程板卡管理（ls/connect/config） | [板卡管理](./board) |
| `cargo xtask image` | TGOS rootfs/guest 镜像管理 | [镜像管理](./image) |
| `cargo xtask axbt` | 从最终 ELF 生成 target 侧 AXBT map | [回溯 map](./backtrace) |
| `cargo xtask ovmf` | 获取经校验的 OVMF CODE/VARS 路径 | 本节 |
| `cargo xtask axloader` | UEFI bootloader 构建与 HTTP smoke 测试 | [Axloader](./axloader) |
| `cargo xtask agent-review-bench` | 历史拉取请求快照的离线评审基准 | [评审基准](./agent-review-bench) |
| **OS 子系统** | | |
| `cargo xtask arceos` | ArceOS 构建/运行/测试 | [ArceOS](./arceos/overview) |
| `cargo xtask starry` | Starry 构建/运行/测试/app/perf/kmod | [Starry](./starry/overview) |
| `cargo xtask axvisor` | Axvisor 构建/运行/测试（含 `test uboot`） | [Axvisor](./axvisor/overview) |

通用的参数解析、Snapshot、Build Info、feature 校验和 QEMU `to_bin` 契约见 [参数与配置](./configuration)；三套系统共享的 QEMU/板卡测试编排（用例发现、build wrapper、pipeline 类型、rootfs 缓存、grouped runner）见 [测试基础设施](./test_infra)；CI 自动化见 [自动 CI 测试](./ci)。

---

## 3. 质量检查

### 3.1 标准测试

按包内 `[[package.metadata.axbuild.std_test_profiles]]` 声明执行宿主测试。无参数时运行全部已准入的包和组合；`--since <REF>` 只选择相对该 git 引用已提交差异影响的包。

```bash
cargo xtask test
```

详见 [Std 白名单测试](./test)。

### 3.2 内核测试

构建并运行确实依赖 QEMU/板卡的 `harness = false` Cargo 集成 axtest target；宿主可运行的测试应使用普通 `#[test]` 和 `cargo xtask test`。无参数时从 Cargo metadata 选择所有直接声明 workspace axtest dev-dependency 的 package；`--workspace`、可重复 `-p/--package`、`--exclude`、`--test` 与构建参数采用 Cargo 风格。`--arch` 会过滤到支持该架构的执行单元，每个 test bin 独立构建并启动一次 QEMU。

```bash
cargo xtask ktest qemu --workspace --arch x86_64
cargo xtask ktest qemu -p starry --test axtest_kernel --arch x86_64
# 程序已归入apps/arceos/sg2002-usb-msc，保留板卡测试目标
cargo xtask ktest board -p arceos-axtest-sg2002-usb-msc --test axtest -b aka-00-sg2002
```

详见 [内核测试](./ktest)。

### 3.3 Clippy 检查

对 workspace 包按 feature × target 矩阵执行 clippy。三种模式互斥：`--all` 或无参数 = 全量；`--package` = 显式；`--since` = 增量。

| 参数 | 说明 |
|------|------|
| `--all` | 审计全部 workspace 包 |
| `--package <PACKAGE>`（可重复） | 仅检查指定的 workspace 包 |
| `--since <REF>` | 仅检查自 git ref 以来变更及受影响的包 |

```bash
cargo xtask clippy                         # 全量（手动或定时检查）
cargo xtask clippy --package axcpu
cargo xtask clippy --since origin/dev        # 提交 PR 前按改动选择
```

`--since` 只读取相对基线已提交的差异；仍在工作区中的 Rust 改动应先用 `--package` 指定受影响软件包，提交后再按需要使用增量入口。

详见 [Clippy 检查](./clippy)。

### 3.4 并发检查

用 `syn` 识别可疑的 `Relaxed` 原子序同步模式。

| 参数 | 说明 |
|------|------|
| `--since <REF>` | 仅检查自 git ref 以来变更的 Rust 文件（省略则全量） |

```bash
cargo xtask sync-lint                     # 全量（手动）
cargo xtask sync-lint --since origin/dev  # 增量（CI 使用）
```

详见 [Sync Lint](./sync_lint)。

### 3.5 跨架构 crate 测试

`cross-test` 为目标架构安装对应的 Rust musl target，用 `rust-lld` 静态链接测试二进制，并通过 qemu-user 运行。命令要求显式指定 `--arch` 和至少一个 `--package`，适合验证不依赖内核启动、但必须在目标用户态执行的组件逻辑。

| 参数 | 说明 |
|------|------|
| `--arch <ARCH>` | 目标架构，支持 `aarch64`、`x86_64`、`riscv64`、`loongarch64` |
| `-p/--package <PACKAGE>`（可重复） | 要测试的 workspace 包，必需 |
| `--features <FEATURES>` | 传给 Cargo 的 feature 列表，可用逗号分隔 |
| `--no-default-features` | 禁用包的默认 feature |
| `--lib` | 只运行包的库测试 |
| `<NAME_FILTER>` | 可选的 Cargo 测试名过滤参数 |

以下命令在 RISC-V qemu-user 中运行 `axvm` 的 `host-test` 库测试：

```bash
cargo xtask cross-test --arch riscv64 --package axvm --features host-test --lib
```

该入口不替代 QEMU 系统启动或板卡测试。组件测试证明目标用户态下的库逻辑，真实运行路径仍需由对应系统测试覆盖。

### 3.6 本地 CI 检查

`cargo xtask ci test` 读取 `.github/ci/checks/*.toml`，按清单文件名排序，再按清单内的声明顺序，在仓库根目录用 `bash -e -o pipefail` 逐项执行命令。系统检查由 `check.suite` 生成统一入口，其他检查执行 `command`。首个检查失败后，命令立即停止并返回非零。

省略筛选参数等价于 `--group all`，只运行 `phase` 为 `static`、`test` 或 `starry_apps` 的常规清单。基准检查需要显式指定 `--group benchmarks` 或 `--manifest benchmarks.toml`；夜间检查只能通过 `--manifest` 指定。

| 参数 | 说明 |
|------|------|
| `--group <GROUP>` | 按常规清单名（不含扩展名）、清单分组或检查项分组筛选；也可用 `benchmarks` 单独选择基准清单 |
| `--manifest <FILE>`（可重复） | 指定 `.github/ci/checks` 下的清单文件名，可省略 `.toml`；与 `--group` 互斥 |
| `--include-board` | 显式包含 runner profile 中需要实体板卡的检查 |

`--group` 匹配时忽略大小写和分隔符。`Starry Apps` 与 `starry-apps` 等价，都不会选中基准清单里的同名分组。即使显式指定清单，命令仍会根据 `.github/ci/runner-profiles.toml` 跳过 `runs_on` 包含 `board` 的检查，并在执行前列出跳过项；运行这些检查需要加上 `--include-board`。

```bash
cargo xtask ci test --group arceos      # 运行 ArceOS 分组检查
cargo xtask ci test --group benchmarks  # 运行 benchmarks.toml 检查
cargo xtask ci test --group all         # 运行常规检查，仍跳过实体板卡检查
cargo xtask ci test --manifest axvisor-nightly.toml  # 运行 AxVisor 夜间检查
cargo xtask ci test --manifest arceos.toml --manifest benchmarks.toml   # 指定清单
cargo xtask ci test --group arceos --include-board                      # 包含板卡测试
```

本地始终执行 `command`，不切换到 `pull_request_command`，也不自动设置 `SINCE_REF`。如果当前环境没有设置 `SINCE_REF`，`sync-lint` 和 `axbuild` 独立构建检查会按全量执行，可能比 CI 的增量检查耗时更长。

本地只校验选择和执行所需的字段，完整的清单与 runner 配置校验由 `tools/ci/ci_plan.py` 和 `tools/ci/ci_runner_profiles.py` 负责。本地不模拟 GitHub CI 的事件调度、容器环境、密钥注入、产物传输、runner 预检或性能报告聚合；依赖这些能力的检查仍需在对应工作流中验证。

## 4. 工程工具

### 4.1 板卡管理

远程板卡管理，通过 ostool-server 交互。

| 子命令 | 用法 | 说明 |
|--------|------|------|
| `ls` | `board ls [--server <H>] [--port <P>]` | 列出可用板卡类型 |
| `connect` | `board connect -b <TYPE> [--server <H>] [--port <P>] [--session-file <REL=LOCAL>...]` | 分配板卡并连接串口，可上传一次性会话文件 |
| `config` | `board config` | 编辑板卡服务器配置 |

详见 [板卡管理](./board)。

### 4.2 回溯 map

构建流程会自动为最终 ELF 生成 AXBT map。需要单独生成时运行：

```bash
cargo xtask axbt --elf target/<target>/<profile>/kernel
```

map 随 initramfs/bundle 进入目标机，由 `axbacktrace` 在目标侧解析；宿主机不再
读取回溯日志或运行 `addr2line`。详见 [回溯 map](./backtrace)。

### 4.3 镜像管理

TGOS rootfs/guest 镜像管理。**全局选项**（所有子命令可用）：`-R/--registry <URL>`、`-D/--download-dir <PATH>`、`-E/--extract-dir <PATH>`。

| 子命令 | 用法 | 说明 |
|--------|------|------|
| `ls` | `image ls [-v] [PATTERN]` | 列出注册表镜像（`-v` 详情，`PATTERN` 正则过滤） |
| `pull` | `image pull [<IMAGE>] [--arch <ARCH>] [--no-extract]` | 拉取镜像并校验 SHA-256 |
| `resize` | `image resize <IMAGE> --size-mib <MIB> [-o <OUT>]` | 扩容 ext rootfs；不指定 `-o/--output` 时原地修改 `IMAGE`，建议先复制备份或显式指定独立的输出文件；不支持缩容 |
| `check` | `image check <IMAGE> [--sha256 <HASH>]` | 输出并可选校验本地镜像 SHA-256 |

`pull` 的 `<IMAGE>` 可选带 `:version`（如 `rootfs-riscv64-alpine.img:0.0.11`）；省略时配合 `--arch` 拉取该架构默认 rootfs。

`resize` 不指定 `-o/--output` 时会直接修改输入镜像。如果这个 rootfs 还要继续使用，建议先备份，或者用 `-o` 把扩容结果写到新文件：

```bash
cargo xtask image resize rootfs-riscv64-alpine.img \
  --size-mib 4096 \
  -o rootfs-expanded.img
```

详见 [镜像管理](./image)。

### 4.4 OVMF 固件

通过 Ostool 的固定版本、镜像探测和 SHA-256 校验流程准备 OVMF，并在 stdout 输出一个
仅包含 `code`、`vars` 路径的 JSON 对象：

```bash
cargo xtask ovmf --arch x86_64
TGOS_OVMF_DIR=/path/to/cache cargo xtask ovmf --arch aarch64
```

`--arch` 支持 `x86_64`、`aarch64`、`riscv64`、`loongarch64` 和 `ia32`。默认缓存根目录为
`$TMPDIR/ostool/ovmf`；`TGOS_OVMF_DIR` 只覆盖缓存根目录，不绕过版本选择和校验。

### 4.5 UEFI 引导

UEFI bootloader（axloader）构建与 HTTP smoke 测试。

| 子命令 | 用法 | 说明 |
|--------|------|------|
| `build` | `axloader build [--target <T>] [--release\|--debug]` | 编译（默认 `x86_64-unknown-uefi`，默认 release） |
| `test qemu` | `axloader test qemu [--target <T>]` | host 单测 + QEMU HTTP smoke test |

详见 [Axloader](./axloader)。

### 4.6 评审基准

离线回放 `tools/agent-review-bench/cases/*.toml` 中登记的历史拉取请求快照，并对评审问题评分。该命令用于维护评审基准，不参与日常构建：

```bash
cargo xtask agent-review-bench list
cargo xtask agent-review-bench check
cargo xtask agent-review-bench run --case <id> --agent codex --min-recall 100
```

详见 [评审基准](./agent-review-bench)。

### 4.7 性能基准

`cargo xtask benchmark` 是所有性能测量的公开入口。它只接受显式单选的一个清单用例，按 `--os` 选择后端并沿用原性能清单的默认配置；`--list` 枚举可运行项，`--plan` 打印实际配置、执行器和实际运行的系统而不启动被测系统。

```bash
cargo xtask benchmark --list
cargo xtask benchmark --os arceos --test task
cargo xtask benchmark --os starry --test block-io --plan
cargo xtask benchmark --os linux --test block-io
cargo xtask benchmark --os starry --test block-io
```

参数按运行目标生效，配置覆盖只能使用该条目已有的性能配置，板卡覆盖参数仅用于 Starry/Linux 的板卡项。

| 参数 | 说明 |
|------|------|
| `--os <os>` | 后端：`arceos`、`axvisor`、`starry` 或 `linux` |
| `--test <name>` | 清单中的单一测试名，不接受应用路径、多选或任意命令 |
| `--list` | 列出可用用例 |
| `--plan` | 打印选中用例的实际执行计划 |
| `--arch <ARCH>` | QEMU 项覆盖默认架构，ArceOS runtime-memory 不支持 |
| `--qemu-config <PATH>` | QEMU 项选择该条目已有的性能配置，ArceOS runtime-memory 不支持 |
| `--board-config <PATH>` | Starry/Linux 板卡项选择该条目已有的性能配置 |
| `--board-type <TYPE>` | 仅 Starry/Linux 板卡项覆盖物理板卡类型 |
| `--linux-kernel <PATH>` | Linux QEMU 或 ArceOS runtime-memory 指定内核 |

`--qemu-config` 与 `--board-config` 只能选择当前条目已有的性能配置；`sysbench` 的 `qemu-aarch64.toml` 短烟测以及 `uvc-rknn` 的 smoke、长跑配置仅供单端诊断，不能传给 `benchmark`。ArceOS `runtime-memory` 只允许 `--linux-kernel` 覆盖，该参数也适用于 `--os linux` 的 QEMU 用例。ArceOS 与 AxVisor 的板卡项固定使用清单默认配置，`benchmark` 不接受 `--board-config` 或 `--board-type`，也不支持 `--server`、`--port`。需要非默认板卡服务时使用对应 `starry app board`、`axvisor test board` 或 `ktest board` 单端诊断命令。ArceOS 提供 `task`、`component-load`、`component-call` 和 `runtime-memory`，AxVisor 提供 `ivshmem`、`vcpu-perf` 和 `task-switch`。Starry 的 QEMU 项为 `block-io`、`compile-sim`、`ltp-hackbench`、`ltp-netstress`、`wakeup-latency`、`sysbench`，板卡项为 `block-rw`、`network-throughput`、`uvc`、`uvc-rknn`，另有手工项 `aka00-tennis-yolo` 和 `sysbench-board`。`--os linux` 和 `--os starry` 各自只运行一个系统。CI 在同一任务中按此顺序执行两条命令并打印对比表。

AxVisor 的 `task-switch` 正式运行沿用同一个 `axvm` `task_switch` ktest、Orange Pi 5 Plus、固定 CPU `@0x400` 的单 vCPU、FIFO(80)、PMU、`rdtsc`、500,000 次 `spawn` 与 30 轮每轮 10,000,000 次切换，使用 `tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/pmu/{host.toml,run.toml,guest-builds.toml,guest-build.toml,vm.toml}` 的无 GPIO、无直通虚拟化客户机。它要求 `TASK_SWITCH_PROFILE=pmu` 且完整宿主 ktest 输出 `AXTEST_SUITE_OK`，正式历史指标为 `task-switch-pmu/avg_cycles/index-<n>`，与旧 GPIO 数据分离。原 root 直通和 `latency/` 仅保留为手工诊断，直通资源无法确认 DMA 停止会导致宿主销毁失败，guest 成功也不能视为正式有效测量，不能关闭清理门禁或把旧路径写成通过。

普通 `starry app qemu/board`、`--all`、`--linux-stage`、`arceos board` 和 `ktest board` 行为保持不变，仍用于应用 smoke、单端排查或底层诊断；常规性能测量统一使用 `benchmark`。16 条 CI check 的清单映射、配对边界和报告规则见 [基准验证](../ci/testing/benchmarks)。

---

## 5. ArceOS 命令

`cargo xtask arceos` 的全部子命令。详细原理见 [ArceOS 概述](./arceos/overview)、[构建](./arceos/build)、[运行](./arceos/runtime)、[测试](./arceos/test)。

**通用参数**（`build` / `qemu` / `uboot` / `board`）：

| 参数 | 说明 |
|------|------|
| `--preset <NAME>` | 直接选择内置 Rust 构建预设 |
| `-c/--config <CONFIG>` | 用户 TOML，可完全自定义或稀疏覆盖预设 |
| `-p/--package <PACKAGE>` | ArceOS app 包名，也可由配置或预设选择 |
| `--arch <ARCH>` | 目标架构，默认 `aarch64` |
| `-t/--target <TARGET>` | target triple |
| `--smp <CPUS>` | CPU 核数 |
| `--debug` | debug 构建 |

| 子命令 | 说明 |
|--------|------|
| `build` | 编译 ArceOS app |
| `qemu` | 编译并在 QEMU 中运行 |
| `uboot` | 编译并通过 U-Boot 运行 |
| `board` | 编译并在远程板卡运行 |
| `test qemu` | QEMU 测试套件（Rust + C） |
| `test board` | 板级测试套件 |
| `defconfig <PRESET>` | 原子导出展开 TOML，成功后更新文件选择 |
| `config ls` / `config show` | 列出静态预设或展示解析结果，不写快照 |

**各运行目标的额外参数**：

| 子命令 | 额外参数 |
|--------|----------|
| `qemu` | `--qemu-config <PATH>`、`--rootfs <IMAGE>` |
| `uboot` | `--uboot-config <PATH>` |
| `board` | `--board-config <PATH>`、`-b/--board-type <TYPE>`、`--server <HOST>`、`--port <PORT>` |

**测试子命令**：

| 子命令 | 用法 |
|--------|------|
| `test qemu` | 详见下面的参数表 |
| `test board` | `[-c/--test-case <C>] [--board <B>] [-b/--board-type <T>] [--server <H>] [--port <P>] [--list]` |

`test qemu` 的常用参数：

| 参数 | 说明 |
|------|------|
| `--arch <ARCH>` | 选择目标架构，如 `riscv64`、`aarch64`；正常运行时至少需要 `--arch` 或 `--target`，`--list` 除外 |
| `-t/--target <TARGET>` | 指定完整 target triple |
| `-g/--test-group <GROUP>` | 选择测试组，如 `rust`、`c`、`cpu`、`drivers` 或其它目录型测试组 |
| `-c/--test-case <CASE>` | 只运行一个测试批次或测试用例 |
| `-l/--list` | 列出发现的测试用例，不构建、不启动 QEMU |
| `--plan` | 只打印测试启动计划，不构建、不启动 QEMU |
| `--host-cpu-affinity <CPU_LIST>` | 在 Linux 宿主上把 QEMU 测试绑定到指定 CPU，如 `0` 或 `0,1` |

ArceOS Build Config 通过 `CommonConfig` 的 features、log、max_cpu_num、env、runtime 与 rustflags 描述构建输入；`validate_features()` 验证能力。`--preset` 直接展开静态配方，`--config` 可选择稀疏覆盖或完整自定义文件。Cargo 基础配置默认 `to_bin = false`，所以普通 `build` 默认产出 ELF。ArceOS 的 Build Config 也可以在根级显式写 `to_bin = true`，让构建阶段同时保留 ELF 和 raw BIN。执行 `qemu`、`uboot` 或 `board` 等运行命令时，是否再准备 BIN 由所选运行配置决定，例如 QEMU TOML 的 `to_bin`；部分 UEFI 路径还要求同时显式设置 `uefi = true` 和 `to_bin = true`。

```bash
cargo xtask arceos build --package arceos-helloworld --arch aarch64
cargo xtask arceos qemu  --package arceos-httpserver
cargo xtask test qemu --os arceos --arch riscv64 --case rust/task-yield
```

---

## 6. Starry 命令

`cargo xtask starry` 的全部子命令，命令面最广。详细原理见 [Starry 概述](./starry/overview)、[构建](./starry/build)、[运行](./starry/runtime)、[测试](./starry/test)、[应用运行](./starry/app)、[性能剖析](./starry/perf)、[内核模块](./starry/kmod)、[rootfs 准备](./starry/rootfs)。

**通用参数**（`build` / `qemu` / `uboot` / `board`）：

| 参数 | 说明 |
|------|------|
| `-c/--config <CONFIG>` | 显式 Build Info 路径 |
| `--arch <ARCH>` | 目标架构，默认 `riscv64` |
| `-t/--target <TARGET>` | target triple |
| `--smp <CPUS>` | CPU 核数 |
| `--debug` | debug 构建 |

| 子命令 | 说明 |
|--------|------|
| `build` | 编译整个 Starry 内核 |
| `qemu` | 编译并在 QEMU 中运行（含 rootfs 准备） |
| `uboot` | 编译并通过 U-Boot 运行 |
| `board` | 编译并在远程板卡运行 |
| `test qemu` / `test board` | QEMU / 板级测试 |
| `app list` / `app qemu` / `app board` | `apps/starry/` 应用运行 |
| `perf` | qperf 性能剖析 |
| `kmod build` | 编译内核模块 |
| `rootfs` | 准备默认 managed rootfs |
| `defconfig <PRESET>` | 导出指定预设，并更新默认选择 |
| `config ls` / `config show` | 列出可用预设、板卡 ID 和目标，或展示解析结果而不写快照 |
| `quick-start ...` | 兼容便捷入口 |

**各运行目标的额外参数**：

| 子命令 | 额外参数 |
|--------|----------|
| `qemu` | `--qemu-config <PATH>`、`--rootfs <IMAGE>`、`--rootfs-write-policy <discard\|persist>` |
| `uboot` | `--uboot-config <PATH>` |
| `board` | `--board-config <PATH>`、`-b/--board-type <TYPE>`、`--server <HOST>`、`--port <PORT>` |

**测试子命令**：

| 子命令 | 用法 |
|--------|------|
| `test qemu` | `[--arch \| -t/--target \| --list] [-c/--test-case <C>]` |
| `test board` | `[-c/--test-case <C>] [--board <B>] [-b/--board-type <T>] [--server <H>] [--port <P>] [--list]` |

**应用运行**（`app`）：

| 子命令 | 用法 | 关键参数 |
|--------|------|----------|
| `app list` | `app list [--kind qemu\|board]` | — |
| `app qemu` | `app qemu [--all] [-t <CASE>] [--cap <CAP>...] [--arch <A>] [--qemu-config <P>] [--debug]` | `--all` 仅运行已准入且能力匹配的常规项；`--cap` 声明能力 |
| `app board` | `app board -t <CASE> [--board-config <P>] [-b <T>] [--server <H>] [--port <P>] [--debug] [--linux-stage]` | `-t` 必需 |

**内核模块**（`kmod build`）：

```bash
cargo xtask starry kmod build [--arch <A>] [--target <T>] [--config <P>] [--smp <N>] [--debug] [-m/--module <PATH>... | --all] [--rootfs <IMAGE>]
```

| 参数 | 说明 |
|------|------|
| `-m/--module <PATH>`（可重复） | 模块 crate 路径（自动查找深度 ≤ 10） |
| `--all` | 构建 `kernels/starry/lkm/` 下所有模块（与 `--module` 互斥） |
| `--rootfs <IMAGE>` | 把产物注入到此 rootfs 的 `/modules/` |

**其他命令**：

| 子命令 | 用法 |
|--------|------|
| `rootfs` | `rootfs [--arch <ARCH>]`（准备默认 managed rootfs） |
| `defconfig` | `defconfig <PRESET>` |
| `config ls` | 列出可用预设、板卡 ID 和目标 |
| `config show` | `config show --preset <NAME>`，展示解析结果，不修改快照 |
| `quick-start` | `quick-start <platform> {build\|run}`（支持 `qemu-{aarch64,riscv64,loongarch64,x86_64}`/`orangepi-5-plus`/`licheerv-nano-sg2002`） |

```bash
cargo xtask starry build
cargo xtask starry qemu
cargo xtask test qemu --os starry --arch riscv64
cargo xtask starry app qemu --all
cargo xtask starry perf --format svg
cargo xtask starry kmod build --all
```

### 6.1 性能剖析

`cargo xtask starry perf` 构建 Starry 并通过 qperf 进行性能剖析，输出火焰图或 callchain 数据：

```text
cargo xtask starry perf [options]
```

| 参数 | 说明 |
|------|------|
| `-c/--case` | 性能测试用例名（默认 `boot`） |
| `--test-case <CASE>` | 复用 Starry QEMU 系统测试用例的构建、设备和 rootfs 资产 |
| `--arch` | 目标架构 |
| `--freq` | 采样频率（Hz，默认 99） |
| `--format` | 输出格式：`folded`、`svg` 或 `all`，默认 `all`。`pprof` 取值虽然保留，但当前会报 `not supported yet` |
| `--mode` | 采样模式：`tb`（translation block，默认）/ `insn`（指令级） |
| `--max-depth` | 最大调用栈深度（默认 128） |
| `--top <N>` | 输出热点函数排名的数量（默认 80） |
| `--min-percent <PERCENT>` | 火焰图最小帧宽度百分比（默认 0.3，必须非负） |
| `--timeout` | 采集超时（秒，默认 20） |
| `--output-dir`/`--out` | 输出根目录，最终报告位于 `<DIR>/perf/<arch>/latest` |
| `--host-time`/`--no-host-time` | 收集/禁用 QEMU 进程的 host wall/user/system CPU 时间 |
| `--host-perf` | 在 host 侧用 `perf stat` 采集 QEMU 进程指标 |
| `--host-perf-events` | host perf stat 事件（逗号分隔，默认 `task-clock,cycles,...`） |
| `--shell-init-cmd`/`--workload` | Guest shell 出现 boot 提示后发送的命令 |
| `--shell-prefix` | 发送 `--shell-init-cmd` 前匹配的提示子串 |
| `--start-marker`/`--stop-marker` | Guest stdout 标记，控制采样窗口起止 |
| `--workload-timeout` | 采样窗口超时（秒），超时则停止 QEMU |
| `--qemu-arg <ARG>` | 追加一个原始 QEMU 参数，可重复；选项和值分别传入 |
| `--qperf-metrics` | 启用 feature-gated 的 in-guest qperf 指标计数 |
| `--flamegraph` | 即使 `--format` 非 SVG 也生成火焰图 |
| `--flamegraph-kind` | 火焰图格式：`svg`（默认）/`html`/`folded` |
| `--full-stack` | 保留本构建可采集的最深栈 |
| `--perf-callchain`（别名 `--callchain`） | 调用栈采集模式：支持 `leaf`、`fp`，当前不支持 `logical`。不指定时默认 `leaf`；指定 `--full-stack` 时有效模式为 `fp` |
| `--perf-debuginfo` | 从保留函数完整路径的 `limited` 切换到完整 DWARF。`--full-stack` 也会启用完整 DWARF |
| `--perf-force-frame-pointers` | 强制帧指针以支持 FP 解栈 |
| `--demangle` | 在 qperf-analyzer 中强制 Rust demangle |
| `--no-truncate` | 火焰图中保留极小帧（min width 设为 0） |
| `--include-kernel-symbols` | 包含内核符号（Starry 默认开启） |
| `--include-user-symbols` | 包含用户符号（当前 qperf 仅解析内核 ELF） |
| `--symbol-style` | 折叠栈符号风格：`full`（默认）/`short`/`module` |
| `--focus` | 为匹配正则的帧生成额外的聚焦折叠栈/火焰图 |
| `--kernel-filter` | 仅保留内核态帧 |
| `--smp` | CPU 核数 |
| `--debug` | debug 构建 |

### 6.2 内核模块

`cargo xtask starry kmod build` 编译 Starry 可加载内核模块（`.ko`）：

```text
cargo xtask starry kmod build [--arch <ARCH>] [--target <TARGET>] [--config <PATH>] [--smp <N>] [--debug] \
                              [-m/--module <PATH>... | --all] [--rootfs <IMAGE>]
```

模块从 `kernels/starry/lkm/` 目录或 `--module` 显式指定的路径发现（支持目录深度 ≤ 10 的自动查找）。Rust 模块复用 Starry 内核构建配置的 Cargo 环境，使用独立链接脚本 `kernels/starry/scripts/kmod-linker.ld` 把 rlib 部分链接为 ET_REL `.ko`；Linux Kbuild C 模块仅在所选架构与 host 架构相同时调用模块目录自带的 Makefile。`--rootfs` 指定时，所有产物会通过 `debugfs` 注入到镜像的 `/modules/` 目录下。

`--all` 与 `--module` 互斥；两者都未提供时默认扫描 `kernels/starry/lkm/`。

---

## 7. Axvisor 命令

`cargo xtask axvisor` 的全部子命令。详细原理见 [Axvisor 概述](./axvisor/overview)、[构建](./axvisor/build)、[运行](./axvisor/runtime)、[测试](./axvisor/test)。

**通用参数**（`build` / `qemu` / `uboot` / `board`）：

| 参数 | 说明 |
|------|------|
| `-c/--config <CONFIG>` | 显式 Build Info 路径 |
| `--arch <ARCH>` | 目标架构，默认 `aarch64` |
| `-t/--target <TARGET>` | target triple |
| `--smp <CPUS>` | CPU 核数 |
| `--debug` | debug 构建 |
| `--vmconfig <VMCONFIGS>`（可重复） | Guest VM 配置文件列表 |

| 子命令 | 说明 |
|--------|------|
| `build` | 编译 Axvisor |
| `qemu` | 编译并在 QEMU 中运行 |
| `uboot` | 编译并通过 U-Boot 运行 |
| `board` | 编译并在远程板卡运行 |
| `test qemu` | QEMU 测试 |
| `test uboot` | U-Boot 测试（Axvisor 独有） |
| `test board` | 板级测试 |
| `defconfig <PRESET>` | 导出指定预设的构建配置 |
| `config ls` | 列出可用预设、板卡 ID 和目标 |
| `config show` | `config show --preset <NAME>`，展示解析结果，不修改快照 |

**各运行目标的额外参数**：

| 子命令 | 额外参数 |
|--------|----------|
| `qemu` | `--qemu-config <PATH>`、`--rootfs <IMAGE>` |
| `uboot` | `--uboot-config <PATH>` |
| `board` | `--board-config <PATH>`、`-b/--board-type <TYPE>`、`--server <HOST>`、`--port <PORT>` |

**测试子命令**：

| 子命令 | 用法 | 关键参数 |
|--------|------|----------|
| `test qemu` | `[--arch \| -t/--target \| --list] [-g/--test-group <G>] [-c/--test-case <C>]` | 三选一 |
| `test uboot` | `-b/--board <BOARD> [--guest <GUEST>] [--uboot-config <P>]` | `--guest` 默认 `linux` |
| `test board` | `[-g/--test-group <G>] [-c/--test-case <C>] [--board <B>] [-b/--board-type <T>] [--server <H>] [--port <P>] [--list]` | — |

Axvisor 的平台支持由 Build Config 的 features 选择，QEMU CPU、UEFI 和设备参数由所选 TOML 定义。x86 虚拟化后端不在 Build Config 的 features 中选择：`vmx` 和 `svm` 不是合法的构建 feature，axbuild 会拒绝；运行时 Axvisor 根据 CPUID 探测当前环境支持的 Intel VMX 或 AMD SVM 能力，并选用对应后端。QEMU CPU 参数或真实硬件负责向 Axvisor 暴露这些能力。

```bash
cargo xtask axvisor build
cargo xtask axvisor qemu --vmconfig platforms/axplat-dyn/boards/qemu-aarch64/axvisor/guests/linux-smp1.toml
cargo xtask axvisor test uboot --board OrangePi-5-Plus
```
