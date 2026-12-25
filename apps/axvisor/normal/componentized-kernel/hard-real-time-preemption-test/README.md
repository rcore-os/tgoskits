# 硬实时任务抢占延迟、响应时间抖动与中断入口延迟测试

本测例在 `BallPick-Robot-Real` 上同时启动 Linux 和 Zephyr 两个客户机。Linux 在物理 CPU1 上持续运行 `cyclictest`，Zephyr 在物理 CPU2 上运行低优先级计算任务和高优先级任务。Zephyr 的定时器到期处理函数释放高优先级任务，高优先级任务恢复运行后抢占低优先级任务，完成固定工作后进入下一轮等待。

测例支持三项内部计时指标，可单独执行一项，也可合并执行抢占延迟与响应时间抖动：

- **抢占延迟**：从定时器到期处理函数释放高优先级任务之前的计数器读数，到高优先级任务开始执行后第一处计数器读数之间的时间；验收指标为不超过 50 μs。GPIO3_A0 输出硬件测量波形，连接物理 31 脚，30 脚接地，示波器数据由验收人员采集。
- **响应时间抖动**：从同一个释放时刻到高优先级任务完成固定工作之后的计数器读数之间的响应时间波动；验收指标为抖动不超过 20 μs。仅使用 Zephyr 内部 `CNTVCT_EL0` 统计，不使用示波器，也不依赖 GPIO 波形判定。
- **中断入口延迟**：从 ARM 通用定时器 `CNTV` 比较值到期（`CNTV_CVAL_EL0` 到期时刻）到 Zephyr 定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数之间的时间；验收指标为不超过 20 μs。仅使用内部计数器统计，不使用示波器和 GPIO。

每轮采集 10000 次，共采集 3 轮，总计 30000 次。每轮结束后通过串口输出该轮的 `ROUND` 结果，全部轮次结束后输出 `SUMMARY` 汇总结果；输出中不包含阈值和 PASS/FAIL 判定。

## 1. 测试边界

### 抢占延迟与响应时间抖动

计时起点是定时器到期处理函数中释放高优先级任务之前的计数器读数。随后 GPIO3_A0 拉高并调用 `k_sem_give()`。高优先级任务被调度后，第一处计数器读数作为入口时刻，随后 GPIO3_A0 拉低；然后执行固定工作，完成后读取完成时刻。

- 抢占延迟 `L = 任务入口读数 − 释放前读数`。软件测量值是释放操作到高优先级任务第一处测量指令之间的时间。GPIO 写入和总线传输存在固定延迟，因此软件计时值与示波器脉宽用于分别判定，不要求逐点相等。
- 响应时间 `R = 任务完成读数 − 释放前读数`，其中包含高优先级任务入口后的固定工作和 GPIO 拉低写入的固定开销。固定工作为固定次数的无分支依赖整数计算（`WORKLOAD_ITERATIONS=4096`），每次结果与预先计算值比较，不一致时计入 `work_errors`；固定工作不使用外设、日志、睡眠或动态内存。
- 每轮和全部样本统计响应时间的最小值和最大值，并计算 `jitter_us = max(R) − min(R)`；统计量先按原始计数器 ticks 计算，再换算为微秒并显示两位小数。

示波器单通道观察 GPIO3_A0 的高电平脉宽。上升沿表示释放高优先级任务，下降沿表示高优先级任务开始执行，高电平脉宽对应抢占响应区间。周期只用于确认定时器触发间隔，不作为延迟结果。响应时间抖动测试不需要示波器，只读取 Zephyr 内部统计结果。

### 中断入口延迟

中断入口延迟测试使用 Zephyr 当前系统定时器使用的 ARM 通用定时器虚拟定时器 `CNTV`（GIC PPI INTID 27）：

- `T0`：定时器比较值到期时刻，即 `CNTV_CVAL_EL0` 保存的到期比较值；
- `T1`：Zephyr 定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数；
- 指标：`irq_latency = T1 − T0`，只测到处理程序开始执行，不包含处理程序后续执行时间。

测例通过 Zephyr 动态中断表临时包装系统定时器中断入口：入口读取 `CNTVCT_EL0` 和 `CNTV_CVAL_EL0`，记录延迟后立即调用原有的 `arm_arch_timer_compare_isr()`，保证系统时钟、调度和 `k_timer` 继续正常工作。测试结束后恢复原中断表项。该测量值包含 Zephyr 异常向量、GIC/vGIC 和 AxVisor 虚拟定时器投递路径；在当前独占 vCPU + GICv3 配置下走硬件辅助定时器投递，不包含软件 vGIC 定时器注入的额外维护退出，也不包含中断处理程序后续执行时间。该测试不需要 GPIO 和示波器。

在硬件辅助投递路径中，AxVisor 对本地定时器 PPI 使用硬件 list register 映射；本地定时器 PPI 退出时若确认客户机虚拟定时器 PPI 已置起、当前不需要重新调度且调用方允许重入，会通过 `run_with_reentry` 立即再次进入客户机，而不先返回外层退出处理循环。客户机同步退出、非定时器中断或需要重新调度时，返回外层完整退出处理流程。基准分支的每次客户机进入与退出仍执行完整的 vGIC CPU interface load/save/refill/fold 事务；保留已加载 vGIC CPU interface、在空 LR 通道中原地重装并跳过每 tick 完整事务的快速重入循环属于后续 AxVisor 内核优化，不在本测例范围内，因此当前 `run_irq_latency_test` 结果是对照该优化前的基线。

Linux 与 Zephyr 使用不同物理 CPU，Linux 的持续负载用于观察另一个客户机运行时的系统环境。CPU1 和 CPU2 的绑定由 `linux.toml` 和 `zephyr.toml` 中的物理 CPU 亲和性配置确定；Zephyr 客户机的设备树由 AxVisor 根据主机 FDT 和 VM 配置生成。

为保证实时测试路径和减少宿主调度干扰，宿主构建配置通过 `[runtime] exclusive_cpu_pool = "2"` 将逻辑 CPU2 纳入独占池，`zephyr.toml` 通过 `[base] exclusive_vcpus = [0]` 为 Zephyr vCPU 申请 CPU2 的独占租约。AArch64 + GICv3 下该配置使 AxVisor 对定时器 PPI 使用硬件辅助虚拟中断投递（硬件 list register 映射），而不是软件注入路径。宿主构建配置同时设置 `scheduler_tick_ms = 3600000`，避免默认 10 ms 宿主调度 tick 在测量窗口内退出客户机；`uboot-shell.toml` 在 `cmdline` 中设置 `cpufreq.default_governor=performance`，使宿主采用 performance 策略（持续请求限制内最高可用 OPP），避免 ONDEMAND 调频切换引入尾部抖动；该策略不固定 OPP，实际运行频率仍受 OTP/PVTM、温度和 DSU 约束。上述配置是当前测试的标准运行条件，若修改 CPU 拓扑需同步调整 `exclusive_cpu_pool` 的逻辑 CPU 编号。

## 2. 命令与文件作用

Zephyr Shell 提供以下 4 条测例命令，均使用小写命令名，内部通过模式位选择测量和输出内容：

| 命令 | 说明 |
| --- | --- |
| `run_preemption_test` | 只输出抢占延迟结果。 |
| `run_response_jitter_test` | 只输出响应时间抖动结果，不需要示波器。 |
| `run_irq_latency_test` | 只输出中断入口延迟结果，不需要示波器或 GPIO。 |
| `run_preemption_and_jitter_test` | 一次采样同时输出抢占延迟和响应时间抖动结果。 |

| 文件 | 作用 |
| --- | --- |
| `build-aarch64-unknown-none-softfloat.toml` | 构建 AxVisor，设置 Error 日志、`runtime.exclusive_cpu_pool = "2"`、`runtime.scheduler_tick_ms = 3600000` 并同时打包 Linux、Zephyr 两个 VM 配置。 |
| `linux.toml` | VM1 的 Linux 配置，使用板端 `/componentized-kernel/guest/` 下的 Linux 内核和 Ubuntu 根盘，绑定物理 CPU1。 |
| `zephyr.toml` | VM2 的 Zephyr 配置，引用板端本测例专属二进制，绑定物理 CPU2，并通过 `exclusive_vcpus = [0]` 使用独占 CPU 租约；未配置 `dtb_path`，客户机设备树由 AxVisor 生成。 |
| `uboot-shell.toml` | 使用 `BallPick-Robot-Real` 启动 AxVisor，通过 `cpufreq.default_governor=performance` 设置宿主调频策略，不自动启动客户机。 |
| `zephyr/guest/main.c` | 实现高优先级抢占低优先级任务、固定工作、内部计时、GPIO3_A0 标记、响应时间统计、命令和结果输出。 |
| `zephyr/guest/irq_latency.c`、`irq_latency.h` | 保存/替换/恢复系统定时器中断表项，在中断入口读取 `CNTV_CVAL_EL0` 与 `CNTVCT_EL0`，统计中断入口延迟。 |
| `zephyr/prj.conf` | Zephyr 客户机构建配置，包含 `CONFIG_DYNAMIC_INTERRUPTS=y` 等选项。 |
| `zephyr/build-guest.sh` | 构建 Zephyr 二进制。 |

Linux 客户机使用板端 `/componentized-kernel/guest/` 下的内核和根盘，本测例不复制内核和根文件系统。

## 3. 构建 Zephyr

在 TGOSKits 仓库根目录准备 Zephyr SDK、`ZEPHYR_BASE`、交叉编译器、CMake 和 Ninja。然后执行：

```bash
export ZEPHYR_BASE=/path/to/tgosimages/build/zephyr

export ZEPHYR_TOOLCHAIN_VARIANT=cross-compile
export CROSS_COMPILE=/path/to/zephyr-sdk/bin/aarch64-zephyr-elf-
apps/axvisor/normal/componentized-kernel/hard-real-time-preemption-test/zephyr/build-guest.sh \
  -DPython3_EXECUTABLE=/path/to/zephyr-pyenv/bin/python
sha256sum target/ballpick-hard-real-time-preemption/zephyr/zephyr.bin
```

## 4. 板卡文件

Linux 客户机需要在板卡原生 Ubuntu 中提供以下文件：

| 路径 | 用途 |
| --- | --- |
| `/componentized-kernel/guest/linux/7.1.0-rc2-ivshmem+` | Linux 内核 |
| `/componentized-kernel/guest/rootfs-aarch64-orangepi-jammy.img` | Linux 根盘 |

本测例只新增以下专属目录，三项指标共用同一份产物：

```text
/componentized-kernel/guest-tests/hard-real-time-preemption/
└── zephyr.bin
```

Zephyr 客户机的设备树由 AxVisor 在启动时根据主机 FDT 和 VM 配置生成，不需要在板端部署 `zephyr.dtb`。

确认客户机未使用目标文件后，在板卡原生 Ubuntu 中部署构建产物。首次准备目录，后续更新前先保存旧文件并核对 SHA-256。

```bash
sudo install -d -m 0755 /componentized-kernel/guest-tests/hard-real-time-preemption
sudo install -m 0644 target/ballpick-hard-real-time-preemption/zephyr/zephyr.bin \
  /componentized-kernel/guest-tests/hard-real-time-preemption/zephyr.bin
sha256sum /componentized-kernel/guest-tests/hard-real-time-preemption/zephyr.bin
sync
```

Linux 根盘需要提供 `cyclictest`。进入 Linux 客户机后先确认：

```sh
command -v cyclictest
```

如果该根盘尚未安装 `cyclictest`，在客户机网络可用时安装一次 `rt-tests`，安装完成后继续复用 `/componentized-kernel/guest/rootfs-aarch64-orangepi-jammy.img`：

```sh
apt-get update
apt-get install -y rt-tests
sync
command -v cyclictest
```

如果板卡现场没有可用网络，或者根盘暂时没有 `cyclictest`，先检查本测例是否使用了 PCIe 和 Realtek 网卡驱动。构建配置应包含 `ax-driver/rk3588-pcie` 和 `ax-driver/realtek-rtl8125`。进入 Linux 客户机后确认网卡和 DNS：

```sh
ip -br addr
ip route
ping -c 4 www.baidu.com
getent hosts repo.huaweicloud.com
```

只有在现场网络确实不可用时，才使用 Linux 客户机内置的持续计算负载完成双客户机并发条件验证。这个命令只负责保持 Linux 的 vCPU 持续运行，不替代 `cyclictest` 的线程唤醒延迟统计：

```sh
taskset -c 0 sh -c 'while :; do :; done' >/dev/null 2>&1 &
linux_load_pid=$!
echo "LINUX_LOAD_PID=$linux_load_pid"
```

其中 Linux 客户机的 CPU0 对应配置中的物理 CPU1。Zephyr 仍运行在配置中的物理 CPU2。测试结束后停止负载：

```sh
kill "$linux_load_pid"
```

## 5. 手动验收

仅验证抢占延迟并需要示波器波形时，将示波器探头接到物理 31 脚 GPIO3_A0，地夹接物理 30 脚 GND，记录高电平脉宽的最大值；响应时间抖动和中断入口延迟测试不需要连接示波器。三种方式都应保存串口日志。

在 TGOSKits 仓库根目录启动 AxVisor。将占位符替换为实际板卡服务参数。

```bash
case_dir=apps/axvisor/normal/componentized-kernel/hard-real-time-preemption-test
cargo xtask axvisor board \
  --config "$case_dir/build-aarch64-unknown-none-softfloat.toml" \
  --board-config "$case_dir/uboot-shell.toml" \
  --board-type BallPick-Robot-Real \
  --server '<board-server>' \
  --port '<board-port>'
```

看到 `axvisor:/$` 后启动 Linux VM1，并进入客户机控制台：

```text
vm start --console 1
```

进入 Linux Shell 后启动持续实时负载。将输出保存到文件，便于验收后查看最大延迟：

```sh
cyclictest -p 90 -m -i 1000 -l 1000000 \
  --histfile=/root/hard-rt-cyclictest.hist | tee /root/hard-rt-cyclictest.log
```

保持 `cyclictest` 或持续计算负载运行。按 `Ctrl+X`、松开后按 `h` 返回 AxVisor，然后启动 Zephyr VM2：

```text
vm start --console 2
```

看到 `zephyr:~$` 后选择执行。每条命令运行约 30 秒，期间不要输入其他命令：

```text
run_preemption_and_jitter_test
```

或单独测试一项：

```text
run_preemption_test
run_response_jitter_test
run_irq_latency_test
```

`run_preemption_test` 只输出抢占延迟，`run_response_jitter_test` 只输出响应时间抖动，`run_irq_latency_test` 只输出中断入口延迟，`run_preemption_and_jitter_test` 一次采样输出抢占延迟和响应时间抖动两项。

Zephyr 会在每轮结束后输出该轮结果，全部完成后输出汇总结果。`run_preemption_and_jitter_test` 类似以下输出：

```text
ROUND 1/3 preemption samples=10000 min_us=... avg_us=... max_us=... skipped=0
ROUND 1/3 response_jitter samples=10000 response_min_us=... response_max_us=... jitter_us=... skipped=0 work_errors=0
ROUND 2/3 preemption samples=10000 min_us=... avg_us=... max_us=... skipped=0
ROUND 2/3 response_jitter samples=10000 response_min_us=... response_max_us=... jitter_us=... skipped=0 work_errors=0
ROUND 3/3 preemption samples=10000 min_us=... avg_us=... max_us=... skipped=0
ROUND 3/3 response_jitter samples=10000 response_min_us=... response_max_us=... jitter_us=... skipped=0 work_errors=0
SUMMARY preemption samples=30000 min_us=... avg_us=... max_us=... triggers=30000 handled=30000 skipped=0
SUMMARY response_jitter samples=30000 response_min_us=... response_max_us=... jitter_us=... triggers=30000 handled=30000 skipped=0 work_errors=0
```

`run_irq_latency_test` 类似以下输出：

```text
ROUND 1/3 irq_latency samples=10000 min_us=... avg_us=... max_us=... skipped=0
ROUND 2/3 irq_latency samples=10000 min_us=... avg_us=... max_us=... skipped=0
ROUND 3/3 irq_latency samples=10000 min_us=... avg_us=... max_us=... skipped=0
SUMMARY irq_latency samples=30000 min_us=... avg_us=... max_us=... triggers=30000 handled=30000 skipped=0
```

单项测试只输出对应指标的 `ROUND` 和 `SUMMARY` 行。GPIO 或计数器初始化失败时输出简短的 `ERROR reason=...` 行并返回，不输出测量结果。

验收时保存 Zephyr 串口输出、Linux `cyclictest` 输出，以及抢占延迟项所需的示波器截图。测量结果应满足 `ROUND` 覆盖 1/3、2/3、3/3，`SUMMARY` 中 `samples=30000`、`triggers=30000`、`handled=30000`、`skipped=0`，响应时间抖动项还应满足 `work_errors=0`。抢占延迟的 `max_us` 不超过 50 μs，示波器记录的最大高电平脉宽也不超过 50 μs；响应时间抖动的 `jitter_us` 不超过 20 μs；中断入口延迟的 `max_us` 不超过 20 μs。程序只输出测量结果，不打印阈值或 PASS/FAIL 判定。当前分支未包含后续 AxVisor 定时器 PPI 快速重入优化，`run_irq_latency_test` 的中断入口延迟结果作为优化前基线，达到 20 μs 验收指标需要在该优化合入后重新测量。

测试结束后按 `Ctrl+X`、松开后按 `h` 返回 AxVisor，再按 `Ctrl+A`、松开后按 `x` 释放板卡。Linux 的 `cyclictest` 在释放板卡前停止，避免根盘仍被客户机使用。

## 6. 结果解释

`ROUND` 和 `SUMMARY` 中的 `*_us` 字段来自 Zephyr 通过虚拟 CPU 内部 `CNTVCT_EL0` 计数器得到的统计结果（`CNTFRQ_EL0=24000000 Hz`），单位为微秒，显示精确到小数点后两位。`samples` 是本轮或总计实际处理的样本数，`triggers` 是定时器到期触发次数，`handled` 是高优先级任务或中断处理实际处理的样本数，`skipped` 是上一次释放尚未处理时被忽略的触发次数（中断入口延迟项用于计数无效时间戳样本）。当前周期为 1000 μs，任务处理时间远小于触发周期，理论上应保持 `skipped=0`。如果持续出现跳过，说明任务处理时间加调度延迟已经接近或超过触发周期，应重新评估周期设置。

- 抢占延迟项：`ROUND` 中的 `min_us`、`avg_us`、`max_us` 统计该轮 `L = T1 − T0` 的最小值、平均值和最大值；`SUMMARY` 统计三轮总计。
- 响应时间抖动项：响应时间 `R = T2 − T0`，其中 `T1` 为高优先级任务入口，`T2` 为固定工作完成并写回结果后的计数器读数。`response_min_us` 和 `response_max_us` 分别是响应时间的最小值和最大值，`jitter_us = response_max_us − response_min_us`；`work_errors` 统计固定工作返回值与期望值不一致的次数。
- 中断入口延迟项：`T0` 为 `CNTV_CVAL_EL0` 比较值到期时刻，`T1` 为定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数，`irq_latency = T1 − T0`，只统计到处理程序开始执行，不包含处理程序后续执行时间。该值包含 Zephyr 异常入口和 AxVisor 的 GICv3 硬件辅助定时器投递路径（由 `runtime.exclusive_cpu_pool` 和 `exclusive_vcpus` 启用），不依赖 GPIO 或示波器。

定时器 ISR 负责产生周期性释放事件，调度器负责让高优先级任务抢占正在执行的低优先级任务。三项测量都只使用 Zephyr 内部统计作为软件测量结果，不依赖 GPIO 波形判定；抢占延迟项仍可按验收要求用示波器观察 GPIO3_A0 波形。测量区间不包含 Linux `cyclictest` 自身的线程唤醒延迟；Linux 输出用于证明另一个客户机在测试期间持续运行，Zephyr 的抢占延迟统计（以及需要时的 GPIO 波形）、响应时间抖动统计和中断入口延迟统计分别作为对应指标的测量结果。
