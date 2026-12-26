---
sidebar_position: 14
sidebar_label: "系统集成"
---

# ArceOS、StarryOS 与 Axvisor 内存集成

三套系统共享启动内存、运行时分配器和页表机制，但不共享同一套地址空间策略。ArceOS 使用 `ax-mm`，StarryOS 在公共机制上增加 Linux 虚拟内存策略，Axvisor 使用 `axaddrspace` 管理客户机第二阶段地址转换；设备分别通过 `dma-api` 和 `mmio-api` 获取 DMA 内存与 MMIO 寄存器能力。

## 1. 启动顺序

系统集成从 `someboot` 已交接的内存图开始，不重复解释固件扫描、区间裁剪或 Buddy 内部算法。组件边界和禁止依赖见[内存管理源码结构](./source-map.md)，本章只说明 ArceOS、StarryOS 与 Axvisor 如何按顺序接入公共机制。

### 1.1 引导处理器路径

动态平台的引导处理器从 `someboot` 已交接的内存图进入 `ax-runtime::ax_runtime::start()`。固件解析、early bump 和每 CPU 区域构造见[启动内存发现与交接](./boot-memory.md#13-完整启动流程)，这里从所有权交接点开始。

```mermaid
sequenceDiagram
    autonumber
    participant Boot as someboot
    participant Hal as ax-plat / axplat-dyn
    participant Alloc as ax-alloc
    participant Mm as ax-mm
    participant Rt as ax-runtime
    Boot->>Rt: handed-off memory map + preallocated per-CPU areas
    Rt->>Hal: init primary per-CPU state
    Rt->>Alloc: init CPU0 Slab metadata
    Rt->>Hal: init early platform
    Rt->>Alloc: global_init largest Free region
    Rt->>Alloc: global_add_memory remaining regions
    Rt->>Mm: init_memory_management 创建内核页表并写根寄存器
    Rt->>Hal: init later devices
    Rt->>Rt: scheduler / 中断请求 / drivers / filesystems
```

`init_percpu_slab()` 可以在全局 Buddy 初始化前建立空的 CPU-local Slab；真正小对象 allocation 必须等 `init_allocator()` 完成。设备 probe 在 allocator 和 kernel page table 建立之后执行。

### 1.2 应用处理器路径

应用处理器使用 someboot 已预留 stack 进入 `rust_main_secondary()`，先绑定 per-CPU data，再初始化本地 Slab和 local 硬件抽象层状态。

| 顺序 | 操作 | 保证条件 |
| --- | --- | --- |
| 1 | 超出编译 CPU capacity 的 hart 停驻 | 不索引越界 per-CPU storage |
| 2 | `ax_percpu::init_secondary(cpu_id)` | 本 CPU per-CPU address 有效 |
| 3 | `ax_alloc::init_percpu_slab(cpu_id)` | scheduler/中断请求前 local Slab ready |
| 4 | `ax_mm::init_memory_management_secondary()` | 加载共享 kernel root 并 local flush |
| 5 | scheduler/处理器间中断/中断请求 init | 此后运行正常并发路径 |

应用处理器不调用 `global_add_memory()`，也不重新分配 boot stack。全局 Buddy 只由引导处理器完成物理区交接。

## 2. ArceOS 集成

ArceOS 是公共 runtime 和 Host Stage-1 的主要集成者。它使用统一 allocator 服务内核对象、页表、用户页、任务栈与设备 DMA。

### 2.1 内核与用户地址空间

启用 paging 时，`ax-runtime` 调用 `ax_mm::init_memory_management()`，后者创建 fine-grained kernel page table、写 root register 并 flush；当前没有多核失效 capability 校验，跨核 shootdown 由解除共享映射的调用点按需执行（见[页表分层](./page-table.md#42-多核远端失效)）。

| 资源 | ArceOS 路径 | Usage |
| --- | --- | --- |
| Rust heap/object | `GlobalAlloc` → Slab/Buddy | `RustHeap` |
| Stage-1 page table | `ax-mm::paging::PagingAllocator` → Normal pages | `PageTable` |
| allocation-backed 虚拟内存区域 | `ax-mm::Backend::Alloc` | `VirtMem` |
| kernel task stack | `StackHandle` → `RuntimeStack` → heap / `KernelVirtualAllocation` | `RustHeap` 或 `TaskStack` |
| MMIO 虚拟地址 | `ax-mm::iomap` → Linear backend | 不拥有物理 RAM |

runtime page-fault handler 先诊断 kernel stack guard，再把其他 fault 交给 `kernel_aspace().handle_page_fault()`。ArceOS policy 不实现 Linux overcommit 或 file 虚拟内存区域 reclaim。

### 2.2 DMA 与驱动

启用相应设备能力时，`ax-runtime` 提供 Klib 回调，`axklib::dma::KlibDma` 把 `DeviceDma` allocation 接到 `ax-alloc`。

| 层 | ArceOS 职责 |
| --- | --- |
| `ax-runtime` | mask → 普通/DMA32 页入口、cache/页表项/虚拟地址平台回调 |
| `axklib` | 实现 `DmaOp`、coherent mapping/cache policy、bounce buffer |
| `dma-api` | 验证 constraints、资源获取即初始化与 ownership transition |
| driver | 持有 owner、预分配 ring、在正确时机 sync/quiesce |

驱动 core 不依赖 `ax-mm` 或 `ax-alloc`，只依赖 `dma-api`。OS glue 不能把 allocator raw page token泄露给 portable driver。

## 3. StarryOS 集成

StarryOS 复用 ArceOS 运行时、主机页表、分配器与驱动框架，再通过 Starry kernel `mm/`、syscall 和 procfs 接线提供 Linux 进程虚拟内存。

### 3.1 进程虚拟内存

Starry kernel 的 `AddrSpace` 与 ArceOS `ax-mm::AddrSpace` 并列，不在后者外面再包一层 Linux 虚拟内存区域。两者共享 `ax-memory-set` 和 Stage-1 mechanism，但 backend policy 不同。

| 能力 | 公共机制 | Starry 专属策略 |
| --- | --- | --- |
| 虚拟地址 range container | `ax-memory-set` | Linux mmap/mprotect/mremap 的区域查找与拆分 |
| 页表项 | `ax-mm::paging::PageTable`（`ArchPagingMeta` 来自 `ax-mm`） | Cow/Shared/File/Linear backend |
| physical pages | `ax-alloc` | 常驻内存集大小 category、写时复制 refs、page cache owner |
| 内存不足 | allocator 释放内部锁后调用有界 clean-page reclaim 并重试 | `FaultResult` 区分成功、暂态重试、权限错误、未映射和 SIGBUS |
| admission | 无公共 allocator policy | syscall/resource 层处理 `RLIMIT_AS`；`Committed_AS` 当前展示为 0 |

当前 `/proc/sys/vm/overcommit_memory` 由 procfs 展示，`/proc/meminfo` 的 `Committed_AS` 仍固定为 0；不能把它描述成已经有独立 committed-memory ledger。

### 3.2 调度激活与进程所有权

`ProcessMemoryOwnerCell` 原子发布当前 MM 与 private futex domain，`CLONE_VM` 显式复制 user reference。读者先登记 epoch，再取得发布指针的独立 `Arc`；写者发布新指针、关闭旧 epoch，并等待旧读者退出后才释放旧 publication。两侧 SeqCst fence 阻止读者登记和写者零计数检查互相漏看。

`MmHandle::scheduler_address_space()` 在任务创建或 exec 的准备阶段分配 runtime token。切换时 `RuntimeMmOwner::prepare_activation()` 只取得预分配的 MM anchor 和 inline activation，并发布 CPU active bit；`ax-runtime` 安装完整 root/tag/generation/epoch 后持有 activation。旧 activation 只有收到 `AddressSpaceSwitchProof` 才减少 active accounting。

| 所有者 | 结束时机 |
| --- | --- |
| `MmHandle` user reference | 进程 exit 或 exec 旧 MM 退休 |
| `MmPin` | 内核运行中的访问或 task token detach |
| CPU activation | 安装其他 root 后，或 offline 完成全 TLB flush 后 |
| runtime token 的 MM anchor | CPU lease 清空，scheduler resource reaper 销毁 token 时 |

激活回调只修改计数并发布预分配回收队列，不运行最终页表析构。exec 在停止 sibling 前准备新 MM、runtime token 和命令行/env 的 `Arc`；切换成功后才退休旧 MM。FD 表逐项撤销 CLOEXEC owner，锁外执行文件关闭回调。

`MmPin::handle_page_fault_result()` 在短暂的 MM 锁内生成计划，随后在锁外准备页面、文件 I/O 和页表 deposit，重新加锁时校验 VMA epoch 与 PTE preimage。显式用户内存预备也进入此事务，失败候选的取消及 TLB 确认在锁外处理。apply 阶段仍会为回滚快照和退休所有者准备元数据；它不持有分配器内部锁。`page_cache_reclaim()` 只尝试 clean cache eviction，不进入 MM 事务或设备回调，因此元数据分配失败不会反向等待当前 MM 锁。

`UserVirtualAddressLayout::platform_default()` 缓存启动后不变的平台地址宽度与 Starry ABI 交集；缓存只含可复制的地址值，不保存 MM 所有者。用户内存复制仍执行范围检查、IRQ 上下文检查和异常表恢复。

`MappingGraphReservation` 持有实际的反向映射容量份额。`RmapSet` 将现有映射数与尚未提交的预留数一起计入容量需求；扩容在 IRQ 锁外分配，再在锁内复制并切换存储。并发 fork 各自取得份额，提交时消费份额并更新 rmap 与映射计数，取消时归还份额。被替换的 Vec 由令牌保留，调用方释放 PTE stripe 和 mapping graph 锁后才析构，避免提交阶段扩容或在 IRQ 锁内释放存储。

### 3.3 设备内存

Starry `/dev/dma_heap`、ION compatibility 和 RGA/JPEG/NPU/TPU glue 使用 `dma-api`。用户 fd 只提供查找入口，实际 allocation 生命周期由 `Arc` owner 保留。

| 场景 | Ownership |
| --- | --- |
| dma-buf fd live | `DmaBufFile` 持有 `Arc<DmaBufAlloc>` |
| fd close、mmap 仍 live | 虚拟内存区域 retainer继续持有同一 Arc |
| accelerator operation | import glue 持有 operation-lifetime retainer |
| 最后引用释放 | `CoherentArray` Drop 恢复 mapping 并释放 Dma32 页 |

设备 backend 不释放 imported buffer，也不维护与 fd/mmap 分离的裸引用计数。

## 4. Axvisor 集成

Axvisor 的核心内存对象是 Guest Physical Address（客户机物理地址，GPA）空间和嵌套页表。宿主分配器与客户机策略通过 `NestedPageTableOps` 分离；`axaddrspace` 的内部状态、后端所有权、直接映射、缺页和并发细节见[Axvisor 客户机地址空间设计与实现](./axaddrspace.md)。

### 4.1 嵌套页表

各架构保留原有 `NestedPageTable<HostPagingHandler>` 领域名称，并实现 `NestedPageTableOps` 供 `axaddrspace` 使用。统一 frame provider 是新 capability，不需要无意义地把所有 adapter 重命名为 Runtime provider。

| 架构 | Stage-2/嵌套页表 形态 | Root consumer |
| --- | --- | --- |
| AArch64 | 第二阶段地址转换表 | `VTTBR` 与虚拟机控制寄存器 |
| x86_64 | EPT/嵌套页表 adapter | VMCS/VMCB |
| RISC-V | nested translation table | HGATP |
| LoongArch64 |架构 嵌套页表 adapter | vCPU translation control |

`page-table-generic` 提供可变层级的递归 engine；具体 entry format、geometry、flush 和 vCPU register programming 由 AxVM 架构模块拥有。

### 4.2 客户机内存所有权

`axaddrspace::Backend::Alloc` 通过 嵌套页表 adapter 申请 Host frame，支持 eager populate 或 Guest fault lazy allocation。`Backend::Linear` 映射调用方已有 Host 物理地址。

| Guest memory | Owner | teardown |
| --- | --- | --- |
| allocation-backed RAM | `AddrSpace`/backend | unmap 成功后逐页释放，或 `AddrSpace::drop()` |
| 线性保留 RAM | 外部虚拟机或平台所有者 | 只删除嵌套页表映射 |
| 嵌套页表页帧 | 具体嵌套页表所有者 | 页表析构或虚拟机销毁 |
| emulated device buffer | 对应 device model/DMA owner | 不由 Guest RAM backend隐式释放 |

Guest teardown 必须先停止 vCPU 和设备 DMA，再清除地址空间。页表/Guest RAM owner 不能在硬件仍访问时提前 Drop。

## 5. 构建配置

配置通过真实 crate feature 组合能力。文档中的 profile 是构建目标，不是要求创建一个集中 profile manager 或虚构 Cargo feature。

### 5.1 嵌入式配置

嵌入式默认采用主流实时操作系统的简单机制：启动期固定容量 metadata、Buddy、固定 size-class Slab，以及驱动 ring/descriptor 预分配。只有经过消费者审计并纳入具体 hard-实时 构建的中断请求/实时 路径，才声明“通用动态分配次数为 0”；默认构建当前不作这一保证。

| 配置目标 | 启用内容 | 不启用内容 |
| --- | --- | --- |
| 单核最小 ArceOS | Buddy + local Slab，按需 Stage-1 | 多核 shootdown、Stage-2、Starry policy |
| 多核 embedded | per-CPU Slab + 处理器间中断/hardware broadcast | 非统一内存访问、page migration、compaction |
| hard-实时 | 具体驱动和子系统的固定池 | 实时 critical 中 GlobalAlloc/Buddy/reclaim |
| fixed-function device | 只链接实际 driver DMA/MMIO capability | 通用 pool manager、未使用 reserve |

这种方案类似实时操作系统的“简单 heap + fixed block/pool +静态预分配”取舍，但保留 Rust 资源获取即初始化、typed errors和多段物理内存支持。它不复制 Linux 的完整物理内存子系统。

### 5.2 系统与虚拟化配置

Starry 和 hypervisor 在同一底座上增加所需策略，不迫使嵌入式镜像承担这些成本。

| 配置目标 | 增加内容 | 仍保持的边界 |
| --- | --- | --- |
| Starry default | Linux 虚拟内存区域、常驻内存集大小、写时复制、proc/sys 展示、注册 page-cache reclaim | allocator 不在锁内回收，重试有界 |
| Axvisor | `stage2`、`axaddrspace`、显式 Guest RAM | Host allocator 仍为 `ax-alloc` |
| 混合 Host + device | `dma-api` 与实际 driver | 输入输出内存管理单元未实现时保持 identity/bypass domain |

关闭 Starry 或 Stage-2 后，对应代码和静态状态应由编译裁剪，不应通过 always-on registry 保留。尚无消费者的 reserve 和通用 hard-实时 guard 不进入当前实现。

## 6. 资源路径实例

三套系统共享物理页和页表机制，但它们的最终 owner、错误翻译和 teardown 顺序不同。同一个“需要 16 KiB memory”的规模请求会在 ArceOS、StarryOS 与 Axvisor 中走过不同的实际路径。

### 6.1 ArceOS 映射

ArceOS 内核若需要一个按需填页的 16 KiB虚拟区，由 `ax-mm::AddrSpace` 创建 `MemoryArea<Backend>`，`Backend::Alloc { populate: false }` 在虚拟内存区域建立阶段只创建 empty mapping，后续 fault 才逐页申请 `Normal × VirtMem`。

```mermaid
flowchart LR
    Caller["ArceOS subsystem"] --> Axmm["ax-mm::AddrSpace::map_alloc"]
    Axmm --> Set["ax-memory-set virtual areas"]
    Set --> PT["axcpu::paging Stage-1"]
    PT --> Empty["empty 页表项 entries"]
    Fault["kernel/user fault"] --> Backend["ax-mm Alloc backend"]
    Backend --> Alloc["ax-alloc Normal pages"]
    Backend --> PT
```

如果调用方使用 `populate: true`，backend 通过 `populate_pages()` 逐页准备并安装物理页；页帧申请或 `map_page()` 中途失败时，`rollback_populated_pages()` 删除当前操作已经安装的前缀并归还相应 frame。这个保证只覆盖单次 ArceOS eager populate，不代表跨多个 `MemoryArea` 的上层操作具有通用事务语义。`Backend::Linear` 只映射外部物理地址，unmap 不释放其 backing。

| 层 | 16 KiB alloc mapping 的责任 |
| --- | --- |
| `ax-mm` | 选择虚拟范围、backend 和 flags |
| `ax-memory-set` | 虚拟内存区域查找、split/shrink 与直接 backend 调用 |
| Stage-1 | 写页表项、分配下级 table frame、地址转换后备缓冲区 invalidation |
| `ax-alloc` | 提供实际 data frame和 table frame |

ArceOS 不经过 Starry kernel `mm/`，也不需要 Linux 常驻内存集大小或 overcommit 展示。将常驻内存集大小或 overcommit 放进 `ax-mm` 会使嵌入式消费者承担无关策略。

### 6.2 Starry 匿名映射

Starry 的 16 KiB `MAP_PRIVATE | MAP_ANONYMOUS | PROT_READ | PROT_WRITE` 先通过 syscall 应用程序二进制接口验证，再由 `AddrSpace::map_with_permissions_publication()` 构造并发布 persistent `VmaMap` successor。未使用 `MAP_POPULATE` 时，建立 mapping 不立即消耗四个 resident frame。

```text
sys_mmap
  -> validate flags, fd, offset and user range
  -> prepare VmaMap successor and MutationReceipt
  -> publish VMA root and VmEpoch
  -> return user 虚拟地址

later write fault
  -> MmPin::handle_page_fault_result
  -> AddrSpace::plan_page_fault / release metadata lock
  -> AddrSpace::prepare_page_fault outside metadata lock
  -> prepare PageObject(FrameLease) via ax-alloc Normal × VirtMem
  -> lock PTE stripe and revalidate identity
  -> install PTE + publish MappingSlot/rmap + receipt
```

mapping 成功时 `ProcessVmStat` 的虚拟内存大小增加 16 KiB，常驻内存集大小仍可能为 0；每个首次写 fault 发布一个 Anon `MappingSlot`，RSS 从这些 slot 派生。syscall 返回值和 errno 由 Starry kernel 处理，已发布但尚未完成 TLB retirement 的状态由 receipt/quarantine 保留，不能伪装成未发生。

### 6.3 Axvisor 客户机内存

Axvisor 的 16 KiB allocation-backed Guest RAM 使用 Guest physical range作为 `axaddrspace` 的地址键，再由 `NestedPageTableOps` 将 客户机物理地址映射到 Host 物理地址。它不建立 Host进程虚拟内存区域，也不维护 Linux 常驻内存集大小。

```mermaid
flowchart LR
    VM["virtual-machine configuration"] --> AS["axaddrspace AddrSpace"]
    AS --> MS["ax-memory-set virtual areas"]
    MS --> Guest["Backend::Alloc"]
    Guest --> Ops["NestedPageTableOps::alloc_frame"]
    Ops --> Host["ax-alloc Host pages"]
    MS --> 嵌套页表["axvm nested page table"]
    嵌套页表 --> Vcpu["客户机物理地址 visible to vCPU"]
```

延迟分配的客户机 RAM 在嵌套缺页时逐页申请，预先分配的 RAM 在映射阶段准备。虚拟机销毁的硬顺序是停止虚拟 CPU、停止或隔离设备 DMA、清除客户机映射、销毁嵌套页表，最后释放主机页帧。

| Teardown 顺序 | 原因 |
| --- | --- |
| 1. stop vCPU | 防止继续执行 Guest load/store |
| 2. quiesce device DMA | 防止 passthrough/emulated queue继续访问 Guest RAM |
| 3. unmap Guest RAM | 移除 客户机物理地址 → 主机物理地址 translation |
| 4. destroy 嵌套页表 | 释放页表 frame |
| 5. release remaining owners | Host frame回到 allocator |

把第 5 步提前会使仍运行的虚拟 CPU 或设备访问已复用页面。`axvm` 的第二阶段页表只负责第 3、4 步的翻译结构，无法替代虚拟机生命周期同步。

### 6.4 设备分配路径

驱动请求 16 KiB coherent buffer时不直接依赖 `ax-alloc`。`DeviceDma` 校验 device约束，`KlibDma` 把地址 mask、两侧对齐和用量描述成一条 `PageRequest` 并切换 cache policy。

```text
portable driver
  -> DeviceDma::coherent_array_zero_with_align
  -> dma-api DmaAllocation owner
  -> axklib::dma::KlibDma
  -> ax-alloc PageRequest(count=4, placement=Within(mask), UsageKind::Dma)
  -> ax-alloc OwnedPages + PageSegment（物理与虚拟地址来自同一次分配）
```

这条路径跨越多层是因为每层分别拥有 device constraint、资源获取即初始化 token、platform cache policy 和物理页；不能为了减少调用层数把 mask/domain/cache状态塞进通用 allocator。相反，不承担新一致性条件的转发 facade 应删除。
