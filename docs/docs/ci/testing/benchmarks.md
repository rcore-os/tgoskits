---
sidebar_position: 7
sidebar_label: "基准验证"
---

# 性能基准验证

TGOSKits 的三条日常验证入口分别承担应用 smoke、AxVisor 功能 nightly 和性能基准。`.github/workflows/starry-apps.yml` 只负责 Starry 应用 smoke、NixOS 与可选 Clippy，`.github/workflows/axvisor-nightly.yml` 只负责非性能 AxVisor nightly，`.github/workflows/benchmarks.yml` 负责所有来自 `.github/ci/checks/benchmarks.toml` 的性能 check。这样，某个性能组的板卡失败不会阻断另一个日常入口，也不会把性能检查混入应用或功能 nightly 的矩阵。

## 1. 所有者与调度

性能 check 的唯一定义位置是共享清单 `.github/ci/checks/benchmarks.toml`。`load_catalog()` 在文件名识别为 `benchmarks.toml` 时自动为每个 check 设置 `nightly_only` 与 `performance_report`，因此单项不再重复声明这两个字段；`group` 仍由每个 check 覆盖，用来选择矩阵和报告前缀。

主 CI 在 [Workspace 清单](https://github.com/rcore-os/tgoskits/blob/dev/.github/ci/checks/workspace.toml) 中登记 `benchmark-host-checks`。修改 `tools/axbuild/`、`tests/benchmarks/`、`apps/arceos/task-switch/` 或 `apps/arceos/component-bench/` 时，拉取请求会在 `ubuntu-base` 上执行以下检查。

- 在 AArch64 上交叉测试 `task-switch` 的数据转换。
- 检查 `block-rw-bench/rust` 的格式，运行 Clippy 和 `board_profiles` 测试。
- 关闭默认功能，运行 `arceos-component-bench` 装载器库测试。
- 显式指定 `apps/arceos/component-bench/module/Cargo.toml`，测试独立工作区的所有二进制目标。

各命令依次执行，任一失败都会使任务失败。宿主机检查不占用实体板卡，也不向性能矩阵提供构建产物。

### 1.1 三条入口

三条入口都使用 `cron` 和 `workflow_dispatch`，并各自维护独立的并发组。定时运行固定读取 `dev`，手动运行则测试派发时选择的 revision；只有定时运行会把结果发布到 `dev` 性能历史。下表说明工作流边界，具体命令仍以检查清单为准。

| 工作流 | 负责内容 | 规划入口 |
| --- | --- | --- |
| `starry-apps.yml` | 四架构应用 smoke、NixOS、可选完整 Clippy | `build_starry_apps_plan()` |
| `axvisor-nightly.yml` | `phase = "nightly"` 的 AxVisor 功能场景 | `build_axvisor_nightly_plan()` |
| `benchmarks.yml` | `benchmarks.toml` 中全部 ArceOS、AxVisor 与 Starry 性能 check | `build_benchmarks_plan()` |

`benchmarks.yml` 的 `plan` job 在定时运行读取 `dev`，手动运行固定触发该次派发的 revision，并把 `arceos_performance_matrix`、`axvisor_performance_matrix`、`starry_performance_matrix` 和 `starry_board_performance_matrix` 传给后续 caller。手动运行只验证指定 revision，不进入性能历史发布链路；定时运行固定以 `dev revision` 汇总结果，三个性能来源都更新同一份按来源索引的 Pages 历史。各性能任务在自己的 runner 上通过 `cargo xtask` 构建并运行当前版本的工具，四个矩阵均只依赖 `plan`。

### 1.2 基准调度

性能工作流按 UTC `40 21 * * *` 调度，对应北京时间次日 05:40；它与 Starry Apps 的 `0 18 * * *`、AxVisor Nightly 的 `20 19 * * *` 分开。该时间给 AxVisor 当前最长的 135 分钟板卡检查留出间隔，但 GitHub 调度延迟、runner 排队和实体板卡占用仍可能改变实际开始时间。

`benchmarks.yml` 的 workflow concurrency group 使用 `benchmarks-${{ github.ref }}` 且 `cancel-in-progress: false`。因此新事件不会取消正在运行的同一分支基准任务。结束后的 `benchmark-updates` job 只整理本次增量并 dispatch `docs.yml`；Pages 发布由 docs workflow 的 `docs-pages` 队列串行处理。

## 2. 清单与矩阵

统一清单只定义检查，不控制执行入口。`build_benchmarks_plan()` 通过 `BENCHMARK_GROUPS` 明确接受 `ArceOS`、`AxVisor` 与 `Starry Apps` 三组，遇到未知组会返回 `PlanError`，避免新增性能 check 被静默遗漏。

### 2.1 矩阵分组

`build_benchmarks_plan()` 在启用检查后按 `group` 和 `runs_on` 拆分矩阵。ArceOS 性能 check 进入单一 `arceos_performance_matrix`；AxVisor 性能 check 进入 `axvisor_performance_matrix`；Starry Apps 中不含 `board` 的行进入 `starry_performance_matrix`，含 `board` 的行进入 `starry_board_performance_matrix`。当前清单因此规划为 3 个 ArceOS（2 个板卡、1 个 QEMU）、3 个 AxVisor、6 个 Starry QEMU 和 4 个 Starry 板卡 check。

| `group` | 矩阵 | 运行环境 | 报告前缀 |
| --- | --- | --- | --- |
| `ArceOS` | `arceos_performance_matrix` | 板卡与 QCS 自托管 profile（组件板卡 + AArch64 QEMU） | `arceos-nightly-performance` |
| `AxVisor` | `axvisor_performance_matrix` | 板卡 profile | `axvisor-nightly-performance` |
| `Starry Apps` | `starry_performance_matrix` | QCS 自托管 profile | `starry-apps-nightly-performance` |
| `Starry Apps` | `starry_board_performance_matrix` | 板卡 profile | `starry-apps-nightly-performance` |

ArceOS 矩阵中的两个组件板卡 check 各自构建并运行一次 OrangePi 5 Plus 单核基准（`--smp 1`）。两者都使用 `board` profile、`resource_group = "orangepi-5-plus"` 和 `arceos-nightly-performance` 报告前缀。CI 显式传入 `--raw`，让 `reusable-command.log` 保留 `cargo xtask arceos board` 的板端原始协议行。

| Check ID | 命令 | 构建配置 / 板卡配置 |
| --- | --- | --- |
| `arceos-performance-component-load-orangepi-5-plus` | `apps/arceos/component-bench/run.sh board load --raw` | `build-aarch64-unknown-none-softfloat.toml` / `board-orangepi-5-plus.toml` |
| `arceos-performance-component-call-orangepi-5-plus` | `apps/arceos/component-bench/run.sh board call --raw` | `call-build.toml` / `call-board.toml` |

两套配置都在 `apps/arceos/component-bench/` 下，两条 check 以 `arceos-app-board` 注册各自的 `cases`；套件路由按最深路径匹配，各配置只对应所属 check，共享的 `run.sh` 对应两者。命中 `apps/arceos/component-bench` 的 PR 改动会保留在 CI 影响面统计中并进入套件路由；这些 check 只在基准工作流的定时或手动入口运行。`call` 启用 `call-only` feature，不构建动态模块。它对同一 `u64` 操作比较内联、直接调用和组件接口调用，预热后执行 31 轮，每条路径每轮 100,000 次；对每轮批耗时配对求差、折算到单次调用，再取中位数。

动态加载基准使用 `ax-sched-rr`、`ax-timer-list`、`ax-memory-set`、`ax-io` 和 `ax-cpumask` 五个独立编译的 AArch64 ELF。每轮各加载一次，第 r 轮从第 `(r-1) mod 5` 个模块开始（第一轮按上述顺序，第二轮从 `ax-timer-list` 开始，第三轮从 `ax-memory-set` 开始，第四轮从 `ax-io` 开始，第五轮从 `ax-cpumask` 开始，此后循环），共 31 轮、155 条样本。每次从读取内存中的 ELF 开始，先完成段装载、重定位、页权限设置和指令缓存同步，再执行初始化和首次功能验证。每次测量后卸载；固件传输、系统启动、物理磁盘 I/O 和卸载均不计时。

同一 `arceos_performance_matrix` 还包含 `arceos-performance-runtime-memory-aarch64`。三个 check 共用 `ArceOS` 组、矩阵和 `arceos-nightly-performance` 前缀，但每个 check 以 `${performance_artifact_prefix}-${check_id}` 独立上传报告与 JSON；组件指标使用 `component-bench/` 用例前缀，运行时内存指标使用 `runtime-memory/` 用例前缀，进入同一 `arceos` 历史后仍按用例分组。

Starry 板卡矩阵不设置额外的 `max_parallel` 限制，每个矩阵项使用独立的 concurrency group。`resource_group` 继续记录板卡资源类型，但不把同组矩阵项合并到同一个 GitHub 锁中；拥有多个相同标签的空闲板卡时，runner 池可以同时分发同组任务。板卡会话服务负责每个会话的资源分配和隔离。QEMU 矩阵保持并行；ArceOS 性能矩阵与 AxVisor 性能矩阵保持 `fail_fast: false`，一个场景失败不会取消其他性能用例。

AxVisor 板卡性能用例位于 `tests/benchmarks/axvisor`；`board_test_group_roots()` 将该目录纳入默认 `.` 组，因此 `--board` 和 `--test-case` 仍通过原入口选择用例。`vm_configs` 是宿主 initramfs 的打包输入，客户机启动资源由 `prepare_guest_payload()` 放到 `/guest/builtin`，不再嵌入宿主内核。无宿主块设备的 VCPU 用例直接保留内存根。

运行 Orange Pi 5 Plus 的 `ivshmem-benchmark` 测例前，部署方将同批 Linux `Image`、`ivshmem.ko`、`ivshmem-linux-bench` 与 Zephyr 镜像、DTB 从 tgosimages `orangepi.tar.xz` 安装到板端持久根分区 `/guest/ivshmem/benchmark/`。Linux 逐轮发出整块载荷，Zephyr 读完后原样回传，Linux 校验全部字节。`ci_perf_report.py` 将 Linux 发送与接收的速率写入 `ivshmem-roundtrip/` 序列。Linux 从 SD 卡根分区 `/dev/mmcblk0p2` 启动，DTB 由 AxVisor 生成。 [板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark)

`ivshmem-latency` 测量同一对客户机往返一条 48 字节探针消息的延迟。两侧在 MessageLanes 轮询 profile 下打开连接并用 `ivshmem_set_notify` 关闭门铃通知，此后不再写 BAR0 门铃、也不读事件状态寄存器，只靠轮询 BAR2 共享内存推进，所以一次往返不包含任何 MMIO 陷入；模式行与统计行都以 `notify=poll` 标注这一口径。与 `ivshmem-benchmark` 一样，两台客户机都从板端根文件系统启动：Linux 从 `/dev/mmcblk0p2` 启动并在板端 shell 里用 `sudo -n` 运行普通用户态程序 `/guest/ivshmem/latency/linux/ivshmem-linux-latency`，内核与 `ivshmem.ko` 沿用 `/guest/ivshmem/benchmark/linux/`，Zephyr 则加载 `/guest/ivshmem/latency/zephyr/zephyr.bin` 与 `zephyr.dtb`，没有 initramfs，也不从宿主内存加载镜像。程序内部仍以纳秒计时，统计行改为微秒并保留三位小数（`min_us`、`avg_us`、`p50_us`、`p95_us`、`p99_us`、`max_us`，小数部分就是原来的纳秒余数）；`ci_perf_report.py` 把明确 `notify=poll` 的微秒样本发布为 `ivshmem-latency/roundtrip/` 下的最小值、平均值与 p50/p95/p99/最大值六个序列，单位标注为 `us`，此前的 `*_ns` 纳秒旧日志继续按原单位解析为 `ns` 序列，报告按单位分小节（`IVSHMEM latency metrics (us)` 与 `(ns)`）列出，不与微秒数值混列。发布阶段只写入明确 `notify=poll` 的样本；`notify=doorbell` 与缺失通知模式（解析为 `notify=unknown`）的样本只保留在明细中并注明未发布原因，正式板测缺少有效 `poll` 结果时明确报错，其它 `notify` 取值作为异常样本忽略。宿主 `cargo xtask test` 已包含 Linux C ABI 契约（含 `ivshmem_set_notify`）与 Starry 对 `ivshmem_set_notify` 返回 `-EOPNOTSUPP` 的不支持契约检查。结果行只作为验收记录。 [板卡基准与镜像准备](https://github.com/rcore-os/tgoskits/tree/dev/tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-latency)

这两个板卡用例在性能清单中共用同一个 check `test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem`：清单中的单个 `[[check.suite]]` 使用 `board = "orangepi-5-plus"`，并以 `cases` 同时登记 `board-orangepi-5-plus/ivshmem-benchmark` 与 `board-orangepi-5-plus/ivshmem-latency`；命令在 `--board orangepi-5-plus` 下用一次 `--test-case ivshmem-benchmark,ivshmem-latency` 顺序运行两个用例，但每个用例会各自申请独立的板卡会话，可能分配到不同物理板；同一个 check 与 `resource_group` 只表示板卡类型相同，不保证同一次上板、同一会话或同一块物理板。报告不按 check 归类：`ci_perf_report.py` 仍按日志里的 `AXVISOR_IVSHMEM_BENCH_MODE=roundtrip` 写入 `ivshmem-roundtrip/`，并仅将明确 `notify=poll` 的延迟统计行发布到 `ivshmem-latency/` 正式序列（`doorbell`/`unknown` 只入明细，正式板测缺少有效 `poll` 时报错）；展示平台按两个用例各自的 `suite` 来源验证与 `source` 目录分别展示，且都归到 `board:orangepi-5-plus` 环境，所以合并不会改变历史序列的归属。

OrangePi 网络吞吐检查选择 `benchmark/network-throughput` 并显式传入 `--board-config board-orangepi-5-plus.toml`，避免应用同时提供 OrangePi 与 AKA 配置时无法确定配置文件。`tests/benchmarks/starry/network-throughput/network-bench.sh` 使用 ostool-server 专用 3000 端口的 HTTP 上传、下载和终态查询接口；每条流只有在 `completed` 且客户端与服务端字节数一致时才计入结果。`STARRY_NETWORK_BENCH_RESULT` 经报告器保存为 `network-throughput/<case>/<direction>`，与原 iperf3 指标分别保留历史。

### 2.2 ArceOS 运行时内存

`arceos-performance-runtime-memory-aarch64` 在 `qcs` 上执行 `bash tests/benchmarks/arceos/runtime-memory/benchmark.sh`。清单中的 `arceos-benchmark-qemu` suite 指定 `arch = "aarch64"` 和 `cases = ["runtime-memory"]`。脚本在相同的 QEMU 配置下分别运行 Linux 和 ArceOS 上的同一份常驻负载，读取宿主 QEMU 进程的 `Pss`，不是直接测量内核占用。

正式测量对每端取 5 轮稳态 PSS 均值的中位数。`run.py` 用未舍入的数值判断 ArceOS 相对 Linux 的降幅是否至少为 15%。只有正式通过后，脚本才输出 `ARCEOS_RUNTIME_MEMORY_RESULT`，由 `ci_perf_report.py` 提取三项指标。失败或本地 `--smoke` 自检不产生可发布的测量结果。

| 历史指标 | 含义 | 单位 | 趋势方向 |
| --- | --- | --- | --- |
| `runtime-memory/pss/linux` | Linux 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/pss/arceos` | ArceOS 端稳态 PSS | MiB | 越低越好 |
| `runtime-memory/reduction` | `100 × (Linux PSS − ArceOS PSS) / Linux PSS` | % | 越高越好 |

看板的 `source=arceos` 页面在“内存”分类下展示三条独立趋势。降幅本身比较的是同一次测量的两个系统，而看板告警比较的是每一项指标与其自身的历史基线；告警阈值不会替代正式测量的通过条件。

### 2.3 数据流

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

**本地复核**：从仓库根目录运行 `apps/arceos/component-bench/run.sh board load` 或 `apps/arceos/component-bench/run.sh board call`。每次只能选一项；缺少模式或模式未知时只提示用法并以非零状态退出。省略 `--raw` 时，脚本用 `mktemp` 新建唯一日志 `target/arceos-component-bench/board.<模式>.XXXXXXXX.log`，实时显示构建、板卡分配、U-Boot、内核、ArceOS 启动和诊断，只在终端隐藏基准机器记录、成功标记和样本。结束后脚本校验原始日志并打印本模式的摘要与路径。也可直接复核之前保存的日志（替换示例文件名）：

```bash
python3 tools/ci/ci_perf_report.py --summary --mode load --log target/arceos-component-bench/board.load.4Fh2xQ9a.log
python3 tools/ci/ci_perf_report.py --summary --mode call --log target/arceos-component-bench/board.call.F5q7Na2p.log
```

校验通过后才打印 `PASS`，数值固定三位小数。若 xtask、`tee`、终端过滤或日志校验失败，脚本输出失败原因、日志末尾 10 行和本次日志路径，保持非零退出码（优先保留 `cargo` 的退出码）。CI 使用 `--raw`，不走本地过滤与摘要路径。

### 3.1 汇总结果

`benchmarks.yml` 的 `result` job 同时下载 `arceos-nightly-performance-*`、`axvisor-nightly-performance-*` 和 `starry-apps-nightly-performance-*` 三个报告前缀，把每个 check 的 Markdown 合并到 workflow summary，并检查 `plan` 与四个性能矩阵的结果。它不负责发布历史，也不替代矩阵 job 里的详细日志；失败检查的原始输出仍在对应 Actions job。

### 3.2 历史发布

`benchmark-updates` 由 `tools/ci/ci_perf_updates.py` 将各来源的非空指标数组分别写入 `arceos.json`、`axvisor.json` 和 `starry.json`；ArceOS 目录包含组件与运行时内存各 check 的 JSON，指标名仍保留对应用例前缀。定时工作流在上传前额外检查 `arceos.json` 非空；如果 ArceOS 报告缺失或没有指标，即使其他来源有数据，也不会上传增量或触发发布。收集成功后，job 上传保留 30 天的 `benchmark-updates` artifact，为 docs-pages 排队或短暂部署故障保留恢复窗口，并执行 `gh workflow run docs.yml --ref dev`，携带 benchmark run ID、固定 revision 和 UTC 日期。

`ci_perf_pages.py` 按 `BENCHMARK_SOURCES` 读取三个来源的增量，兼容旧的双来源 artifact 和早期仅含 AxVisor 的历史数组。某个来源没有增量时保留它的原有历史；带 benchmark run ID 的派发如果找不到任何有效增量，或增量格式错误，构建失败，不发布部分合并结果。ArceOS 使用 `SOURCE_TITLES` 中的 `arceos` 来源，组件基准与运行时内存用例写入同一来源，页面按用例分别展示。

`docs.yml` 是唯一 Pages publisher。`Prepare performance dashboard` 步骤只准备环境变量并调用 `tools/ci/ci_perf_pages.py`，该脚本通过 `actions/configure-pages` 的 `base_url` 读取线上 `benchmark/history.json`，并在脚本内复用 `ci_perf_dashboard.py` 的 `load_history`/`update_history` 合并增量。页面本身属于 Docusaurus 站点（`docs/src/pages/benchmark/`），由同一次 `yarn build` 生成，脚本只维护 `benchmark/history.json`，不再写出 `index.html`。history 存在时只使用 Pages 内容；仅当它返回 404 时，才一次性只读 `perf-data` 分支中的 `history.json` 作为 bootstrap。该 bootstrap 必须完整成功，普通文档发布才复制遗留 history；fetch 失败、文件缺失或为空都会阻止 Pages 部署。benchmark dispatch 还必须拿到线上或遗留 history 作为 seed，否则构建失败，避免空历史覆盖累计数据。随后脚本按原 schema 合并本次增量，并为新增条目记录产生它的 benchmark run ID，生成的 `history.json` 仍经现有 Pages artifact 与 deploy job 发布。线上读取使用 `Cache-Control: no-cache` 请求头和 cache-buster；线上读取的网络错误或非预期状态会阻止部署。首次 Pages 发布成功后，唯一持久历史是 Pages，`perf-data` 分支冻结且不再被任何 workflow 写入、推送或部署。

### 3.3 展示页面

`https://rcore-os.cn/tgoskits/benchmark` 是 Docusaurus 站点里的一个页面（`docs/src/pages/benchmark/index.js`），在浏览器里读取同目录的 `benchmark/history.json`，所以数据更新不需要改动页面代码。`docs/plugins/benchmark` 在构建后把页面同时发布到 `benchmark/index.html`，旧的目录地址 `/tgoskits/benchmark/` 也是同一份页面。

默认视图是跨来源的性能总览：每个来源一张卡片（最近一次构建、综合变化、状态计数），以及一张汇总全部用例的表格（指标数、综合变化、状态计数和近期趋势），按 `history.js` 的 `SOURCE_TITLES` 顺序分组。点击用例进入对应来源并只显示该用例。页面左侧固定一条层级树导航：第一级是总览、告警和各数据源（数据源随 `history.json` 自动出现，带构建次数）；点击某个数据源切换到它并紧接着展开它的分类（第二级），点击某个分类把内容筛选到该分类（URL 参数 `cat`）并紧接着展开它下面的用例（第三级），点击用例选中它并滚动到该用例区块，再点一次取消选中。整行可点击，带展开箭头（▸/▾），每级缩进 16px，不画连线，选中项高亮，默认展开当前所在路径；父节点带 `aria-expanded`，选中项带 `aria-current`，整棵树可用 Tab、Enter 和空格操作。点击已展开的数据源只折叠它、不取消选中；再次点击已选中的分类只折叠或展开它的用例。当前构建没有数据的分类不列出，已选中的分类始终保留并标注「该构建无数据」；当前构建未测量的用例默认不列出，勾选“包含当前构建未测量的历史指标”后才会出现。侧栏高度固定为视口高度减去导航栏高度并在内部滚动，右边框画在侧栏自身，因此页面内容很短时边框也通到窗口底部。顶部控制条只保留当前构建、趋势范围和视图。窄屏下导航栏收起成一个按钮，点开以抽屉形式显示。地址不带 `source` 参数时是总览，带 `source=axvisor` 之类的参数时直接进入该来源，带 `page=alerts` 时进入告警页。

告警页与总览、数据源并列，列出各来源中相对基线变化超过 5% 的指标：劣化超过 10% 为退化，劣化超过 5% 为关注，改善超过 5% 为改善，先按严重程度再按变化幅度排序。默认只显示全局最新构建日期当天的告警，并在页面上标明该日期；可以用时间范围快捷切换（最新一次构建、近 7 天、近 30 天、全部历史）或日期选择器查看历史，结果按构建日期倒序分组，每组可折叠，默认只展开最新一组。每条告警给出严重级别、数据源、用例、分组与指标名、当前值与基线值、带方向箭头的变化幅度、构建日期与序号以及链接到提交的修订短哈希；点击就地展开该指标最近 10 次构建的数值与基线、迷你趋势和「查看图表」按钮，点它切换到对应数据源、选中该用例并滚动到对应图表，找不到图表时落到用例区块。页面顶部按严重级别和数据源给出计数汇总，没有告警时显示空状态文案。数据层是 `docs/src/lib/benchmark/alerts.js` 的纯函数，页面用 `useMemo` 按所选范围计算一次，不在每次渲染时重算。

页面把指标名当作路径：首段是用例，末段是曲线，中间各段与单位确定分组。例如 `runtime-memory/pss/linux` 和 `runtime-memory/pss/arceos` 同属 `pss` 分组，但分别绘图。用例标题、分类和源码目录在 `docs/src/lib/benchmark/catalog.js` 维护；`docs/plugins/benchmark` 在构建时读取 `.github/ci/checks/benchmarks.toml`，提供每个用例对应的 check 与运行环境，`yarn test` 会校验目录、清单和仓库目录三者一致。未登记的用例仍会显示，只是没有标题和溯源信息。

对比规则：每条折线的基线是它在当前构建之前的最近 10 个有效数据点（不含当前这次）去掉一个最大值和一个最小值后的平均；有效点不足 10 个就有几个算几个，只有 1~2 个时不去极值直接求平均，没有有效点则没有基线；当前构建之前没有有效数据点的指标标为「新增」，不计入综合变化。相对基线劣化超过 10% 标为退化、超过 5% 标为关注，改善超过 5% 标为改善，其余视为持平。图上每条折线各画一条同色虚线基线，劣于基线的数据点标红。当前构建没有测量的指标默认隐藏，勾选“包含当前构建未测量的历史指标”后显示。

拆图规则：一个指标一张图。同一路径与单位下只要有不止一条折线，就每条折线单独成一张图，标题为「原分组标题 · 折线标题」，分组 id 为「指标路径 + 单位 + 折线标签」，便于以后把同一参数的不同系统放进同一张图；只有一条折线的分组保持原有 id 与标题。唯一的例外是同一负载的重复采样轮次，它们聚合成一条均值线加最小–最大带，由 `docs/src/lib/benchmark/catalog.js` 用例定义里的 `aggregate` 标记，目前只有 task-switch（index-0..29 共 30 轮重复采样）。组件不硬编码用例 id。用例定义里标记 `disabled` 的用例（目前是 tennis-yolo，CI check 已停用）不进入归一化后的数据，源页面、总览看板和 CSV 导出都不显示它。

单位换算：页面统一用标准单位显示，图表、表格、告警与 CSV 导出都用换算后的单位；换算表在 `catalog.js` 的 `UNIT_CONVERSIONS`。目前有三项：发布的速率 `MB/s` 换算成 `Gbps`（1 Gbps = 125 MB/s）；加速比 `x1000`（比值 ×1000）换算成比值本身 `×`；vCPU 负载的 `blocks/s` 换算成 `ops/s`（1 块 = 256 轮 × 3 次异或移位 = 768 次基本运算）。

若历史文件包含组件基准数据，页面分别绘制三项调用延迟（ns）和十五项动态加载耗时（μs，越低越好，包括 `ax-cpumask` 的三项）。仅将旧的 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_ns`（单位 `ns`）在读取时除以 1000，并入 `component-bench/ax_sched_rr_dynamic_load_to_ready_median_us`。同一构建优先使用新记录；其余十四项不从旧数据推算，不展示模拟加载结果，也不换算调用延迟或其他纳秒指标。组件与运行时内存指标都写入 `arceos` 来源，并按各自用例分别展示。

跨系统对比：其他系统对同一参数的测量结果画成图里的一条横向实线（紫色，带数值标签和图例项），数值与来源写在 `catalog.js` 的 `COMPARISONS` 里。目前只有 rust-shyper：任务调度的 10 组最大切换开销平均值 256 cycles，以及共享内存读写在 256KiB / 512KiB / 1MiB / 10MiB 四档下的平均速率（写对应 `send`、读对应 `receive`）。要新增系统或参数，在 `COMPARISONS` 里加一条即可。

本地预览：在 `docs/` 执行 `yarn start`，并临时放一份 `history.json` 到 `docs/static/benchmark/`（不要提交）。
