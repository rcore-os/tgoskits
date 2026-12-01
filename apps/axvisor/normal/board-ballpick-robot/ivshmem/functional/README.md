# Linux、StarryOS 与 Zephyr 原生 ivshmem 通信

## 1. 功能与拓扑

本目录验证同一 AxVisor 启动中的 Linux、StarryOS 与 Zephyr 通过原生 ivshmem link 完成请求和回复。三台客户机使用同一个 write-back message-lane profile，各自独占本地 output，并直接连接另外两个 peer。测试只覆盖功能链路、超时取消和 VM reset 后恢复，不承担吞吐或中断时延基准。

### 1.1 客户机与 peer

三台 VM 的 ID、CPU 拓扑和名称保持稳定，peer ID 则决定消息目标。Linux 与 StarryOS 使用静态 POSIX 程序 `/usr/bin/ivshmem-roundtrip`，Zephyr 使用 shell 命令 `ivshmem`。shell 提示符是自动流程定位控制台的依据，因此启动脚本和 initramfs 必须保持这些值。

| VM | 客户机 | peer ID | 交互 shell | 工作负载入口 |
| --- | --- | ---: | --- | --- |
| 1 | Linux | 0 | BusyBox `sh`，`root@linux-ivshmem:~#` | `/usr/bin/ivshmem-roundtrip` |
| 2 | StarryOS | 1 | BusyBox `sh`，`root@starry-ivshmem:~#` | `/usr/bin/ivshmem-roundtrip` |
| 3 | Zephyr | 2 | Zephyr shell，`zephyr:~$` | `ivshmem` |

`configs/linux-smp1.toml`、`configs/starry-smp1.toml` 和 `configs/zephyr-smp1.toml` 都声明 `max_peers = 3` 和 `output_size = 0x18000`，并省略 `common_size`、`message_lanes` 与 `bar2_cache`；`common_size` 默认取 0，默认 profile 启用 message lanes 并选择 Write-Back。`IvshmemPciOptions` 在首次 reservation 时固定这组 profile，后续 peer 只要解析结果不同就会拒绝启动。

### 1.2 命令与 RTT

命令参数中的 peer ID 是 profile 内的远端 slot，不是 VM ID。超时单位为毫秒，省略时为 30000；`send` 发起五轮请求并等待回复，`reply` 等待五轮请求并逐条回复。共享状态机 `ballpick_ivshmem_run()` 在每条退出路径关闭句柄，POSIX 信号处理只设置取消标志。

```text
# Linux 或 StarryOS
/usr/bin/ivshmem-roundtrip send <peer-id> [timeout-ms]
/usr/bin/ivshmem-roundtrip reply <peer-id> [timeout-ms]

# Zephyr
ivshmem send <peer-id> [timeout-ms]
ivshmem reply <peer-id> [timeout-ms]

# POSIX background job
/usr/bin/ballpick-ivshmem-job start <send|reply> <peer-id>
/usr/bin/ballpick-ivshmem-job result <send|reply> <peer-id>
```

发送端最终的 PASS 行必须以五轮交换的平均 RTT 结尾，格式为 `rtt_us=N`；回复端 PASS 行在 `count=5` 后结束，不附加 RTT 字段。自动 fixture 分别校验这两个明确的 PASS 形状。

镜像归档的构建阶段把 `guest-job.sh` 安装为 `/usr/bin/ballpick-ivshmem-job`。`start` 为每次调用创建新的临时日志和状态文件，后台启动固定 30000 ms 的 roundtrip，等待真实 WAITING 后返回；`result` 等待同一次调用的子进程结束，只在状态为 0 时显示原 PASS 日志。这样串口只需接收短命令，不需要一次传入多行 shell 程序。

## 2. 资产与配置

功能用例不再通过 `guest-builds.toml` 或 shell `host_prepare` 准备资产。启动镜像在 tgosimages 构建机使用 [`scripts/apps/ivshmem-board-artifacts.sh`](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh) 构建；builder 从包含当前 `client/`、`guest-init.c`、`guest-job.sh` 和 `linux-init.sh` 的 TGOSKits Git ref 检出源码。TGOSKits 执行机不需要安装或配置 tgosimages，也不会运行 shell 资产准备。

### 2.1 手动部署

在板卡原生 Linux 中将镜像归档的 `guest` 子树复制到板卡根文件系统。该步骤由操作者显式执行，不在 `cargo xtask` 启动流程中运行：

```sh
cp -a <archive-root>/guest/. /guest/
```

复制后必须存在以下固定路径：

```text
/guest/ivshmem/ballpick/
├── linux/
│   ├── Image
│   └── initramfs.cpio.gz
├── starry/
│   ├── orangepi-5-plus
│   └── initramfs.cpio.gz
└── zephyr/
    ├── zephyr.bin
    └── zephyr.dtb
```

板卡宿主按 `board-ballpick-robot-ivshmem.toml` 的 `/dev/mmcblk0p2` ext4 bootargs 启动，因此 AxVisor 能通过根文件系统访问上述 `/guest` 路径。功能 guest 不再依赖 host initramfs 中的临时资产。

### 2.2 镜像内容

Linux initramfs 的 `/init` 由 `linux-init.sh` 提供：挂载 proc、sysfs 和 devtmpfs，校验 `uname -r`，加载 `/lib/modules/ivshmem.ko`，检查 `/dev/tgos-ivshmem-*` 后进入 BusyBox shell。StarryOS initramfs 由 `guest-init.c` 直接 `execve` BusyBox 和 profile；若 BusyBox 动态链接，则同时放入匹配的 musl loader。Zephyr 使用配套的 `zephyr.bin` 和 runtime `zephyr.dtb`，保留 UART6 与虚拟 PL011 控制台。

### 2.3 客户机配置

Linux 与 StarryOS 使用已验证的 `0x4008_0000` entry/load，ramdisk 保持在 `0x5000_0000`。它们的内核 DTB 来自 AxVisor 根据宿主设备图派生的 guest tree；配置只指定 `dtb_load_addr`，不提供私有 `dtb_path`。

Zephyr `.bin` 是 bootable ARM64 Image header，首条指令为 32-bit branch，`0x38` 处为 `ARMd` magic；在 `CONFIG_ARM_MMU` 默认配置下，entry 和 kernel load 都固定为 `0x4000_0000`。runtime DTB 通过 `dtb_load_addr = 0x4700_0000` 显式装载。

| 文件 | 关键边界 |
| --- | --- |
| [configs/linux-smp1.toml](configs/linux-smp1.toml) | VM1，peer 0，Linux Image 与 initramfs |
| [configs/starry-smp1.toml](configs/starry-smp1.toml) | VM2，peer 1，StarryOS kernel 与 initramfs |
| [configs/zephyr-smp1.toml](configs/zephyr-smp1.toml) | VM3，peer 2，Zephyr BIN/DTB、UART6 直通和虚拟 PL011 |

三个 guest 配置中的 `group_id`、`max_peers` 和 `output_size` 必须保持一致，并解析出相同的 common 区大小、message-lane 与 cache profile。当前配置省略 `common_size`、`message_lanes` 和 `bar2_cache`，由默认值得到 0、lanes 和 Write-Back。修改任一字段时，应同时替换整条 link 的三端产物，不能只迁移一台 guest。

## 3. 运行方法

自动执行和交互执行使用同一组 checked-in guest 配置。默认板型为 `BallPick-Robot`，Zephyr guest 继续通过 UART6 passthrough 使用物理串口；自动入口按 fixture 的 `shell_check_steps` 注入命令，交互入口只启动宿主，客户机与应用命令由测试者输入。

### 3.1 自动板卡执行

在将镜像归档的 `guest` 子树复制到板卡 `/guest` 后，从 TGOSKits 仓库根目录选择现有 app board 分组。manifest 默认使用仓库统一的 `BallPick-Robot`，正常命令不需要板型覆盖。

```bash
cargo xtask axvisor app board -g normal \
  -t board-ballpick-robot/ivshmem/functional \
  --server <服务地址> --port <端口>
```

只有当本地板卡 runner 实际注册了等价物理 UART6 profile 时，才需要显式追加
`--board-type OrangePi-5-Plus-Robot-UART6` 覆盖默认值。

该入口通过 `build-aarch64-unknown-none-softfloat.toml` 直接引用 `functional/configs/` 下 checked-in 的客户机配置。`board-ballpick-robot-ivshmem.toml` 设置 `axvisor.vm_start=1,2,3`，并使用新的临时日志目录隔离每轮结果。

### 3.2 交互启动

需要逐条观察命令时，可以加载 `configs/uboot-shell.toml`。交互配置不设置 `axvisor.vm_start`，看到 `axvisor:/$` 后依次启动三台客户机。

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/ivshmem/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/ivshmem/functional/configs/uboot-shell.toml \
  --server <服务地址> --port <端口>

vm start 1
vm start 2
vm start 3
vm list
```

从 guest 返回宿主时按 Ctrl+X，松开后按 `h`。`vm console <id>` 只连接已经运行的 guest；超时或取消检查应位于正常运行链路之后，避免把预期错误当作普通链路成功。

### 3.3 链路顺序

自动流程先完成三条链路，每条链路要求发送端和回复端各输出一次 PASS，并验证五轮请求回复。

1. Linux peer 0 发送到 Zephyr peer 2，Zephyr 回复 Linux。
2. Linux peer 0 发送到 StarryOS peer 1，StarryOS 回复 Linux。
3. Zephyr peer 2 发送到 StarryOS peer 1，StarryOS 回复 Zephyr。

链路的发送端都必须显示五轮平均 RTT `rtt_us=N`，回复端则应以 `count=5` 结束。某条链路只看到一端 PASS 时不得判定通过；另一端仍需从独立日志或当前控制台验证自己的 PASS。

## 4. 结果与恢复

以下输出是自动 fixture 应观察到的稳定 contract。它们描述验收条件，不代替主代理实际运行产生的板卡日志和结论。

### 4.1 稳定标记

所有运行标记都从行首开始，并带本地 peer、远端 peer、模式、超时或错误信息。发送和回复使用同一套标记，测试据此区分等待、成功、超时、取消和失败。

| 标记 | 含义 |
| --- | --- |
| `BALLPICK_IVSHMEM_WAITING local=N peer=N mode=send\|reply timeout_ms=N` | 命令已经开始等待对端 |
| `BALLPICK_IVSHMEM_PASS local=N peer=N mode=send count=5 rtt_us=N` | 发送端完成五轮请求回复，并报告平均 RTT |
| `BALLPICK_IVSHMEM_PASS local=N peer=N mode=reply count=5` | 回复端完成五轮请求回复，行尾不带 RTT |
| `BALLPICK_IVSHMEM_TIMEOUT local=N peer=N mode=send\|reply timeout_ms=N elapsed_ms=N` | 请求超时 |
| `BALLPICK_IVSHMEM_CANCELED local=N peer=N mode=send\|reply timeout_ms=N elapsed_ms=N` | 用户主动取消 |
| `BALLPICK_IVSHMEM_FAIL local=N peer=N mode=send\|reply error=N elapsed_ms=N` | 协议、打开、收发或关闭失败 |

正常链路的 PASS 必须包含 `count=5`。发送端缺少 `rtt_us=N` 或回复端附加 RTT 字段都不符合当前 contract，自动 fixture 不会把这类输出视为通过。

### 4.2 超时与取消

三条链路完成后，在没有 Linux 发送端的情况下，Zephyr 先执行 1 秒 reply 超时检查，再执行 30 秒 reply 并立即用 Ctrl+C 取消。超时应在约 1 秒后返回，取消应在进入等待后的 5 秒内返回。

```text
ivshmem reply 0 1000
ivshmem reply 0 30000
```

超时步骤只接受 `BALLPICK_IVSHMEM_TIMEOUT`，取消步骤只接受 `BALLPICK_IVSHMEM_CANCELED`。随后 Zephyr 必须能够接受新命令，不能继续报告 busy，也不能留下旧句柄。

取消后、任何 reset 之前，fixture 必须在刚才取消的 Zephyr peer0 lane 上重新完成一次请求回复。流程依次重新接入 Linux、启动新的发送 job、重新接入 Zephyr 执行 reply、再重新接入 Linux 收集发送结果。

```text
# 接入 Linux
/usr/bin/ballpick-ivshmem-job start send 2
# 接入 Zephyr
ivshmem reply 0
# 接入 Linux
/usr/bin/ballpick-ivshmem-job result send 2
```

这一步要求 Linux 先输出 `BALLPICK_IVSHMEM_WAITING local=0 peer=2 mode=send`，Zephyr 输出 `BALLPICK_IVSHMEM_PASS local=2 peer=0 mode=reply count=5`，Linux 最终输出带平均 RTT 的 `BALLPICK_IVSHMEM_PASS local=0 peer=2 mode=send count=5 rtt_us=N`。通过后才能进入 reset 阶段。

### 4.3 复位恢复

同一 lane 的取消恢复通过后，自动流程返回宿主，要求三台 VM 均为 `running`，再复位 Zephyr。`reset_vm_by_id()` 的成功输出固定为 `✓ VM[3] reset and started successfully`；fixture 要求该成功标记，不匹配旧 `IvcManager` refusal 文本。

```text
vm list
vm reset 3
vm list
```

两次 `vm list` 都必须显示 VM1、VM2 和 VM3 为 `running`。随后 StarryOS 启动新的 reply job，重启后的 Zephyr 发送新请求，最后由 StarryOS 收集该次 reply job 的结果。

```text
# 接入 StarryOS
/usr/bin/ballpick-ivshmem-job start reply 2
# 接入重启后的 Zephyr
ivshmem send 1 30000
# 接入 StarryOS
/usr/bin/ballpick-ivshmem-job result reply 2
```

该 reset 后链路要求 Zephyr 输出 `BALLPICK_IVSHMEM_PASS local=2 peer=1 mode=send count=5 rtt_us=N`，StarryOS 输出 `BALLPICK_IVSHMEM_PASS local=1 peer=2 mode=reply count=5`。强制删除 UART6 guest 不属于本迁移的功能判定。

## 5. 维护边界

维护该用例时，应同时关注自动 fixture、checked-in guest 配置和 tgosimages 镜像归档契约。协议 wire、C 工作负载和 Zephyr UART6 直通属于既有边界，本文档不要求为配置调整重写这些实现。

### 5.1 文件职责

下表区分手工配置、自动检查和直接参与宿主构建的 guest 配置。

| 文件 | 作用 |
| --- | --- |
| [build-aarch64-unknown-none-softfloat.toml](build-aarch64-unknown-none-softfloat.toml) | AxVisor 构建特性和 checked-in guest 配置列表 |
| [board-ballpick-robot-ivshmem.toml](board-ballpick-robot-ivshmem.toml) | UART6 板型、自动启动、命令注入和结果判定 |
| [configs/uboot-shell.toml](configs/uboot-shell.toml) | 只启动宿主的手工会话 |
| [configs/linux-smp1.toml](configs/linux-smp1.toml) | Linux peer 0 与固定 `/guest/ivshmem/ballpick/linux` 路径 |
| [configs/starry-smp1.toml](configs/starry-smp1.toml) | StarryOS peer 1 与固定 `/guest/ivshmem/ballpick/starry` 路径 |
| [configs/zephyr-smp1.toml](configs/zephyr-smp1.toml) | Zephyr peer 2、`0x4700_0000` DTB GPA、UART6 和虚拟控制台 |

### 5.2 修改约束

修改 guest 资产时保持 Linux/StarryOS initramfs 提示符、Zephyr `ivshmem` 命令名和稳定 marker 不变。自动流程依赖这些文本定位控制台和判断结果；改变任一名称时，应同步更新 `board-ballpick-robot-ivshmem.toml` 以及主代理保存的运行证据，不能用旧日志证明新 fixture 通过。

三份配置直接引用固定板端路径，不再包含路径或地址占位符。需要调整 profile 时，三端必须使用完全相同的 link 字段；需要调整 UART6、PL011、guest RAM 或 PCI 窗口时，还要同步 tgosimages 镜像归档中的 Zephyr 编译期 overlay 与 runtime DTB 生成逻辑。
