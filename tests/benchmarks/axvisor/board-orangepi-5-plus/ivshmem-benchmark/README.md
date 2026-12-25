# Orange Pi 5 Plus Linux 与 Zephyr ivshmem 往返基准

本用例验证 AxVisor 下 Linux 客户机与 Zephyr 客户机通过 `ivshmem-pci` 往返传输数据。Linux 在 Zephyr 就绪后发起请求，Zephyr 暂存并原样回显，Linux 接收后完成全量校验。实现位于 [Linux 发起端](./linux/main.c) 与 [Zephyr 回显端](./zephyr/src/main.c)。

从源码构建归档时，tgosimages 的 `scripts/apps/ivshmem-board-artifacts.sh` 需要使用本目录下的 `linux/main.c` 和 `zephyr/`，并将 `roundtrip.h` 纳入源文件校验。公共驱动和协议仍由 `apps/` 提供。板上的部署路径不变。

## 1. 部署

部署使用兼容当前测例和 Orange Pi 5 Plus 平台的 tgosimages `orangepi.tar.xz`。归档可以由 tgosimages 正式发布流程提供，也可以从本地 tgosimages 构建得到。实际路径通过 `archive` 和 `board_root` 参数指定。

### 1.1 选择归档

归档应包含 `ivshmem/manifest.toml`、`ivshmem/SHA256SUMS` 和完整的 `ivshmem/benchmark/`。先根据 `manifest.toml` 的来源信息选择归档，并核对其中的 `linux_release`。Linux `Image`、配套的 `ivshmem.ko`、`ivshmem-linux-bench` 以及 Zephyr 的 `zephyr.bin`、`zephyr.dtb` 必须全部来自同一归档。

[板级 TOML](./board-orangepi-5-plus.toml) 会读取客户机的 `uname -r` 并与固定字符串比较，成功正则也检查同一 release。板级配置中的内核 release 检查必须和所选归档 `manifest.toml` 的 `linux_release` 一致，换内核时二者同步修改。

### 1.2 安装资产

归档中的 `ivshmem/benchmark` 原样对应已挂载 SD 分区中的 `/guest/ivshmem/benchmark`。下面列出本测例使用的清单文件和五项运行文件，五项运行文件从同一目录安装到对应的板端路径。

```text
ivshmem/
├── manifest.toml
├── SHA256SUMS
└── benchmark/
    ├── linux/Image
    ├── linux/ivshmem.ko
    ├── linux/ivshmem-linux-bench
    ├── zephyr/zephyr.bin
    └── zephyr/zephyr.dtb
```

`Image`、`ivshmem.ko`、`zephyr.bin` 和 `zephyr.dtb` 安装为 `0644`，`ivshmem-linux-bench` 安装为 `0755`，安装后的文件和目录由 root 拥有。下面的命令以 root 运行整段，解包或 `SHA256SUMS` 校验失败时立即中止，`set -eu` 覆盖整段流程，`trap` 在退出时清理临时目录。

```sh
sudo sh -eu <<'SH'
archive=/path/to/orangepi.tar.xz
board_root=/path/to/mounted-sd-root
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
tar -xJf "$archive" -C "$work"
(cd "$work/ivshmem" && sha256sum -c SHA256SUMS)
target="$board_root/guest/ivshmem/benchmark"
source_tree="$work/ivshmem/benchmark"
install -d -m 0755 -o root -g root "$target/linux" "$target/zephyr"
install -m 0644 -o root -g root "$source_tree/linux/Image" "$source_tree/linux/ivshmem.ko" "$target/linux/"
install -m 0755 -o root -g root "$source_tree/linux/ivshmem-linux-bench" "$target/linux/ivshmem-linux-bench"
install -m 0644 -o root -g root "$source_tree/zephyr/zephyr.bin" "$source_tree/zephyr/zephyr.dtb" "$target/zephyr/"
SH
```

安装完成后卸载 SD 分区，再把卡放回板卡。

## 2. 板端准备

板卡需要已有可启动的 Linux 根文件系统、普通用户自动登录和受限 sudo 授权。这些前置条件由板端系统维护，不由基准归档提供。

[Linux VM 配置](./guest-linux.toml) 从 `/dev/mmcblk0p2` 的 ext4 根分区启动，不设置 `dtb_path`，由 AxVisor 生成客户机 DTB，也不使用 initramfs。[Zephyr VM 配置](./guest-zephyr.toml) 使用归档中的 `zephyr.dtb`。CPU、内存和禁用节点以对应 TOML 为准。

Linux 启动后应自动登录 `orangepi` 并出现 `orangepi@orangepi5plus:~` 提示符。`/sbin/init`、根分区内容和自动登录都属于当前板测的前置条件。

测试通过 `sudo -n` 加载模块并运行基准程序，因此 sudo 不得要求密码。当前板测只需要下面两条精确授权，路径必须与部署目录一致。

```text
orangepi ALL=(root) NOPASSWD: /usr/sbin/insmod /guest/ivshmem/benchmark/linux/ivshmem.ko, /guest/ivshmem/benchmark/linux/ivshmem-linux-bench ""
```

`ivshmem.ko`、`ivshmem-linux-bench` 以及它们的所有上级路径必须由 root 拥有。sudo 要求密码、程序不可执行或字符设备未出现都会使准备阶段失败。

## 3. 运行验收

板端准备完成后，从 TGOSKits 仓库根目录通过统一性能入口运行板测：

```sh
cargo xtask benchmark --os axvisor --test ivshmem
```

统一入口固定沿用基准清单中的 Orange Pi 5 Plus 构建和板卡配置，不接受 `--board-config` 或 `--board-type` 覆盖；需要显式指定配置时使用下面的底层板测入口。这里的“两端”是 AxVisor 下的 Linux 与 Zephyr 客户机，不走 Starry 与宿主 Linux 的配对路径。实体板卡必须由板卡服务分配，持久根分区中的 Linux、模块、程序和 Zephyr 资产必须与本次归档一致。

需要排查固件、U-Boot、串口或原板测协议时，仍可直接运行底层 AxVisor 板测入口；下面的命令选择当前用例和板服务中的 Orange Pi 5 Plus 板卡类型，板级 TOML 控制整体超时与失败正则：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus --test-case ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

性能清单把本用例与 [延迟基准](../ivshmem-latency/README.md) 合并成同一个板卡 check（`test-axvisor-self-hosted-board-orangepi-5-plus-ivshmem`）：清单中的单个 `[[check.suite]]` 在 `orangepi-5-plus` 板卡下同时登记 `board-orangepi-5-plus/ivshmem-benchmark` 与 `board-orangepi-5-plus/ivshmem-latency`。需要与延迟用例共享一次上板时，从 TGOSKits 仓库根目录运行：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus --test-case ivshmem-benchmark,ivshmem-latency
```

任务等待 Linux 自动登录，检查 `uname -r` 为板级 TOML 记录的 release，确认模块和程序可用，通过 `sudo -n` 加载 `ivshmem.ko` 并等待 `/dev/tgos-ivshmem-*` 出现。随后测试启动 VM 2，再运行 `/guest/ivshmem/benchmark/linux/ivshmem-linux-bench`。

准备成功标记包含实际内核 release 和 PCI 地址，运行结果给出每档成功操作的平均带宽及累计传输计数。示例使用占位符，实际值以归档、板级 TOML 和本次日志为准。

```text
IVSHMEM_LINUX_PREPARE_READY release=<linux-release> device=/dev/tgos-ivshmem-<PCI 地址>
[test_output] average sendBandwidth = <发送速率> MB/s, average receiveBandwidth = <接收速率> MB/s, testTime = <轮数>, datasize = <字节数>
AXVISOR_IVSHMEM_BENCH_RESULT=PASS mode=roundtrip cases=<档数> testTime=<轮数> sent_bytes=<字节数> received_bytes=<字节数> verified_chunks=<块数>
IVSHMEM_LINUX_INIT BENCHMARK_EXIT=0 stable=idle
IVSHMEM Zephyr benchmark echo pass bytes=<字节数> chunks=<块数> mode=roundtrip
```

验收需要同时看到 Linux 准备标记、各档带宽结果、Linux 正常退出和 Zephyr 回显结束标记。板级 TOML 还覆盖客户机启动失败、根设备等待、模块准备失败、段错误以及两端基准 `FAIL`。

## 4. 指标口径

当前实现的验收矩阵为 256 KiB、512 KiB、1 MiB 和 10 MiB 四档，每档 100 轮。该矩阵描述当前归档和板级 TOML 的实测配置，后续发布应以实际归档与 TOML 为准。

Linux 启动时初始化随机源缓冲区，并在每轮结束后随机修改少量字节。发送回调读取 `len/4` 个源字节，把每个字节零扩展为 `uint32_t` 并写满载荷。接收计时扫描每 128 个 32 位字读取一次，并按模 2^32 求和。完整回传校验在计时扫描之后执行，覆盖每个载荷字节。负载形状和微秒计时窗口对齐参考 `testBandwidth`，当前实现见 [Linux 基准程序](./linux/main.c) 和 [基准参数和统计](./roundtrip.h)、[共享帧协议](../../../../../apps/common/ivshmem/include/tgos_ivshmem_app.h)。

`sendBandwidth` 是 Linux 单次成功发布操作的平均速率，窗口包括共享写回和描述符提交。`receiveBandwidth` 是 Linux 单次成功读取操作的平均速率，窗口包括读取协议、接收扫描和归还共享槽。失败轮询、等待 Zephyr 回传、控制帧和完整校验时间不进入窗口。Zephyr 负责自动回显和计数核对，不进入 Linux 侧带宽窗口。

日志字段沿用 `MB/s` 字样，数值实际按 MiB/s 计算。`testTime` 是每档轮数，`datasize` 是单个方向一轮传输的字节数，`sent_bytes`、`received_bytes` 和 `verified_chunks` 是整个测例的累计计数。

这两个带宽分别描述两个成功操作窗口，不能相加当作往返链路总吞吐，也不能把其中一项解释成完整往返延迟。往返完成由两端计数、全量校验、Linux 正常退出和 Zephyr 回显结束标记共同确认。
