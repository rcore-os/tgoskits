# 虚拟化开销测试

使用 LMBench 对比同一块板上裸机 Linux 与 AxVisor 客户机的性能。两侧均使用 `init=/bin/sh` 进入 Ubuntu 根文件系统的 root Shell，跳过桌面和后台服务。每项在两侧各测 10 次，分别取中位数计算虚拟化开销。所有测项均应满足开销 ≤ 5%。

## 1. 测试准备

在测试机上先启动裸机并采样，再启动 AxVisor 和客户机并采样。两侧共用 eMMC 上的一份测试目录，第二次采样结束后自动对比。下文用 `run-example` 标识这一组结果，复测时将两条采样命令中的编号一起改成新值，例如 `run-next`。

### 1.1 测试机和板卡

测试机需要可运行仓库的 `cargo board`、`cargo xtask` 命令，以及安装了 `pexpect` 的 Python 3。以下启动命令均在仓库根目录的交互式终端执行。将 `<board-type>`、`<board-server>`、`<board-port>` 替换为实际板型、服务器地址和端口。两次启动需使用同一块物理板。

本用例按 RK3588 Orange Pi 5 Plus 的八核 eMMC 布局配置。裸机和八核客户机都使用 `/componentized-kernel/guest/linux/6.1.99-rockchip-rk3588`，确保比较两侧使用同一份内核。两侧按顺序使用同一个 Ubuntu 根分区 `/dev/mmcblk0p2`，客户机通过 eMMC 直通访问。保留这套环境可以和原有 6.1.99 测试对照。四类设备测试使用的 7.1 内核和 VirtIO 根盘不参与本项采样。本板 eMMC 使用 `/mmc@fe2e0000`，配置中禁用的 `/mmc@fe2c0000` 对应可移动 SD 卡槽。

### 1.2 板端启动文件

[裸机启动脚本](boot-native.py) 从 U-Boot 的 `mmc 0:2`（Linux 中的 `/dev/mmcblk0p2`）加载以下三个文件。[八核客户机配置](linux-smp8-host-fixed.toml) 通过 `kernel_path` 引用其中的内核。客户机不声明 native CPU DVFS；物理 CPU 调频由 Host 通过 `cpufreq.fixed_frequency_hz=1800000000,2256000000,2256000000` 固定，Linux 裸机侧由 `measure.sh native` 固定到同一组实际 OPP 并核对真实频率。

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

将本用例的 [measure.sh](lmbench/measure.sh)、[compare.py](lmbench/compare.py)、[contract-check.sh](lmbench/contract-check.sh) 和解包目录放到板端以下位置。同步前核对三份脚本的 SHA-256，保留两个 Shell 脚本的执行权限和已有的 `results/`。启动脚本 [boot-native.py](boot-native.py) 只在测试机使用。

```text
/componentized-kernel/guest-tests/lmbench/
├── measure.sh
├── compare.py
├── contract-check.sh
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
./measure.sh native run-example
```

正常完成时，终端会打印 `Measurement complete.` 和下一条客户机采样命令。如需中途停止，按 **Ctrl+C**，下次采样换用新的运行编号。等脚本清理完成并返回 root 提示符后，按 **Ctrl+A**，松开后按 **x** 释放板卡，等待测试机终端恢复。不要在采样中途断开串口。

## 3. 客户机采样

返回测试机的仓库根目录，执行以下命令。[构建配置](build-aarch64-unknown-none-softfloat.toml) 使用 `Info` 日志并编译 `ax-driver/rk3588-cpufreq` 宿主调频驱动，不声明 native 委托。[客户机配置](linux-smp8-host-fixed.toml) 分配 8 个 vCPU 和 2 GiB 内存，使用 passthrough 地址空间但不声明 native CPU DVFS 或 virtual-cpufreq；物理 CPU 调频由 Host 固定 OPP 持有，客户机没有物理 CPU power bindings。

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

看到客户机的 `#` 提示符后，先确认客户机没有任何物理 CPU 调频入口，再执行采样。使用与裸机相同的编号；`HOST_FIXED_KHZ` 必须来自本次 AxVisor 串口日志中 Host cpufreq 确认的三个频域实际交付频率（kHz，顺序与裸机三个 policy 一致），不能填请求值进行猜测：

```sh
cd /componentized-kernel/guest-tests/lmbench
./contract-check.sh &&
HOST_FIXED_KHZ=1800000,2256000,2256000 ./measure.sh guest run-example
```

`contract-check.sh` 会按需挂载并恢复 `/proc` 和 `/sys`，确认八个 CPU 在线且设备树可读。看到 `ISOLATION_PASS` 表示客户机没有物理调频入口。检查失败时停止采样。若使用板端旧脚本，先确认这两个文件系统已挂载并检查 `/proc/device-tree/cpus/`，避免误判。

测试结束后还要核对宿主三个频域的 `confirmed delivered OPP ... under fixed policy` 日志。若热控改变了实际频率，则本组数据不能作为固定频率对照。

等待终端打印 `Overall result`、`Passed` 和 `Report`。返回 `#` 后，按 **Ctrl+X**，松开后按 **h** 返回 AxVisor，再按 **Ctrl+A**、**x** 释放板卡。

## 4. 采样与判定

每侧只运行一次 `measure.sh`，10 轮共采集 230 个样本。脚本测量 23 项，覆盖系统调用、进程创建、上下文切换、内存复制、内存访问延迟、管道、Unix socket、信号量、信号、缺页和缓存读取。

### 4.1 自动采样

脚本自动准备最小 Linux 环境，并将本次更改限制在采样期间。重复使用已有同侧结果的编号时，脚本拒绝覆盖。

1. 按需挂载 `/proc`、`/sys`。如果根分区只读，临时将其重新挂载为可写。
2. 裸机 Linux 保存每个 CPU 调频域的频率下限，将下限提高到该域当前允许的上限，保留原调频策略；Host 固定 OPP 客户机没有 guest cpufreq，记录 `frequency_mode=host_fixed` 并核对 `HOST_FIXED_KHZ` 与裸机实测三频域读数一致。
3. 将 LMBench 绑定到 CPU 4，校准后运行 10 轮。脚本设置 `ENOUGH=100000`，每次调用使用 `-N 1`。每个内部计时窗口的目标为 0.1 秒，每项保留 10 个独立输出。一条命令可能包含多个窗口。内存访问延迟按 128 字节步长扫描，取 32 KiB、256 KiB、2 MiB 和 16 MiB 四个数据点。
4. 实时打印各项结果，最后汇总每项的样本数和中位数。裸机采样前后读取实际频率；Host 固定 OPP 客户机核对主机日志导出的 `HOST_FIXED_KHZ` 三频域读数与裸机实际读数偏差不超过 1%。两次数据齐全后自动运行 `compare.py`。
5. 退出时恢复频率下限，清理临时文件，将结果同步到 eMMC，恢复脚本改动的挂载状态。

LMBench `loop_o` 会把校准测得的负差值截断为 `0.00000000`；虚拟化环境下的计时噪声可能触发该情况。若 `loop_o` 返回非正值，脚本至多重试 3 次；仍非正时判定校准失败并退出，不伪造校准值，也不放宽比较门槛。

上下文切换只测 `context-switch-8`。脚本在 CPU 4 上运行 `lat_ctx -N 1 -s 16 8`，8 个 Linux 进程通过管道轮流传递数据，每个进程的工作集为 16 KiB。按 [LMBench 的计算方式](https://github.com/intel/lmbench/blob/master/src/lat_ctx.c#L85-L112)，每次切换耗时已经扣除了单进程管道操作和工作集访问基线 `ovr`。该值反映 Linux 进程之间的切换开销。

### 4.2 中位数与开销判定

每个测项分别对裸机和客户机的 10 个读数从小到大排序，取第 5 和第 6 个读数的算术平均值作为该侧中位数。脚本使用同一批次两侧的中位数计算开销，保留全部原始样本。

- 时延越低越好，开销为 `(客户机中位数 / 裸机中位数 − 1) × 100%`。
- 带宽越高越好，开销为 `(1 − 客户机中位数 / 裸机中位数) × 100%`。

判定使用未舍入的开销。23 项均 ≤ 5% 时输出 `PASS`，任一项超标时输出 `FAIL`。负值表示该组客户机时延更低或带宽更高。比较器发现样本不完整、频率模式不受支持或两侧记录的对比条件不匹配时输出 `INVALID`。当前支持 `linux_cpufreq`/`linux_cpufreq` 与 `linux_cpufreq`/`host_fixed` 两种频率模式，并继续核对三频域读数在 1% 内一致。

### 4.3 结果文件与复算

两侧采样完成后，脚本自动生成中位数报告。以 `run-example` 为例，板端 `/componentized-kernel/guest-tests/lmbench/results/run-example/` 下包含以下文件。

| 文件 | 内容 |
| --- | --- |
| `native.log`、`guest.log` | 各侧的测量日志、样本数和中位数 |
| `native.tsv`、`guest.tsv` | 各侧的原始样本、频率、内核和工具信息 |
| `comparison-median.tsv` | 各项的裸机中位数、客户机中位数、开销和判定 |

在板端的 `/componentized-kernel/guest-tests/lmbench/` 目录可直接复算。在测试机复算时，将同一编号的两份采样 TSV 复制到本用例的 `lmbench/results/run-example/`，在 `lmbench/` 目录执行相同命令。

```sh
python3 compare.py results/run-example/native.tsv results/run-example/guest.tsv
```

比较器只接受 10 轮、每个内部计时窗口目标为 100 ms 的样本，固定使用中位数。轮数或时间窗口不符时输出 `INVALID`。比较器还会校验固定的 23 个测项，以及两侧各自记录在 TSV 元数据中的 LMBench `timing_o`、`loop_o` 校准值。字段必须存在且为有效数值（`timing_overhead_us` 非负、`loop_overhead_us` 为正），并在对比输出中列出。两侧校准值是各自运行环境的实测开销，允许不同，不能要求逐值相等；缺少测项、出现额外测项或校准元数据缺失/非法时输出 `INVALID`，不会生成有效对比报告。文件系统可写时，结果写入 `guest.tsv` 所在目录的 `comparison-median.tsv`。文件系统只读时，终端仍会打印完整结果和判定，并提示 `Report: not saved (read-only file system)`。已有报告保持不变，无需重新挂载根分区。

在测试机执行 `python3 -B lmbench/test_compare.py` 可离线检查比较器。保留旧批次及其对应版本的脚本。旧批次若含额外测项，当前比较器会返回 `INVALID`。验收时使用新编号，在两侧用同一版脚本重新采集全部 23 项。
