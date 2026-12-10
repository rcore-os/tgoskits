---
sidebar_position: 3
sidebar_label: "动态平台"
---

# 动态平台 `axplat-dyn`

`axplat-dyn` 是当前仓库默认维护的平台实现（`platforms/axplat-dyn`）。它不把板级常量写死在 Cargo feature 中，而是通过 `someboot` / `somehal` 在启动时获取平台事实，再把这些事实适配成 `ax-plat` 接口。

## crate 元数据与 feature

`Cargo.toml` 中的 `[package.metadata.axplat]`：

```toml
[package.metadata.axplat]
platform = "dyn"
arch     = "aarch64"
crate    = "axplat_dyn"
dynamic  = true
```

`dynamic = true` 表示它由启动时发现平台事实，而不是静态板级平台包提供固定事实；该标志会被 `axbuild` xtask 识别。

| feature | 默认 | 启用的能力 |
| --- | --- | --- |
| `smp` | ✓ | 多核 boot；转发到 `ax-plat/smp` |
| `rtc` | ✗ | LoongArch RTC epoch offset 初始化 |
| `efi` | ✗ | `somehal/efi` → UEFI 启动路径 |
| `fp-simd` | ✗ | `ax-cpu/fp-simd`，aarch64/loongarch64 启用 FP/SIMD |
| `uspace` | ✗ | `somehal/uspace` + 用户态地址空间 |
| `hv` | ✗ | `somehal/hv`；AArch64 平台交接到 EL2，`ax-hal::KernelMmu` 选择 `ax_cpu::mmu::El2` |
| `thead-mae` | ✗ | T-Head 扩展；`somehal/thead-mae` + `ax-cpu/riscv-thead-mae` |

依赖：`anyhow`、`ax-cpu`、`cpu-local`、`ax-driver`、`ax-lazyinit`、`axklib`（`buddy-slab`）、`ax-plat`、`heapless`、`log`、`ax-memory-addr`、`ax-percpu`、`rdrive`、`someboot`、`somehal`、`thiserror`。

## lib.rs 总览

`platforms/axplat-dyn/src/lib.rs`：

```rust
#![no_std]
extern crate alloc;
extern crate ax_driver as _;
extern crate somehal;

#[macro_use] extern crate ax_plat;
#[macro_use] extern crate log;

mod boot;
mod console;
pub mod drivers;
mod generic_timer;
mod init;
mod irq;
mod mem;
mod platform;
mod power;

pub use boot::{boot_stack_bounds, bootargs};
pub use generic_timer::try_init_epoch_offset;

pub fn enable_timer_irq() { somehal::timer::irq_enable(); }

pub fn ipi_irq() -> ax_plat::irq::IrqId { somehal::irq::ipi_irq() }
```

IRQ 是动态平台的基础契约，不再出现在 feature 表中。四个真实架构后端都必须
提供 interrupt controller、timer IRQ、dispatch 与 EOI 能力。

注意：`extern crate ax_driver as _` 与 `extern crate somehal` 只是为了把它们拉入依赖图，并不在 `axplat-dyn` 内直接调用。

## 组件分工

| 组件 | 职责 |
| --- | --- |
| `someboot`（`platforms/someboot`） | 固件入口、UEFI/FDT 获取、重定位、早期页表、BSS、boot stack、SMP 启动准备 |
| `somehal`（`platforms/somehal`） | 运行时平台事实：内存图、console、timer、IRQ、power、CPU 拓扑；架构后端实现 `PlatOp` |
| `axplat-dyn` | 将 `somehal` 能力实现为 `ax-plat` 接口；接入 `rdrive` 设备发现；提供链接脚本 |
| `ax-hal` | 对上提供稳定 HAL facade |

`axplat-dyn` 默认假设更早的架构级 bring-up 已由 `someboot` / `somehal` 完成。它主要完成接口适配和运行时后期初始化，不重新实现最早期的 CPU 模式切换、固件退出和页表建立。

内核通过 `axplat-dyn/efi` 启用 someboot 的 EFI 入口，可以作为固件默认启动项直接运行。固件直接启动和标准 pre-EBS 交接由目标内核退出 Boot Services。LoongArch legacy post-EBS 交接从已验证的快照恢复启动资源。三条路径最终都由 somehal 接收资源，`efi-handoff` 只在需要发布交接的映像中启用。[EFI 交接设计](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/someboot-boot-resources.md)

## 初始化主线

```mermaid
flowchart TD
    Firmware["UEFI / FDT / QEMU"] --> Someboot["someboot early boot"]
    Someboot --> Somehal["somehal runtime facts"]
    Somehal --> AxplatDyn["axplat-dyn InitIf"]
    AxplatDyn --> AxHal["ax-hal"]
    AxHal --> Runtime["ax-runtime"]
```

## boot.rs — 入口与 boot stack

`#[somehal::entry(Kernel)]` 在进入主核函数体前构造逐核数据、接收早期控制台并安装平台回调。`platforms/axplat-dyn/src/boot.rs` 按以下顺序完成资源和内存交接，此时本地 IRQ 保持屏蔽。

1. `bind_current_cpu()` 将主核的逐核区安装到 `cpu_local`，供后续平台锁使用。
2. `somehal::initialize_boot_resources()` 接收启动资源池和 initramfs。
3. `somehal::mem::complete_boot_takeover()` 在运行时分配器启动前完成内存接管。LoongArch 继承启动在此回收上一镜像的临时内存。
4. `ax_plat::call_main()` 把主核逻辑编号和 FDT 物理地址交给运行时。没有 FDT 时传 `0`。

启用 SMP 时，`platforms/somehal/src/lib.rs` 的 `secondary_entry()` 负责次核报到、等待放行、绑定逐核区、切换内核页表并初始化本地 IRQ。`#[somehal::secondary_entry]` 的函数体随后用 `meta.cpu_idx` 调用 `ax_plat::call_secondary_main()`。

`Kernel` 实现 `KernelOp` 和 `MmioOp`。`current_cpu_idx()` 通过 `ax_plat::percpu::this_cpu_id()` 读取已绑定的逻辑编号，MMIO 映射由 `axklib::mmio::op()` 提供。

`boot_stack_bounds(cpu_idx)` 查询 `somehal::smp::cpu_meta(cpu_idx)`，返回 `(stack_top_virt - stack_size, stack_size)`，供 `ax-percpu` 与 stack overflow 检查使用。

`bootargs()` 通过 `somehal::bootargs()` 读取已保存的启动参数。

## platform.rs — 平台名

```rust
// platforms/axplat-dyn/src/platform.rs（简化）
fn platform_name() -> &'static str {
    somehal::platform_name().unwrap_or_else(default_platform_name)
}
```

`default_platform_name()` 按目标架构给出 `"aarch64-plat-dyn"`、`"riscv64-plat-dyn"` 等回退字符串。

## init.rs — 两阶段初始化

`platforms/axplat-dyn/src/init.rs`：

- `init_early`：在 aarch64/loongarch64 且开启 `fp-simd` 时启用 FP/SIMD；调用 `somehal::timer::enable()` 启动系统时钟。
- `init_later`：调用 `somehal::post_paging()`（内部完成 `someboot::post_allocator()` + `driver::rdrive_setup()`）；若启用 `rtc` feature 且目标是 loongarch64，则通过 `try_init_epoch_offset()` 从固件 RTC 读取 epoch。

`init_early_secondary` / `init_later_secondary` 在 `smp` feature 下处理从核镜像逻辑。

## mem.rs — 内存视图构造

`platforms/axplat-dyn/src/mem.rs` 在首次访问时通过 `ax_lazyinit::OnceLock` + `heapless::Vec` 懒构造三张静态表：

| 列表 | 容量 | 来源 |
| --- | --- | --- |
| `FREE_LIST` | 32 | `somehal::mem::memory_map()` 中 `MemoryType::Free` |
| `RESERVED_LIST` | 32 | `MemoryType::Reserved \| KImage \| PerCpuData`，并附加架构相关空洞（x86 低 2 MiB、loongarch 低 256 MiB） |
| `MMIO_LIST` | 16 | `MemoryType::Mmio`，以及 x86 固定区（IOAPIC `0xfec0_0000`、HPET `0xfed0_0000`、LAPIC `0xfee0_0000`） |

`push_non_overlapping` 负责合并/拆分相邻或重叠的 range，确保最终列表单调不重叠。someboot 预留逐核区，somehal 在最终映射中构造逐核数据。`boot.rs` 的 `bind_current_cpu()` 从 `ax_percpu::area()` 取得逐核区并安装到 `cpu_local`。

`phys_to_virt` / `virt_to_phys` 直接转发到 `somehal::mem`。

## console.rs — 控制台适配

`platforms/axplat-dyn/src/console.rs` 把 `ax_plat::console::ConsoleIf` 转发到 `somehal::console`：

```rust
fn write_bytes(bytes) { somehal::console::_write_bytes(bytes) }
fn read_byte()        { somehal::console::read_byte() }
fn device_id()        { somehal::console::device_id() }
fn claim_runtime_output() { somehal::console::claim_runtime_output() }
```

x86_64 上特别处理：当 IRQ 向量落在 PCI INTx 区间时，通过 `ax_plat::irq::IrqSource::AcpiGsi` 翻译；否则按 legacy IRQ 处理。

## power.rs — 关机与 SMP boot

`platforms/axplat-dyn/src/power.rs`：

```rust
fn cpu_num() -> usize { somehal::smp::cpu_meta_list().count() }
fn system_off() -> !  { somehal::power::shutdown() }
fn system_reset() -> !{ somehal::power::reset() }
fn cpu_boot(cpu_id, _stack_top_paddr) {
    let startup = somehal::power::start_secondary_cpu(cpu_id).unwrap();
    while startup.status() != SecondaryCpuStartupStatus::Alive {
        // axplat-dyn uses the somehal timer to enforce a 10-second deadline.
    }
    startup.release().unwrap()
}
```

`PowerIf::cpu_boot()` 的公共契约保持同步；`axplat-dyn` 负责轮询和 10 秒超时策略。someboot 只提供非阻塞 `start/status/release` 机制，因此未来具有真实 timer/waker 的上层可以自行包装异步等待。`stack_top_paddr` 继续由动态平台忽略，因为 secondary stack 已在 someboot 发布的 immutable `PerCpuMeta` 中确定。

## generic_timer.rs — TimeIf 实现

`platforms/axplat-dyn/src/generic_timer.rs` 为 `struct GenericTimer` 实现 `ax_plat::time::TimeIf`：

```rust
fn current_ticks()        -> u64  { somehal::timer::ticks() }
fn ticks_to_nanos(t)      -> u64  { (t as u128 * 1_000_000_000 / freq as u128) as u64 }
fn nanos_to_ticks(ns)     -> u64  { (ns as u128 * freq as u128 / 1_000_000_000) as u64 }
fn set_oneshot_timer(ns)          {
    let delta = ns.saturating_sub(current_nanos);
    somehal::timer::set_next_event_in_ticks(nanos_to_ticks(delta))
}
```

`freq` 来自 `somehal::timer::freq()`。LoongArch + `rtc` feature 下还有 `try_init_epoch_offset_from_firmware()`，读取 `somehal::rtc::epoch_time_nanos()`。

## irq.rs — IrqIf 实现

`platforms/axplat-dyn/src/irq.rs` 是平台与中断子系统交互的核心：

```rust
fn handle(vector) {
    let active = somehal::irq::begin_irq(vector.0)?;
    let irq    = active.id();
    // riscv64 + hv：若属于 PLIC domain，尝试虚拟注入
    let outcome = ax_plat::irq::dispatch_irq(irq);
    // loongarch64 + hv：若 dispatch 未处理，回退到 guest 路由
    drop(active); // 触发 EOI/complete
}
```

- `set_enable`、`set_affinity`：在 `ax_plat::irq::IrqAffinity` / `IpiTarget` 与 `somehal::irq` 对应枚举之间转换。
- `resolve_percpu(hwirq)`：aarch64 走 `somehal::irq::aarch64_gic_irq_id_checked`；其它架构用 `CPU_LOCAL_IRQ_DOMAIN` 包装。
- `send_ipi` / `ipi_irq`：转发 `IpiTarget` 到 `somehal::irq::send_ipi`。
- `feature = "hv"` 时（RISC-V）：通过 `AtomicPtr<fn(usize) -> bool>` 暴露 `register_virtual_irq_injector`，让 hypervisor 注入 guest 中断。

### irq/loongarch64_hv.rs — guest IRQ 路由表

`platforms/axplat-dyn/src/irq/loongarch64_hv.rs` 实现 `LoongArchHvIrqIf`，用 256 槽静态表把物理 IRQ ↔ `(vm_id, vcpu_id, guest_vector)` 关联起来：

```rust
static GUEST_IRQ_ROUTES:   [AtomicUsize; 256] = ...;
static GUEST_IRQ_TARGETS:  [AtomicUsize; 256] = ...;
const LOONGARCH_IRQ_TRACE_LIMIT: usize = 80;
```

`register_guest_irq_route` 显式检测冲突；`inject_virtual_irq(physical_irq)` 调用注册过的 injector 把中断送进对应 vCPU。

## drivers/mod.rs — 设备 probe

整个模块只有一个函数 (`platforms/axplat-dyn/src/drivers/mod.rs`)：

```rust
pub fn probe_all_devices() -> Result<(), PlatformProbeError> {
    if !rdrive::is_initialized() {
        warn!("rdrive is not initialized; skip platform device probe");
        return Ok(());
    }
    rdrive::probe_all(false)?;
    Ok(())
}
```

它假设 `somehal::post_paging()` 已经在 `init_later` 中调用过 `rdrive_setup()`。具体的设备发现机制见 [devices.md](devices.md) 与 [somehal.md](somehal.md)。

## build.rs — 链接脚本生成

`platforms/axplat-dyn/build.rs` 将 `link.ld` 复制为 `axplat.x`，不解析运行时 CPU 容量：

- `INCLUDE "link.x"` 引入 somehal/someboot 提供的脚本。
- 定义 `boot_stack`、`boot_stack_top`，启动栈保持启动层所有权。
- runtime 与 HAL 的容量由 `ax-config` 构建 helper 统一校验，实际 CPU 拓扑与 CPU-local 区域仍由固件发现结果决定，见[分层配置契约](https://github.com/rcore-os/tgoskits/blob/dev/docs/design/layered-build-config.md)。
- CPU-local 输出节和中性边界符号由 include 的 someboot 脚本统一提供；x86 trap 通过 `__CPU_LOCAL_TSS_OFFSET` 取得相对 CPU-area prefix 的 TSS 偏移。

## 约束

- 动态平台名应来自运行时发现结果，而不是旧式平台 feature。
- IRQ source 必须保持 namespace 清晰：CPU trap vector、firmware source、controller-local hardware line 和 guest GSI/vector 不能混用。
- 平台发现设备时应保留 FDT/ACPI/PCI 元数据，交给平台 resolver 解析 IRQ 和资源。
- `axplat-dyn` 的所有硬件事实都来自 `somehal`；要替换底层实现请参考 [somehal.md](somehal.md)。
