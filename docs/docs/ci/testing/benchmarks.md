---
sidebar_position: 7
sidebar_label: "基准验证"
---

# 性能基准验证

TGOSKits 的三条日常验证入口分别承担应用 smoke、AxVisor 功能 nightly 和性能基准。`.github/workflows/starry-apps.yml` 只负责 Starry 应用 smoke、NixOS 与可选 Clippy，`.github/workflows/axvisor-nightly.yml` 只负责非性能 AxVisor nightly，`.github/workflows/benchmarks.yml` 负责所有来自 `.github/ci/checks/benchmarks.toml` 的性能 check。这样，某个性能组的板卡失败不会阻断另一个日常入口，也不会把性能检查混入应用或功能 nightly 的矩阵。

所有性能测量统一使用 `cargo xtask benchmark --os <os> --test <name>`。`tg-xtask` 负责从清单选择用例并调度，`axbuild` 提供显式的 QEMU 和板卡执行能力。入口只接受清单中的单个用例，不接受其他应用路径或任意命令。

## 1. 所有者与调度

性能 check 的唯一定义位置是共享清单 `.github/ci/checks/benchmarks.toml`。`load_catalog()` 在文件名识别为 `benchmarks.toml` 时自动为每个 check 设置 `nightly_only` 与 `performance_report`，因此单项不再重复声明这两个字段；`group` 仍由每个 check 覆盖，用来选择矩阵和报告前缀。

主 CI 在 [Workspace 清单](https://github.com/rcore-os/tgoskits/blob/dev/.github/ci/checks/workspace.toml) 中登记 `benchmark-host-checks`。修改 `tools/axbuild/` 或 `tests/benchmarks/` 时，拉取请求会在 `ubuntu-base` 上执行以下检查。

- 在 AArch64 上交叉测试 `task-switch` 的数据转换。
- 检查 `block-rw-bench/rust` 的格式，运行 Clippy 和 `board_profiles` 测试。
- 关闭默认功能，运行 `arceos-component-bench` 装载器库测试。
- 显式指定 `tests/benchmarks/arceos/component-bench/module/Cargo.toml`，测试独立工作区的所有二进制目标。

各命令依次执行，任一失败都会使任务失败。宿主机检查不占用实体板卡，也不向性能矩阵提供构建产物。

### 1.1 统一性能入口

`cargo xtask benchmark` 用一个入口覆盖 ArceOS、AxVisor、StarryOS 以及 StarryOS/Linux 对照。`--list` 列出可运行项和仓库内的源码目录，`--plan` 打印选中项实际使用的配置、执行器和实际运行的系统，这两个参数都不启动被测系统。常规运行必须显式给出 `--os` 与 `--test`，默认架构、QEMU 配置、板卡配置和板卡类型直接沿用原性能清单。

| `--os` | `--test` | 默认执行边界 |
| --- | --- | --- |
| `arceos` | `task`、`component-load`、`component-call`、`runtime-memory` | `task` 是 x86_64 单核 QEMU 手工基准；`component-load`/`component-call` 是 Orange Pi 5 Plus 单核板测微基准；`runtime-memory` 在 AArch64 QEMU 内自行比较 Linux 与 ArceOS |
| `axvisor` | `ivshmem`、`vcpu-perf`、`task-switch` | Orange Pi 5 Plus 实体板运行；`ivshmem` 测量 Linux 与 Zephyr 客户机之间的往返带宽和延迟，`vcpu-perf` 与 `task-switch` 继续由 `axvm` 内核 axtest 执行器驱动，`task-switch` 使用虚拟化 PMU 配置 |
| `starry` | QEMU：`block-io`、`compile-sim`、`ltp-hackbench`、`ltp-netstress`、`wakeup-latency`、`sysbench`；板卡：`block-rw`、`network-throughput`、`uvc`、`uvc-rknn`；手工：`aka00-tennis-yolo`、`sysbench-board` | 只运行 StarryOS |
| `linux` | 上述 Starry 配对项 | 只运行 Linux，提供相同负载的对照数据 |

每条命令只运行所选系统。CI 的 `_validate_benchmark_command()` 要求 Starry 对比任务恰好包含两条命令，先 Linux 后 StarryOS，且 `--test` 相同。准备、身份核对、运行或清理失败都会使任务失败。

QEMU 项支持 `--arch` 与 `--qemu-config` 覆盖，ArceOS `runtime-memory` 仅允许 `--linux-kernel` 这一项覆盖；Starry/Linux 对比中只有 `--os linux` 的 QEMU 命令接受 `--linux-kernel`。`--qemu-config` 与 `--board-config` 必须指向当前用例已有的性能配置；例如 `compile-sim` 只接受 `qemu-x86_64-benchmark.toml`，同目录的 LTP 配置仅作诊断。`sysbench` QEMU 只接受默认的 `qemu-aarch64-matrix.toml`，`qemu-aarch64.toml` 只是 smoke 诊断，`uvc-rknn` 只接受 `configs/board-orangepi-5-plus-bench.toml`，smoke 与长跑配置仅用于单端诊断。`--board-config` 与 `--board-type` 仅适用于 Starry/Linux 板卡项，ArceOS 与 AxVisor 板卡项固定使用清单默认配置，不能通过 `benchmark` 覆盖；统一入口也不支持 `--server`、`--port`。ArceOS `component-load` 与 `component-call` 保留原板卡执行流程；AxVisor `vcpu-perf` 与 `task-switch` 保留 `axvm` 内核执行器及 `ktest-board` 登记，公开入口统一为 `benchmark`。

### 1.2 三条入口

三条入口都使用 `cron` 和 `workflow_dispatch`，并各自维护独立的并发组。定时运行固定读取 `dev`，手动运行则测试派发时选择的 revision；只有定时运行会把结果发布到 `dev` 性能历史。下表说明工作流边界，具体命令仍以检查清单为准。

| 工作流 | 负责内容 | 规划入口 |
| --- | --- | --- |
| `starry-apps.yml` | 四架构应用 smoke、NixOS、可选完整 Clippy | `build_starry_apps_plan()` |
| `axvisor-nightly.yml` | `phase = "nightly"` 的 AxVisor 功能场景 | `build_axvisor_nightly_plan()` |
| `benchmarks.yml` | `benchmarks.toml` 中全部 ArceOS、AxVisor 与 Starry 性能 check | `build_benchmarks_plan()` |

`benchmarks.yml` 的 `plan` job 在定时运行读取 `dev`，手动运行固定触发该次派发的 revision，并把 `arceos_performance_matrix`、`axvisor_performance_matrix`、`starry_performance_matrix` 和 `starry_board_performance_matrix` 传给后续 caller。手动运行只验证指定 revision，不进入性能历史发布链路；定时运行固定以 `dev revision` 汇总结果，三个性能来源都更新同一份按来源索引的 Pages 历史。各性能任务在自己的 runner 上通过 `cargo xtask` 构建并运行当前版本的工具，四个矩阵均只依赖 `plan`。

### 1.3 基准调度

性能工作流按 UTC `40 21 * * *` 调度，对应北京时间次日 05:40；它与 Starry Apps 的 `0 18 * * *`、AxVisor Nightly 的 `20 19 * * *` 分开。该时间给 AxVisor 当前最长的 135 分钟板卡检查留出间隔，但 GitHub 调度延迟、runner 排队和实体板卡占用仍可能改变实际开始时间。

`benchmarks.yml` 的 workflow concurrency group 使用 `benchmarks-${{ github.ref }}` 且 `cancel-in-progress: false`。因此新事件不会取消正在运行的同一分支基准任务。结束后的 `benchmark-updates` job 只整理本次增量并 dispatch `docs.yml`；Pages 发布由 docs workflow 的 `docs-pages` 队列串行处理。

## 2. 清单与矩阵

统一清单登记检查和原有 suite，不另建第二套执行入口。`build_benchmarks_plan()` 通过 `BENCHMARK_GROUPS` 明确接受 `ArceOS`、`AxVisor` 与 `Starry Apps` 三组，遇到未知组会返回 `PlanError`，避免新增性能 check 被静默遗漏。Starry 的 Linux 对照在原有 QEMU、板卡 check 内顺序执行，四个矩阵不拆出 Linux 行，工作流也不增加 Linux CI job。

### 2.1 矩阵分组

`build_benchmarks_plan()` 在启用检查后按 `group` 和 `runs_on` 拆分矩阵。ArceOS 性能 check 进入单一 `arceos_performance_matrix`；AxVisor 性能 check 进入 `axvisor_performance_matrix`；Starry Apps 中不含 `board` 的行进入 `starry_performance_matrix`，含 `board` 的行进入 `starry_board_performance_matrix`。当前清单因此规划为 3 个 ArceOS（2 个板卡、1 个 QEMU）、3 个 AxVisor、6 个 Starry QEMU 和 4 个 Starry 板卡 check。

| `group` | 矩阵 | 运行环境 | 报告前缀 |
| --- | --- | --- | --- |
| `ArceOS` | `arceos_performance_matrix` | 板卡与 QCS 自托管 profile（组件板卡 + AArch64 QEMU） | `arceos-nightly-performance` |
| `AxVisor` | `axvisor_performance_matrix` | 板卡 profile | `axvisor-nightly-performance` |
| `Starry Apps` | `starry_performance_matrix` | QCS 自托管 profile | `starry-apps-nightly-performance` |
| `Starry Apps` | `starry_board_performance_matrix` | 板卡 profile | `starry-apps-nightly-performance` |

表中 16 条 CI check 均以统一命令作为清单入口，不再直接调用 `run.sh`、`starry app` 或 `ktest` 命令。命令使用原性能清单的默认架构、构建配置、QEMU 配置、板卡配置和板卡类型，底层执行器由对应后端保留。

| 矩阵 | Check ID | 统一命令 |
| --- | --- | --- |
| `arceos_performance_matrix` | `arceos-performance-component-load-orangepi-5-plus` | `cargo xtask benchmark --os arceos --test component-load` |
| `arceos_performance_matrix` | `arceos-performance-component-call-orangepi-5-plus` | `cargo xtask benchmark --os arceos --test component-call` |
| `arceos_performance_matrix` | `arceos-performance-runtime-memory-aarch64` | `cargo xtask benchmark --os arceos --test runtime-memory` |
| `axvisor_performance_matrix` | `test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem` | `cargo xtask benchmark --os axvisor --test ivshmem` |
| `axvisor_performance_matrix` | `test-axvisor-self-hosted-board-orangepi-5-plus-vcpu-perf` | `cargo xtask benchmark --os axvisor --test vcpu-perf` |
| `axvisor_performance_matrix` | `test-axvisor-self-hosted-board-orangepi-5-plus-task-switch` | `cargo xtask benchmark --os axvisor --test task-switch` |
| `starry_performance_matrix` | `starry-performance-block-io-x86-64` | `cargo xtask benchmark --os linux --test block-io`<br/>`cargo xtask benchmark --os starry --test block-io` |
| `starry_performance_matrix` | `starry-performance-compile-sim` | `cargo xtask benchmark --os linux --test compile-sim`<br/>`cargo xtask benchmark --os starry --test compile-sim` |
| `starry_performance_matrix` | `starry-performance-ltp-hackbench` | `cargo xtask benchmark --os linux --test ltp-hackbench`<br/>`cargo xtask benchmark --os starry --test ltp-hackbench` |
| `starry_performance_matrix` | `starry-performance-ltp-netstress` | `cargo xtask benchmark --os linux --test ltp-netstress`<br/>`cargo xtask benchmark --os starry --test ltp-netstress` |
| `starry_performance_matrix` | `starry-performance-wakeup-latency` | `cargo xtask benchmark --os linux --test wakeup-latency`<br/>`cargo xtask benchmark --os starry --test wakeup-latency` |
| `starry_performance_matrix` | `starry-performance-sysbench` | `cargo xtask benchmark --os linux --test sysbench`<br/>`cargo xtask benchmark --os starry --test sysbench` |
| `starry_board_performance_matrix` | `starry-performance-block-rw-orangepi-5-plus` | `cargo xtask benchmark --os linux --test block-rw`<br/>`cargo xtask benchmark --os starry --test block-rw` |
| `starry_board_performance_matrix` | `starry-performance-network-throughput-orangepi-5-plus` | `cargo xtask benchmark --os linux --test network-throughput`<br/>`cargo xtask benchmark --os starry --test network-throughput` |
| `starry_board_performance_matrix` | `starry-performance-uvc-orangepi-5-plus` | `cargo xtask benchmark --os linux --test uvc`<br/>`cargo xtask benchmark --os starry --test uvc` |
| `starry_board_performance_matrix` | `starry-performance-uvc-rknn-orangepi-5-plus` | `cargo xtask benchmark --os linux --test uvc-rknn`<br/>`cargo xtask benchmark --os starry --test uvc-rknn` |

ArceOS 矩阵中的两个组件板卡 check 各自构建并运行一次 OrangePi 5 Plus 单核基准（`--smp 1`）。两者都使用 `board` profile、`resource_group = "orangepi-5-plus"` 和 `arceos-nightly-performance` 报告前缀，统一入口保留原始板端协议供 `ci_perf_report.py` 解析。两条 check 仍以 `arceos-app-board` 注册各自的 `cases`；套件路由按最深路径匹配，各配置只对应所属 check，共享的 `run.sh` 对应两者。命中 `tests/benchmarks/arceos/component-bench` 的 PR 改动会保留在 CI 影响面统计中并进入套件路由；这些 check 只在基准工作流的定时或手动入口运行。`call` 启用 `call-only` feature，不构建动态模块。它对同一 `u64` 操作比较内联、直接调用和组件接口调用，预热后执行 31 轮，每条路径每轮 100,000 次；对每轮批耗时配对求差、折算到单次调用，再取中位数。

组件模式仍是真实 Orange Pi 5 Plus 板测微基准，不是 `ktest`，因此保留原板卡构建和运行器，只通过 `cargo xtask benchmark --os arceos --test component-load` 或 `cargo xtask benchmark --os arceos --test component-call` 统一选择。`load` 与 `call` 的底层配置分别为 `build-aarch64-unknown-none-softfloat.toml` / `board-orangepi-5-plus.toml` 和 `call-build.toml` / `call-board.toml`。

动态加载基准使用 `ax-sched-rr`、`ax-timer-list`、`ax-memory-set`、`ax-io` 和 `ax-cpumask` 五个独立编译的 AArch64 ELF。每轮各加载一次，第 r 轮从第 `(r-1) mod 5` 个模块开始（第一轮按上述顺序，第二轮从 `ax-timer-list` 开始，第三轮从 `ax-memory-set` 开始，第四轮从 `ax-io` 开始，第五轮从 `ax-cpumask` 开始，此后循环），共 31 轮、155 条样本。每次从读取内存中的 ELF 开始，先完成段装载、重定位、页权限设置和指令缓存同步，再执行初始化和首次功能验证。每次测量后卸载；固件传输、系统启动、物理磁盘 I/O 和卸载均不计时。

同一 `arceos_performance_matrix` 还包含 `arceos-performance-runtime-memory-aarch64`。三个 check 共用 `ArceOS` 组、矩阵和 `arceos-nightly-performance` 前缀，但每个 check 以 `${performance_artifact_prefix}-${check_id}` 独立上传报告与 JSON；组件指标使用 `component-bench/` 用例前缀，运行时内存指标使用 `runtime-memory/` 用例前缀，进入同一 `arceos` 历史后仍按用例分组。`cargo xtask benchmark --os arceos --test task` 使用 `tests/benchmarks/arceos/scheduler-latency-bench` 的 x86_64 单核 QEMU 配置，属于手工入口，不进入当前 16 条 CI 清单。

Starry 板卡矩阵不设置额外的 `max_parallel` 限制，每个矩阵项使用独立的 concurrency group。`resource_group` 继续记录板卡资源类型，但不把同组矩阵项合并到同一个 GitHub 锁中；拥有多个相同标签的空闲板卡时，runner 池可以同时分发同组任务。板卡会话服务负责每个会话的资源分配和隔离。QEMU 矩阵保持并行；ArceOS 性能矩阵与 AxVisor 性能矩阵保持 `fail_fast: false`，一个场景失败不会取消其他性能用例。

AxVisor 板卡性能用例位于 `tests/benchmarks/axvisor`，统一入口将 `ivshmem`、`vcpu-perf`、`task-switch` 映射到现有实体板配置。`vcpu-perf` 与 `task-switch` 不是普通应用测量：它们在 Orange Pi 5 Plus 上实际运行客户机竞争负载和 FIFO(80) 双任务切换，并必须验证完整汇总输出，因此继续由 `axvm` 的 `vcpu_perf`、`task_switch` axtest 内核执行器驱动，保留 `board_test_group_roots()` 和 `ktest-board` 套件登记；`benchmark` 只提供统一公开入口，不把系统集成用例改写成 Starry/Linux 配对。当前性能清单中保留 `ktest-board` 内核执行器的只有这两项，其他基准保持各自的应用或专用执行器。`vm_configs` 是宿主 initramfs 的打包输入，客户机启动资源由 `prepare_guest_payload()` 放到 `/guest/builtin`，不再嵌入宿主内核。无宿主块设备的 VCPU 用例直接保留内存根。

`task-switch` 的正式入口沿用同一个 `axvm` `task_switch` ktest、Orange Pi 5 Plus 实体板、绑定物理 CPU `@0x400` 的单 vCPU、FIFO(80)、PMU、`rdtsc`、500,000 次 `spawn` 和 30 轮每轮 10,000,000 次切换，并使用 `tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/pmu/{host.toml,run.toml,guest-builds.toml,guest-build.toml,vm.toml}`。客户机为无 GPIO、无设备直通的虚拟化实例。正式运行必须具备 `TASK_SWITCH_PROFILE=pmu` 且完整宿主 ktest 输出 `AXTEST_SUITE_OK`，历史指标为 `task-switch-pmu/avg_cycles/index-<n>`。旧 GPIO 数据继续保留在原 `task-switch/avg_cycles/index-<n>` 序列，两套口径独立。

原 root 直通 GPIO 与 `latency/` 配置仅保留为手工诊断。直通资源在客户机完成测量后无法确认 DMA 停止，宿主销毁必然失败；即使客户机成功也不能作为正式有效测量，不能关闭清理门禁或把旧路径写成通过。

运行 Orange Pi 5 Plus 的 `ivshmem-benchmark` 测例前，部署方将同批 Linux `Image`、`ivshmem.ko`、`ivshmem-linux-bench` 与 Zephyr 镜像、DTB 从 tgosimages `orangepi.tar.xz` 安装到板端持久根分区 `/guest/ivshmem/benchmark/`。Linux 逐轮发出整块载荷，Zephyr 读完后原样回传，Linux 校验全部字节。`ci_perf_report.py` 将 Linux 发送与接收的速率写入 `ivshmem-roundtrip/` 序列。Linux 从 SD 卡根分区 `/dev/mmcblk0p2` 启动，DTB 由 AxVisor 生成。 [板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark)

`ivshmem-latency` 测量同一对客户机往返一条 48 字节探针消息的延迟。两侧在 MessageLanes 轮询 profile 下打开连接并用 `ivshmem_set_notify` 关闭门铃通知，计时传输期间不写 BAR0 门铃、也不读事件状态寄存器，只靠轮询 BAR2 共享内存推进，所以一次往返不包含任何 MMIO 陷入；模式行与统计行都以 `notify=poll` 标注这一口径。与 `ivshmem-benchmark` 一样，两台客户机都从板端根文件系统启动：Linux 从 `/dev/mmcblk0p2` 启动并在板端 shell 里用 `sudo -n` 运行普通用户态程序 `/guest/ivshmem/latency/linux/ivshmem-linux-latency`，内核与 `ivshmem.ko` 沿用 `/guest/ivshmem/benchmark/linux/`，Zephyr 则加载 `/guest/ivshmem/latency/zephyr/zephyr.bin` 与 `zephyr.dtb`，没有 initramfs，也不从宿主内存加载镜像。程序内部仍以纳秒计时，统计行改为微秒并保留三位小数（`min_us`、`avg_us`、`p50_us`、`p95_us`、`p99_us`、`max_us`，小数部分就是原来的纳秒余数）。

`ci_perf_report.py` 在报告明细中按原单位分表列出有效样本，保留重复行和各行的发布状态。`notify=doorbell` 和缺少通知模式的样本（`notify=unknown`）只进入明细。正式板测必须有一组有效的 `notify=poll` 结果。预热次数、测量次数和六项统计值均相同的记录只发布一次，比较时先统一成整数纳秒。若缺少有效结果或多组结果不一致，检查会失败，任务摘要保留诊断明细。

正式 JSON 中的 `ivshmem-latency/roundtrip/*` 六个指标统一以微秒（`us`）发布。历史页面在按名称合并前，仅将这六个指标中原单位为 `ns` 的值除以 1000。例如旧记录的 `3500 ns` 与新记录的 `3.500 us` 在曲线上均为 `3.5 us`。带宽指标沿用原有名称和单位。

宿主 `cargo xtask test` 已包含 Linux C ABI 契约（含 `ivshmem_set_notify`）与 Starry 对 `ivshmem_set_notify` 返回 `-EOPNOTSUPP` 的不支持契约检查。结果行只作为验收记录。 [板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency)

统一入口 `cargo xtask benchmark --os axvisor --test ivshmem` 通过 `--board orangepi-5-plus --test-case ivshmem-benchmark,ivshmem-latency` 依次运行往返带宽和延迟用例。性能清单在同一个 check 的 `[[check.suite]]` 下登记两个用例。每个用例会单独申请板卡会话，`resource_group` 相同只表示板卡类型相同，实际分配的物理板可能不同。展示平台按各自的 `source` 目录区分两组指标，二者都归入 `board:orangepi-5-plus` 环境，保留各自的历史序列。

OrangePi 网络吞吐检查默认沿用 `benchmarks.toml` 中的 `board-orangepi-5-plus.toml` 与 `OrangePi-5-Plus`，也可用 `--board-config`、`--board-type` 覆盖。配对时两端使用同一块网卡、同一设备与本次重新上传的程序，不回退到宿主或历史结果。`tests/benchmarks/starry/network-throughput/network-bench.sh` 使用 ostool-server 专用 3000 端口的 HTTP 上传、下载和终态查询接口；每条流只有在 `completed` 且客户端与服务端字节数一致时才计入结果。Starry 端 `STARRY_NETWORK_BENCH_RESULT` 仍保存为 `network-throughput/<case>/<direction>`，Linux 端同名指标增加 `linux/` 前缀并在同一 check 中并列展示。

### 2.2 Starry 与 Linux 配对

`Run command` 把两条完整命令分别作为 GitHub Actions 折叠区的标题。每条命令独立运行，任一端失败就终止任务。`Render performance report` 从本次日志中校验两段结果，直接打印指标、单位、Starry、Linux 及 Starry / Linux 比值，并将同一份表格写入任务摘要。网站展示已发布的数据。

QEMU 的两次 `benchmark_qemu()` 使用相同配置和同源 rootfs 的独立副本，运行结束后丢弃写入。板卡任务通过 `TG_BENCH_BOARD_ID_FILE` 指定本次任务独享的临时文件。Linux 成功释放板卡后，`xtask` 将其编号写入文件，随后 `benchmark_starry_board()` 申请该板卡。文件缺失或为空时，Starry 命令会失败。单独运行时不设置该变量即可按板型申请。

Linux 端自动登录普通用户 shell 后核对 `uname` 与 `/proc/version`，命令不会自动提权；运行前必须具备目标设备访问权限和工作目录写权限。普通 Linux 进程按 Starry 最终 CPU 容量限制亲和性，必要时使用 `taskset`；逻辑 CPU 编号相同不代表两端硬件同构。两端会话脚本需要网络下载本次资产，并依赖 `sha256sum` 与 `mktemp`；离线板原 `cargo xtask starry app board --linux-stage` 仅用于手工诊断，不能用无网络的旧持久化程序参与统一配对。上传阶段只使用本次生成的新程序，不得复用旧程序；`block-rw` 还要求 `HOME` 与 `/` 位于同一根设备。两端原始输出保持分开，互不覆盖。

两个 UVC 用例的 Linux 端通过内核 `uvcvideo` 驱动采集，自动登录用户需要对 `/dev/video0` 有读写权限（通常由 `video` 组提供）。程序检查驱动名和实际协商的 MJPEG 160×120、10 fps 模式，使用 V4L2 流式缓冲区接收真实帧。Starry 继续通过 libuvc 访问 USB 接口。对比结果包含两种系统采集栈的开销。Linux 无需写入原始 USB 节点，脚本不会修改设备权限或请求管理员密码。

运行 `uvc` 时，两端各保持一个设备句柄打开，执行三轮各 3 秒的启停，检查每轮收到的帧和字节，最后保存一张 JPEG。Linux 检查 STREAMON 和 STREAMOFF，Starry 检查 libuvc 的异步传输取消。任一端失败或相机模式不匹配都会拒绝配对。`uvc-rknn` 在两端使用同一套图片校验、解码和 60 秒推理流程。

AKA-00 需先按文档准备并部署归档，预置串口自动登录的默认 Linux 和可用 TPU；出现登录提示时安全停止。

每一端在启动被测系统前打印一行开始边界，成功并完成清理后再打印结束边界；边界必须独立成行，若前一输出没有行尾换行，应先在边界前补换行，避免与原始输出粘连，其余原始输出保持不裁剪。边界中的 `case` 使用应用在磁盘和发现树中的实际路径，例如 CLI `ltp-hackbench` 对应 `benchmark/qemu/ltp-hackbench`，手工 CLI `sysbench-board` 也沿用实际应用路径 `benchmark/sysbench`，不能替换成短名；`os` 为 `linux` 或 `starry`。下面的 QEMU 示例也适用于板卡配对，只需替换实际应用路径：

```text
TG_BENCH_BEGIN os=linux case=benchmark/qemu/ltp-hackbench
...
TG_BENCH_END os=linux case=benchmark/qemu/ltp-hackbench
TG_BENCH_BEGIN os=starry case=benchmark/qemu/ltp-hackbench
...
TG_BENCH_END os=starry case=benchmark/qemu/ltp-hackbench
```

报告任务只按这一组有序边界拆分两端输出，不猜测日志归属。Starry 段的原始指标名保持不变；Linux 段中与 `<name>` 同名的应用指标记录为 `linux/<name>`，并在同一次 check 的报告里与 Starry 指标并列展示。配对结果写入同一条 Starry 性能历史条目，不新增 Linux CI job、历史来源或性能比例阈值。

板卡服务、默认 Linux shell、设备权限或本次上传资产不可用时，命令直接失败，不宣称完成配对。

### 2.3 ArceOS 运行时内存

`arceos-performance-runtime-memory-aarch64` 在 CI 中由 `qcs` runner 执行 `cargo xtask benchmark --os arceos --test runtime-memory`；统一入口沿用该清单项的 AArch64 架构和 `arceos-benchmark-qemu` 默认配置。底层脚本仍在相同的 QEMU 配置下分别运行 Linux 和 ArceOS 上的同一份常驻负载，读取宿主 QEMU 进程的 `Pss`，不是直接测量内核占用；需要指定已准备的内核时可传 `--linux-kernel`。

正式测量取每端 3 个有效轮次的稳态 PSS 均值的中位数。每轮完成 150 个请求并采集 120 个稳态样本，单个请求的应答期限为 15 秒。若数据完整且仅有采样间隔超限或应答积压，脚本丢弃该次数据，重新启动 QEMU 测量该端该轮，最多重测一次。应答超时、校验失败或样本无效会直接终止测量。

`run.py` 用未舍入的数值判断 ArceOS 相对 Linux 的降幅是否至少为 15%。只有正式通过后，脚本才输出 `ARCEOS_RUNTIME_MEMORY_RESULT`，由 `ci_perf_report.py` 提取三项指标。失败或本地 `--smoke` 自检不产生可发布的测量结果。

| 历史指标 | 含义 | 单位 | 趋势方向 |
| --- | --- | --- | --- |
| `runtime-memory/pss/linux` | Linux 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/pss/arceos` | ArceOS 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/reduction` | `100 × (Linux PSS − ArceOS PSS) / Linux PSS` | % | 越高越好 |

看板的 `source=arceos` 页面在“内存”分类下展示三条独立趋势。降幅本身比较的是同一次测量的两个系统，而看板告警比较的是每一项指标与其自身的历史基线；告警阈值不会替代正式测量的通过条件。

### 2.4 数据流

下图说明从统一清单到 Pages 历史更新的数据流。矩阵仍按自己的成功条件选择数据，最后的桥接 job 只把本次增量交给唯一 Pages publisher，不承担累计历史。

```mermaid
flowchart TD
    manifest[benchmarks.toml] --> plan[build_benchmarks_plan]
    plan --> arceos[arceos_performance_matrix]
    plan --> axvisor[axvisor_performance_matrix]
    plan --> starryqemu[starry_performance_matrix]
    plan --> starryboard[starry_board_performance_matrix]
    arceos --> reusable[reusable-check-matrix]
    axvisor --> reusable
    starryqemu --> reusable
    starryboard --> reusable
    reusable --> updates[benchmark-updates]
    updates --> artifact[benchmark-updates artifact]
    artifact --> docs[docs.yml]
```

`benchmark-updates` 只在定时运行且 `plan`、`arceos_performance`、`axvisor_performance`、`starry_performance` 与 `starry_board_performance` 全部成功时运行。手动派发或任一性能矩阵失败时，该 job 不收集报告，不上传 `benchmark-updates` artifact，也不触发 `docs.yml`。

## 3. 报告与历史

`reusable-check-matrix.yml` 负责单个 check 的报告渲染和 artifact 上传：`matrix.performance_report` 为真时，它调用 `tools/ci/ci_perf_report.py` 生成 Markdown 与 JSON，并把 artifact 命名为 `${performance_artifact_prefix}-${check_id}`。前缀由 `_normalize_check()` 根据解析后的 `group` 推导，因此各性能组的报告 artifact 前缀互不混用。

对于 Starry/Linux 配对日志，`ci_perf_report.py` 必须先识别完整的 `TG_BENCH_BEGIN` / `TG_BENCH_END` 有序边界，再分段解析原始应用输出；缺少边界、顺序错误或边界未配对都会使报告失败。Starry 段保留应用原有的指标名，Linux 段将同名指标改写为 `linux/<name>`，随后把两侧指标放入同一次 check 的并列对照中。报告不计算或强制性能比例阈值，也不从历史结果补齐缺失的任一端。

未注册定时 CI 的 Starry 手工板卡项仍可在本地解析完整配对日志。`sysbench-board` 使用独立 check id `starry-performance-sysbench-board`，不得混用正式 QEMU matrix 的 `starry-performance-sysbench`；`aka00-tennis-yolo` 使用 `starry-performance-aka00-tennis-yolo`。两个命令都把 `--log` 指向完整配对日志，并同时提供 `--check-name`、`--output` 和 `--json-output`：

```bash
python3 tools/ci/ci_perf_report.py \
  --check-id starry-performance-sysbench-board \
  --check-name 'Starry sysbench board' \
  --log target/bench/sysbench-board.log \
  --output target/bench/sysbench-board.md \
  --json-output target/bench/sysbench-board.json

python3 tools/ci/ci_perf_report.py \
  --check-id starry-performance-aka00-tennis-yolo \
  --check-name 'Starry AKA-00 tennis YOLO' \
  --log target/bench/aka00-tennis-yolo.log \
  --output target/bench/aka00-tennis-yolo.md \
  --json-output target/bench/aka00-tennis-yolo.json
```

对于 ArceOS，`ci_perf_report.py` 按 check ID 区分组件基准与运行时内存：组件 check 只接受对应 `load` 或 `call` 协议，runtime-memory check 只接受一次完整的 `ARCEOS_RUNTIME_MEMORY_RESULT` 三项指标；缺失、重复、非有限值或混入其他协议都会失败。组件 JSON 使用 `component-bench/` 用例前缀，运行时内存 JSON 使用 `runtime-memory/` 用例前缀，因此同一 `arceos-nightly-performance` 报告前缀下仍能按 check 和用例分别归档，进入 `arceos` 历史后也不会合并成同一组指标。

**调用开销（`call`）**：`component_bench` 头后是三个有符号的每次调用净耗时（单位 `ns`），最后是 `COMPONENT_BENCH_OK`。`Call overhead (median, ns/call)` 表将 `component_minus_inline_median_ns_per_call`、`direct_minus_inline_median_ns_per_call`、`extra_abstraction_median_ns_per_call` 依次显示为 `Component - inline`、`Direct - inline` 和 `Component - direct`。

**动态加载（`load`）**：按固定顺序输出五个 `component_dynamic_load` 头（`format=elf64-aarch64`、正字节数、`rounds=31`）、按轮换顺序输出 155 条样本，再按固定模块顺序各输出三项中位数，最后仅一次 `COMPONENT_DYNAMIC_LOAD_OK`。样本示例：

```text
component_dynamic_sample module=ax-sched-rr round=1 load_us=123.456 init_us=0.001 us=123.457 unit=μs base=0x1000 entry=0x1abc relocations=3 ready=1
```

每条样本的基址和入口地址须非零，入口不得低于基址，重定位数须为正且 `ready=1`。耗时固定三位小数，`μ` 为 U+03BC。装载耗时与总耗时须为正，初始化允许为零。报告按整数纳秒逐条校验 `load_us + init_us = us`，并对以下三列**分别**取第 16 个顺序统计量（排序后的中位数），不将两个分段中位数相加来推算总耗时。

| 样本字段 | 中位数指标后缀 | 计时范围 |
| --- | --- | --- |
| `load_us` | `_dynamic_load_median_us` | 读取 ELF 到装载完成 |
| `init_us` | `_dynamic_init_median_us` | 初始化和首次功能验证 |
| `us` | `_dynamic_load_to_ready_median_us` | 从开始装载到就绪 |

依次使用 `ax_sched_rr`、`ax_timer_list`、`ax_memory_set`、`ax_io`、`ax_cpumask` 作为指标前缀，共 15 项，例如 `ax_sched_rr_dynamic_load_to_ready_median_us=196.583 μs`。`Dynamic loading (median, μs)` 表每个组件一行，列出 `ELF load`、`Init + check` 和加粗的总耗时 `To ready`。缺项（包括旧的四个模块日志）、重复、模块名错配（例如 `ax-net`）、顺序错误、分段和不符、单位混用、中位数不符、旧单模块日志或模拟镜像加载结果均不能生成有效报告。

**本地复核**：常规测量从仓库根目录运行 `cargo xtask benchmark --os arceos --test component-load` 或 `cargo xtask benchmark --os arceos --test component-call`，统一入口沿用清单中的单核板卡配置并保留原始协议输出。若需要在主机侧查看过滤后的摘要或只保留一份唯一日志，仍可使用底层 `tests/benchmarks/arceos/component-bench/run.sh board load` 或 `tests/benchmarks/arceos/component-bench/run.sh board call`；每次只能选一项，省略 `--raw` 时脚本用 `mktemp` 新建 `target/arceos-component-bench/board.<模式>.XXXXXXXX.log`，实时显示构建、板卡分配、U-Boot、内核、ArceOS 启动和诊断，只在终端隐藏基准机器记录、成功标记和样本。结束后脚本校验原始日志并打印本模式的摘要与路径。也可直接复核之前保存的日志（替换示例文件名）：

```bash
python3 tools/ci/ci_perf_report.py --summary --mode load --log target/arceos-component-bench/board.load.4Fh2xQ9a.log
python3 tools/ci/ci_perf_report.py --summary --mode call --log target/arceos-component-bench/board.call.F5q7Na2p.log
```

校验通过后才打印 `PASS`，数值固定三位小数。若 xtask、`tee`、终端过滤或日志校验失败，脚本输出失败原因、日志末尾 10 行和本次日志路径，保持非零退出码（优先保留 `cargo` 的退出码）。底层脚本加 `--raw` 仍可绕过本地过滤直接输出原始协议；常规 CI 和本地测量使用统一 `benchmark` 入口，不再以 `run.sh` 作为公开入口。

### 3.1 汇总结果

`benchmarks.yml` 的 `result` job 同时下载 `arceos-nightly-performance-*`、`axvisor-nightly-performance-*` 和 `starry-apps-nightly-performance-*` 三个报告前缀，把每个 check 的 Markdown 合并到 workflow summary，并检查 `plan` 与四个性能矩阵的结果。它不负责发布历史，也不替代矩阵 job 里的详细日志；失败检查的原始输出仍在对应 Actions job。

### 3.2 历史发布

`benchmark-updates` 只处理定时运行且 `plan` 与四个性能矩阵全部成功的本轮结果。`tools/ci/ci_perf_updates.py` 使用本轮计划逐来源核对 ArceOS、AxVisor 和 Starry，其中 Starry 合并 QEMU 与板卡两个矩阵。计划内的每个 check 都必须产出一个非空、有效的 JSON 报告，Starry 的每项指标还必须存在同名、同单位的 `linux/<name>` 对照。任一 check、JSON 或 `linux/` 对照缺失时，不分发 `benchmark-updates` artifact，也不触发 Pages 更新。校验通过后将三个来源分别写入 `arceos.json`、`axvisor.json` 和 `starry.json`，保留 30 天 artifact，并触发 `docs.yml` 携带 benchmark run ID、固定 revision 和 UTC 日期。

`ci_perf_pages.py` 按 `BENCHMARK_SOURCES` 分别读取三个来源的增量，兼容旧的双来源 artifact 和早期仅含 AxVisor 的历史数组。某个来源没有增量时保留它的原有历史，自身不按本轮计划逐项检查缺项。带 benchmark run ID 的派发如果找不到任何有效增量，或增量格式错误，构建失败，不发布部分合并结果。非严格的本地汇总与 Pages 读取历史兼容继续保留。ArceOS 使用 `SOURCE_TITLES` 中的 `arceos` 来源，组件基准与运行时内存用例写入同一来源，页面按用例分别展示。

`docs.yml` 是唯一 Pages publisher。`Prepare performance dashboard` 步骤只准备环境变量并调用 `tools/ci/ci_perf_pages.py`，该脚本通过 `actions/configure-pages` 的 `base_url` 读取线上 `benchmark/history.json`，并在脚本内复用 `ci_perf_dashboard.py` 的 `load_history`/`update_history` 合并增量。页面本身属于 Docusaurus 站点（`docs/src/pages/benchmark/`），由同一次 `yarn build` 生成，脚本只维护 `benchmark/history.json`，不再写出 `index.html`。history 存在时只使用 Pages 内容；仅当它返回 404 时，才一次性只读 `perf-data` 分支中的 `history.json` 作为 bootstrap。该 bootstrap 必须完整成功，普通文档发布才复制遗留 history；fetch 失败、文件缺失或为空都会阻止 Pages 部署。benchmark dispatch 还必须拿到线上或遗留 history 作为 seed，否则构建失败，避免空历史覆盖累计数据。随后脚本按原 schema 合并本次增量，并为新增条目记录产生它的 benchmark run ID，生成的 `history.json` 仍经现有 Pages artifact 与 deploy job 发布。线上读取使用 `Cache-Control: no-cache` 请求头和 cache-buster；线上读取的网络错误或非预期状态会阻止部署。首次 Pages 发布成功后，唯一持久历史是 Pages，`perf-data` 分支冻结且不再被任何 workflow 写入、推送或部署。

### 3.3 展示页面

`https://rcore-os.cn/tgoskits/benchmark` 是 Docusaurus 站点里的一个页面（`docs/src/pages/benchmark/index.js`），在浏览器里读取同目录的 `benchmark/history.json`，所以数据更新不需要改动页面代码。`docs/plugins/benchmark` 在构建后把页面同时发布到 `benchmark/index.html`，旧的目录地址 `/tgoskits/benchmark/` 也是同一份页面。

默认视图是跨来源的性能总览：每个来源一张卡片（最近一次构建、综合变化、状态计数），以及一张汇总全部用例的表格（指标数、综合变化、状态计数和近期趋势），按 `history.js` 的 `SOURCE_TITLES` 顺序分组。点击用例进入对应来源并只显示该用例。页面左侧固定一条层级树导航：第一级是总览、告警和各数据源（数据源随 `history.json` 自动出现，带构建次数）；点击某个数据源切换到它并紧接着展开它的分类（第二级），点击某个分类把内容筛选到该分类（URL 参数 `cat`）并紧接着展开它下面的用例（第三级），点击用例选中它并滚动到该用例区块，再点一次取消选中。整行可点击，带展开箭头（▸/▾），每级缩进 16px，不画连线，选中项高亮，默认展开当前所在路径；父节点带 `aria-expanded`，选中项带 `aria-current`，整棵树可用 Tab、Enter 和空格操作。点击已展开的数据源只折叠它、不取消选中；再次点击已选中的分类只折叠或展开它的用例。当前构建没有数据的分类不列出，已选中的分类始终保留并标注「该构建无数据」；当前构建未测量的用例默认不列出，勾选“包含当前构建未测量的历史指标”后才会出现。侧栏高度固定为视口高度减去导航栏高度并在内部滚动，右边框画在侧栏自身，因此页面内容很短时边框也通到窗口底部。顶部控制条只保留当前构建、趋势范围和视图。窄屏下导航栏收起成一个按钮，点开以抽屉形式显示。地址不带 `source` 参数时是总览，带 `source=axvisor` 之类的参数时直接进入该来源，带 `page=alerts` 时进入告警页。

告警页与总览、数据源并列，列出各来源中相对基线变化超过 5% 的指标：劣化超过 10% 为退化，劣化超过 5% 为关注，改善超过 5% 为改善，先按严重程度再按变化幅度排序。默认只显示全局最新构建日期当天的告警，并在页面上标明该日期；可以用时间范围快捷切换（最新一次构建、近 7 天、近 30 天、全部历史）或日期选择器查看历史，结果按构建日期倒序分组，每组可折叠，默认只展开最新一组。每条告警给出严重级别、数据源、用例、分组与指标名、当前值与基线值、带方向箭头的变化幅度、构建日期与序号以及链接到提交的修订短哈希；点击就地展开该指标最近 10 次构建的数值与基线、迷你趋势和「查看图表」按钮，点它切换到对应数据源、选中该用例并滚动到对应图表，找不到图表时落到用例区块。页面顶部按严重级别和数据源给出计数汇总，没有告警时显示空状态文案。数据层是 `docs/src/lib/benchmark/alerts.js` 的纯函数，页面用 `useMemo` 按所选范围计算一次，不在每次渲染时重算。

页面把指标名当作路径：首段是用例，末段是曲线，中间各段与单位确定分组。例如 `runtime-memory/pss/linux` 和 `runtime-memory/pss/arceos` 同属 `pss` 分组，但分别绘图。用例标题、分类和源码目录在 `docs/src/lib/benchmark/catalog.js` 维护；`docs/plugins/benchmark` 在构建时读取 `.github/ci/checks/benchmarks.toml`，提供每个用例对应的 check 与运行环境，`yarn test` 会校验目录、清单和仓库目录三者一致。未登记的用例仍会显示，只是没有标题和溯源信息。

对比规则：每条折线的基线是它在当前构建之前的最近 10 个有效数据点（不含当前这次）去掉一个最大值和一个最小值后的平均；有效点不足 10 个就有几个算几个，只有 1~2 个时不去极值直接求平均，没有有效点则没有基线；当前构建之前没有有效数据点的指标标为「新增」，不计入综合变化。相对基线劣化超过 10% 标为退化、超过 5% 标为关注，改善超过 5% 标为改善，其余视为持平。图上每条折线各画一条同色虚线基线，劣于基线的数据点标红。当前构建没有测量的指标默认隐藏，勾选“包含当前构建未测量的历史指标”后显示。

拆图规则：一个指标一张图。同一路径与单位下只要有不止一条折线，就每条折线单独成一张图，标题为「原分组标题 · 折线标题」，分组 id 为「指标路径 + 单位 + 折线标签」，便于以后把同一参数的不同系统放进同一张图；只有一条折线的分组保持原有 id 与标题。唯一的例外是同一负载的重复采样轮次，它们聚合成一条均值线加最小–最大带，由 `docs/src/lib/benchmark/catalog.js` 用例定义里的 `aggregate` 标记，目前只有正式 `task-switch-pmu/avg_cycles/index-0..29` 的 30 轮重复采样，旧 GPIO 序列不并入该聚合。组件不硬编码用例 id。用例定义里标记 `disabled` 的用例（目前是 tennis-yolo，CI check 已停用）不进入归一化后的数据，源页面、总览看板和 CSV 导出都不显示它。

单位换算：页面统一用标准单位显示，图表、表格、告警与 CSV 导出都用换算后的单位；换算表在 `catalog.js` 的 `UNIT_CONVERSIONS`。目前有三项：发布的速率 `MB/s` 换算成 `Gbps`（1 Gbps = 125 MB/s）；加速比 `x1000`（比值 ×1000）换算成比值本身 `×`；vCPU 负载的 `blocks/s` 换算成 `ops/s`（1 块 = 256 轮 × 3 次异或移位 = 768 次基本运算）。

若历史文件包含组件基准数据，页面分别绘制三项调用延迟（ns）和十五项动态加载耗时（μs，越低越好，包括 `ax-cpumask` 的三项）。仅将旧的 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns`（单位 `ns`）在读取时除以 1000，并入 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_us`。同一构建优先使用新记录；其余十四项不从旧数据推算，不展示模拟加载结果，也不换算调用延迟或其他纳秒指标。组件与运行时内存指标都写入 `arceos` 来源，并按各自用例分别展示。

跨系统对比：Starry/Linux 配对由同一次 check 中带 `linux/` 前缀的 Linux 指标和原始 Starry 指标并列生成，不写入手工常量。其他外部系统的固定参考值才画成横向实线（紫色，带数值标签和图例项），数值与来源写在 `catalog.js` 的 `COMPARISONS` 里；目前只有 rust-shyper 的任务调度与共享内存参考值。要新增外部参考，在 `COMPARISONS` 里加一条即可。

本地预览：在 `docs/` 执行 `yarn start`，并临时放一份 `history.json` 到 `docs/static/benchmark/`（不要提交）。
