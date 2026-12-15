---
sidebar_position: 3.5
sidebar_label: "somehal 运行时 HAL"
---

# somehal 运行时 HAL

`platforms/somehal` 是位于 `someboot` 与 `axplat-dyn` 之间的多架构运行时 HAL。其设计目标是提供统一的 `PlatOp` 契约，覆盖 AArch64 / LoongArch64 / RISC-V / x86_64，并支持 GICv2/v3 运行时识别、rdrive 设备发现和 ACPI/FDT 双路径。

## crate 概览

`#![no_std]` + `#![cfg_attr(not(test), no_main)]` + `#![feature(used_with_arg)]`。`no_main` 是因为 `somehal` 本身不导出 Rust 入口，而是通过 `someboot::entry` 宏注入。

`platforms/somehal/src/lib.rs` 的部分模块和导出如下。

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

pub use boot_console::{ConsoleDeviceIdError, device_id as console_device_id};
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
`rdrive`。[平台初始化接口](../../../../platforms/somehal/src/lib.rs) ·
[动态平台入口](../../../../platforms/axplat-dyn/src/boot.rs)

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

`platforms/somehal/src/setup.rs`：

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
// platforms/somehal/src/driver.rs（简化）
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

- ARMv8 通用 timer：`compatible = "arm,armv8-timer"`，见 `platforms/somehal/src/arch/aarch64/systick.rs`。
- x86 ACPI IOAPIC：`AcpiId { hid: "ACPIIOAP", ... }`，见 `platforms/somehal/src/arch/x86_64/mod.rs`。
- AArch64 GIC：通过 `arm_gic_driver` crate 注册，见下文。

## irq — IRQ domain 注册表

`platforms/somehal/src/irq/domain.rs` 维护 IRQ domain 控制面表，`irq/mod.rs` 保持对外入口，`irq/endpoint.rs` 保存共享 CPU 入口表。固定身份只有 `0`（legacy 兼容）、`1`（x86 LAPIC）和 `u16::MAX`（CPU-local trap cause）；控制器域从 `2` 起单调分配，启动到关机不复用。

```rust
static IRQ_DOMAINS: RawSpinLock<IrqDomainTable> = RawSpinLock::new(IrqDomainTable::new());

pub enum IrqDomainKind {
    X86IoApic, X86Msi, AArch64Gic, RiscvPlic,
    LoongArchEioIntc, LoongArchPchPic, LoongArchLioIntc, MsiParent, PciMsix,
}

pub struct IrqDomain {
    pub id:     IrqDomainId,
    pub owner:  DeviceId,
    pub parent: Option<IrqDomainId>,
    pub kind:   IrqDomainKind,
}
```

`IrqDomainKind` 只用于控制面分类，不再作为 singleton 索引；同 kind 多实例由 `(owner, parent, kind, instance)` 区分。只在 owner 不足以区分实例时使用额外的固件 ID，例如 ACPI PCH-PIC 的控制器编号。

### 注册 API

| 函数 | 作用 |
| --- | --- |
| `register_root(owner, kind, instance)` | 注册根域并返回动态分配的 id；同一注册键重试返回原 id |
| `register_child(owner, parent, kind, instance)` | 注册子域，父域必须已登记 |
| `domain_by_id` | 按运行期身份查询单个域 |
| `domains_by_owner` / `domains_by_kind` | 返回匹配域快照，允许多实例 |
| `unique_domain(kind)` | 仅用于确实要求唯一实例的控制面；多个匹配返回 `Ambiguous` |
| `domain_is_kind` | 控制面分类辅助，硬中断入口不得调用 |
| `intc_by_domain(domain)` | 解析 `rdrive` `Device<Intc>` 并核对 `Intc::domain()` |
| `set_controller_irq_enabled` | 在控制器锁内核对域身份后通过 `Intc` 能力开关 IRQ |
| `set_controller_irq_affinity` | 通过 `Intc::set_affinity` 迁移路由；后端不能自行编码目标时返回 `Unsupported` |
| `validate_controller_irq` | 只读校验本地来源，不访问寄存器 |

PreKernel 探测完成后封住静态根域注册，运行期 MSI/级联路由保留各自的发布机制，不另存一份启动域快照。硬中断只使用 claim 或预先发布的 CPU endpoint、向量携带的身份，不查询控制面表。级联路由仍使用它自己的 IRQ-save 锁。

控制面统一使用 `irq_framework::IrqAffinity`（`somehal`、`ax_plat`、`axplat-dyn` 有意重新导出同一类型），不再维护 `Fixed { cpu_id }` 之类的本地副本。`rdif-intc::Interface` 提供 `validate_irq`（纯本地范围校验，不写寄存器）和可选的 `set_affinity`；`Intc::validate_irq` / `set_enabled` / `set_affinity` 先核对 `IrqId::domain` 再交给驱动，因此普通控制调用不会因为同 owner 的另一能力而误操作其他控制器实例。目标编码依赖平台 CPU 身份表的后端（GIC CPU interface、x86 APIC、LoongArch 级联）保持架构 glue，驱动返回 `Unsupported`。

### `PlatOp` 契约

`platforms/somehal/src/common.rs` 是每个架构后端必须实现的契约：

```rust
pub trait PlatOp {
    type ActiveIrq;

    fn irq_set_enable(irq: IrqId, enable: bool) -> Result<(), IrqError>;
    fn irq_set_affinity(_irq: IrqId, _aff: IrqAffinity) -> Result<(), IrqError> { Err(Unsupported) }
    fn send_ipi(_irq: IrqId, _target: IpiTarget) { panic!(...) }
    fn ipi_irq() -> IrqId;
    fn begin_irq(raw: usize) -> Option<Self::ActiveIrq>;
    fn active_irq_id(active: &Self::ActiveIrq) -> IrqId;
    fn systick_irq() -> IrqId;
    fn resolve_irq_source(source: IrqSource) -> Result<IrqId, IrqError>;

    fn secondary_init();
    fn secondary_init_intc(cpu_idx: usize);
    fn secondary_init_systick();

    fn send_ipi_to_cpu(cpu_id: usize) { ... }
}
```

`irq/mod.rs` 的外层 `ActiveIrq` 持有架构特定的 `Plat::ActiveIrq`；普通宿主路径结束时由该事务完成中断。

### 公共 IRQ free functions

全部转发到 `Plat::*`：`irq_set_enable`、`irq_set_affinity`、`send_ipi`、`ipi_irq`、`systick_irq`、`begin_irq`、`resolve_irq_source`、`send_ipi_to_cpu`。架构扩展：`aarch64_gic_irq_id(_checked)`、`irq_setup_by_fdt`。

## irq_routing.rs — 架构无关 IRQ 工具

`platforms/somehal/src/irq_routing.rs` 是与运行 arch 解耦的辅助逻辑（用 `cfg(any(test, target_arch = ...))` 控制），便于单元测试：

- **LoongArch**：`classify_cpu_irq`、`cpu_local_hwirq_is_runtime_irq`、`AcpiControllerRoutes`（记录 `AcpiGsiRoute` ↔ `IrqId`，供 `controller_input` 反向查找）。
- **RISC-V**：`RISCV_S_*_CAUSE` 常量、`classify_riscv_trap`、`riscv_cpu_local_hwirq_is_runtime_irq`、`riscv_cpu_local_irq_from_raw`、`riscv_local_irq_raw`、`riscv_plic_hwirq_from_source`、`riscv_resolve_controller_line`。

## plic_control.rs — RISC-V PLIC 控制事务

`PlicControl` 直接用已冻结的 `CpuEndpoints<PlicContextId>` 选目标，不复制 context 表，也不为每次操作分配。探测时验证 MMIO 映射能覆盖全部来源和目标 context；启用或切换亲和性时先验证请求，再写寄存器。没有可用 context 或指定了别的控制器的 CPU 就返回错误；禁用状态下改亲和性不启用硬件。

`PlicGates` 先锁来源，再在修改 enable word 时锁对应字，防止完成操作与亲和性切换交错或破坏同字相邻来源。`SourceGate::complete()` 使用原 claim 的 context；若该来源已被屏蔽，先把优先级设为 0，再临时使能、完成并恢复。测试用寄存器模型验证这些写入的可观察结果，真实投递与连续完成则由双 PLIC QEMU 用例验证。

## boot_console.rs — 控制台解析

`platforms/somehal/src/boot_console.rs` 的 `device_id()` 按以下顺序解析硬件 console：

1. **bootargs**：解析 `console=ttyS<n>`、`console=ttyAMA<n>`、`console=tty<n>`、`console=ttynull`。最后一个**硬件** serial 胜出；纯 tty 配置返回 `NoHardwareDevice`。
2. **ACPI SPCR**：通过 `rdrive::acpi_spcr_console_device_id()`，仅 serial index 0。
3. **FDT stdout-path**：读 `/chosen/stdout-path` 或 `linux,stdout-path`，并解析 alias。

该模块的测试用于验证控制台解析与选择规则；质量取决于能否识别选择错误，不以输入组合或用例数量衡量。

## 架构后端

每个后端在 `platforms/somehal/src/arch/<arch>/mod.rs`（见 `platforms/somehal/src/arch`）定义 `pub struct Plat;` 并 `impl PlatOp for Plat`。

### AArch64 (`arch/aarch64/mod.rs`)

- 子模块：`gic`（含 `v2` / `v3`）、`systick`。
- **GIC 版本运行时识别**：`GIC_BACKEND: AtomicU8` 取值 `Backend::{None, V2, V3}`。首次 `init_cpu` 时通过 ICC 支持位自动检测。`gic::init_current_cpu` / `init_cpu(cpu_idx)` 分别处理 BSP 与 secondary。`module_driver!` 通过 `arm_gic_driver` crate 注册 GIC probe。
- **systick**：注册 `arm,armv8-timer` FDT 驱动，捕获 IRQ 向量；从核上运行 `setup_systick_irq()`。
- **`resolve_irq_source`**：`AcpiGsi(gsi)` 和 `AcpiGsiRoute(route)` 直接映射到 GIC hwirq（ARM 上没有 IOAPIC 间接层）。

### RISC-V (`arch/riscv64/mod.rs`)

- 子模块：`plic`。
- CPU-local IRQ（timer/IPI/external）通过 `irq_routing::riscv_*` 分类。
- `ipi_irq() = IrqId::new(CPU_LOCAL_DOMAIN, HwIrq(S_SOFT_CAUSE))`。
- `resolve_percpu` 校验是否为运行时 IRQ cause。
- `send_ipi` 手动遍历 `AllExceptCurrent`。

### LoongArch64 (`arch/loongarch64/mod.rs`)

- 子模块：`eiointc`、`pch_pic`、`irq_common`。
- **IOCSR IPI**：`IOCSR_IPI_SEND = 0x1040`，写入值 `(cpu_id << 16) | vector`，可选阻塞位 `1 << 31`。
- 中断号：`EIOINTC_IRQ = 3`、`IPI_IRQ = 12`。
- `begin_irq` 流程：先 ACK timer/IPI，外部 IRQ 走 `eiointc::claim_irq`，再解析 PCH-PIC route，`Drop` 时 `eiointc::complete_irq`。
- `ActiveIrq` 用 `enum Completion { None, EioIntc { irq } }` 表达完成动作。
- ACPI GSI 路由：先 `rdrive::probe::acpi::with_acpi(|s| s.routing().resolve_gsi(gsi))`，再按 `AcpiGsiController::PchPic` 分发。

### x86_64 (`arch/x86_64/mod.rs`)

- 子模块：`lapic`、`vector`。
- 通过 `module_driver!` 注册 ACPI IOAPIC 驱动，`AcpiId { hid: "ACPIIOAP", ... }`。
- `struct X86IoApicIntc` 实现 `rdif_intc::Interface::{translate_acpi, supports_acpi_gsi, configure_acpi}`。
- 维护 `routes: Vec<AcpiGsiRoute>`、`vector_routes: Vec<(usize, IrqId)>`、`destinations: Vec<(usize, u8)>`。
- 每个 IOAPIC 的 redirection 表初始化为全部 MASKED；`MASKED_IOAPIC_PLACEHOLDER_VECTOR = 0x21`。
- 公开：`lapic_ipi_irq_id`、`lapic_timer_irq_id`、`local_vector_irq_id`、`validate_external_vector`、`SPURIOUS_VECTOR`，以及测试用 `APIC_IPI_VECTOR`、`APIC_TIMER_VECTOR`、`ioapic_gsi_irq_id`。

## build.rs

`platforms/somehal/build.rs` 把 `link.ld` 拷贝到 `${OUT_DIR}/link.x`。`link.ld` 内 `INCLUDE "someboot.x"` 并提供 `__someboot_secondary` / `__somehal_secondary` 的默认回退实现。

## 与上下游的契约

- **上游（`someboot`）**：依赖 `someboot` 暴露的 `fdt_addr` / `rsdp_addr_phys` / `mem::phys_to_virt` / `smp::cpu_meta_list` / `rtc::epoch_time_nanos` 等。
- **下游（`axplat-dyn`）**：通过 `somehal::init`、`somehal::post_paging`、`somehal::irq::begin_irq` 等被消费；`KernelOp` 是 `axplat-dyn` 必须实现的 trait。
- **架构无关 helper**：`PlatOp`、`IrqDomain`、`boot_console`、`irq_routing` 都被多个 arch 共享，新增架构只需实现 `PlatOp` 并在 `arch/<new>/mod.rs` 中注册 probe driver。

## 扩展接口

- **新增架构**：创建 `src/arch/<arch>/`，定义 `pub struct Plat;` 并实现 `PlatOp`；按需在 `irq_routing.rs` 添加架构无关 helper；通过 `module_driver!` 注册中断控制器。
- **新增 IRQ domain**：在 `IrqDomainKind` 加枚举值，由 arch 后端在控制器注册时调用 `register_root` / `register_child` 并保存返回的 `IrqDomainId`；硬中断路径从 claim endpoint 取得身份，不增加 per-kind singleton 槽。
- **新增 console 解析路径**：在 `boot_console.rs` 的 `device_id()` 中按优先级追加；按 [test-quality](https://github.com/rcore-os/tgoskits/blob/dev/.agents/skills/test-quality/SKILL.md) 优先复用或增强完整解析与选择验证，不为每个控制台名称或参数取值新增用例。
