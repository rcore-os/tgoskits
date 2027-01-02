---
sidebar_position: 3
sidebar_label: "动态平台"
---

# 动态平台 `axplat-dyn`

官方的三个[平台工程](contract.md)共用 `platforms/axplat-dyn`。例如，运行同一个 ArceOS 应用时，RISC-V 平台可以从设备树读取硬件布局，x86_64 平台可以从 ACPI 表获取设备资源。应用依赖内核提供的服务，无需解析这两种固件数据。

最终可执行文件由 `platforms/axplat-dyn/bin` 下的工程生成。工程同时选择内核、硬件能力和入口函数。`axplat-dyn` 是这些工程共用的硬件实现库。固定硬件可以自行实现[平台契约](contract.md)，省去固件发现流程。

## 平台能力

动态平台在 `Cargo.toml` 的 `[package.metadata.axplat]` 中声明 `dynamic = true`。运行时读取硬件信息，编译时选择需要链接的实现。以下功能中只有 `smp` 默认启用。

| 功能 | 选择依据 |
| --- | --- |
| `smp` | 需要启动从核并管理每个处理器的本地存储 |
| `rtc` | 在 LoongArch64 上尝试用固件实时时钟校准系统时间 |
| `efi`、`efi-handoff` | 前者选择固件入口，后者用于需要向下一阶段交接的镜像 |
| `fp-simd` | 在使用浮点及向量寄存器前启用硬件，并为任务保存和恢复寄存器状态 |
| `uspace`、`tls` | 用户态上下文和内核线程局部存储。两者同时启用时以用户态配置为准 |
| `hv` | 需要虚拟化。动态平台自动启用 `fp-simd`。AArch64 启动路径和官方处理器后端同时选择异常级 2 |
| `thead-mae` | 目标使用玄铁内存属性扩展 |

中断控制器、定时器和中断确认是基础能力。没有虚拟化需求时可省去 `hv` 和客户机中断路由。

## 组件分工

| 组件 | 职责 |
| --- | --- |
| `someboot`（`boot/someboot`） | 处理固件入口、设备树、重定位、早期页表、零初始化数据段和多核启动准备 |
| `somehal`（`platforms/common/somehal`） | 提供内存图、控制台、定时器、中断、电源和处理器拓扑信息，详见 [somehal](somehal.md) |
| `axplat-dyn` | 实现板卡接口，交接启动资源，准备设备发现并提供链接脚本 |
| `axplat-arch` | 用 `ax-cpu` 的指令实现处理器契约，核对当前执行环境 |
| `ax-plat` | 定义硬件接口，供各内核库重新导出 |
| `ax-runtime` | 初始化调度、内存与中断服务，按需启动设备探测 |

固件直接启动和在退出启动服务前交接的路径均由目标镜像退出启动服务。LoongArch 在退出启动服务后交接时，从已验证的快照恢复启动资源。三条路径最终都由 somehal 接收资源，详见[固件交接设计](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/someboot-boot-resources.md)。

## 启动顺序

```mermaid
sequenceDiagram
    participant FW as 固件
    participant Boot as someboot 与 somehal
    participant Board as 动态平台
    participant Kernel as 所选内核
    participant Runtime as 公共运行时
    FW->>Boot: 启动镜像
    Boot->>Board: 进入平台绑定的主核入口
    Board->>Kernel: 完成资源交接并传入 PrimaryBoot
    Kernel->>Runtime: 选择根文件系统策略与启动回调
    Runtime->>Board: 开启计数器
    Runtime->>Runtime: 初始化调度时钟、内存与调度器
    Runtime->>Board: 准备设备发现
    Runtime->>Runtime: 注册中断并按需探测设备
    Runtime->>Kernel: 执行启动回调
```

## 启动入口和启动栈

平台二进制用 `#[platform::export]` 选择本镜像的板级接口实现。`#[axplat_dyn::primary_cpu]` 和 `#[axplat_dyn::secondary_cpu]` 负责接入主核和次核入口，内核启动仍是普通 Rust 调用。动态平台构造逐核数据、接收早期控制台并安装平台回调，然后完成主核的资源和内存交接。此时本地中断保持屏蔽。

1. `bind_current_cpu()` 将主核的逐核区安装到 `cpu_local`，供后续平台锁使用。
2. `somehal::initialize_boot_resources()` 接收启动资源池和 initramfs。
3. `somehal::mem::complete_boot_takeover()` 在运行时分配器启动前完成内存接管。LoongArch 继承启动在此回收上一镜像的临时内存。
4. 主核回调接收 `ax_plat::boot::PrimaryBoot`，其中包含主核逻辑编号和设备树物理地址。没有设备树时，启动参数为 `0`。

启用对称多处理时，`somehal` 负责次核报到、等待放行、绑定逐核区、切换内核页表并初始化本地中断。次核回调随后接收含逻辑编号的 `ax_plat::boot::SecondaryBoot`。

`Kernel` 实现 `KernelOp` 和 `MmioOp`。`current_cpu_idx()` 通过 `ax_percpu::this_cpu_id()` 读取已绑定的逻辑编号，内存映射输入输出由 `axklib::mmio::op()` 提供。

`ax_plat::mem::boot_stack_bounds(cpu_idx)` 查询 `somehal::smp::cpu_meta(cpu_idx)`，返回 `(stack_top_virt - stack_size, stack_size)`，供启动栈边界检查使用。

`bootargs()` 通过 `somehal::bootargs()` 读取已保存的启动参数。

## 平台名称

`PlatformInfoIf::platform_name` 优先返回固件提供的名称。没有名称时使用目标架构对应的名称，例如 `aarch64-plat-dyn`。平台名称只用于诊断。

## 两阶段初始化

主核和从核在早期初始化时都调用 `somehal::timer::enable()`，使硬件计数器可读。AArch64 和 LoongArch64 启用 `fp-simd` 时还会打开对应的硬件能力。此时本地中断仍处于屏蔽状态。钩子返回后，`ax-runtime` 用统一的流程为当前处理器建立调度时钟。

主核调度器就绪后，`init_later` 调用 `somehal::post_paging()`，完成分配器交接和设备发现环境初始化。随后平台安装内置设备的直接内存访问支持。在启用 `rtc` 的 LoongArch64 上，平台还会从固件读取实时时钟，通过 `axklib::time::try_init_epoch_offset` 初始化系统时间。从核无需重复配置共享设备。

## 内存视图

`MemIf::phys_memory_regions()` 首次调用时，将 `somehal::mem::memory_map()` 中的有序描述符转换为一份 `PhysMemRegion` 清单。结果由 `REGIONS` 缓存，容量沿用 `someboot::mem::MAX_PHYS_MEMORY_REGIONS`。

- `MemoryType::Free` 的范围向内对齐到 4 KiB 边界，空区间不发布。归档可回收页保留 `RECLAIMABLE` 标志。
- `MemoryMapping::NoMap` 对应 `RESERVED | NO_MAP`。其他区间按描述符传递读写、执行权限与缓存属性。
- someboot 在选取启动分配区前处理 x86 低地址 RAM、固定设备窗口、实际 LAPIC 地址和 LoongArch 低地址 DMA 保留策略。平台层只转换清单并检查区间是否重叠，保留固件空洞和排除页。

`phys_to_virt` / `virt_to_phys` 直接转发到 `somehal::mem`。

## 控制台和处理器启动

`console.rs` 将早期输入和输出交给 `somehal::console`。写操作处理部分写入。运行时串口接管前先确认对应的设备和中断来源。x86_64 上落入 PCI INTx 范围的控制台向量通过 `IrqSource::AcpiGsi` 解析。

`power.rs` 通过逻辑编号请求启动从核，等待从核报到后放行。超时错误包含目标处理器信息。运行时按已接纳的逻辑编号等待从核完成调度和中断初始化。处理器在线后才能接收跨核任务。

## 定时器和中断

`generic_timer.rs` 实现 `TimeIf`，提供计数、频率、稳定性和单次定时器操作。`ax-time` 负责将计数换算为时间。运行时在选择调度时钟时会使用计数器的稳定性。

`platforms/axplat-dyn/src/irq.rs` 的 `InterruptController::handle` 调用 `somehal::irq::handle_irq(vector.0, dispatch)`。控制器先认领中断，平台在回调中用 `ActiveIrq::id()` 取得最终逻辑线路。普通投递走 `dispatch_irq_on`，IPI 通过 `dispatch_ipi_irq_on` 先确认物理通知，再调用逻辑处理器。硬件完成后才释放路由引用。LoongArch 的客户机注入仍在宿主未处理后执行。

`IrqIf::reachable_cpus` 返回硬件能单独寻址的 CPU 集合。`global_state` 返回可恢复的目标和使能状态。注册、迁移和独占租约共用同一描述符，只有平台适配器能把目标提交给 `somehal`。`resolve_percpu` 在 AArch64 校验 GIC 域，其他架构使用处理器本地域。`send_ipi` 复核目标已上线后交给对应后端。

### RISC-V 物理中断转交

启用 `hv` 后，`ActiveIrq::forward_external` 可以移交来自 PLIC 或 APLIC/IMSIC 的认领。`irq/riscv64_hv.rs` 只维护一组 `HOST_EXTERNAL_CLAIMS`。`HostClaimSlot` 校验完整 `IrqId`、接收核、绑定身份和认领代际。客户机接收后，由 EOI 或停机排空负责归还。若 AxVM 拒收已签发的令牌，平台在本地完成认领，硬件失败时由原槽保留重试责任。控制和失败恢复见[中断事务](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/irq-control.md)。

## 设备发现

`somehal::post_paging()` 根据固件信息初始化设备发现环境。平台为符合条件的设备安装直接内存访问支持。运行时在中断和调度基础设施就绪后调用 `rdrive::probe_all(false)`。设备的注册和探测顺序见[设备发现](devices.md)与[系统集成](../driver/integration.md)。

## 链接脚本

`platforms/axplat-dyn/build.rs` 把 `link.ld` 复制为 `axplat.x`。该脚本通过 `INCLUDE "link.x"` 引入引导层的链接布局，`boot_stack` 和 `boot_stack_top` 指向引导层保留的启动栈。引导脚本同时定义处理器本地存储段的边界。x86_64 的异常入口通过 `__CPU_LOCAL_TSS_OFFSET` 找到当前处理器的任务状态段。

`ax-config` 在构建时校验处理器容量。固件发现结果决定实际的处理器拓扑，运行时再按已分配的本地存储和容量上限确定可启动数量。详见[分层配置契约](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/layered-build-config.md)。
