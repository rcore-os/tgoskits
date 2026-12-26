# RK3588 板卡上的 AxVisor 应用

本目录仅维护 BallPick-Robot 测试报告所需的内容。新增或迁入的用例须有报告中的明确对应项，
并经人工确认。目录约束见 [AGENTS.md](AGENTS.md)。

本目录集中维护客户机功能、原生 ivshmem、网络、机器人业务和任务切换测量。先选择下表中的场景，再按对应 README 准备资源和运行；不同场景不能同时占用同一块实体板卡或共享同一份可写客户机磁盘。

## 场景选择

场景使用不同的设备分配和判定方式。进入客户机 shell 只证明启动成功，完整通过条件以各应用的结果标记和退出码为准。

### 功能与业务

功能场景提供仓库内交互配置，使用 `cargo xtask axvisor board` 启动后按文档手工操作；自动用例则使用 `cargo xtask axvisor app board`。

| 场景 | 验证内容 | 操作说明 |
| --- | --- | --- |
| `kernel-types` | openEuler Embedded、Ubuntu、Zephyr、StarryOS 和 ArceOS 的功能检查，以及 cyclictest、LMBench 和 IOZone 测量 | [客户机检查](kernel-types/README.md) |
| RK3588 芯片适配 | AxVisor 与 Ubuntu 客户机启动，内核、设备树和 CPU 信息查询 | [芯片适配测试](kernel-types/linux/functional/README.md#21-瑞芯微-rk3588-芯片适配测试) |
| `pci-network` | Linux 直通 PCIe 网卡、驱动、DHCP 和 ping | [物理网络](pci-network/README.md) |
| `virtio-net-peer` | 128 台 ArceOS 的虚拟网络及同次启动下的移除验证 | [虚拟网络](virtio-net-peer/README.md) |
| `robot-real-starry-zephyr` | StarryOS 感知与 Zephyr 控制端协作 | [AKA 联调](robot-real-starry-zephyr/README.md) |
| `robot-real-linux`、`robot-real-starry` | 单个客户机通过 USB 运行摄像头、NPU 与完整捡球程序 | [Linux 机器人检查](robot-real-linux/README.md)、[StarryOS 机器人检查](robot-real-starry/README.md) |
| `linux-guest-checks` | 检查直通 Ubuntu 的 RKNPU 驱动、NPU 设备信息、YOLOv8 图片推理和 Linux 基础功能 | [启动与检查](linux-guest-checks/README.md)、[推理包构建与部署](linux-guest-checks/rknn-yolov8-image/README.md#编译运行包) |
| `four-vm-test` | openEuler Embedded、Linux、Zephyr、ArceOS 同次启动下的功能和并发性能检查 | [四客户机交互检查](four-vm-test/README.md) |

`linux-guest-checks`、`kernel-types/arceos` 和 `four-vm-test` 只提供手工检查，不通过自动用例发现和判定。AKA 还要求相机、控制设备和真实校准文件；其他场景通过不代表机器人业务可用。

### 基准测量

基准按固定工作量采集结果，不能通过只看启动信息代替测量完成。

| 场景 | 工作量 | 正式入口 |
| --- | --- | --- |
| [ivshmem](ivshmem/README.md) | Ubuntu 从既有 VirtIO 根盘启动，手动开始与 Zephyr 的四档共享内存往返测试 | `cargo xtask axvisor board`，由用例交互配置启动 |
| [Orange Pi 5 Plus ivshmem 传输基准](../../../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md) | Linux 发起、Zephyr 回显，四档各 100 次整块往返并全量核验 | `cargo xtask axvisor test board --board orangepi-5-plus --test-case ivshmem-benchmark` |
| [task-switch](task-switch/README.md) | Zephyr 两个线程交替执行，10 组各 1 亿次切换 | 进入 Zephyr Shell 执行 `run_task_switch` |

`task-switch` 通过 `ktest board` 启动专用板测程序，由测试程序设置宿主 vCPU 的 FIFO 策略，并提供人工 Shell 和自动执行入口。

## 配置布局

各应用的 `configs/` 集中保存客户机描述、客户机构建参数和手动启动配置。客户机按现有镜像的启动方式运行。手工测试进入串口后，按各场景的说明补齐所需的挂载和联网操作。

| 文件类型 | 位置 | 原因 |
| --- | --- | --- |
| 客户机描述，如 `linux.toml`、`starry-smp1.toml` | 应用的 `configs/` | 集中维护镜像、磁盘、内存和设备分配 |
| 客户机构建参数，如 `guest-build.toml`、`arceos-guest-build.toml` | 应用的 `configs/` | 由正式构建准备声明或显式命令引用 |
| `uboot-shell.toml`、按操作系统划分的交互配置 | 应用的 `configs/` | 通过 `--board-config` 显式指定 |
| `ci.toml` | 人工触发场景的根目录 | `mode = "manual"` 声明该场景由测试人员发起 |
| 自动发现的 `board-*.toml`、`build-*.toml` | 原有应用或子测例目录 | 保留现有发现、构建和选择入口 |
| `guest-builds.toml` | 与对应运行配置相邻 | 运行器从该位置读取客户机构建准备声明 |

`vm_configs` 使用工作区路径引用移动后的客户机描述；`arceos_build_configs` 则相对 `guest-builds.toml` 所在目录解析。新增场景时按这两个字段各自的路径语义填写，不能直接复制另一目录的相对路径。

`kernel-types` 下各系统把客户机配置和交互启动配置放在各自的 `configs/`。已登记的 `robot-real-linux` 和 `robot-real-starry` 仍由 AxVisor Nightly 调度。

## 运行环境

命令从 TGOSKits 仓库根目录执行。启动和连接板卡时，显式传入 `--board-type <板卡类型> --server <服务地址> --port <端口>`，将占位符替换为实际值。

### 服务与工具链

先查询服务中的板卡类型和可用性，交叉工具链路径按本机安装位置调整。`board ls` 查询整个服务的板卡列表，只传服务地址和端口；实际启动时再指定板卡类型。

以下命令从 TGOSKits 仓库根目录执行，配置文件直接使用仓库内路径。

```bash
export PATH=/opt/aarch64-linux-musl-cross/bin:$PATH
cargo xtask board ls --server <服务地址> --port <端口>
cargo xtask axvisor app board -g normal -t board-ballpick-robot --list \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

`--list` 只展示自动用例，不构建或占用板卡。交互配置使用 `configs/` 下不以 `board-` 开头的文件名，通过 `--board-config` 显式指定。

### 镜像与文件系统

各应用的 `vm_configs` 决定打包的客户机描述；`/guest` 绝对路径由板卡 AxVisor 宿主读取。Linux 和 StarryOS 常用的独立磁盘分别是 `rootfs-aarch64-orangepi-jammy-0.img` 和 `-1.img`。部署时先备份原文件，再配套替换内核、DTB 和 rootfs，执行 `sync` 后释放原生 Linux 会话。

`linux-guest-checks` 使用 `/guest/linux/orangepi-5-plus`、板卡原生 Ubuntu 根分区和 `/guest/axvisor/npu/` 下的推理包。ArceOS 功能用例使用板端预置的 `/guest/arceos/arceos-vm-shell.bin`。ArceOS 网络客户机由本仓库构建。Zephyr 任务切换使用板端预置的 `/guest/zephyr/task-switch/`。openEuler Embedded 使用官方内核和独立根盘，详见[镜像准备](kernel-types/README.md#openeuler-embedded-镜像)。其他发布资源和工具由 tgosimages 提供。

## 结果与会话

交互入口负责保持串口，自动入口负责按配置执行和判定；两种方式的退出码含义不同。

### 通过条件

手工运行时，保存客户机命令、输出和退出码，并按各 README 的完整检查项判定。自动运行时，要求目标成功标记与外层命令返回 0 同时成立。计时结果只描述本次环境，不能将某次测量值写成所有板卡必须达到的值。

### 退出与记录

`Ctrl+X` 后按 `h` 返回 AxVisor，`Ctrl+A` 后按 `x` 结束串口会话。Linux、StarryOS 的文件写入完成后先执行 `sync`；涉及直通设备的场景按应用说明执行关机或板级复位，不用 VM 重置替代设备回收。

记录源码版本、发布版本、内核与 DTB 摘要、磁盘来源、运行命令及日志。历史通过记录不能替代修改后的实测；启动停滞、退出失败和未完成的阶段应独立记录。

### 板卡复核入口

从仓库根目录使用仓库内的 StarryOS 交互配置启动宿主，直接指定配置路径和板卡连接参数。该配置启动 VM1，测试命令由测试者手动输入。

```bash
cargo xtask axvisor board \
  --config apps/axvisor/normal/board-ballpick-robot/kernel-types/starry/functional/build-aarch64-unknown-none-softfloat.toml \
  --board-config apps/axvisor/normal/board-ballpick-robot/kernel-types/starry/configs/starry-uboot-shell.toml \
  --board-type <板卡类型> --server <服务地址> --port <端口>
```

在 AxVisor Shell 中确认 VM1 正在运行并进入串口。

```text
vm list
vm console 1
```

进入 StarryOS 客户机的 Shell 后，按 [StarryOS 功能测试](kernel-types/README.md#starryos-功能测试) 依次检查系统信息、文件读写和网络。

通过后按 Ctrl+X、h 返回宿主，执行 `vm reset 1`。确认 VM1 恢复为 `running` 后再次进入串口并重复三项检查，共复位三轮。
