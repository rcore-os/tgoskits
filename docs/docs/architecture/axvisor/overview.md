---
sidebar_position: 1
sidebar_label: "概览"
slug: /architecture/axvisor
---

# Axvisor 架构

Axvisor 是第一类虚拟机管理程序。平台工程把 `axvisor` 内核库链接成宿主镜像，内核使用共享运行时提供的调度、内存和文件系统服务，虚拟化后端负责客户机的创建与执行。

本文聚焦 Axvisor 的组织原理、配置体系与关键执行路径。若需要先运行虚拟开发板示例，请先阅读 [Axvisor 快速上手](/docs/quickstart/axvisor)。客户机设计按职责分为[客户机配置](./guest-configuration.md)、[资源规划](./machine-profile.md)、[设备运行时](./device-runtime.md)和[客户机控制台](./guest-console.md)四篇文档。AxVM 内部怎样区分共同架构动作、部分架构能力和单一实现，见[《AxVM 分层能力接口设计》](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/axvm-capability-layering.md)。

## 系统定位

适配新板时，先确认处理器支持虚拟化，再为宿主分配内存、中断和存储资源。宿主完成启动后，根据客户机清单和镜像创建虚拟机。仅需在串口管理客户机时，可以关闭网络和网页管理，保留用于读取配置和镜像的文件系统。

## 架构概览

从 `platforms/axplat-dyn/bin/axvisor/src/main.rs` 开始阅读。实线表示启动或调用，虚线表示构建时提供的配置。

```mermaid
flowchart TD
    P["动态平台装配 Machine"] --> H["主核 Kernel::run_rust_main"]
    P --> AP["从核 Kernel::start_secondary"]
    H --> R["ax-runtime 初始化宿主"]
    R --> M["平台 main 调用 axvisor::run"]
    B["板卡配置与客户机镜像"] -.-> M
    M --> C["挂载根文件系统并读取清单"]
    C --> S["验证启动选择"]
    S --> G["AxvmManager"]
    G --> V["axvm 创建并运行客户机"]
    M --> T["串口命令行与可选网页管理"]
    T --> G
```

## 分层职责

需要自带虚拟化后端的平台可以调用 `axvisor::Kernel::<Machine>::new(boot).run(application)`，将客户机管理交给自己的启动函数。平台通过 `axvisor::backend::GuestBackend` 接入客户机操作，并用 `boot_guests` 复用启动选择逻辑。接口示例在 `tests/contracts/axvisor-backend/`。官方平台选择内置的 AxVM 实现。

## 运行时模块

下表中的内核路径相对于 `kernels/axvisor/src/`。需要定位具体处理器行为时，再进入 `components/virtualization/axvm/src/arch/`。

| 位置 | 职责 |
| --- | --- |
| `lib.rs`、`run.rs` | 接收启动参数，启动宿主，安排客户机和管理服务 |
| `builtin.rs`、`backend/startup.rs` | 准备根文件系统、解析内置清单和启动选择 |
| `manager.rs`、`vm_pool.rs` | 管理虚拟机实例和可用客户机配置 |
| `guest_console/`、`console_mux/` | 分离宿主日志、宿主命令行和客户机控制台 |
| `shell/`、`control/` | 提供命令行和可选的网页控制接口 |

## 核心设计机制

读取配置和创建实例分开执行。读取 `/guest/builtin/configs/*.toml` 时登记编号、名称和配置内容。启动选择通过校验后才准备客户机内存、虚拟处理器和设备。只登记的客户机可以稍后通过管理接口启动。

## 配置体系

AxVisor 的配置体系分为两层：板级配置控制 Hypervisor 本身的构建行为；VM 配置定义每个 Guest 的资源与运行参数。二者缺一不可。

### 板级配置

板级配置控制 Hypervisor 自身的构建目标、feature 组合和日志级别。每份配置对应一种硬件平台（QEMU 虚拟机或物理开发板），决定最终编译出的 Hypervisor 镜像适配哪个目标。

构建预设位于 `tools/axbuild/src/axvisor/config/presets/`，可通过 `cargo xtask axvisor config ls` 枚举。`platforms/axplat-dyn/boards/qemu-<arch>/axvisor/qemu-<arch>.toml` 管理对应架构的 QEMU 宿主启动方式。实体板卡设备树位于 `platforms/axplat-dyn/boards/<board>/hardware/`。

### VM 配置

VM 配置定义每个客户机的资源与运行参数，包括 CPU 数量、内存区域、内核镜像路径和设备直通规则。QEMU 客户机配置位于 `platforms/axplat-dyn/boards/qemu-<arch>/axvisor/guests/`，实体板卡客户机配置位于 `platforms/axplat-dyn/boards/<board>/axvisor/guests/`。文件名保留客户机系统和变体，覆盖 ArceOS、Linux、RT-Thread、FreeRTOS、Zephyr 等系统。

单个 VM 配置通常包含三段：

| 配置段 | 说明 |
| --- | --- |
| `[base]` | VM id、name、guest_type、CPU 数和物理 CPU 绑定 |
| `[kernel]` | entry point、image location、kernel path、load address、memory regions |
| `[devices]` | 结构化的 `passthrough` 与 `disabled` 物理设备选择器 |

中断控制器、定时器和固件接口由架构创建；默认串口优先由 host FDT/ACPI 派生并以 machine profile 兜底。普通虚拟设备通过 `[[devices.virtual]]` 的 `id + model + options` 交给代码 catalog 创建 dyn model，`console0` 可按 ID 覆盖型号和语义参数，但配置始终不填写地址或中断号。`virtualized` 客户机只映射显式选择的物理设备；`passthrough` 客户机继承可申请的宿主设备基线，再按配置排除或替换。两种 profile 都从空 Stage-2 开始，最终图中真正授权的资源才建立映射。解析器只保留数字 `vm_type` 的只读兼容入口，序列化与 schema 统一使用 `guest_type`；`emu_devices`、裸地址/IRQ 和 `interrupt_mode` 等已移除字段会被拒绝。

## 关键执行流程

以 AArch64 的串口与块设备测试为例，构建工具读取用例配置并准备客户机镜像。宿主启动后，先检查根文件系统和客户机目录，再检查处理器是否进入客户机。

```bash
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/general/shell-and-block
```

### 从配置到 Guest 启动

下面的调用顺序对应 `run.rs` 中的内置后端。排查问题时，先确认清单中的编号符合 `axvisor.vm_start` 选择条件，再检查客户机启动输出。

```mermaid
sequenceDiagram
    participant R as 宿主入口
    participant C as 客户机目录
    participant M as AxvmManager
    participant V as AxVM
    R->>C: prepare_root
    R->>M: new
    R->>C: load_current_catalog
    R->>M: prepare_builtin_guests
    M-->>R: 启动与仅准备的客户机集合
    R->>M: start_builtin_guests
    M->>V: 创建实例并启动所选客户机
    R->>R: 启动可选网页服务和命令行
```

### vCPU 运行循环

宿主调度虚拟处理器任务，虚拟化后端负责切换处理器状态。客户机因设备访问或中断退出时，后端将退出原因交给对应的架构或设备实现处理。排查客户机无输出时，分开核对虚拟处理器是否运行、串口是否被映射以及控制台当前连接的客户机。

### VM 生命周期

VM 从创建到退出经历多个离散状态：

```mermaid
stateDiagram-v2
    [*] --> Loading
    Loading --> Loaded: 配置解析 内存建立 镜像装载完成
    Loaded --> Running: `vm start` 或宿主 selector `axvisor.vm_start`
    Running --> Suspended: vm suspend
    Suspended --> Running: vm resume
    Running --> Stopping: shutdown error stop
    Loaded --> Stopping: stop before run
    Stopping --> Stopped: 最后一个 vCPU 退出
    Stopped --> Running: vm start
    Stopped --> [*]
```

Shell 命令的状态约束：

- `Loaded` 不能直接 `resume`，只能 `start`。
- `Suspended` 不能重复 `suspend`。
- `Stopping` 期间通常需等待 vCPU 真正退出。

## VM 间共享内存通信

在 AArch64 客户机清单中添加 `ivshmem-pci` 端点，同一 `group_id` 的客户机各用一个 `peer_id`。客户机通过 PCI 枚举端点，在 BAR2 中写自己的输出区、读对端的输出区，通过 BAR0 门铃通知对端。AxVisor 可经虚拟 ITS 投递 MSI-X，客户机也可轮询共享环。四端用例展示了 ArceOS、Zephyr、Starry 和 Linux 如何加入同一组。[客户机配置](./guest-configuration.md) · [四端用例](https://github.com/rcore-os/tgoskits/tree/dev/tests/system/axvisor/qemu/aarch64/ivshmem-mix)
