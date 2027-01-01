# Orange Pi task-switch 调度切换基准

本用例在 Orange Pi 5 Plus 上以固定到 RK3588 `cpu@400` 的单个 vCPU 运行 ArceOS 虚拟化客户机，测量 FIFO(80) 两个任务之间 `yield` 往返的 PMU 周期与 `rdtsc` 开销。正式运行执行 500,000 次 `spawn` 与 30 轮、每轮 10,000,000 次切换。客户机在 EL1 完成测量、换算和输出，宿主侧由 `axvm` 的 `task_switch` axtest 验证完整结果。

## 1. 定位与分工

本用例只在实体 Orange Pi 5 Plus 的 AxVisor 虚拟化客户机路径上采集 FIFO 切换开销，与 QEMU 快速回归和历史 GPIO 手工诊断分别维护口径。

### 1.1 与 QEMU 调度延迟基准的关系

`tests/benchmarks/arceos/scheduler-latency-bench` 在 x86_64 QEMU 中用 `std::time::Instant` 测量同类 FIFO(80) `yield` 往返与 `spawn` 开销，适合快速回归。本用例在实体 Orange Pi 5 Plus 上使用 PMU 周期和 `rdtsc` 取证，覆盖 QEMU 无法观察的实板路径。两者的证据互补，不能互相替代。

### 1.2 平台与权限前提

正式客户机只支持 AArch64 RK3588 `cpu@400`（Cortex-A76）上固定单 vCPU 并绑定物理 CPU `@0x400` 的部署，不能当作通用 ARMv8 配置。`PMCCNTR_EL0` 等 PMU 寄存器能否读取仍取决于板卡启动环境是否放开 MDCR_EL2 的 PMU trap，EL1 客户机无法自行解除 trap，仓库也不写入 MDCR_EL2。运行中触发 PMU trap 会使正式用例失败，不会接受零值或无效读数。

正式配置不访问 GPIO3_C6，也不启用设备直通，客户机保持虚拟化，VM 生命周期不持有需要确认 DMA 停止的直通设备。

## 2. 正式测量与判定

正式测量保留原有工作量和计时通路，并移除 GPIO 访问。客户机执行 500,000 次 `spawn` 测量，并完成 30 轮、每轮 10,000,000 次 `yield` 往返；每个有效轮次输出包含 `avg_cycles`、`min_cycles` 和 `max_cycles` 的汇总。

### 2.1 成功条件

正式运行必须处于 `TASK_SWITCH_PROFILE=pmu`，并等待完整宿主 ktest 成功。客户机需输出每轮 `AXVISOR_TASK_SWITCH_GROUP_SUMMARY` 和最终 `TASK_SWITCH_SUMMARY`，宿主 ktest 需完成并输出 `AXTEST_SUITE_OK`。缺少轮次、零值或坏值、超时、客户机提前结束或宿主未完成都视为失败，只有客户机摘要不能代替完整宿主成功。

### 2.2 指标与历史口径

每个有效轮次由 `tools/ci/ci_perf_report.py` 记录为 `task-switch-pmu/avg_cycles/index-<n>`，其中 `index` 为 0 到 29。`AXTEST_SUITE_OK` 只证明完整测量完成，不是性能达标；既有平均切换目标仍按 `avg_cycles < 800` 解释，逐轮 `max_cycles` 需要单独报告。旧 GPIO 路径的数据保留在原 `task-switch/avg_cycles/index-<n>` 历史序列，不与 `task-switch-pmu/` 合并，也不能用旧路径结果补齐正式序列。

## 3. 运行与诊断

正式测量与历史诊断使用不同配置目录。正式入口只使用 `pmu/`；原 root 直通和 `latency/` 仅保留为手工诊断，不能转化为正式指标。

### 3.1 正式入口

从仓库根目录执行统一入口：

```bash
cargo xtask benchmark --os axvisor --test task-switch
```

该命令固定使用 Orange Pi 5 Plus 板卡配置和 `tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/pmu/` 下的 `host.toml`、`run.toml`、`guest-builds.toml`、`guest-build.toml`、`vm.toml`，不接受 `--board-config` 或 `--board-type` 覆盖。它继续由同一个 `axvm` `task_switch` axtest 执行完整宿主 ktest，要求 `TASK_SWITCH_PROFILE=pmu` 且最终输出 `AXTEST_SUITE_OK`，缺少任一条件都不能作为正式结果。

### 3.2 手工诊断

根目录下的 `board-orangepi-5-plus.toml`、`build-aarch64-unknown-none-softfloat.toml`、`guest-build.toml`、`guest-builds.toml` 与 `task-switch.toml` 是原 GPIO3_C6 设备直通路径，仅保留作手工诊断。该路径使用 `guest_type = "passthrough"` 映射物理设备；客户机完成测量后无法确认直通资源已停止 DMA，宿主销毁必然失败。即使客户机输出成功摘要，也不能算正式有效测量，不得关闭清理门禁或把旧路径表述为通过。旧 GPIO 测量背景见[任务切换测量契约](../../../../../docs/design/task-switch-measurement.md)，该历史口径不替代本文的正式 PMU 边界。

继续排查该路径时可运行底层 `ktest board`：

```bash
cargo xtask ktest board -p axvm --test task_switch -b orangepi-5-plus \
  --config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/build-aarch64-unknown-none-softfloat.toml \
  --board-config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/board-orangepi-5-plus.toml
```

该手工路径的 `BENCHER_GPIO_FAILED`、`BENCHER_MEASUREMENT_FAILED` 与 `TASK_SWITCH_SUMMARY` 只用于排查 GPIO 或读数和聚合结果，不能抵消宿主销毁失败。

`latency/` 同样保留为手工诊断配置，用于短窗口周期 tick 暂停复现，不进入正式 `benchmark`。先把配置复制到临时目录 `$pause_config`：

```bash
bench=tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch
mkdir -p target
pause_config=$(mktemp -d target/task-switch-paused.XXXXXX)
cp "$bench"/latency/*.toml "$pause_config/"
```

在 `"$pause_config/guest-build.toml"` 中启用暂停 feature，并设置 10 ms 的客户机周期。以下字段覆盖原值，其余字段沿用复制后的配置。客户机仍使用单 vCPU 和原有绑核，宿主周期由 `host.toml` 独立设置。

```toml
features = ["bench-pause-scheduler-tick"]
max_cpu_num = 1

[runtime]
scheduler_tick_ms = 10
nohz_full = ""
```

`bench-pause-scheduler-tick` 包含 `task-switch-latency`。每轮在两个 FIFO 任务就绪后由 `bench_switch()` 调用 `with_scheduler_tick_paused()`，将周期 tick 从本地时钟事件的期限中移除。一次性期限仍正常触发，循环退出后恢复原 tick 节奏。日志 `TASK_SWITCH_WINDOW_IRQS` 记录采样窗口内客户机处理的周期 tick（`periodic`）和进入调度服务的计时器事件（`timer`）。周期 tick 非零会使测试失败。取消该 feature 即可恢复原有配置行为。

客户机构建、AxVisor 宿主构建与虚拟机描述分别放在同一目录的三个配置文件中。`guest-build.toml` 描述客户机包名、目标与能力：`package = "task-switch"`、`target = "aarch64-unknown-none-softfloat"`、`features = ["bench-fifo-policy"]` 与 `max_cpu_num = 1`；根级 `rustflags` 数组追加 `target-cpu=cortex-a76`、禁用 NEON 和 `--max-store-memcpy=16`，stack protector 由 axbuild 自动生成。soft-float ABI 与 `-neon` 保留，严格对齐由共享 AArch64 目标 JSON 提供，不重复传入会触发 unstable warning 的 `+strict-align`。短复制内联策略遵循[短复制内联设计](../../../../../docs/design/aarch64-inline-copy.md)，在此仅作为该 A76 客户机的专属配置，不修改全局默认值。`guest-builds.toml` 通过 `arceos_build_configs = ["guest-build.toml"]` 让宿主构建前先构建客户机。`build-aarch64-unknown-none-softfloat.toml` 只保留宿主运行确实需要的 `ax-driver/rockchip-sdhci` 与 `fs`，并继续声明 `vm_configs`；`task-switch.toml` 则固定 `guest_type = "passthrough"`、`cpu_num = 1` 与 `phys_cpu_ids = [0x400]`。

根级数组不会主动遮蔽生成的 target rustflags，因此 `[env] DWARF = "y"` 可启用调试信息与帧指针，`BACKTRACE = "y"` 只启用帧指针。不要再使用整体替换来源的 `[env] RUSTFLAGS`；显式环境覆盖的兼容语义见 [构建参数追加契约](../../../../../docs/design/axbuild-rustflags.md)。

客户机的 FIFO 作用域由 `bench-fifo-policy` 控制：`main()` 在 `rdtsc`/`spawn` 之后调用 `configure_current_task_for_switch_bench()` 把主任务移入 FIFO(80)，`spawn_switch_peer()` 以同一策略创建 peer，运行时全局默认策略保持 Fair。宿主侧 vCPU 宿主任务的策略不再靠宿主 feature 选择，而是随 `axvm::VmCreatePlan` 一起提交：`axvm::VmManager::create()` 接收整份计划，控制任务用其中的 `vcpu_schedule_policy` 为每个 vCPU 宿主任务安装同一策略，`VmHandle::start()` 与 `VmHandle::reset()` 产生的每次运行都复用该策略；`axvm::SchedulePolicy` 与 `axvm::RtPriority` 仍是公共类型，本用例不再需要 `bench-fifo-vcpu-policy` 这类基准专用特性。

### 3.2 标准命令

本地与持续集成共用标准入口：只构建客户机时执行 `cargo xtask arceos build --config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/guest-build.toml`，只构建宿主时执行 `cargo xtask axvisor build --config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/build-aarch64-unknown-none-softfloat.toml`。需要实体板卡与已配置板卡服务时执行：

```bash
cargo xtask ktest board -p axvm --test task_switch -b orangepi-5-plus \
  --config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/build-aarch64-unknown-none-softfloat.toml \
  --board-config tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/board-orangepi-5-plus.toml
```

运行采样窗口停 tick 版时，使用上一节复制的宿主构建配置和板卡运行配置。`xtask` 会读取 `run.toml` 同目录的 `guest-builds.toml`，从而构建刚才修改的客户机。

```bash
cargo xtask ktest board -p axvm --test task_switch -b orangepi-5-plus \
  --config "$pause_config/host.toml" \
  --board-config "$pause_config/run.toml"
```

检查板卡日志，三轮采样各应输出一行 `TASK_SWITCH_WINDOW_IRQS periodic=0 timer=...` 并最终出现 `AXTEST_SUITE_OK`；缺少任一轮窗口日志即表示复现失败。该配置仍引用原 root 直通资产，受同样的 DMA 清理限制，不能转为正式 PMU 指标。纯算术换算可单独用 `cargo xtask cross-test --arch aarch64 -p task-switch --no-default-features` 检查，该命令不运行板测。原 GPIO3_C6 信号与仪器成本只属于手工诊断口径，不得混入 `task-switch-pmu` 或据此改写正式历史。

## 4. 目录布局与用例发现

性能测例已由已合入的 PR2504 统一到 `tests/benchmarks/` 下。AxVisor 板卡用例发现逻辑除 `tests/system/axvisor/<group>` 与 `apps/axvisor/<group>` 外，还在 `normal` 组下搜索 `tests/benchmarks/axvisor`；`tests/benchmarks/axvisor` 承载真实板卡性能用例，仍留在 `tests/benchmarks/` 而不迁移到 `tests/system` 或 `apps`。本用例因此位于：

```text
tests/benchmarks/axvisor/board-orangepi-5-plus/task-switch/
├── README.md
├── pmu/
│   ├── host.toml
│   ├── run.toml
│   ├── guest-builds.toml
│   ├── guest-build.toml
│   └── vm.toml
├── latency/                                  # 手工诊断：周期 tick 暂停
├── board-orangepi-5-plus.toml                # 手工诊断：root 直通/GPIO
├── build-aarch64-unknown-none-softfloat.toml # 手工诊断
├── guest-build.toml                          # 手工诊断
├── guest-builds.toml                         # 手工诊断
└── task-switch.toml                          # 手工诊断
```

`test board` 的默认 `.` 组仍搜索 `test-suit/axvisor` 与 `tests/benchmarks/axvisor`，`discovery.rs::CaseSource` 将应用与测试分开。正式性能测量使用 `cargo xtask benchmark --os axvisor --test task-switch` 和 `pmu/` 配置；`.github/ci/checks/benchmarks.toml` 继续以 `ktest-board` 登记 `package`、`test`、`board` 与配置路径，规划器据此校验并路由改动。root 直通 GPIO 与 `latency/` 只保留为手工诊断，不进入正式报告，不能把旧路径成功摘要写成 `task-switch-pmu` 结果。
