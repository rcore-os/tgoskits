---
sidebar_position: 3.5
sidebar_label: "somehal 运行时 HAL"
---

# somehal 运行时 HAL

`platforms/common/somehal` 是位于 `someboot` 与 `axplat-dyn` 之间的多架构运行时 HAL。其设计目标是提供统一的 `PlatOp` 契约，覆盖 AArch64 / LoongArch64 / RISC-V / x86_64，并支持 GICv2/v3 运行时识别、rdrive 设备发现和 ACPI/FDT 双路径。

## crate 概览

`#![no_std]` + `#![cfg_attr(not(test), no_main)]` + `#![feature(used_with_arg)]`。`no_main` 是因为 `somehal` 本身不导出 Rust 入口，而是通过 `someboot::entry` 宏注入。

`platforms/common/somehal/src/lib.rs` 的部分模块和导出如下。

```rust
mod boot_console;
pub(crate) mod common;
pub mod cpu;
mod driver;
pub mod irq;
mod irq_routing;
pub mod platform;
pub mod rtc;
pub mod setup;

#[cfg(target_arch = "...")]
pub mod arch; // 按目标架构条件编译

pub use boot_console::{ConsoleDeviceIdError, ConsoleSelection, device_id as console_device_id};
pub use page_table_generic::{PagingError, PagingResult};
pub use platform::platform_name;
pub use setup::KernelOp;
pub use someboot::{bootargs, entry, fdt_addr, fdt_addr_phys, mem, rsdp_addr_phys, smp};
pub use somehal_macros::somehal_secondary_entry as secondary_entry;

pub fn init(kernel: &'static dyn KernelOp) {
    setup::set_kernel_op(kernel);
}
```

主核入口宏先构造逐核数据、接收早期控制台并安装 `KernelOp`。平台绑定主核后，
在本地 IRQ 屏蔽时调用 `initialize_boot_resources()` 接收资源池和 initramfs，
再进行内存接管。主核安装运行时页表后，`post_paging()` 核对
`current_cpu_idx() == Some(0)` 和 IRQ 屏蔽状态，补齐次核启动记录并初始化
`rdrive`。[平台初始化接口](https://github.com/rcore-os/tgoskits/blob/dev/platforms/common/somehal/src/lib.rs) ·
[动态平台入口](https://github.com/rcore-os/tgoskits/blob/dev/platforms/axplat-dyn/src/boot.rs)

默认次核回调接收 `PerCpuMeta`，使用 C ABI，进入后停驻当前 CPU。

```rust
#[unsafe(no_mangle)]
pub extern "C" fn __somehal_secondary_default(_meta: &smp::PerCpuMeta) {
    loop {
        core::hint::spin_loop();
    }
}
```

`someboot::secondary_entry` 声明平台回调。somehal 等待主核放行后绑定逐核区域、
切换运行时页表并初始化本核中断，再调用内核侧 `__somehal_secondary`。
两个导出的回调都使用 `unsafe extern "C" fn(&smp::PerCpuMeta)`，回调返回后由 someboot 停驻次核。

## 公共 re-export 与入口函数

| 来源 | 导出 |
| --- | --- |
| `someboot` | `bootargs`、`entry`、`fdt_addr(_phys)`、`mem`、`rsdp_addr_phys`、`smp` |
| `somehal` | `console`、`power`、`timer`、`boot_resources` |
| `somehal-macros` | `somehal_secondary_entry` → 别名 `secondary_entry` |
| `page-table-generic` | `PagingError`、`PagingResult` |
| `setup` | `KernelOp` trait，以及 `MmioOp`/`MmioAddr`/`MmioRaw`/`MapError`（re-export 自 `mmio-api`） |
| `platform` | `platform_name() -> Option<&'static str>` |
| `boot_console` | `ConsoleDeviceIdError`、`device_id()` |
| `cpu` | `current_cpu_idx() -> Option<usize>` |
| `rtc` | `epoch_time_nanos() -> Option<u64>` |

## setup.rs — `KernelOp` 契约

`platforms/common/somehal/src/setup.rs`：

```rust
pub use mmio_api::{MapError, MmioAddr, MmioOp, MmioRaw};

pub trait KernelOp: MmioOp {
    fn bind_current_cpu(&self, cpu_index: CpuIndex) -> Result<(), CpuBindError> {
        let _ = cpu_index;
        Err(CpuBindError::Unsupported)
    }

    fn current_cpu_idx(&self) -> Option<usize> { None }
}
```

`set_kernel_op(op: &'static dyn KernelOp)` 把实例写入全局，**同时调用 `mmio_api::init(op)`**，从此所有 driver 内的 `mmio_api::ioremap` 都会回流到这个 kernel 实例的 `MmioOp` 实现。`axplat-dyn` 的 `Kernel` 把它委托给 `axklib::mmio::op()`。

## driver.rs — 设备发现入口

`rdrive_setup()` 是 somehal 的**唯一设备发现入口**，根据 `someboot` 暴露的事实选择 FDT 或 ACPI：

```rust
// platforms/common/somehal/src/driver.rs（简化）
pub fn rdrive_setup() {
    if let Some(addr) = someboot::fdt_addr() {
        rdrive::init(rdrive::Platform::Fdt {
            addr: NonNull::new(addr).unwrap(),
        }).unwrap();
    } else if let Some(rsdp) = someboot::rsdp_addr_phys() {
        rdrive::init(rdrive::Platform::Acpi(rdrive::probe::acpi::AcpiRoot::new(
            rsdp, someboot::mem::phys_to_virt,
        )));
    } else {
        warn!("No FDT or ACPI RSDP found; skip rdrive initialization");
    }
}
```

随后各架构模块用 `module_driver!`（来自 `rdrive`）注册 probe-time driver：

- ARMv8 通用 timer：`compatible = "arm,armv8-timer"`，见 `platforms/common/somehal/src/arch/aarch64/systick.rs`。
- x86 ACPI IOAPIC：`AcpiId { hid: "ACPIIOAP", ... }`，见 `platforms/common/somehal/src/arch/x86_64/mod.rs`。
- AArch64 GIC：通过 `arm_gic_driver` crate 注册，见下文。

## 中断域与最终路由

一台机器可以有两片 PLIC，两片都能报告来源 10。单独记录类型或来源号会把它们混在一起。`platforms/common/somehal/src/irq/mod.rs` 的 `init_boot_irqs` 在启动时建立控制器、域和处理器之间的关系。中断到达时由本核的接口给出完整的 `IrqId`，处理函数无需重新查找设备。

### 注册与发布

`domain.rs` 中的 `IrqDomainTable` 以设备、父域、控制器类型和实例键识别一个域。启动期间重复注册同一身份返回同一个编号。父域必须先存在，域编号在本次启动内不复用。`unique_domain` 在多个同类实例存在时报告歧义。需要枚举的控制路径使用 `domains_by_kind` 或 `domains_by_owner`。

`topology.rs` 先执行探测、校验父子关系，再调用 `PlatOp::finalize_boot_irq_topology` 构造端点。后端确认启动 CPU 可用后发布端点并封存根域。启动完成后仍可以通过 `register_child` 注册运行时子域。GICv3 的本地接口需要先就绪才能配置 ITS，通用入口仍等主核初始化成功才通过 `publish_runtime` 允许分发。

### 控制与分发

`control.rs` 的 `with_intc_by_domain` 取得所属设备标识后释放域表锁，再进入 `rdrive`。设备锁保护域归属校验、`validate_irq` 和硬件操作。设备忙时返回 `Busy`。控制器类型不能代替设备身份。

`active.rs` 的 `ActiveIrq` 保存一次硬件认领和一次路由解析的结果。`id()` 供分发使用。完成时仍使用原控制器、原上下文与原物理编号。没有映射时两个编号相同。LIOINTC 等需要读取挂起位才能判断来源的级联控制器继续在后端解复用。

### 路由与撤销

`route.rs` 只表达一个物理中断到一个最终逻辑中断的关系。物理域必须是逻辑域的严格祖先。域层次可以是 GIC → ITS → MSI-X，实际绑定直接连接 GIC 和 MSI-X。`RouteOwner::bind_irq_route` 校验分配记录并同时检查两个方向。重复绑定同一对成功，复用任一端或把逻辑端继续用作物理端返回 `Busy`。不存在的线路和非法祖先关系返回 `InvalidIrq`。

启动固定关系由 `FixedRoutes` 冻结成按域内编号排序的正反向切片。只有需要动态映射的域持有 `DynamicRoutes`。读端从已发布的控制器引用二分查找，动态表的锁只保护查找和取得在途引用。写入前在锁外准备容量，按祖先到后代的顺序同时持有两端的锁更新索引。相比全局线性查找，这使无关控制器无需争用一把路由锁，代价是插入和移除时需要移动域内条目。

x86 的硬件向量可重复分配。`X86IoApicCpuInterface::claim_vector` 在读取物理身份的同一次原子更新中取得读者计数，覆盖动态路由尚未返回逻辑叶的间隔。中断退出时先执行本地 APIC 的 EOI，再归还向量。`quiesce_vector` 同时关闭向量和动态映射的准入，任一层仍有读者都不能复用向量。

PCI 先屏蔽 MSI-X，发布路由并安装处理函数后才按需解屏蔽。释放时，`PciIrqLease` 先屏蔽线路，`quiesce` 关闭新读者，已有 `ActiveIrq` 在硬件完成后释放在途引用。等待期间释放提供者锁和路由锁。排空后 `unbind_irq_route` 移除双向索引，已释放的线路保持屏蔽。无法确认停用或排空时记录告警并保留向量，避免交给其他设备。分配失败时回收尚未启用的绑定。

## irq_routing.rs — 架构无关 IRQ 工具

`platforms/common/somehal/src/irq_routing.rs` 是与运行 arch 解耦的辅助逻辑（用 `cfg(any(test, target_arch = ...))` 控制），便于单元测试：

- **LoongArch**：`classify_cpu_irq`、`cpu_local_hwirq_is_runtime_irq`、`apply_parent_first_transition`（子控制器操作失败时恢复父线路）。
- **RISC-V**：`RISCV_S_*_CAUSE` 常量、`classify_riscv_trap`、`riscv_cpu_local_hwirq_is_runtime_irq`、`riscv_cpu_local_irq_from_raw`、`riscv_local_irq_raw`、`riscv_plic_hwirq_from_source`、`riscv_resolve_controller_line`。

## boot_console.rs — 控制台解析

`platforms/common/somehal/src/boot_console.rs` 的 `device_id()` 按以下顺序解析硬件 console：

1. **bootargs**：解析 `console=ttyS<n>`、`console=ttyAMA<n>`、`console=tty<n>`、`console=ttynull`。只读取独立 `--` 之前的参数，最后一个硬件选择生效。`ttyS<n>` 保留编号，由运行时按注册表精确匹配；纯 tty 配置返回 `NoHardwareDevice`。
2. **ACPI SPCR**：通过 `rdrive::acpi_spcr_console_device_id()`，未指定控制台时优先使用，显式 `ttyAMA0` 无别名时也可使用。
3. **FDT stdout-path**：读 `/chosen/stdout-path` 或 `linux,stdout-path`，并解析 alias。

该模块的测试用于验证控制台解析与选择规则；质量取决于能否识别选择错误，不以输入组合或用例数量衡量。

## 架构后端

每个后端在 `platforms/common/somehal/src/arch/<arch>/mod.rs`（见 `platforms/common/somehal/src/arch`）定义 `pub struct Plat;` 并 `impl PlatOp for Plat`。

### AArch64 (`arch/aarch64/mod.rs`)

- 子模块：`gic`（含 `v2` / `v3`）、`systick`。
- **GIC 版本运行时识别**：`GIC_BACKEND: AtomicU8` 取值 `Backend::{None, V2, V3}`。首次 `init_cpu` 时通过 ICC 支持位自动检测。`gic::init_current_cpu` / `init_cpu(cpu_idx)` 分别处理 BSP 与 secondary。`module_driver!` 通过 `arm_gic_driver` crate 注册 GIC probe。
- **systick**：注册 `arm,armv8-timer` FDT 驱动，捕获 IRQ 向量；从核上运行 `setup_systick_irq()`。
- **`resolve_irq_source`**：`AcpiGsi(gsi)` 和 `AcpiGsiRoute(route)` 直接映射到 GIC hwirq（ARM 上没有 IOAPIC 间接层）。

### RISC-V (`arch/riscv64/mod.rs`)

`arch/riscv64/plic.rs` 对每个实例解析一次 `interrupts-extended`。序号取自完整列表，跳过机器态项目仍占用原硬件编号。`PlicContextPlan` 给控制面提供该实例的 CPU 到上下文对应关系。所有实例的计划共同生成 `PlicEndpoint` 表，供本核认领使用。控制器可以只覆盖部分 CPU，空槽不补其他实例。单入口无法区分的重叠绑定和启动 CPU 缺少端点都会阻止发布。

`register_plic` 在映射前检查各片 PLIC 的物理窗口互不重叠。每个 `MappedPlic` 持有映射及唯一的 `ax_riscv_plic::PlicPort`。设备控制和逐核端点共享它。端点表在启动后保持不变，因此延期完成的 `PlicClaim` 可以一直借用原端口。分发期间不占用驱动锁，完成时也无需查询当前 CPU 或重新查找设备。

`riscv_plic.rs` 的 `SourceConfig` 只记录每条线路的硬件目标和启用状态。逻辑策略保留在 IRQ 注册表中。固定 CPU 先通过该实例的端点表翻译，空槽返回 `InvalidCpu`。已屏蔽的线路通过 `validate_configuration` 校验目标，等显式启用时才写寄存器。已启用的线路通过 `configure_source` 先撤下旧目标再打开新目标。操作返回错误时保留上次成功的配置。

`irq::init_cpu` 在外部控制器就绪后才打开本核的 `sie.SEXT`。无端点的次核仍可使用定时器和处理器间中断。APLIC 与 IMSIC 后端复用逐核槽位检查，各自保留自己的认领及完成语义。

### LoongArch64 (`arch/loongarch64/mod.rs`)

- 子模块：`eiointc`、`pch_pic`、`liointc`。
- **IOCSR IPI**：`IOCSR_IPI_SEND = 0x1040`，写入值 `(cpu_id << 16) | vector`，可选阻塞位 `1 << 31`。
- 中断号：`EIOINTC_IRQ = 3`、`IPI_IRQ = 12`。
- `eiointc::claim_irq` 在分发前确认锁存事件。PCH-PIC 通过固定路由取得输入编号，完成时不再次清除 EIO 挂起位。LIOINTC 保留独立的完成操作。
- ACPI GSI 路由：先 `rdrive::probe::acpi::with_acpi(|s| s.routing().resolve_gsi(gsi))`，再按 `AcpiGsiController::PchPic` 分发。

### x86_64 (`arch/x86_64/mod.rs`)

- 子模块：`lapic`、`vector`。
- 通过 `module_driver!` 注册 ACPI IOAPIC 驱动，`AcpiId { hid: "ACPIIOAP", ... }`。
- `struct X86IoApicIntc` 实现 `rdif_intc::Interface::{translate_acpi, supports_acpi_gsi, configure_acpi}`。
- 维护 `routes: Vec<AcpiGsiRoute>`、`vector_routes: Vec<(usize, IrqId)>`、`destinations: Vec<(usize, u8)>`。
- 每个 IOAPIC 的 redirection 表初始化为全部 MASKED；`MASKED_IOAPIC_PLACEHOLDER_VECTOR = 0x21`。
- 公开：`lapic_ipi_irq_id`、`lapic_timer_irq_id`、`local_vector_irq_id`、`validate_external_vector`、`SPURIOUS_VECTOR`，以及测试用 `APIC_IPI_VECTOR`、`APIC_TIMER_VECTOR`、`ioapic_gsi_irq_id`。

## build.rs

`platforms/common/somehal/build.rs` 把 `link.ld` 拷贝到 `${OUT_DIR}/link.x`。`link.ld` 内 `INCLUDE "someboot.x"` 并提供 `__someboot_secondary` / `__somehal_secondary` 的默认回退实现。

## 与上下游的契约

- **上游（`someboot`）**：依赖 `someboot` 暴露的 `fdt_addr` / `rsdp_addr_phys` / `mem::phys_to_virt` / `smp::cpu_meta_list` / `rtc::epoch_time_nanos` 等。
- **下游（`axplat-dyn`）**：通过 `somehal::init`、`somehal::post_paging`、`somehal::irq::handle_irq` 等被消费；`KernelOp` 是 `axplat-dyn` 必须实现的 trait。
- **架构无关 helper**：`PlatOp`、`IrqDomain`、`boot_console`、`irq_routing` 都被多个 arch 共享，新增架构只需实现 `PlatOp` 并在 `arch/<new>/mod.rs` 中注册 probe driver。

## 扩展接口

- **新增架构**：创建 `src/arch/<arch>/`，定义 `pub struct Plat;` 并实现 `PlatOp`；按需在 `irq_routing.rs` 添加架构无关 helper；通过 `module_driver!` 注册中断控制器。
- 新增外部控制器时用 `register_root` 或 `register_child` 记录归属，在控制器中保存供入口读取的端点。
- **新增 console 解析路径**：在 `boot_console.rs` 的 `device_id()` 中按优先级追加；按 [test-quality](https://github.com/rcore-os/tgoskits/blob/dev/.agents/skills/test-quality/SKILL.md) 优先复用或增强完整解析与选择验证，不为每个控制台名称或参数取值新增用例。
