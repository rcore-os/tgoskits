---
sidebar_position: 1
sidebar_label: "总体架构"
---

# 总体架构

要找一块板最终运行的程序，先从平台开始。官方动态平台的三个入口位于 `platforms/axplat-dyn/bin/`。以 Starry 为例，`bin/starry/src/main.rs` 在 `Machine` 上选择板级接口的实现，再分别通过 `Kernel::<Machine>::new(boot).run()` 和 `Kernel::<Machine>::start_secondary(boot)` 启动主核和从核。内核库负责启动系统服务和首个用户进程，平台负责生成最终镜像。

## 依赖方向

图中实线表示选择和依赖，虚线表示平台为接口提供实现。每次构建只选择所需的入口与功能。自己的平台工程可以放在仓库外。

```mermaid
flowchart TD
    P["平台工程与板卡配置"] --> A["bin/arceos"]
    P --> S["bin/starry"]
    P --> V["bin/axvisor"]
    A --> App["Hello World"]
    P --> T["apps/arceos/runner"]
    T --> Other["选中的其他应用库"]
    A & T --> AK["arceos"]
    S --> SK["starry"]
    V --> VK["axvisor"]
    AK --> R["ax-runtime 与共享组件"]
    SK --> R
    VK --> R
    VK --> VM["虚拟化组件"]
    R --> I["ax-plat 硬件接口"]
    P -. "实现所选能力" .-> I
```

## 三套系统

三个内核库并列维护。共同的内存管理、任务调度、中断分发和时钟服务在 `components/` 中实现。系统专属行为跟随各自内核，平台可以直接从所选内核的公开接口取得启动类型和硬件契约。

### ArceOS

[ArceOS](./arceos) 将应用和内核链接在同一镜像中。平台绑定应用库，按需启用分页、文件系统、网络或图形。固定硬件可以参考 `platforms/static-virt/`，自行提供内存布局、定时器和中断入口。

### Starry

[Starry](./starry) 提供 Linux 兼容的进程、系统调用和文件系统。启动逻辑在 `kernels/starry/src/boot/`，信号与用户态地址空间分别由 `src/signal/` 和 `src/user_abi/memory/` 管理。最小配置可从内存根文件系统运行首进程。

### Axvisor

[Axvisor](./axvisor) 在共享运行时之上管理客户机，复用 `components/virtualization/` 中的虚拟处理器、地址空间和设备模型。平台需要提供虚拟化后端。客户机管理保留文件系统，网络和网页管理可按需启用。

## 核心层次

下表按开发任务列出维护位置。板卡硬件资料只保留一份，各系统的启动参数随板卡存放。

| 开发任务 | 维护位置 |
| --- | --- |
| 查找程序入口和动态平台实现 | `platforms/axplat-dyn/bin/`、`platforms/axplat-dyn/src/` |
| 修改设备树、固件参数或客户机配置 | `platforms/axplat-dyn/boards/<板名>/` |
| 实现引导与固件交接 | `boot/` |
| 修改内核启动和系统策略 | `kernels/{arceos,starry,axvisor}/` |
| 维护通用机制与物理驱动 | `components/`、`drivers/` |
| 添加应用、系统用例或树外接口验证 | `apps/`、`tests/system/`、`tests/contracts/` |
| 修改构建与验证工具 | `tools/axbuild/`、`tools/xtask/`、`tools/ci/` |

## 驱动框架重构方向

宿主物理设备路径正在收敛到 `rdrive + rdif`。这个方向将 FDT/ACPI 等运行时发现来源和外部自定义平台适配放进同一套 `rdrive` 注册与 probe 主线，并让文件系统、网络、显示、输入、vsock、Starry 和 Axvisor 直接消费 `rdif-*` / `rd-*` 设备。

本轮重构不迁移 `axdevice` / `axdevice_base`。它们继续作为 Axvisor / axvm 的 guest emulated device model，与宿主物理设备路径保持边界。

→ 详细设计见 [驱动框架](./driver/overview)

## 平台层架构

平台工程选择内核和应用，提供最终入口并完成链接。通用动态平台复用 `someboot` 和 `somehal`，固定硬件可以单独实现 `ax-plat` 契约。公共运行时使用 `ax-irq`、`ax-time`、`ax-percpu` 和可选的 `ax-mm`。参见[平台工程和内核库](platform/overview.md)。

## 网络栈架构

网络栈能力收敛在 `components/net/ax-net`，对上提供 TCP、UDP、raw socket、DNS、DHCP、ARP、poll/waker 等统一 API，对下通过 `rd-net` 设备适配真实网卡。多网口方案保持单 `smoltcp::iface::Interface + SocketSet` 协议栈模型，通过接口 registry、路由表、设备队列和 net-poll worker 管理多个接口。

→ 详细设计见 [网络栈架构](./net/overview)

## 文件系统架构

文件系统由 `axfs-ng-vfs` 和 `ax-fs-ng` 共同组成。前者维护节点、目录项、路径位置和 namespace-local mount topology，后者提供文件句柄、页缓存、ext4/FAT 和根盘选择；`ax-block` 独立拥有卷扫描、物理缓存以及 IRQ 驱动的多队列块运行时。共享运行时注入页、DMA、IRQ、任务和时间能力，Starry 在公共 VFS 之上实现 Linux 文件 syscall 与伪文件系统。

→ 详细设计见 [文件系统架构](./fs/overview)

## 改动影响评估

先看配置或代码被谁使用，再选择验证范围。修改某块板的共享设备树时，检查使用该设备树的所有系统。只修改 Starry 首进程参数时，验证对应的首进程启动与退出即可。变更跨系统的启动接口时，还要检查树外静态平台，确认下游无需依赖官方动态平台。
