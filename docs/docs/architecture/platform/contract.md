---
sidebar_position: 2
sidebar_label: "平台契约"
---

# 平台契约

以一个串口程序为例，板卡工程选择 ArceOS 和一个应用库，自己提供启动代码、链接脚本、可分配内存和中断控制器。内核建立任务运行环境，随后调用应用库的 `run`。固定板卡可以从 `platforms/static-virt` 开始，通用固件平台可直接参考 `platforms/axplat-dyn/bin/arceos`。

## 1. 最终程序

内核库公开 `platform::Platform` 契约。板卡库用普通 Rust `impl` 实现 `BootIf`、`ConsoleIf` 等接口，最终程序在本地类型 `Machine` 上选择每个接口的实现。只有标记 `#[platform::export]` 的装配才为这个镜像生成 `trait-ffi` 调用符号。不要再为同一接口单独导出一份实现。

### 1.1 静态平台

只运行串口应用的板卡可以使用 [static-virt 示例](https://github.com/rcore-os/tgoskits/blob/dev/platforms/static-virt/src/main.rs)，不需要动态平台启动代码。板卡完成栈、映射和本地中断准备后，将启动凭证交给内核。下面省略了板卡自己的 `Machine` 装配。

```rust
use arceos::{Kernel, PrimaryBoot, platform};

fn start(boot: PrimaryBoot) -> ! {
    let kernel = Kernel::<Machine>::new(boot);
    kernel.run(|| platform::console::write_text_bytes(b"ready\\n"))
}
```

实际汇编入口在 `platforms/static-virt/src/aarch64.S` 和 `armv7.S`。平台在唯一的主处理器入口构造 `PrimaryBoot`。每个已获准启动的从处理器使用专属的 `SecondaryBoot`，两种凭证都只能在创建它的处理器上使用，不能复制、跨线程转交或共享。未建立相应硬件状态时构造凭证违反安全前提。

### 1.2 动态平台

从 [ArceOS 的最终程序](https://github.com/rcore-os/tgoskits/blob/dev/platforms/axplat-dyn/bin/arceos/src/main.rs) 可以看到完整装配。更换串口时，只需为新类型实现 `platform::console::ConsoleIf`，选择该类型作为 `Machine` 的 `Console`，并核对串口硬件和中断初始化是否匹配。不能仅仅引入另一个自动导出符号的库。

以 ArceOS 为例，左侧是内核需要的能力，右侧是这块板选择的实现。普通 `impl` 定义类型关系，`#[platform::export]` 让这组选择真正参与链接。

```rust
use arceos::{Kernel, PrimaryBoot, SecondaryBoot, platform};
use axplat_dyn as board;

struct Machine;

#[platform::export]
impl platform::Platform for Machine {
    type Boot = board::BootResources;
    type Memory = board::Memory;
    type Console = board::Console;
    type Timer = board::Timer;
    type Interrupts = board::InterruptController;
    type Power = board::Power;
    type CpuTopology = board::CpuTopology;
    type Initialization = board::Initialization;
    type Info = board::BoardInfo;
}
```

主核和次核属性分别接入 `__someboot_main` 和 `__somehal_secondary`。开启 `smp` 时，两个入口放在同一模块，缺少次核入口将无法通过编译。主核负责一次性初始化，次核收到放行信号后进入同一装配的调度器。平台示例只启动 Hello World，其他内置 Rust 应用在 `apps/arceos/runner` 中选择。`main()` 不是固件入口，不能在初始化标准库之前直接调用它。

```rust
#[axplat_dyn::primary_cpu]
fn kernel_main(boot: PrimaryBoot) -> ! {
    let kernel = Kernel::<Machine>::new(boot);
    kernel.run_rust_main()
}

fn main() {
    arceos_helloworld::run();
}

#[axplat_dyn::secondary_cpu]
fn secondary_main(boot: SecondaryBoot) -> ! {
    Kernel::<Machine>::start_secondary(boot)
}
```

[Starry](https://github.com/rcore-os/tgoskits/blob/dev/platforms/axplat-dyn/bin/starry/src/main.rs) 用 `run()` 启动首个用户进程，不需要 Rust 标准库入口。[Axvisor](https://github.com/rcore-os/tgoskits/blob/dev/platforms/axplat-dyn/bin/axvisor/src/main.rs) 在标准库就绪后启动客户机管理服务。C 应用由 `platforms/axplat-dyn/adapters/arceos-c` 将运行时回调接到 C 的 `main`。

## 2. 硬件实现

`ax-plat` 只定义调用约定以及跨边界的数据类型。平台通过内核的公开路径取得这些接口。中断分发、时间换算和跨核页表失效分别归属相应的共享组件。

### 2.1 板卡接口

平台实现需要明确地址、资源和设备所有权。板卡名字是诊断信息，代码根据契约返回的能力选择行为。

| 接口 | 实现责任 |
| --- | --- |
| `boot::BootIf` | 发布启动参数、可选熵、原始设备树字节和初始文件系统。归档的读取、转移和释放分别有独立所有权 |
| `mem::MemIf` | 给出内存范围、直接映射、内核地址空间、启动栈及缓存维护条件 |
| `console::ConsoleIf` | 提供早期输出和输入，在串口接管失败时保持明确的所有权 |
| `irq::IrqIf` | 区分陷阱向量、控制器本地编号、全局中断标识和固件中断来源，通过 `reachable_cpus` 和 `global_state` 查询可达范围与可恢复状态，提供路由设置接口 |
| `ax_irq::riscv64_hv::RiscvHvIrqIf` | 在宿主上解析物理中断并管理独占线路，由 `RiscvHvIrqSink` 向客户机提交认领令牌 |
| `time::TimeIf` | 读取单调计数器，提供频率和单次定时事件 |
| `init::InitIf` | 分开早期初始化和调度器可用后的硬件初始化 |
| `cpu::CpuTopologyIf`、`power::PowerIf` | 解析处理器拓扑、释放从核、关机和复位 |
| `platform::PlatformInfoIf` | 返回板卡名称 |

板卡需要通过 `BootIf::get_fdt` 提供已解析设备树时，在所选内核上启用 `fdt`。若仅需向内核暴露已校验的只读原始设备树字节视图，可实现 `BootIf::fdt_bytes`（不依赖 `fdt` 特性，默认返回 `None`）。固定硬件工程可以省去这个功能和解析器。

每个处理器进入运行时后，先核对本地存储和逻辑编号，再安装异常入口。平台的早期初始化钩子负责让单调计数器可读。返回后由运行时统一初始化调度时钟。只要硬件计数器已经可读，固定板卡就无需额外配置时钟。启用分页的内核随后建立正式页表。调度器就绪后，运行时调用可选的后期初始化钩子，最后完成中断注册和处理器上线。

平台移交初始内存文件系统时，只有实现 `unsafe trait InitramfsTransfer` 才能交出待回收页。实现者必须保证整页已映射、范围稳定且没有其余使用者。不能满足这些条件时保留归档内存，仍然可以提供只读归档。

中断控制器需要在允许设备注册前准备就绪。单次定时事件应在重新编程前按硬件规则完成确认。处理器间中断以实际的 `IrqId` 派发，调用方不假设中断域编号或寄存器编码。

三个内核都从根模块导出 `platform`、`percpu`、`cpu_local` 和 `irq`，其中 Axvisor 需启用 `runtime`。Starry 的内存管理和时钟分别通过 `paging`、`clock` 提供，关闭 `linux` 后这些底层接口仍然可用。ArceOS 分别在 `display` 和 `input` 启用时导出 `graphics` 和 `input`。

`components/platform/ax-plat/src/irq.rs` 保留兼容域 `LEGACY_IRQ_DOMAIN`（0）、本地 APIC 域 `X86_LAPIC_DOMAIN`（1）和处理器本地域 `CPU_LOCAL_IRQ_DOMAIN`（`u16::MAX`）。外部控制器由 `somehal` 在探测时分配域号。相同类型的两个控制器可以各自拥有同一个来源号，因此调用方要保存完整的 `IrqId`。

迁移已有平台时，设备从固件绑定解析出所属域。确实只能接受单实例的调用方用 `unique_domain` 并处理缺失及歧义。旧的外部控制器常量与枚举顺序均不能用来推断域号。域的注册和分发规则见 [SomeHAL](somehal.md)。

### 全局中断选核

设备在 `IrqRequest::placement` 中声明每个动作的约束，共享线路只保留一个硬件结果。`Registry::resolve_placement` 在硬件可达集合内排除未上线、被 housekeeping 排除或已关闭准入的 CPU。通过写入试探会改变禁用状态下的 PLIC 配置，共享检查失败时也会影响原使用者。因此 `IrqOps::reachable_cpus` 只读，平台写操作只接收 `IrqAffinity`。

| 请求策略 | 首次注册 | 已有共享线路 |
| --- | --- | --- |
| `Default` | 无额外限制时保留平台默认路由。有 housekeeping 时先选合法默认核，再选最小合法编号 | 沿用已有结果 |
| `Fixed(cpu)` | 越界、不可达或策略禁止返回 `InvalidCpu`，未上线或关闭准入返回 `CpuOffline` | 只接受同一固定目标 |
| `Prefer(cpu)` | 首选、合法默认核、最小合法编号，始终选一个 CPU | 沿用已有固定目标，遇到 `Any` 返回 `Busy` |

`Descriptor::shared_target` 先检查作用域、共享模式、硬中断执行方式和固定目标。共享追加不编程目标。可从 `irq_affinity(handle)` 读取线路的生效值。Timer 和 IPI 使用 `IrqScope::PerCpu`，附加全局选核要求会被拒绝。

`ax_runtime::interrupt_bootstrap` 在主核登记由实际启动上限确定的 CPU 集合。若禁用注册的 `Prefer` 仅能到达尚未启动的次核，框架可先配置已屏蔽线路。此时 `enable_irq` 记录使能意图，只有选定目标进入 `Registry::cpu_online` 才开放投递。等待期间的禁用和释放会取消使能。严格固定请求和运行期已关闭准入的 CPU 不适用此规则。

在允许响应 IPI 的任务上下文中使用 `ax_irq::set_affinity(handle, placement)` 迁移，只有有效的注册句柄能更改该动作的要求。`ax-irq` 的注册表负责调用 `ax-plat` 的硬件路由接口。首次配置和迁移从 `global_state` 读取控制器已提交的目标与使能状态。恢复失败后通过 `irq_fault(irq)` 查询原始错误、恢复错误及屏蔽状态，使用 `retry_irq_recovery(irq)` 继续原回滚。详见[全局中断注册与迁移](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/irq-control.md)。

### 硬件可达性

`somehal::irq::reachable_cpus` 与写入共用控制器身份和目标编码。控制路径按完整 `IrqId` 校验，运行期 MSI 叶通过 `with_control_target` 固定当前映射。硬件检查只在控制面发生，不进入分发路径。

| 后端 | 可达性依据 |
| --- | --- |
| RISC-V PLIC | 每实例冻结的 `CpuEndpoints` 中已绑定的逻辑下标，硬件 context 序号只用于控制器操作 |
| RISC-V AIA | `AplicMsiRoutes` 的来源范围和各 IMSIC 文件的目标编码。已投递消息仍受 APLIC 的迁移限制 |
| ARM GIC | GICv2 已发现的目标位、GICv3 MPIDR 对应的 Redistributor，LPI 使用 ITS 已验证的 collection |
| x86 IOAPIC 和 MSI | 所属 GSI 或已分配的向量，物理 APIC ID 必须能编码为 8 位 |
| LoongArch | PCH 的冻结父路由及 EIOINTC、LIOINTC 当前实际开放的单核级联 |

无法证明单核路由时返回 `Unsupported`。构造 `CpuMask` 时，`try_from_cpus` 对每个逻辑下标检查 128 位边界。改变控制器拓扑后，可在 `components/runtime/irq-framework/tests/std_sim/` 验证约束和写入次数，再用对应架构的 QEMU 验证真实投递。

`IpiTarget::Current` 向当前 CPU 投递，`IpiTarget::Cpu(CpuId)` 向指定逻辑 CPU 投递。`axplat-dyn` 在请求发出前检查目标范围和在线状态。跨核迁移要使用同步调用等待旧接收核返回，单独发送通知无法证明此前的分发已经排空。

### 双 PLIC 板卡的核对方法

FML13V03 的两片 PLIC 各自只覆盖部分 hart。宿主应以 `interrupts-extended` 中的原始序号定位监管者上下文，控制器编号和拓扑均从当前完整 DTB 取得。不得为了适应单控制器删除第二段 DDR 或另一片 PLIC。Starry 的[八核配置](../../../../tests/system/starry/board/fml13v03/build-riscv64gc-unknown-none-elf.toml)可独立检查内核、串口驱动和启动容量。

```sh
cargo xtask starry build --config tests/system/starry/board/fml13v03/build-riscv64gc-unknown-none-elf.toml
```

构建日志应显示 `SMP=8`。在实板上还要记录完整 DTB 的摘要，核对 `0x80000000` 和 `0x2000000000` 两段 DDR、八核各自的 CPU Area 与两个中断域。需要从高地址可用内存分配并写回校验，在页表切换前后持续检查串口收发，最终进入 initramfs Shell。离线布局与 QEMU 测试各自只能说明对应输入和模拟器上的结果。客户机直通支持唯一的监管者 PLIC 或 APLIC 域。多域请求在安装前被拒绝，双 PLIC 宿主投递与单控制器客户机直通须分别验收。参见[直通中断的完成权](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/irq-control.md#4-risc-v-直通中断的完成权)。

### 2.2 处理器接口

`ax-plat/src/arch` 规定中断屏蔽、异常向量、处理器本地寄存器、内存屏障和上下文切换契约。`ax-cpu` 提供已有处理器的底层指令，`platforms/common/axplat-arch` 将这些指令接到公共契约。

任务创建时使用后端提供的内存布局保存寄存器，切换时复用已有存储。启用分页后，描述符编码、页表几何和失效操作需要相互匹配。页表修改必须在相关处理器完成失效后才能回收旧页。使用用户态时用户寄存器优先于内核线程局部存储，具体硬件配置由平台和处理器后端保持一致。

## 3. 下游扩展

使用已有内核时，从该库的公开入口选择能力。无分页 ArceOS 无需设备树解析、动态驱动框架或虚拟化。Starry 的用户态扩展和 Axvisor 的客户机后端还需要各自的专属实现。

| 参考工程 | 可独立核对的契约 |
| --- | --- |
| `platforms/static-virt` | 已支持的处理器后端与外部 ARMv7-A 指令实现 |
| `tests/contracts/starry-abi-consumer` | 用户寄存器、系统调用和用户地址访问边界 |
| `tests/contracts/axvisor-backend` | 客户机后端、生命周期动作和状态快照 |

接口消费工程用于检查内核导出的类型是否足够。某一指令集上的外部后端编译成功，只证明对应接口能够装配。该指令集上的用户程序或客户机仍需独立启动验证。
