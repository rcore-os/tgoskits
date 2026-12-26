---
sidebar_position: 4
sidebar_label: "启动内存"
---

# 启动内存发现与交接

动态平台的启动内存由 `someboot` 管理。U-Boot 或其他固件把 Device Tree Blob（设备树二进制对象，DTB）地址交给入口代码，`someboot` 从设备树收集所有 RAM 段和保留区，再用固定容量内存图裁剪内核镜像、启动页表、设备树副本、每 CPU 数据和启动栈，最后把剩余 `Free` 段交给运行时分配器。

## 1. 固件输入

固件输入是硬件事实来源，不是运行期 allocator。启动路径必须在没有堆、没有调度器且页表可能尚未建立的条件下完成解析。

启动内存的主要源码入口如下。入口代码只保存固件参数；内存图、early allocator 和交接分别由独立模块维护，避免架构汇编直接操作运行时 Buddy。

| 阶段 | 源码 | 发布的结果 |
| --- | --- | --- |
| 架构入口 | `platforms/someboot/src/arch/*/entry.rs` | 固件参数、当前 CPU 标识和初始执行环境 |
| 设备树 RAM | `platforms/someboot/src/fdt/memory.rs` | 全部 RAM bank、reservation block、`/reserved-memory` |
| UEFI RAM | `platforms/someboot/src/source/efi/memmap/mod.rs` | 归一后的 可分配 RAM、固件保留区和 MMIO 的描述符及映射策略 |
| 描述符与区间操作 | `components/kernutil/src/memory.rs`、`memory/ranges-ext/src/lib.rs` | `MemoryDescriptor`、`MemoryType`、`RangeOp` 实现与 `VecOp::merge_add()` 区间覆盖 |
| early allocator | `platforms/someboot/src/mem/ram.rs` | 引导处理器专用的线性 bump 分配器 |
| 启动编排 | `platforms/someboot/src/mem/mod.rs` | KImage、架构保留区、已用 early 前缀和最终发布的 map |
| 每 CPU 对象 | `platforms/someboot/src/smp/` | 全部 CPU 的 metadata、boot stack 和 linker data |
| 运行时交接 | `axplat-dyn` → `ax-plat` → `ax-runtime` | 多个独立 Buddy section 和 CPU-local Slab |

这些阶段按单向所有权交接排列：前一阶段发布的范围分类成为后一阶段的可信输入，后续代码不能重新解释或直接使用已经标记为保留的启动字节。

### 1.1 U-Boot 与 设备树二进制对象 契约

U-Boot 或 OpenSBI 通过架构启动协议传入设备树指针，由 `someboot::fdt` 解析。UEFI 入口通过 `efi-boot` 取得最终固件内存图，`someboot::source::efi::memmap` 按内核策略归一描述符。RISC-V UEFI 还使用设备树核对保留区和建表条件。各架构的寄存器、页表切换和地址规则集中在 1.4 节。

固件私有结构不会进入 `ax-alloc`。完成解析后，公共路径只处理物理半开区间和 `MemoryType`，因此设备树、UEFI 与动态平台可以共用后续裁剪和交接算法。

### 1.2 多段 RAM 扫描

`platforms/someboot/src/fdt/memory.rs::append_fdt_ram()` 遍历每个 扁平设备树 memory node，并继续遍历该 node 的所有 `reg` region。每个非零且不溢出的范围都会以 `MemoryType::Free` 加入内存图，因此正常的多 bank RAM 会被完整保留为多个物理段。

```rust
for memory in fdt.memory() {
    for region in memory.regions() {
        // normalize_region(...) 后加入 MemoryType::Free
    }
}
```

`normalize_region()` 使用 checked addition 计算末地址，并调用架构的 `canonicalize_paddr()` 规范化物理地址。零长度或溢出的 region 被忽略，合法 region 不需要相邻或连续。

### 1.3 完整启动流程

主核先在候选内存图上规划地址和归属，接管资源后再执行。页表只使用冻结的请求，因此登记已分配对象不会改变待安装的映射。

```mermaid
flowchart TD
    Entry["架构入口"] --> Source{"启动输入"}
    Source -->|"原生 EFI"| EFI["读取最终 EFI 内存图"]
    Source -->|"直接启动"| Direct["读取 DTB 内存节点"]
    Source -->|"继承交接"| Inherited["校验并读取继承清单"]
    EFI --> Inventory["规范化物理区间与映射属性"]
    Direct --> Inventory
    Inherited --> Inventory
    Inventory --> Plan["预留启动资源，选择串口与页表区"]
    Plan --> Handoff["按启动协议完成接管"]
    Handoff --> Apply["登记并复制 DTB，登记并初始化逐核区域"]
    Apply --> MMU["建立启动页表"]
    MMU --> Publish["登记实际使用的页表页并排序"]
    Publish --> Runtime["切换页表后通过 MemIf 发布物理清单"]
    Runtime --> Alloc["可分配区加入 Buddy allocator"]
```

### 1.4 架构差异

架构层负责固件入口、物理别名和页表切换。资源规划使用共同的清单和分配边界。

| 架构 | 固件与 RAM 输入 | 架构早期保留 | 页表切换 | 地址处理 |
| --- | --- | --- | --- | --- |
| x86_64 | 主要来自 UEFI/动态平台描述 | 多核启动从可写的普通 `Free` RAM 认领跳板页，登记为 `BootData` | 写 `CR3` 并失效本地翻译 | 重定位前恒等，之后使用 `PHYS_VIRT_OFFSET` |
| AArch64 | UEFI 或 U-Boot 传入设备树 | 无 | 设置 EL1/EL2 translation registers、MAIR 和 TLBI | RAM 使用 `PAGE_OFFSET`，每 CPU 区有额外窗口 |
| RISC-V 64 | 原生 UEFI、OpenSBI/U-Boot 传入设备树 | 无 | 写 Sv39 `satp` 并执行 `sfence.vma` | 重定位配置下区分镜像、每 CPU 区和线性映射 |
| LoongArch64 | UEFI 或设备树 | 无 | 写 `PGDH/PGDL`、ASID，执行 TLB 全量失效与屏障 | 先移除直接映射窗口高位；RAM 与 MMIO 使用不同窗口 |

更完整的页表项、缓存属性和多 CPU 失效差异见[多架构内存实现](./architecture-support.md)。

## 2. 启动内存图

启动内存图位于 `platforms/someboot/src/mem/mod.rs`，类型为 `heapless::Vec<MemoryDescriptor, MEMORY_MAP_CAPACITY>`。输入预算为 512 项。DTB 副本、逐核区域、页表和 early UART 各预留两个区间边界，建立页表后仅登记已使用的页表页。固定容量使启动阶段无需动态扩容。

### 2.1 描述符类型

`components/kernutil/src/memory.rs` 定义了共享的 `MemoryDescriptor` 和 `MemoryType`。描述符保存物理起点、字节长度、内存归属和 `MemoryMapping`。缓存模式和访问权限随同一物理区间传递。

| `MemoryType` | 含义 | 是否进入运行时 Buddy |
| --- | --- | --- |
| `Free` | 可交给运行时的 RAM | 是 |
| `Ram` | 平台已知 RAM，但尚未表示可分配 | 由平台转换规则决定 |
| `KImage` | 内核镜像实际占用页 | 否 |
| `Reserved` | 固件或其他保留 RAM | 否 |
| `FirmwareRuntime` | 退出启动服务后仍由 EFI Runtime Services 持有的 RAM 或设备区 | 否 |
| `Mmio` | 设备寄存器窗口 | 否 |
| `PerCpuData` | per-CPU metadata、stack 和 linker data | 否 |
| `BootData` | 当前启动阶段使用的归档、页表或其他分配 | 由资源所有者显式移交 |
| `ReclaimableInitramfs` | 启动归档独占的完整页 | 消费归档后回收 |
| `BootReclaimable` | 接管前仍由上一启动阶段使用的 RAM | 接管后按回收记录移交 |

`Mmio` 不因为存在物理地址就属于 RAM。MMIO 映射只建立虚拟地址/页表项，不得把设备窗口加入 Buddy，也不得在 unmap 时释放其物理区。

`MemoryType` 在 `components/kernutil/src/memory.rs` 中定义，公共枚举值见上表。`Free` 是枚举默认值，但 `MemoryDescriptor::default()` 的长度为零，不会凭空形成可分配区间；任何非空描述符都必须由固件解析或平台代码显式填写起点、长度和类型。

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryType {
    #[default]
    Free,
    Ram,
    KImage,
    Reserved,
    FirmwareRuntime,
    Mmio,
    PerCpuData,
    BootData,
    ReclaimableInitramfs,
    BootReclaimable,
}
```

`RangeOp` 按 `MemoryType` 与 `MemoryMapping` 一同判断区间能否合并。常规 RAM、不可缓存 RAM 和设备映射保留各自的属性。动态平台在 `MemIf::phys_memory_regions()` 发布一份带分配与映射标志的有序清单，`ax-plat` 直接遍历这份清单。分配器只选 `FREE`，正式页表跳过 `NO_MAP`，并按同一条记录设置设备、缓存和访问权限。

### 2.2 区间合并与冲突

`VecOp::merge_add()` 就地拆分被覆盖的 `Free` 区间。归属和映射策略都相同的相邻或重叠描述符可以合并。遇到冲突或容量不足时，先前的拆分不会自动回滚。EFI 预检失败时丢弃候选清单，直接启动的规划失败则通过可用的早期控制台报告错误并停止。

```mermaid
flowchart LR
    New["new descriptor"] --> Check{"overlap existing?"}
    Check -->|"Free or same ownership and mapping"| Split["shrink/split overwritten range in place"]
    Check -->|"incompatible non-Free region"| Conflict["return RangeError::Conflict\nnew item not added"]
    Split --> Insert["push descriptor"]
    Insert --> Merge["merge adjacent/overlapping\ncompatible ranges"]
```

例如，向已有 `KImage` 区间写入 `Reserved` 会返回 `RangeError::Conflict`。内核镜像的虚拟别名只映射实际占用的完整页，末页包含镜像尾部即可。页表可在这段范围内选用大页，末尾不足一个大页时改用基础页，避免把相邻固件页或设备页映射成可写、可执行的内核内存。

### 2.3 分配资格、直接映射与页表属性

每条 `MemoryDescriptor` 记录物理区间、归属及 `MemoryMapping`。只有 `Free` 区间可交给启动分配器。`Mapped` 记录缓存和写入、执行权限，`NoMap` 将物理区间排除在分配和软件建立的直接映射之外。LoongArch 的直接映射窗口由硬件按地址段生效，无法按页排除。

| 类型 | 分配及映射 |
| --- | --- |
| `Free` | 可分配的普通 RAM，由内核建立直接映射 |
| `KImage`、`PerCpuData`、`BootData` | 已被本次启动占用，按用途保留映射 |
| `FirmwareRuntime` | EFI Runtime Services 持有，保留缓存与访问权限；设备区使用设备映射 |
| `BootReclaimable` | 继承交接完成后，由内核按所有权释放 |
| `ReclaimableInitramfs` | 归档消费完成后，可将完整页交给分配器 |
| `Reserved`、`Mmio` | 保留给固件或设备。是否建立映射以及缓存和权限由描述符决定 |

## 3. 保留区裁剪与启动规划

原生 EFI 以固件的内存图为基础。直接启动可以从 DT 内存节点建立清单，继承启动使用已验证的交接清单。共同规划过程将映像、固件仍持有的内存、initramfs、逐核区需求和平台保留范围纳入同一物理地址空间。`reserve_static_memory()` 先校验设备树结构，再处理 reservation block 和 `/reserved-memory`，防止将解析中断前读到的部分区间作为完整清单。`no-map` 页在清单中写成独立的映射策略。内核映像、启动资源和运行时固件区与排除页重叠时，预检返回失败。

`BootMapView` 为可选的早期 UART 提供临时区间编辑。选择阶段计算编辑造成的 RAM 分割和 UART 映射，并在预检通过时提交。启动路径在接管后才初始化设备。

`BootAllocations` 在同一可用段中确定 DTB 副本、逐核区域和页表页的地址与对齐。按物理地址顺序检查各段，第一个能容纳完整计划的段即为结果。每个候选只生成一次映射请求。`page-table-generic` 以生产映射的分块与层级规则计算页表帧上界。主核切换页表时只使用已验证的页表范围，最后登记实际占用的页。

每次尝试退出 EFI 启动服务前，先按最终清单核对系统表、运行时服务表、固件厂商指针所在位置、配置表数组及运行时描述符，再核对目标地址到物理范围的翻译。表可以跨多个连续描述符，遇到空洞、设备页或 `NoMap` 页时拒绝交接。原始 DTB 在切换页表前复制，只保留副本。x86_64 在固件仍使用原地址时就按最终高地址直接映射准备虚拟地址。预检与固件转换共用选定的 `RuntimeAddressing`。预检沿内存描述符边界逐段比对冻结请求的物理地址、读写执行权限和缓存策略，覆盖 EFI 内存属性表（MAT）细分的范围。LoongArch 直接映射窗口（DMW）只核对覆盖范围、段缓存类型和允许的特权级，无法单独落实每页的只读或禁止执行权限。

引导主核通过 `MappingPlan::acquire()` 独占静态映射工作区。重复申请返回 `MappingPlanBusy`。候选被丢弃或建表消耗计划时，`Drop` 清空请求并解除占用。上限按每条描述符两个别名、映像与逐核区各一个、控制台最多两个别名计算。预检按实际页表索引地址原地排序，线性检查相邻区间。AArch64 启动时共享根表的高低别名会落在相同的索引范围。冲突检查保留每条请求的用途、物理地址、权限和页粒度要求。建表直接读取已通过预检的请求序列。EFI 内存图键失效时丢弃整份候选计划，再用新图重建。

x86_64 多核启动先检查 `0x8000..0x9000` 整页属于可写的普通 `Free` RAM，再将其登记为可写、可执行的 `BootData`。主核通过直接映射写入跳板，次核打开分页后从恒等映射继续执行。固件原有的 `Reserved` 页、设备和排除页均不可认领。单核启动无需跳板。随后才从低 2 MiB 的剩余可用 RAM 中扣除 PC 保留范围，并按 IOAPIC、HPET 和实际 LAPIC 地址声明设备页。

x86_64 次核跳板在进入长模式前通过 32 位寄存器加载 CR3。多核启动选址时，规划器在放置 DTB 副本和逐核区后检查启动根页表的物理地址。若所有候选段都无法把根页表放在 4 GiB 以下，EFI 在退出启动服务前返回 `EFI_OUT_OF_RESOURCES`。下级页表和单核启动不受这一限制。

LoongArch 在直接或原生 EFI 启动时保留低 256 MiB 内的可用 RAM。继承交接保留前一阶段的资源归属，接管后才回收。`complete_takeover()` 在原位将 `BootReclaimable` 改为 `Free`，保留它与原有空闲区之间的边界。这样，小块回收区可以独立加入分配器，避免被相邻大区段的元数据占满。两者都保留固件空洞和 `no-map` 页。

固定 RAM 限制在解包后继续生效。`plan_archive()` 对 DT、EFI 暂存和继承归档统一计算可释放的完整页，继承归档使用经验证的原始分配范围。只要一个完整页与本次启动的固定 RAM 保留区相交，整个归档仍可读取，但 `Initramfs::finish()` 不返回可释放页。规划器将这类归档连同首尾不足一页的部分标为 `Reserved`，防止下次交接时按上一阶段的 `BootData` 再次回收。遇到 `no-map` 或所有权冲突仍须拒绝交接。

`PreparedBootMemory.archive` 保存每个候选的决定。退出 EFI 启动服务失败时，下一轮重新规划，暂存记录保持不变。接管成功后，`execute_primary()` 消费暂存记录并发布最终归档。只有获准回收的页才具有 `ReclaimableInitramfs` 和 `RECLAIMABLE` 标记，计入可用 RAM 统计。

## 4. 启动对象

Early bump 只分配必须在通用 allocator 之前存在、且生命周期明确的对象。普通任务、用户页和设备请求不应继续使用该 arena。

### 4.1 启动页表与设备树

`someboot` 的各架构启动页表通过 `page-table-generic::FrameAllocator` 使用 `someboot::mem::ram::Ram`。分配器仅从已规划的页表区取页。建表完成后、切换页表前，`finish_table_allocation()` 将已用前缀登记为 `BootData`。

| 启动对象 | 分配来源 | 运行期释放 |
| --- | --- | --- |
| 临时/启动页表 frame | `Ram` provider → early bump | 不单独释放，随 used range 保留 |
| 设备树副本 | `BootAllocations::fdt` | 当前启动生命周期内保留 |
| CPU metadata | `BootAllocations::percpu` | 系统生命周期内保留 |
| per-CPU boot stack | `BootAllocations::percpu` | 被 main/secondary task 借用，不释放 |
| per-CPU linker data copy | `BootAllocations::percpu` | 系统生命周期内保留 |

boot 页表引擎不依赖 `ax-alloc`，从而避免“建立运行时页表之前必须先初始化运行时分配器”的循环依赖。

### 4.2 每 CPU 预分配

`platforms/someboot/src/smp/layout.rs` 在引导处理器上为固件报告的全部可用 CPU 一次性预留连续区域。每个 CPU 使用相同的 `area_stride`，内部依次放置 per-CPU linker data、按至少 64 B 对齐的 `PerCpuMeta`、页对齐填充和 boot stack。总大小通过 `area_stride.checked_mul(cpu_count)` 计算，CPU 数为零、对齐非法或地址运算溢出都会在分配前失败。

![启动期每 CPU 预分配区域](./images/boot-percpu-layout.svg)

`initialize_cpu_areas()` 清零已经预留的物理存储。切换到最终映射后，somehal 调用
`ax_percpu::initialize_layout()` 构造逐处理器值，someboot 随后写入 CPU 标识和栈地址，
并在发布区域数量前完成缓存维护。主核安装内核页表后，`somehal::post_paging()`
补齐次核启动记录中的页表地址。次核通过已有的唤醒和发布顺序读取这些记录，
绑定已构造的逐处理器区并初始化本核 Slab。

## 5. 运行时交接

交接分为平台描述符转换和 allocator 初始化两步。中间层继续保留物理段边界，避免低地址 MMIO hole 或固件保留区被误合并。

### 5.1 平台内存区规范化

动态平台将 someboot 定稿的描述符一次转换为 `PhysMemRegion`，并对可分配页做对齐。静态平台直接报告同一类型。 `ax-plat::mem::memory_regions()` 借用 `MemIf::phys_memory_regions()` 的权威清单。分配器消费 `FREE` 区间，正式页表跳过 `NO_MAP` 并使用同一记录的缓存与访问权限。

### 5.2 多段内存进入页分配器

`ax-runtime::init_allocator()` 先找到最大的 `Free` region 并调用 `ax_alloc::global_init()`，随后对其余每个 `Free` region 调用 `global_add_memory()`。当前 `buddy-slab-allocator` 会把这些区域都加入多 section Buddy。

```mermaid
flowchart LR
    R0["Free region A"] --> Init["global_init"]
    R1["Free region B"] --> Add1["global_add_memory"]
    R2["Free region C"] --> Add2["global_add_memory"]
    Init --> Sections["Buddy sections"]
    Add1 --> Sections
    Add2 --> Sections
```

选择最大段作为初始化段可以保证初始 allocator metadata 有足够空间，但不会把其他段降级成“只能供 byte heap 使用”。页分配和大对象分配都可以扫描全部 Buddy section；单次连续分配仍必须完全落在某一个 section 内。

### 5.3 描述符到内核直接映射

运行时依次使用下列接口。 `PhysMemRegion` 同时提供区间、分配资格和映射属性。

```text
someboot::MemoryDescriptor
  -> MemIf::phys_memory_regions
  -> ax-plat::mem::memory_regions
  -> ax-mm::new_kernel_aspace
```

## 6. 当前约束

| 限制 | 当前值或行为 |
| --- | --- |
| EFI 原始描述符缓冲区 | 128 KiB，最终原始图用于 EBS 和原地压缩的虚拟地址转换 |
| 规范化启动清单 | 预检最多 512 条，预留 8 条用于 UART、DTB、逐核区域与页表的边界切分 |
| FDT `no-map` | 最多 128 个合并后的排除区 |
| 早期分配区与 Buddy 连续页 | 分别从单个物理段获得，不能跨越地址空洞 |

超出候选清单或页表预算时，原生 EFI 在退出 Boot Services 前拒绝当前候选。引导主核的默认链接栈为 256 KiB。EFI 候选物理清单使用固定静态存储，FDT 规范化仍有一张临时清单。

## 7. 地址处理实例

启动内存最容易出现的错误不是 allocator 算法错误，而是区间端点、对齐和覆盖顺序错误。`MemoryDescriptor` 的实际更新过程可以展开到具体地址，其结果由 `VecOp::merge_add()` 的拆分/收缩与同类型合并分支决定。

### 7.1 保留区拆分

假设设备树提供 `0x4000_0000..0x5000_0000` 的 256 MiB RAM，同时在保留表中声明 `0x47ff_f123..0x4800_2345`。在使用 4 KiB 页的目标上，`page_range()` 向下对齐起点、向上对齐终点，得到 `0x47ff_f000..0x4800_3000`。

| 步骤 | 内存图 |
| --- | --- |
| 加入 RAM | `Free 0x4000_0000..0x5000_0000` |
| 对齐 reservation | `Reserved 0x47ff_f000..0x4800_3000` |
| `reserve_static_memory()` 完成后 | `Free 0x4000_0000..0x47ff_f000`；`Reserved 0x47ff_f000..0x4800_3000`；`Free 0x4800_3000..0x5000_0000` |

`reserve_static_memory()` 按地址顺序遍历已合并的保留区间和原始内存清单，将裁剪结果写入临时清单。全部区间处理成功后，再替换原清单。已有的 MMIO 与 EFI 运行时区域保留原归属，`no-map` 排除页另行检查。

### 7.2 早期分配对齐

假设 DTB 副本写入 `0x8000_3120..0x8000_3940`。下一段从页边界 `0x8000_4000` 开始按逐核区域的对齐需求分配。逐核区末端向上对齐后确定页表起点，再检查页表预算是否能放入同一空闲段。复制 DTB、初始化逐核区和建立页表都消费这些地址。

### 7.3 交接与二次分配防护

`BootAllocations::validate()` 在接管前检查取整后的 DTB、逐核区域和页表预算互不重叠、均位于空闲 RAM 中，且清单有足够的拆分容量。接管后，`claim_data()` 先将 DTB 副本登记为 `BootData`，逐核区域登记为 `PerCpuData`。建表后只登记已用页，预算尾部仍为 `Free`。运行时分配器在清单完成后才接管这些空闲页。

此次移除了延迟登记使用的 `BootAllocatedRanges`、`ALLOCATED_BOOT_RANGES` 和 `memory_map_setup()`，以及单独发布 EFI 归档的 `publish_staged_uefi()`。启动页表配置从 `PteConfig.mem_attr` 迁移到 `PteConfig.cache`，直接使用 `MemoryCache`，删除了 `MemAttributes` 及其重新导出。

### 7.4 运行时区段结果

延续 7.1 的 RAM bank，再假设 KImage 为 `0x4020_0000..0x40e0_0000`，early bump 已用前缀为 `0x40e0_0000..0x4100_0000`。预检选择 `0x40e0_0000..0x47ff_f000` 中可容纳所需资源的范围。已使用的启动区间按用途登记。在扣除这些范围后，运行时能够接收的 Free 段是可逐项计算的。

```text
0x4000_0000  Free
0x4020_0000  KImage start
0x40e0_0000  KImage end / early arena start
0x4100_0000  early used end / Free resumes
0x47ff_f000  firmware Reserved start
0x4800_3000  firmware Reserved end / Free resumes
0x5000_0000  RAM end
```

最终候选为 `0x4000_0000..0x4020_0000`、`0x4100_0000..0x47ff_f000` 和 `0x4800_3000..0x5000_0000`。`axplat-dyn` 发布清单前会将可用区间向内对齐到 4 KiB 边界，`buddy-slab-allocator` 再消耗每个 region 的 section metadata 和 2 MiB heap 对齐前缀，因此 `managed_bytes()` 必然小于这三段的简单字节和。

### 7.5 大型固件保留区

假设固件还报告一个 12 GiB 保留范围。该范围包含 `12 GiB / 4 KiB = 3,145,728` 个基础页，但启动内存图只需要一个 `MemoryDescriptor`；描述符成本与区间字节数无关。进入运行时前必须按来源判断它属于保留 RAM、MMIO，还是没有可访问存储的物理地址空洞。

```text
12 GiB firmware range
  |
  +-- actual RAM and CPU must access it? -- yes --> Reserved RAM, map required subranges
  |                                          no
  +-- device register/aperture? ------------- yes --> MMIO, device attributes, map on demand
  |                                          no
  +-- firmware-private or address hole ---------> exclude from allocator and direct map
```

若它是固件私有窗口或地址空洞，主流做法是只保留区间元数据并排除分配，不为每个基础页建立普通内存映射。若它确实是 CPU 必须访问的同属性 RAM，页表层应在地址、长度和属性边界允许时选择最大的硬件页尺寸。当前 ArceOS 的 `ax-mm::Backend::Linear` 调用 Stage-1 `map_region(..., false)`，仍会为该范围建立 4 KiB 映射；这不会再导致 map 准备阶段保存 314 万项快照，但会产生约 314 万个叶子页表项，是需要继续测量和收敛的现有限制。

大范围映射的页表与元数据成本见[虚拟内存区域管理](./address-space.md#6-12-gib-映射示例)，大页选择能力见[页表分层与实现](./page-table.md#33-区域页尺寸选择)。


## AArch64 次核启动与 DMA

`MappingPlan::select` 为每个候选内存区间计算启动页表用量。AArch64 还通过
`TransitionPlan` 保存内核映像和每个处理器数据区的恒等映射与高地址别名，
同时计入过渡根页表和 EL1 空低地址根页表。`MappingPlan::build` 用相同的映射
创建这些页表，再把实际使用的页表内存登记为启动数据。

最终内核页表使用 4 KiB 基页时，`ax-mm` 将可分配和可回收 RAM 的直映叶限制为
最大 2 MiB，供后续独占页切换缓存属性。固件禁映区不会进入直映。
只有次核启动记录全部改用最小过渡页表，且主核已经切换到独立的最终页表，
`initial_wb_root_retired()` 才允许启用动态非缓存分配。
