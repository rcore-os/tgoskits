# 虚拟化开销测试

使用 LMBench 对比同一块板上裸机 Linux 与 AxVisor 客户机的性能。两侧均使用 `init=/bin/sh` 进入 Ubuntu 根文件系统的 root Shell，跳过桌面和后台服务。每项在两侧各测 10 次，分别取中位数计算虚拟化开销。所有测项均应满足开销 ≤ 5%。

## 1. 测试准备

在测试机上先启动裸机并采样，再启动 AxVisor 和客户机并采样。两侧共用 eMMC 上的一份测试目录，第二次采样结束后自动对比。下文用 `run-09` 标识这一组结果，复测时将两条采样命令中的编号一起改成新值，例如 `run-10`。

### 1.1 测试机和板卡

测试机需要可运行仓库的 `cargo board`、`cargo xtask` 命令，以及安装了 `pexpect` 的 Python 3。以下启动命令均在仓库根目录的交互式终端执行。将 `<board-type>`、`<board-server>`、`<board-port>` 替换为实际板型、服务器地址和端口。两次启动需使用同一块物理板。

本用例按 RK3588 Orange Pi 5 Plus 的八核 eMMC 布局配置。裸机和八核客户机都使用 `/componentized-kernel/guest/linux/6.1.99-rockchip-rk3588`，确保比较两侧使用同一份内核。两侧按顺序使用同一个 Ubuntu 根分区 `/dev/mmcblk0p2`，客户机通过 eMMC 直通访问。本板 eMMC 使用 `/mmc@fe2e0000`，配置中禁用的 `/mmc@fe2c0000` 对应可移动 SD 卡槽。

### 1.2 板端启动文件

[裸机启动脚本](boot-native.py) 从 U-Boot 的 `mmc 0:2`（Linux 中的 `/dev/mmcblk0p2`）加载以下三个文件。[八核客户机配置](linux-smp8-native-cpufreq.toml) 通过 `kernel_path` 引用其中的内核。

```text
/componentized-kernel/guest/
├── linux/6.1.99-rockchip-rk3588
├── uInitrd
└── dtb/rk3588-orangepi-5-plus.dtb
```

已部署的板卡跳过下面的复制步骤。在新板卡上先通过原生 Ubuntu 的 root Shell 准备这些文件，再运行本用例。以下示例适用于启动分区挂载在 `/boot` 的布局。用 `findmnt` 确认来源为 `/dev/mmcblk0p1`，若挂载点不同，请调整 `boot`。用 `uname -r` 确认原生内核为 `6.1.99-rockchip-rk3588`。

```sh
boot=/boot
findmnt -no SOURCE -T "$boot/Image"
uname -r
```

从启动分区复制同一套内核、初始内存盘和设备树。已有同名文件时保留原文件，`cmp` 逐一核对内容。若出现差异，先核对板卡和内核构建，避免混用不同版本的启动文件。

```sh
(
    set -eu
    dir=/componentized-kernel/guest
    dtb=rk3588-orangepi-5-plus.dtb
    mkdir -p "$dir/linux" "$dir/dtb"
    cp -n "$boot/Image" "$dir/linux/6.1.99-rockchip-rk3588"
    cp -n "$boot/uInitrd" "$dir/uInitrd"
    cp -n "$boot/dtb/rockchip/$dtb" "$dir/dtb/$dtb"
    cmp "$boot/Image" "$dir/linux/6.1.99-rockchip-rk3588"
    cmp "$boot/uInitrd" "$dir/uInitrd"
    cmp "$boot/dtb/rockchip/$dtb" "$dir/dtb/$dtb"
    sync
)
```

### 1.3 板端测试文件

板端需有 Bash、Python 3、GNU coreutils 和 util-linux。首次部署时，在测试机上下载并解包 Ubuntu 22.04 Jammy 发布的 [ARM64 LMBench 软件包](https://packages.ubuntu.com/en/jammy/lmbench)。已有相同版本时直接复用。

```sh
curl -fLO 'https://ports.ubuntu.com/ubuntu-ports/pool/multiverse/l/lmbench/lmbench_3.0-a9+debian.1-6_arm64.deb'
dpkg-deb -x lmbench_3.0-a9+debian.1-6_arm64.deb ubuntu-lmbench
```

将本用例的 [measure.sh](lmbench/measure.sh)、[compare.py](lmbench/compare.py) 和解包目录放到板端以下位置。更新用例时同步两份脚本，保留 `measure.sh` 的执行权限和已有的 `results/`。启动脚本 [boot-native.py](boot-native.py) 只在测试机使用。

```text
/componentized-kernel/guest-tests/lmbench/
├── measure.sh
├── compare.py
└── ubuntu-lmbench/
    └── usr/lib/lmbench/bin/
```

## 2. 裸机采样

在测试机执行以下命令。`boot-native.py` 调用 `cargo board connect`，自动打断 U-Boot，临时设置 `mem=2G` 和 `init=/bin/sh`，加载已有内核并进入串口终端。启动参数仅本次生效，无需手动输入 U-Boot 命令。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/virtualization-overhead-test
python3 "$case_dir/boot-native.py" \
  --board-type '<board-type>' \
  --server '<board-server>' \
  --port '<board-port>'
```

启动脚本沿用 Linux 已打开的控制台，按测试机当前的终端尺寸建立 Bash 会话，检查作业控制并设置 **Ctrl+C** 为中断键。窗口尺寸仅在启动时同步一次。

启动脚本在进入 Bash 前读取板端 `/etc/hostname`，设置本次启动的系统主机名。文件不可读或为空时使用 `ubuntu`。看到 `Linux shell ready.` 和类似 `root@orangepi5plus:/#` 的提示符后，即可输入命令。当前目录会随 `cd` 更新。可用左右键移动光标、上下键调取本次会话的历史命令。

如果出现 `Console setup failed`，脚本会保留串口连接供排查。此时请先不要采样，可按 **Ctrl+A**、**x** 释放板卡。

在裸机 Shell 执行以下命令。两侧均已是 root，无需登录、手动挂载或设置频率。

```sh
cd /componentized-kernel/guest-tests/lmbench
./measure.sh native run-09
```

正常完成时，终端会打印 `Measurement complete.` 和下一条客户机采样命令。如需中途停止，按 **Ctrl+C**，下次采样换用新的运行编号。等脚本清理完成并返回 root 提示符后，按 **Ctrl+A**，松开后按 **x** 释放板卡，等待测试机终端恢复。不要在采样中途断开串口。

## 3. 客户机采样

返回测试机的仓库根目录，执行以下命令。[构建配置](build-aarch64-unknown-none-softfloat.toml) 将 AxVisor 日志级别设为 `Error`，未启用宿主调频。[客户机配置](linux-smp8-native-cpufreq.toml) 分配 8 个 vCPU 和 2 GiB 内存，直通客户机自动获得原生 CPU 调频能力。

```sh
case_dir=apps/axvisor/normal/componentized-kernel/virtualization-overhead-test
cargo xtask axvisor board \
  --config "$case_dir/build-aarch64-unknown-none-softfloat.toml" \
  --board-config "$case_dir/uboot-shell.toml" \
  --board-type '<board-type>' \
  --server '<board-server>' \
  --port '<board-port>'
```

看到 AxVisor 的 `axvisor:/$` 提示符后，进入 1 号客户机的串口。

```sh
vm console 1
```

看到客户机的 `#` 提示符后，执行以下命令。使用与裸机相同的编号，脚本才能找到对应的裸机数据。

```sh
cd /componentized-kernel/guest-tests/lmbench
./measure.sh guest run-09
```

等待终端打印 `Overall result`、`Passed` 和 `Report`。返回 `#` 后，按 **Ctrl+X**，松开后按 **h** 返回 AxVisor，再按 **Ctrl+A**、**x** 释放板卡。

## 4. 采样与判定

每侧只运行一次 `measure.sh`。脚本测量 24 项，覆盖系统调用、进程创建、上下文切换、内存复制、内存访问延迟、管道、Unix socket、信号量、信号、缺页和缓存读取。

### 4.1 自动采样

脚本自动准备最小 Linux 环境，并将本次更改限制在采样期间。重复使用已有同侧结果的编号时，脚本拒绝覆盖。

1. 按需挂载 `/proc`、`/sys`。如果根分区只读，临时将其重新挂载为可写。
2. 保存每个 CPU 调频域的频率下限，将下限提高到该域当前允许的上限，保留原调频策略。
3. 将 LMBench 绑定到 CPU 4，校准后运行 10 轮。脚本设置 `ENOUGH=100000`，每次调用使用 `-N 1`。每个内部计时窗口的目标为 0.1 秒，每项保留 10 个独立输出。一条命令可能包含多个窗口。内存访问延迟按 128 字节步长扫描，取 32 KiB、256 KiB、2 MiB 和 16 MiB 四个数据点。
4. 实时打印各项结果，最后汇总每项的样本数和中位数。采样前后均核对实际频率，偏离目标时停止对比。两侧数据齐全后自动运行 `compare.py`。
5. 退出时恢复频率下限，清理临时文件，将结果同步到 eMMC，恢复脚本改动的挂载状态。

### 4.2 中位数与开销判定

每个测项分别对裸机和客户机的 10 个读数从小到大排序，取第 5 和第 6 个读数的算术平均值作为该侧中位数。脚本使用同一批次两侧的中位数计算开销，保留全部原始样本。

- 时延越低越好，开销为 `(客户机中位数 / 裸机中位数 − 1) × 100%`。
- 带宽越高越好，开销为 `(1 − 客户机中位数 / 裸机中位数) × 100%`。

判定使用未舍入的开销。24 项均 ≤ 5% 时输出 `PASS`，任一项超标时输出 `FAIL`。负值表示该组客户机时延更低或带宽更高。比较器发现样本不完整或两侧记录的对比条件不匹配时输出 `INVALID`。

### 4.3 结果文件与复算

两侧采样完成后，脚本自动生成中位数报告。以 `run-09` 为例，板端 `/componentized-kernel/guest-tests/lmbench/results/run-09/` 下包含以下文件。

| 文件 | 内容 |
| --- | --- |
| `native.log`、`guest.log` | 各侧的测量日志、样本数和中位数 |
| `native.tsv`、`guest.tsv` | 各侧的原始样本、频率、内核和工具信息 |
| `comparison-median.tsv` | 各项的裸机中位数、客户机中位数、开销和判定 |

在板端的 `/componentized-kernel/guest-tests/lmbench/` 目录可直接复算。在测试机复算时，将同一编号的两份采样 TSV 复制到本用例的 `lmbench/results/run-09/`，在 `lmbench/` 目录执行相同命令。

```sh
python3 compare.py results/run-09/native.tsv results/run-09/guest.tsv
```

默认使用中位数。比较器还会校验两侧的 LMBench `timing_o`、`loop_o` 校准值，以及固定的 24 个测项。缺少测项、出现额外测项或校准值不一致时输出 `INVALID`，不会生成有效对比报告。文件系统可写时，结果写入 `guest.tsv` 所在目录的 `comparison-median.tsv`。文件系统只读时，终端仍会打印完整结果和判定，并提示 `Report: not saved (read-only file system)`。已有报告保持不变，无需重新挂载根分区。

历史批次中的 `comparison.tsv` 保存均值报告。如需复现旧的均值计算，可显式传入 `--mean`。旧批次是在加入校准值和固定测项校验前生成的，保留用于历史参考。重新执行当前比较器时，如果两侧校准值不一致，会按当前规则输出 `INVALID`，需要重新采样后才能形成新的有效报告。同一组内两侧的采样次数和计时窗口必须一致。

## 5. 性能测试结果

以下数据取自 2026 年 12 月 16 日在 BallPick-Robot-Real 上保存的三份 `comparison-median.tsv`。每组重新启动裸机和客户机，使用同一 Linux `6.1.99-rockchip-rk3588` 内核和 LMBench 程序。两侧均为 8 核、2 GiB，测试绑定 CPU 4，内部计时窗口目标为 0.1 秒，每项各采样 10 次。三个调频域在采样前后的读数均为 1.800、2.256、2.256 GHz。

### 5.1 分组判定

按中位数计算，三组均有 24 项通过，最高开销为 `run-08` 的 `process-fork`，达到 4.24%。表中用时为各侧采样脚本的运行时间。

| 批次 | 裸机用时 | 客户机用时 | 开销最高的测项 | 最高开销 | 通过项 | 判定 |
| --- | ---: | ---: | --- | ---: | ---: | --- |
| `run-06` | 136.0 秒 | 145.0 秒 | `syscall-stat` | 3.23% | 24/24 | PASS |
| `run-07` | 138.6 秒 | 140.3 秒 | `context-switch` | 4.12% | 24/24 | PASS |
| `run-08` | 134.6 秒 | 139.1 秒 | `process-fork` | 4.24% | 24/24 | PASS |

### 5.2 裸机与客户机中位数对比

每组的两个数值按 **裸机中位数 / 客户机中位数** 排列，右侧为该组对应的虚拟化开销。例如 `run-07` 的双进程上下文切换时延分别为 0.970 和 1.010 µs，开销为 4.12%。为便于阅读，表中时延和带宽已舍入，开销直接取自原报告。

| 测项 | 单位 | run-06 裸机 / 客户机 | 开销 | run-07 裸机 / 客户机 | 开销 | run-08 裸机 / 客户机 | 开销 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syscall-null` | µs | 0.12825 / 0.13020 | +1.52% | 0.12870 / 0.13095 | +1.75% | 0.12885 / 0.13090 | +1.59% |
| `syscall-read` | µs | 0.17025 / 0.17290 | +1.56% | 0.17105 / 0.17385 | +1.64% | 0.17130 / 0.17335 | +1.20% |
| `syscall-write` | µs | 0.15340 / 0.15620 | +1.83% | 0.15405 / 0.15660 | +1.66% | 0.15415 / 0.15700 | +1.85% |
| `syscall-open` | µs | 1.19540 / 1.20475 | +0.78% | 1.19440 / 1.21195 | +1.47% | 1.19615 / 1.21135 | +1.27% |
| `syscall-stat` | µs | 0.59255 / 0.61170 | +3.23% | 0.59325 / 0.60750 | +2.40% | 0.59460 / 0.61175 | +2.88% |
| `syscall-fstat` | µs | 0.40435 / 0.41285 | +2.10% | 0.40120 / 0.40820 | +1.74% | 0.40210 / 0.41265 | +2.62% |
| `process-fork` | µs | 86.50045 / 89.21530 | +3.14% | 88.60360 / 89.57060 | +1.09% | 86.49335 / 90.16360 | +4.24% |
| `context-switch` | µs | 0.97000 / 1.00000 | +3.09% | 0.97000 / 1.01000 | +4.12% | 0.99000 / 1.00500 | +1.52% |
| `context-switch-8` | µs | 3.17000 / 3.21500 | +1.42% | 3.18500 / 3.22000 | +1.10% | 3.19000 / 3.21000 | +0.63% |
| `memory-cp` | MB/s | 6123.125 / 6059.305 | +1.04% | 6169.060 / 5984.330 | +2.99% | 6116.340 / 6024.995 | +1.49% |
| `memory-latency-32k` | ns | 1.7645 / 1.7820 | +0.99% | 1.7710 / 1.7860 | +0.85% | 1.7740 / 1.7870 | +0.73% |
| `memory-latency-256k` | ns | 2.7155 / 2.7525 | +1.36% | 2.7260 / 2.7575 | +1.16% | 2.7220 / 2.7450 | +0.84% |
| `memory-latency-2m` | ns | 3.8645 / 3.9705 | +2.74% | 3.7100 / 3.6830 | -0.73% | 3.6520 / 3.7335 | +2.23% |
| `memory-latency-16m` | ns | 6.9910 / 7.0220 | +0.44% | 6.9900 / 7.1370 | +2.10% | 6.9880 / 7.0635 | +1.08% |
| `pipe-latency` | µs | 3.45345 / 3.54875 | +2.76% | 3.45560 / 3.55645 | +2.92% | 3.47155 / 3.56220 | +2.61% |
| `pipe-bandwidth` | MB/s | 5018.120 / 4948.990 | +1.38% | 5014.260 / 4917.025 | +1.94% | 5011.070 / 4927.815 | +1.66% |
| `unix-latency` | µs | 5.21540 / 5.29030 | +1.44% | 5.27305 / 5.33195 | +1.12% | 5.25690 / 5.34150 | +1.61% |
| `unix-bandwidth` | MB/s | 5448.685 / 5411.525 | +0.68% | 5462.095 / 5393.145 | +1.26% | 5409.740 / 5399.450 | +0.19% |
| `semaphore` | µs | 0.67805 / 0.63765 | -5.96% | 0.65430 / 0.63950 | -2.26% | 0.64905 / 0.63880 | -1.58% |
| `signal-install` | µs | 0.16540 / 0.16750 | +1.27% | 0.16600 / 0.16835 | +1.42% | 0.16620 / 0.16880 | +1.56% |
| `signal-catch` | µs | 0.80770 / 0.80675 | -0.12% | 0.80930 / 0.80725 | -0.25% | 0.81055 / 0.80975 | -0.10% |
| `page-fault` | µs | 0.23940 / 0.24055 | +0.48% | 0.24175 / 0.24310 | +0.56% | 0.24130 / 0.24260 | +0.54% |
| `file-read-cached` | MB/s | 7581.700 / 7617.470 | -0.47% | 7616.590 / 7458.420 | +2.08% | 7531.175 / 7432.345 | +1.31% |
| `mmap-read-cached` | MB/s | 18170.250 / 17979.870 | +1.05% | 18090.250 / 17785.015 | +1.69% | 18267.590 / 17743.145 | +2.87% |
