# BallPick-Robot Zephyr 任务切换测试

在 RK3588 的同一颗 Cortex-A76 上，从 Zephyr Shell 执行 `run_task_switch`，测量两个同优先级协作线程交替让出 CPU 的开销。用例执行 10 组，每组 1 亿次切换，同时从 GPIO3_A0 输出波形。

## 开发阶段准备

[build-guest.sh](zephyr/build-guest.sh) 使用包含 `orangepi_5_plus_rk3588` 板级支持的 Zephyr 源码树。可用 tgosimages 的 `scripts/os/zephyr.sh orangepi-5-plus` 准备 Zephyr 源码、SDK 和 Python 依赖。构建机还需要 CMake、Ninja、`dtc` 和 `fdtput`。在 TGOSKits 根目录设好实际路径后构建。

```bash
export ZEPHYR_BASE=/path/to/tgosimages/build/zephyr
export ZEPHYR_TOOLCHAIN_VARIANT=cross-compile
export CROSS_COMPILE=/path/to/tgosimages/build/zephyr-sdk/bin/aarch64-zephyr-elf-
apps/axvisor/normal/board-ballpick-robot/task-switch/zephyr/build-guest.sh \
  -DPython3_EXECUTABLE=/path/to/zephyr-pyenv/bin/python
sha256sum target/ballpick-zephyr-task-switch/zephyr/{zephyr.bin,zephyr.dtb}
```

将同一批 `zephyr.bin` 和 `zephyr.dtb` 上传到板卡原生 Ubuntu 的登录用户目录。已有文件需要更新时先备份，随后在原生 Ubuntu 中执行以下命令，并与构建机的 SHA-256 输出核对。

```bash
cd ~
sudo install -D -m 0644 zephyr.bin /guest/zephyr/task-switch/zephyr.bin
sudo install -m 0644 zephyr.dtb /guest/zephyr/task-switch/zephyr.dtb
sha256sum /guest/zephyr/task-switch/zephyr.bin /guest/zephyr/task-switch/zephyr.dtb
```

AxVisor 从该路径读入镜像和设备树，再将它们加载到 Zephyr 客户机内存。客户机无需根盘。验收人员使用预置镜像。

## 人工验收

1. 按 [Orange Pi 5 Plus 用户手册 v1.5.1 第 215 页](https://orangepi.net/wp-content/uploads/2023/07/OrangePi_5_Plus_RK3588_user-manual_v1.5.1.pdf) 的 40 针排针表，将示波器探头接到排针物理 **31 脚（GPIO3_A0）**，地夹接 **30 脚（GND）**。配置正、负脉宽测量。
2. 在开发主机进入 TGOSKits 根目录，执行下面的命令。板测程序挂载板卡存储、读取预部署镜像，并创建 Zephyr 客户机。命令使用已配置的默认板卡服务，也可显式指定 `--board-type BallPick-Robot --server <服务地址> --port <端口>`。

   ```bash
   case_dir=apps/axvisor/normal/board-ballpick-robot/task-switch/zephyr
   cargo xtask ktest board -p ballpick-zephyr-task-switch --test zephyr_task_switch \
     -b orangepi-5-plus \
     --config "$case_dir/build-aarch64-unknown-none-softfloat.toml" \
     --board-config "$case_dir/configs/ktest-manual.toml"
   ```

3. 终端直接显示 Zephyr 串口。看到 `zephyr:~$` 后执行下列命令。确认输出中的核标识为 `mpidr=0x400`、异常级为 `el=1`，并看到 GPIO 高低电平读回标记。

   ```text
   run_task_switch
   ```

4. 按组记录正式采样的波形，避开初始化翻转和组间静止。每组结束后串口输出一组统计，组内连续采样。看到 `Bencher end` 和 `AXTEST_SUITE_OK` 后，保存串口日志和示波器截图。板测程序结束客户机，随后释放板卡。

## 结果判定

每组运行 5,000 万次往返，合计 1 亿次切换。主线程让出之前先读通用计数器，再用 `ISB` 和 `PMCCNTR_EL0` 读取 PMU。对端让回后以相反的顺序读取。每次往返的 CPU 周期差折半后统计最小值和最大值。总采样时间及累计 CPU 周期分别除以切换次数得到单次切换的平均值。

确认串口打印编号 0 到 9 的完整结果，每组 `Max CPU cycles` 不超过 800，最后打印 `AXTEST_SUITE_OK`，构建机命令返回 0。示波器数据单列正、负脉宽和最大值。需要判定整组最大脉宽时使用门控或组内采集窗口。中段截图用于展示连续波形。

测量结束后额外打印两条 `ZEPHYR_TASK_SWITCH_PEAK`。一条定位 PMU 周期差最大的往返，另一条定位通用计数器差最大的往返。每条都保留该次的组号、往返编号、原始 CPU 周期差和计数器差。组号和往返编号都从 0 开始。`pmu_cycles` 和 `timer_ticks` 都对应完整往返。按图示口径比较单次切换的周期时，将 `pmu_cycles` 除以二。

[宿主构建配置](zephyr/build-aarch64-unknown-none-softfloat.toml) 保留 60 秒常规调度周期，并通过 #3128 的 `nohz_full` 允许逻辑 CPU 4 按需停 tick。[板测程序](zephyr/host/tests/zephyr_task_switch.rs) 创建单 vCPU 客户机并检查宿主 vCPU 的 FIFO(80) 策略，绑核来自 [Zephyr 配置](zephyr/configs/zephyr.toml)。这个入口未配置按核逐组 tick 计数。测量期间暂停 Zephyr Shell 的串口接收轮询，命令结束后恢复。每组开测前留出串口发送时间，全部初始化和打印均在采样窗口之外。

## 自动执行

将人工步骤中的 `--board-config` 改为 `"$case_dir/configs/ktest-automatic.toml"`。串口驱动看到 Zephyr 提示符后发送同一条 `run_task_switch` 命令，等待同一套结果和测试判定。

## 实板结果

在同一块 BallPick-Robot 上，用同一份 Zephyr 测量源码对照裸机与 AxVisor 客户机。两边均在 MPIDR `0x400` 的 A76 核上运行，测前和测后的估算频率均约 816 MHz。每次完整运行 10 组，每组 1 亿次切换。

| 实板环境 | 平均往返 | 最长往返 | PMU 最小 / 平均 / 峰值 |
| --- | ---: | ---: | ---: |
| 裸机 Zephyr | 497 ns | 583 ns | 152 / 155 / 211 周期 |
| AxVisor + Zephyr，人工入口 | 498 ns | 875 ns | 150 / 155 / 379 周期 |

PMU 列按一次切换折算，平均和最长往返仍为完整的 `A → B → A` 时间。三次测量的 PMU 峰值均低于 800 周期。人工和自动入口均只执行本用例，输出 `AXTEST_SUITE_OK` 并返回 0。

| 实板环境 | 峰值依据 | 组号 / 往返编号 | 同一次往返的 PMU 周期差 | 同一次往返的通用计数器差 |
| --- | --- | --- | ---: | ---: |
| 裸机 Zephyr | PMU 与计时器峰值 | 0 / 0 | 423 周期 | 14 ticks |
| AxVisor + Zephyr，人工入口 | PMU 与计时器峰值 | 0 / 0 | 759 周期 | 21 ticks |

通用计数器为 24 MHz，14 和 21 ticks 分别约为 583 ns 和 875 ns。三次运行的两种峰值都出现在第 0 组首次正式往返。相对裸机，人工和自动入口的平均往返分别相差 +1 ns 和 −1 ns，观察到的最长往返均多 292 ns。三次均通过 GPIO 高低电平读回，此次结果未采集示波器波形。
