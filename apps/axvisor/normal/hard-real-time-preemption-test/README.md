# 硬实时任务抢占延迟、响应时间抖动与中断入口延迟测试

本测例默认在 `BallPick-Robot-Real` 上同时启动 Linux 和 Zephyr 两个客户机。Linux 在物理 CPU1 上持续运行 `cyclictest`，Zephyr 在物理 CPU4（Cortex-A76）上运行低优先级计算任务和高优先级任务。Zephyr 的定时器到期处理函数释放高优先级任务，高优先级任务恢复运行后抢占低优先级任务，完成固定工作后进入下一轮等待。

测例支持三项内部计时指标，可单独执行一项，也可合并执行抢占延迟与响应时间抖动：

- **抢占延迟**：从定时器到期处理函数释放高优先级任务之前的计数器读数，到高优先级任务开始执行后第一处计数器读数之间的时间；验收指标为不超过 50 μs。GPIO3_A0 输出硬件测量波形，连接物理 31 脚，30 脚接地，示波器数据由验收人员采集。
- **响应时间抖动**：从同一个释放时刻到高优先级任务完成固定工作之后的计数器读数之间的响应时间波动；验收指标为抖动不超过 20 μs。仅使用 Zephyr 内部 `CNTVCT_EL0` 统计，不使用示波器，也不依赖 GPIO 波形判定。
- **中断入口延迟**：从 ARM 通用定时器 `CNTV` 比较值到期（`CNTV_CVAL_EL0` 到期时刻）到 Zephyr 定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数之间的时间；验收指标为不超过 20 μs。仅使用内部计数器统计，不使用示波器和 GPIO。

每轮采集 10000 次，共采集 3 轮，总计 30000 次。每轮结束后通过串口输出该轮的 `ROUND` 结果，全部轮次结束后输出 `SUMMARY` 汇总结果；输出中不包含阈值和 PASS/FAIL 判定。

## 1. 测试边界

三项测量使用同一个 Zephyr 系统定时器。抢占延迟和响应时间从任务释放前开始计时，中断入口延迟从比较值到期开始计时。

### 1.1 抢占延迟与响应时间抖动

计时起点是定时器到期处理函数中释放高优先级任务之前的计数器读数。随后 GPIO3_A0 拉高并调用 `k_sem_give()`。高优先级任务被调度后，第一处计数器读数作为入口时刻，随后 GPIO3_A0 拉低；然后执行固定工作，完成后读取完成时刻。

- 抢占延迟 `L = 任务入口读数 − 释放前读数`。软件测量值是释放操作到高优先级任务第一处测量指令之间的时间。GPIO 写入和总线传输存在固定延迟，因此软件计时值与示波器脉宽用于分别判定，不要求逐点相等。
- 响应时间 `R = 任务完成读数 − 释放前读数`，其中包含高优先级任务入口后的固定工作和 GPIO 拉低写入的固定开销。固定工作为固定次数的无分支依赖整数计算（`WORKLOAD_ITERATIONS=4096`），每次结果与预先计算值比较，不一致时计入 `work_errors`；固定工作不使用外设、日志、睡眠或动态内存。
- 每轮和全部样本统计响应时间的最小值和最大值，并计算 `jitter_us = max(R) − min(R)`；统计量先按原始计数器 ticks 计算，再换算为微秒并显示两位小数。

示波器单通道观察 GPIO3_A0 的高电平脉宽。上升沿表示释放高优先级任务，下降沿表示高优先级任务开始执行，高电平脉宽对应抢占响应区间。周期只用于确认定时器触发间隔，不作为延迟结果。响应时间抖动测试不需要示波器，只读取 Zephyr 内部统计结果。

### 1.2 中断入口延迟

中断入口延迟测试使用 Zephyr 当前系统定时器使用的 ARM 通用定时器虚拟定时器 `CNTV`（GIC PPI INTID 27）：

- `T0`：定时器比较值到期时刻，即 `CNTV_CVAL_EL0` 保存的到期比较值；
- `T1`：Zephyr 定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数；
- 指标：`irq_latency = T1 − T0`，只测到处理程序开始执行，不包含处理程序后续执行时间。

测例通过 Zephyr 动态中断表临时包装系统定时器中断入口：入口读取 `CNTVCT_EL0` 和 `CNTV_CVAL_EL0`，记录延迟后立即调用原有的 `arm_arch_timer_compare_isr()`，保证系统时钟、调度和 `k_timer` 继续正常工作。测试结束后恢复原中断表项。该测量值包含 Zephyr 异常向量、GIC/vGIC 和 AxVisor 虚拟定时器投递路径；在当前独占 vCPU + GICv3 配置下走硬件辅助定时器投递，不包含软件 vGIC 定时器注入的额外维护退出，也不包含中断处理程序后续执行时间。该测试不需要 GPIO 和示波器。

在独占 vCPU 上，AxVisor 可将本地定时器 PPI 映射到硬件 LR。每次进入和退出客户机仍经过 `VcpuInterruptBinding::with_loaded_interface()`。GICv2 和 GICv3 后端通过 `CpuInterfaceSnapshot` 传递寄存器和 LR，退出时继续核对中断撤回、路由、优先级和 EOI。中断入口延迟取本次测试的实测最大值，测例无需针对 PPI 27 的特殊重入路径。

Linux 绑定 CPU1（`phys_cpu_ids = [0x100]`）。Zephyr 只有一个 vCPU，绑定 CPU4（Cortex-A76，`phys_cpu_ids = [0x400]`）。构建配置将逻辑 CPU4 放入 `exclusive_cpu_pool = "4"`，`zephyr.toml` 通过 `exclusive_vcpus = [0]` 为 vCPU 0 申请该核的独占租约。`zephyr/app.overlay` 在编译时只启用 `cpu@400`。AxVisor 在启动时根据主机 FDT 和 VM 配置生成客户机设备树。

`scheduler_tick_ms = 3600000` 用于减少宿主调度 tick 对测量的干扰。`uboot-shell.toml` 设置 `cpufreq.default_governor=performance`，使宿主持续请求限制内最高可用 OPP。实际频率仍受 OTP/PVTM、温度和 DSU 约束。

## 2. 命令与文件作用

Zephyr Shell 提供以下 4 条测例命令，均使用小写命令名，内部通过模式位选择测量和输出内容：

| 命令 | 说明 |
| --- | --- |
| `run_preemption_test` | 只输出抢占延迟结果。 |
| `run_response_jitter_test` | 只输出响应时间抖动结果，不需要示波器。 |
| `run_irq_latency_test` | 只输出中断入口延迟结果，不需要示波器或 GPIO。 |
| `run_preemption_and_jitter_test` | 一次采样同时输出抢占延迟和响应时间抖动结果。 |

宿主构建配置选择两个 VM 配置。切换板型时，同时核对板端内核、根盘和 Zephyr 固件路径。

| 文件 | 作用 |
| --- | --- |
| `build-aarch64-unknown-none-softfloat.toml` | 构建 AxVisor，设置 Error 日志、`runtime.exclusive_cpu_pool = "4"`、`runtime.scheduler_tick_ms = 3600000` 并同时打包 Linux、Zephyr 两个 VM 配置。 |
| `linux.toml` | VM1 的 Linux 配置，使用板端 `/componentized-kernel/guest/` 下的 Linux 内核和 Ubuntu 根盘，绑定物理 CPU1。 |
| `zephyr.toml` | VM2 的 Zephyr 配置，引用板端本测例专属二进制，绑定物理 CPU4，并通过 `exclusive_vcpus = [0]` 使用独占 CPU 租约；未配置 `dtb_path`，客户机设备树由 AxVisor 生成。 |
| `uboot-shell.toml` | 使用 `BallPick-Robot-Real` 启动 AxVisor，通过 `cpufreq.default_governor=performance` 设置宿主调频策略，不自动启动客户机。 |
| `zephyr/guest/main.c` | 实现高优先级抢占低优先级任务、固定工作、内部计时、GPIO3_A0 标记、响应时间统计、命令和结果输出。 |
| `zephyr/guest/irq_latency.c`、`irq_latency.h` | 保存/替换/恢复系统定时器中断表项，在中断入口读取 `CNTV_CVAL_EL0` 与 `CNTVCT_EL0`，统计中断入口延迟。 |
| `zephyr/prj.conf` | Zephyr 客户机构建配置，包含 `CONFIG_DYNAMIC_INTERRUPTS=y` 等选项。 |
| `zephyr/build-guest.sh` | 构建 Zephyr 二进制。 |

## 3. 构建客户机

### 3.1 准备源码和工具链

以下命令从 TGOSKits 仓库根目录开始，在同一个 Bash 会话执行。首次准备时在相邻目录克隆 [tgosimages](https://github.com/rcore-os/tgosimages/tree/fcc142ee6cc6eb63d3b69001cf4330c85ca6dfe2)，按其 [构建说明](https://github.com/rcore-os/tgosimages/blob/fcc142ee6cc6eb63d3b69001cf4330c85ca6dfe2/README_CN.md) 安装依赖。使用单独的干净工作目录，避免构建脚本重新准备已有的开发源码树。

```bash
export TGOSIMAGES="$(dirname "$PWD")/tgosimages-rt"
git clone https://github.com/rcore-os/tgosimages.git "$TGOSIMAGES"
git -C "$TGOSIMAGES" switch --detach fcc142ee6cc6eb63d3b69001cf4330c85ca6dfe2
export ZEPHYR_PYENV="$TGOSIMAGES/build/zephyr-pyenv"
(cd "$TGOSIMAGES" && bash scripts/os/zephyr.sh orangepi-5-plus)
```

该脚本准备 Zephyr `30bef2a12619`、包含 `orangepi_5_plus_rk3588` 板级支持的补丁、交叉工具链和 Python 环境。它生成的示例镜像不能替代下一步的测例固件。

### 3.2 构建 Zephyr 测例

构建机需要 CMake、Ninja 和 `dtc`。使用上一步的工具链编译本测例。该版本的 Zephyr RK3588 SoC 配置默认选择 `-mcpu=cortex-a55` 生成兼容指令。实际运行核心由 AxVisor 分配，按第 5 节检查 vCPU 亲和性。

```bash
export ZEPHYR_BASE="$TGOSIMAGES/build/zephyr"
export ZEPHYR_TOOLCHAIN_VARIANT=cross-compile
export CROSS_COMPILE="$TGOSIMAGES/build/zephyr-sdk/bin/aarch64-zephyr-elf-"
apps/axvisor/normal/hard-real-time-preemption-test/zephyr/build-guest.sh \
  -DPython3_EXECUTABLE="$ZEPHYR_PYENV/bin/python"
```

### 3.3 构建 Linux 和根盘

在构建机上生成 Orange Pi 5 Plus 的 Rockchip 6.1 系列内核和 Jammy ext4 客户机根盘。默认根盘在 `/guest-tests/cyclictest/cyclictest` 提供静态链接的 AArch64 测试程序。不要使用整盘烧写镜像 `orangepi-5-plus.img` 作为根盘。

```bash
(cd "$TGOSIMAGES" && ./build.sh platform orangepi-5-plus linux &&
  ./build.sh platform orangepi-5-plus rootfs)
```

## 4. 板卡文件

### 4.1 准备部署目录

`linux.toml` 使用独立副本，保留既有板卡的 `/componentized-kernel/guest/` 路径。内核来源与公共 `/guest/linux/orangepi-5-plus` 相同，根盘使用生成公共 `/guest/rootfs-aarch64-orangepi-jammy-0.img` 的客户机镜像。这里无需改写公共文件。配置中的 `7.1.0-rc2-ivshmem+` 是历史文件名，运行版本以 `uname -r` 为准。

在构建机上将三份文件按目标路径放入临时目录，并为本次构建生成 SHA-256 清单。Zephyr 只部署 `zephyr.bin`。

```bash
(
set -e
stage=$(mktemp -d)
install -Dm0644 "$TGOSIMAGES/IMAGES/orangepi/linux/orangepi-5-plus" \
  "$stage/guest/linux/7.1.0-rc2-ivshmem+"
install -Dm0644 "$TGOSIMAGES/IMAGES/rootfs/rootfs-aarch64-orangepi-jammy.img" \
  "$stage/guest/rootfs-aarch64-orangepi-jammy.img"
install -Dm0644 target/ballpick-hard-real-time-preemption/zephyr/zephyr.bin \
  "$stage/guest-tests/hard-real-time-preemption/zephyr.bin"
(cd "$stage" && sha256sum guest/linux/* guest/*.img guest-tests/*/zephyr.bin > SHA256SUMS)
echo "$stage"
)
```

### 4.2 安装与校验

将上一步输出目录的内容连同 `SHA256SUMS` 传到板卡原生 Ubuntu 登录用户的 `~/hard-rt/`。使用预置资产时可跳过安装，记录原有文件的校验值。更新已有文件前先停止使用这些文件的客户机并备份旧文件。以下命令只安装首次部署时不存在的文件，已有内容不同会停止。

```bash
(
  set -eu
  cd ~/hard-rt
  sha256sum -c SHA256SUMS
  for file in guest/linux/7.1.0-rc2-ivshmem+ guest/rootfs-aarch64-orangepi-jammy.img \
      guest-tests/hard-real-time-preemption/zephyr.bin; do
    dst="/componentized-kernel/$file"
    if sudo test -e "$dst"; then
      sudo cmp "$file" "$dst"
    else
      sudo install -Dm0644 "$file" "$dst"
    fi
  done
  (cd /componentized-kernel && sha256sum -c "$HOME/hard-rt/SHA256SUMS")
)
```

Linux 只提供并发实时负载。`linux.toml` 将 virtio-blk 设为只读，以 `ro rootflags=noload` 挂载正常卸载的 ext4，并在本次启动中停用域名解析、主机名、系统活动统计和内核日志保存服务。不要在运行中向共享根盘安装软件。

## 5. 手动验收

按 [Orange Pi 5 Plus 用户手册 v1.5.1 第 215 页](https://orangepi.net/wp-content/uploads/2023/07/OrangePi_5_Plus_RK3588_user-manual_v1.5.1.pdf) 的 40 针排针表，GPIO3_A0（GPIO 96）对应物理 31 脚，29 脚为 GPIO1_D7。需要验证抢占延迟波形时，将示波器探头接到物理 31 脚 GPIO3_A0，地夹接物理 30 脚 GND，记录高电平脉宽的最大值；响应时间抖动和中断入口延迟测试不需要连接示波器。三种方式都应保存串口日志。

在 TGOSKits 仓库根目录通过 `cargo xtask axvisor board` 启动 AxVisor。将占位符替换为实际板卡服务参数。若使用 `BallPick-Robot`，确认板端具有第 4 节的文件后，将 `uboot-shell.toml` 的 `board_type` 与命令中的 `--board-type` 同步改成该板型。不同板型的结果分别记录。

```bash
case_dir=apps/axvisor/normal/hard-real-time-preemption-test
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

在 Linux Shell 中核对内核、根盘只读状态和可写的 `/dev/shm`。将镜像内的测试目录加入搜索路径，也兼容已将 `cyclictest` 安装到系统路径的旧根盘。记录实际路径。同板对照应保持内核、根盘和测试程序一致。

```sh
uname -r
findmnt -n /
findmnt -n /dev/shm
export PATH="/guest-tests/cyclictest:$PATH"
command -v cyclictest
```

确认找到 `cyclictest` 后启动负载。将输出放在内存文件系统中本次测试独占的临时文件里，并记录后台进程 PID。确认进程名为 `cyclictest` 且输出已出现采样计数 `C:`。如果计数尚未输出，重新执行最后两行。若启动失败，检查日志并停止本次验收。按本节收尾步骤停止进程并清理文件。

```sh
clog=$(mktemp /dev/shm/axrt.XXXXXX)
cyclictest -p 90 -m -i 1000 -l 2000000 >"$clog" 2>&1 & cp=$!
echo "PID=$cp" && cat "/proc/$cp/comm"
tail -c 360 "$clog" | tr '\r' '\n'
```

保留 Linux Shell 和后台进程，按 `Ctrl+X`、松开后按 `h` 返回 AxVisor，然后启动 Zephyr VM2：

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

验收时保存 Zephyr 串口输出、Linux `cyclictest` 输出，以及抢占延迟项所需的示波器截图。测量结果应满足 `ROUND` 覆盖 1/3、2/3、3/3，`SUMMARY` 中 `samples=30000`、`triggers=30000`、`handled=30000`、`skipped=0`，响应时间抖动项还应满足 `work_errors=0`。抢占延迟的 `max_us` 不超过 50 μs，示波器记录的最大高电平脉宽也不超过 50 μs；响应时间抖动的 `jitter_us` 不超过 20 μs；中断入口延迟的 `max_us` 不超过 20 μs。程序只输出测量结果，不打印阈值或 PASS/FAIL 判定。

测试结束后按 `Ctrl+X`、松开后按 `h` 返回 AxVisor，先执行 `vm show 2 --full`，确认 Zephyr 的 vCPU 0 亲和性掩码为 `0x10`（CPU4）。再执行 `vm console 1` 回到同一 Linux Shell。核对 PID、进程名和采样计数。PID 应保持不变，`C:` 应继续增长。任一条件不满足时，保留输出用于排查，该轮不能作为持续负载下的验收结果。

```sh
echo "PID=$cp" && cat "/proc/$cp/comm"
tail -c 360 "$clog" | tr '\r' '\n'
```

确认该 PID 仍是本次启动的进程后，停止负载并等待退出。保存串口中的统计结果，再删除本次临时文件。

```sh
kill -INT "$cp"
wait "$cp"
tail -c 500 "$clog" | tr '\r' '\n'
rm -f -- "$clog"
```

按 `Ctrl+X`、松开后按 `h` 返回 AxVisor，再按 `Ctrl+A`、松开后按 `x` 释放板卡。

## 6. 结果解释

`ROUND` 和 `SUMMARY` 中的 `*_us` 字段来自 Zephyr 通过虚拟 CPU 内部 `CNTVCT_EL0` 计数器得到的统计结果（`CNTFRQ_EL0=24000000 Hz`），单位为微秒，显示精确到小数点后两位。`samples` 是本轮或总计实际处理的样本数，`triggers` 是定时器到期触发次数，`handled` 是高优先级任务或中断处理实际处理的样本数，`skipped` 是上一次释放尚未处理时被忽略的触发次数（中断入口延迟项用于计数无效时间戳样本）。当前周期为 1000 μs，任务处理时间远小于触发周期，理论上应保持 `skipped=0`。如果持续出现跳过，说明任务处理时间加调度延迟已经接近或超过触发周期，应重新评估周期设置。

- 抢占延迟项：`ROUND` 中的 `min_us`、`avg_us`、`max_us` 统计该轮 `L = T1 − T0` 的最小值、平均值和最大值；`SUMMARY` 统计三轮总计。
- 响应时间抖动项：响应时间 `R = T2 − T0`，其中 `T1` 为高优先级任务入口，`T2` 为固定工作完成并写回结果后的计数器读数。`response_min_us` 和 `response_max_us` 分别是响应时间的最小值和最大值，`jitter_us = response_max_us − response_min_us`；`work_errors` 统计固定工作返回值与期望值不一致的次数。
- 中断入口延迟项：`T0` 为 `CNTV_CVAL_EL0` 比较值到期时刻，`T1` 为定时器中断处理程序入口第一处 `CNTVCT_EL0` 读数，`irq_latency = T1 − T0`，只统计到处理程序开始执行，不包含处理程序后续执行时间。该值包含 Zephyr 异常入口和 AxVisor 的 GICv3 硬件辅助定时器投递路径（由 `runtime.exclusive_cpu_pool` 和 `exclusive_vcpus` 启用），不依赖 GPIO 或示波器。

定时器 ISR 负责产生周期性释放事件，调度器负责让高优先级任务抢占正在执行的低优先级任务。三项测量都只使用 Zephyr 内部统计作为软件测量结果，不依赖 GPIO 波形判定；抢占延迟项仍可按验收要求用示波器观察 GPIO3_A0 波形。测量区间不包含 Linux `cyclictest` 自身的线程唤醒延迟；Linux 输出用于证明另一个客户机在测试期间持续运行，Zephyr 的抢占延迟统计（以及需要时的 GPIO 波形）、响应时间抖动统计和中断入口延迟统计分别作为对应指标的测量结果。
