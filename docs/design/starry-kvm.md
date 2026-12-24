# StarryOS KVM 前端与 AxVM 的共用机制

StarryOS 里的用户态虚拟机监控器（VMM）需要通过 `/dev/kvm` 运行客机，并在本线程接收
端口访问和停机事件。首版限定为 x86_64 宿主、Intel VMX/EPT、单 vCPU 和用户态设备模型。
保留实模式和 32 位保护模式验证，不扩展内核中断控制器、SMP 客机、迁移或通用 64 位客机。

[#3463 人工审查](https://github.com/rcore-os/tgoskits/pull/3463#pullrequestreview-6435083769)
后，[ZR233 确认了拆分方向和首版范围](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-7907511352)。
[Josen-B 建议从 AxVM 提取执行机制](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-7942016415)，
把退出、硬件卸载和回收分开确认。
[bullhh 给出的内存契约](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-7975607669)
要求 MM 提供可撤销引用，安装和撤销遵守同一锁序，等到旧转换失效才能释放页。

本版删除了 `f94880ad` 的按页复制和退出写回。第 2 节说明单 vCPU 如何先在原 CPU 上
完成失效，再允许 MM 修改映射。第 2.3 节说明这个顺序的适用范围，第 3.4 节单独说明卸载持续失败的后果。
`starry-kernel/kvm` 默认关闭，仅供可信实验环境使用。

## 1. 复用边界

Axvisor 通过专门的任务管理客机。StarryOS 则由调用 `KVM_RUN` 的线程同步进出客机，
QEMU 在用户态模拟设备。两者都要保证 vCPU 独占运行、正确卸载硬件状态并安全更新二级页表。
这些约束应由同一套机制维护。

### 1.1 依赖方向

沿用 [AxVM 能力分层](./axvm-capability-layering.md) 和
[宿主边界](./axvm-host-application-boundary.md)。图中的箭头表示代码依赖。

```mermaid
flowchart TD
    A["Axvisor 管理任务与设备图"] --> B["AxVM"]
    C["StarryOS KVM 文件与 ioctl"] --> D["StarryOS 调用线程与 VMX 适配"]
    B --> E["axvm-execution"]
    D --> E
    D --> F["StarryOS MM"]
    B --> G["axaddrspace EPT 与 page-table-generic"]
    D --> G
    B --> H["ax-cpu"]
    D --> H
```

[axvm](../../virtualization/axvm/Cargo.toml) 依赖宿主运行库和设备组件。
[axvm-execution](../../virtualization/axvm/execution/src/lib.rs) 位于 AxVM 源码树下，
可以单独构建为 `no_std` 库。它接收已固定 CPU 的后端和宿主提供的检查函数，
不依赖 Linux ABI、用户指针、任务类型或设备图。

### 1.2 代码归属

[AxVM 调用方](../../virtualization/axvm/src/vcpu.rs) 和
[StarryOS 调用方](../../os/StarryOS/kernel/src/virt/vmx.rs)
都经过 `with_bound` 和 `GuestEntry::run`。宿主仍负责具体的硬件配置和退出翻译。

| 边界 | 负责的行为 |
| --- | --- |
| [StarryOS 文件前端](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/mod.rs) | 检查 FD、创建者和权限，读写运行区，处理信号与 Linux 返回值 |
| [StarryOS 宿主适配](../../os/StarryOS/kernel/src/virt/mod.rs) | `Machine::step` 处理一次入场、CPUID、缺页和中断投递。内部只使用寄存器、内存区域与退出原因，不接触 FD、用户指针或 ioctl 编号 |
| AxVM 共用执行 | 硬件加载和卸载，发布运行 CPU，检查入场和再入场，区分取消、重试与架构退出 |
| 二级映射 | 两端用 [同一份 EPT 表项和元数据](../../virtualization/axaddrspace/src/ept.rs)，由 [page-table-generic](../../memory/page-table-generic/) 维护页表，宿主提供分配器 |
| Axvisor 宿主策略 | 保留管理任务、设备图、中断控制器和启动配置 |

执行结果交回宿主后才处理设备和用户指针，原 CPU 上的硬件卸载必须先完成。

### 1.3 适用范围

设备只在打开功能并具备 VMX、固件授权、EPT 和 unrestricted guest 时注册，不修改固件。
`KVM_CREATE_VM` 要求初始用户命名空间的 `CAP_SYS_ADMIN`。VM 和 vCPU 以创建者的
`AddressSpaceId` 校验调用，跨地址空间返回 `EIO`。vCPU 持有 VM 引用，已有的两页
运行区映射在关闭 FD 后仍持有页引用。`RunArea` 使用内核保存的端口输入长度。

[寄存器模型](../../os/StarryOS/kernel/src/virt/model.rs) 只向客机模拟
TSC、PAT 和三项 SYSENTER，禁止 MSR 直通。非法访问保留故障指令地址并注入 `#GP`，
批量读写返回完成项数。端口仅覆盖普通 1、2、4 字节访问。未处理的异常退出仍可能返回
`KVM_EXIT_UNKNOWN`，不能据此承诺通用异常处理。

[中断路由](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/irq.rs) 最多接受 32 条固定投递到
APIC ID 0 的边沿 MSI 路由。直接注入与路由注入共用一个待投递向量，未消费时再入队返回
`EEXIST`。这些限制由接口回归覆盖。

## 2. 用户内存槽

VMM 通过 `KVM_SET_USER_MEMORY_REGION` 将一段客机物理地址（GPA）关联到自己的用户内存。
[Linux v6.12 KVM API 第 4.35 节](https://docs.kernel.org/6.12/virt/kvm/api.html#kvm-set-user-memory-region)、
[本次对照的 v6.18 文档](https://docs.kernel.org/6.18/virt/kvm/api.html#kvm-set-user-memory-region)
和[内存槽实现](https://github.com/torvalds/linux/blob/v6.18/virt/kvm/kvm_main.c#L1900-L1982)
区分 GPA 的重叠与用户页的复用。`kvm_run` 的共享映射仅交换退出信息，不能证明客机 RAM 已共享。

### 2.1 可观察的差异

原型 `f94880ad` 在首次访问时按 GPA 各复制 4 KiB，返回 VMM 前再写回脏页。
两个 GPA 对应同一个用户页时，写入一份副本不会更新另一份。

用同一个 x86_64 程序把同一用户页登记到两个不重叠的 GPA。客机先读 `0x3000`，
再向 `0x2000` 写入 `0x5a`，依次读回两处，并通过 `HLT` 退出。读写均在一次
`KVM_RUN` 内完成，返回后通过寄存器取出读数。两边 `KVM_CAP_USER_MEMORY` 查询值均为 1。

| 实测环境 | 写前读第二处 | 写后读第一处 | 写后读第二处 | 退出后 VMM 读用户页 |
| --- | --- | --- | --- | --- |
| Linux 6.18.58.1 WSL2 | `0x31` | `0x5a` | `0x5a` | `0x5a` |
| StarryOS `f94880ad` | `0x31` | `0x5a` | **`0x31`** | `0x5a` |
| StarryOS 共享映射 | `0x31` | `0x5a` | `0x5a` | `0x5a` |

只检查退出后的用户页会漏掉这个错误。还需要检查 VMM 修改内存、撤权以及客机重入时读到什么。

### 2.2 页的所有权

[受控页引用](../../os/StarryOS/kernel/src/mm/aspace/secondary.rs) 保存
`Arc<MappingSlot>`、用户页地址、映射版本、物理地址和授权的写权限。
[MmPin](../../os/StarryOS/kernel/src/mm/aspace/lifecycle.rs) 只维持地址空间的生命周期。
MM 在映射锁内核对 VMA、页表实际权限、页大小、页内偏移和驻留槽身份。
只接受正常缓存的用户 RAM。只读访问先安装只读 EPT 项，写访问要再次取得授权。

[缺页路径](../../os/StarryOS/kernel/src/virt/memory.rs) 在 MM 锁内取得页引用，
随后持 EPT 锁安装。若需补页或写时复制，先释放锁，交给 MM 完成缺页处理，
回来再取当前页并复核槽地址和权限。跨越缺页处理期间只保留用户地址，
旧的页引用不会被带回安装路径。锁序始终为 MM 映射锁在前，EPT 锁在后。

### 2.3 更新与撤销

`KVM_SET_USER_MEMORY_REGION` 先检查范围、对齐、标志、冲突和总容量，
再分配候选页表，成功后才替换旧表和槽。`memory_size=0` 删除已有槽。
首版最多 32 槽、单 VM 256 MiB。槽修改失败时，上次成功的配置仍有效。

1. [进入硬件前](../../os/StarryOS/kernel/src/mm/aspace/lifecycle/secondary.rs)，
   调用者持有 MM 映射锁，核对地址空间身份、存活状态和待完成的 TLB 请求，再取得这台 VM 的运行许可。
   同一地址空间里的不同 VM 有独立许可，能同时执行。释放映射锁后才进入客机。
2. 需要访问 MM 的线程发现仍有执行者时，先在映射锁内阻止新的入场，再释放映射锁，
   逐个通知执行者退出并等待卸载。执行者在原 CPU 上完成 INVEPT，恢复宿主状态后交还许可。
   等待者重新加锁检查，直到所有旧执行者都已交还许可。回收路径若不能立即加锁就退让。
3. MM 提交映射变更时遍历所有登记的 VM，按地址空间、用户地址范围和版本撤下命中的每个 GPA。
   缺少精确范围时检查整表。若摘除失败，保留该页引用并禁止使用这张 EPT，直到成功替换整表。
4. 已撤下的页暂存到 MM 的待释放链表。链接随安装时的页引用一起分配，撤销时无需另行分配。
   仍有 TLB 请求或 MM 需要修复时继续保留。最后一次确认完成后，先释放映射锁，再逐个释放旧引用。
   内存槽整体替换时，旧 EPT 和页引用同样在解锁后释放。

这里选择在修改宿主页表前等旧执行者退出。StarryOS 部分路径在提交变更前已经修改了 PTE，
仅在提交回调中通知执行者会让客机有机会继续使用旧权限。这种顺序简化了回收判断，
代价是普通 MM 访问也可能打断同一地址空间内的其他 VM。

[bullhh 对首版和稳定版本的建议](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-8015800439)
允许在功能验证时先采用上述顺序。当前按范围摘除 EPT 项，但等待退出的范围仍是整个地址空间。
例如，两台 VM 使用互不重叠的用户页，撤销其中一段时两台都可能暂停，另一台的映射仍应保留。
稳定版本应由 MM 主导按范围撤销，让无关的 VM 继续执行，并验证并发缺页不能重新安装已撤销的映射。
每台 VM 限一个 vCPU。换出、迁移和多 vCPU 仍需单独验证。未声明 `KVM_CAP_SYNC_MMU`。

## 3. 运行控制

以正在执行的 vCPU 收到内存槽删除请求为例，管理者必须先阻止旧映射再次入场。
即使此时已经发生 VM Exit，原物理 CPU 仍可能持有 VMCS，设备也可能正在读旧页。
下文约定哪些步骤由执行者完成，哪些证据由管理者核对。

### 3.1 执行者与运行身份

[OwnedVcpuEngine](../../virtualization/axvm/src/engine.rs) 继续从 Axvisor 管理任务
取得运行上下文。StarryOS 由 `KVM_RUN` 调用线程驱动，独占 vCPU 的可变状态。
两端都把一次运行交给共用层，再由宿主解释返回值。以下约束跨越一次硬件进入和退出。

| 持有者 | 取得与归还 | 期间禁止的操作 |
| --- | --- | --- |
| VM 管理者 | 在短事务内登记执行者或关闭入场，并记录需要等待的对象 | 持有 VM 状态锁进入客机、等待退出或处理用户缺页 |
| 当前执行者 | 独占 vCPU 可变状态，跨一次调用中的内部重试持有，安全返回时交还 | 第二个执行者接管，StarryOS 对竞争的 `KVM_RUN` 返回 `EBUSY` |
| 当前物理 CPU 上的执行者 | 每次加载前固定 CPU，卸载成功并恢复宿主状态后才允许迁移 | 绑定期间睡眠、访问可能缺页的用户地址或调用外部设备 |
| 映射管理者 | 从取得映射引用到旧访问结束、转换失效确认完成 | 凭最后一次关 FD、退出通知或单个引用计数放行回收 |

StarryOS 分开保护 vCPU、内存槽和中断队列。`KVM_RUN` 只跨整次调用持有 vCPU 执行权，
另一个线程仍可入队中断或请求修改映射。修改内存槽必须经过 MM 映射锁，
执行者从申请许可到卸载完毕都使用同一张页表。`Arc<Vm>` 和打开的描述符保留运行实例。
`KVM_CREATE_VM` 登记对内存对象的弱引用，MM 无需永久持有 VM。

Axvisor 继续使用 [运行身份](../../virtualization/axvm/src/identity.rs) 和
[操作确认](../../virtualization/axvm/src/control/confirmations.rs)。
本版 StarryOS 依靠同一次同步调用和原 CPU 上的守卫区分各次绑定，没有跨线程传递卸载确认。
将来若采用异步回复，必须同时校验运行代次、vCPU 实例、操作、绑定序号及原 CPU，
防止旧操作的成功被下一次回收复用。

### 3.2 入场与退出请求

沿用 [vCPU 退出协议](./axvm-vcpu-kick.md) 和 [VcpuSignals](../../virtualization/axvm/src/vcpu.rs)。
`AxVCpu::bind` 和 `unbind` 只改变逻辑状态。真正的加载与卸载在
`with_backend_bound_current_cpu` 的固定 CPU 区间内完成。

1. 执行者在可调度上下文准备运行状态，取得本次运行许可，读取当前页表根和中断队列。
   进入固定 CPU 的区间后，`with_bound` 先加载后端，再调用执行函数。
2. `GuestMode::enter` 发布运行 CPU。`GuestEntry::run` 检查是否需要重试，
   再检查退出请求。后端内部若允许多次进入，必须在每次重入前再检查。
   宿主收到 `Retry` 或 `ExitRequested` 时停止本次尝试，已加载的硬件仍须卸载。
3. 请求方先发布待处理标志，再由 `request_exit` 判断是否需要发跨核通知。
   发布和入场两侧使用配对的 `SeqCst` 屏障。较早的请求由入场复查发现，
   较晚的请求会在当前运行 CPU 上留下退出标志。相同请求无需重复通知。
4. 采集退出结果后离开入场区间，完成本地失效和卸载，再回到可调度上下文。
   StarryOS 在这里处理缺页、信号和端口退出。下一次进入重新获取运行许可。

`request_exit` 返回 `None` 也可能是本地请求或已有请求在途。
即使通知发送失败，等待者也必须等到前一次运行交还许可，不能凭通知结果提前释放旧页。

### 3.3 卸载与资源回收

下表以需要撤销旧映射的一次操作为例。普通 VM Exit 不创建撤销请求，也不会自动完成某项
管理操作。每一项确认只在对应条件成立后发布，等待者醒来后重新核对身份和条件。

| 阶段 | 谁提供证据 | 此时仍需保留的状态 |
| --- | --- | --- |
| 已请求退出 | 管理者已关闭旧准入并发布操作，必要时通知目标 CPU | 全部执行权、绑定和映射，通知本身没有完成语义 |
| 已离开客机 | 执行者已返回宿主或取消入场，销毁 `GuestEntry` 后模式回到 `OUTSIDE` | 独占权、原 CPU 固定约束、硬件控制页和旧映射 |
| 已完成硬件卸载 | 原 CPU 完成后端卸载并恢复宿主状态，随后才允许迁移 | 尚未结束的访问、旧页表、映射引用、物理页和未完成的失效记录 |
| 资源可以回收 | 管理者核齐卸载确认，排空软件访问，撤下旧映射并按第 2.3 节核实所有相关 CPU 的失效结果 | 只释放本次撤销的引用，仍由其他有效槽持有的页继续存活 |

StarryOS 在 `GuestEntry` 析构后仍保留 vCPU 独占权、运行许可和 CPU 固定约束。
`INVEPT` 在原 CPU 上执行，随后 `with_bound` 调用后端卸载。只有这条调用链成功返回，
等待者才能取得运行许可并修改映射。尚未入场就取消也要走完整的卸载流程。

[TranslationGate](../../virtualization/axvm/src/vm/translation.rs) 的 `quiescent` 只统计入场引用，
更新守卫析构会重新开放入口。MM 已撤权时必须另有持续生效的准入限制，避免错误返回后
自动放行。[GuestMemoryPort](../../virtualization/axvm/src/guest_memory.rs) 的 `close` 禁止新访问，
`retire` 检查端口关闭且访问计数为零。解码视图还能持有独立引用。上述条件均不能单独
证明 EPT 缓存已经失效。若采用下次入场前刷新，还需证明此前旧上下文无法复用。

### 3.4 卸载失败时保留什么

[共用执行库](../../virtualization/axvm/execution/src/lib.rs) 为每个 vCPU 保留一个
`Bindings`。`try_begin` 用一次原子操作取得独占权，同时生成只在该实例内有效的序号。
许可记录原 CPU 和序号，不可跨线程传递。离开客机只更新客机状态。
许可从启用成功起关闭重入，只有完整卸载成功才能重新开放。序号耗尽时拒绝新绑定。

| 失败位置 | 保留的状态和下一步 |
| --- | --- |
| 启用成功，加载失败 | 后端保证没有活动 VMCS，只恢复本次启用的 CPU 状态 |
| INVEPT | 原 CPU、执行权、VMCS、位图、EPT 根和 MM 运行许可均保留，不执行 VMCLEAR |
| VMCLEAR | 已完成失效，仍持有 VMCS 和当前 CPU 的 VMXON 区，不提前执行 VMXOFF |
| VMXOFF | 已清除 VMCS，保留本地 VMXON 区及尚未恢复的宿主状态，不再执行 VMCLEAR |

[StarryOS VMX 适配](../../os/StarryOS/kernel/src/virt/vmx.rs)
只对 `InstructionFailed` 提供一次重试机会。共用层先核对当前 CPU 与记录的绑定 CPU，
若不一致就拒绝重试，后续卸载步骤也不会执行。
[VMCS](../../components/axcpu/src/arch/x86_64/virtualization/vmx/vmcs.rs) 和
[PerCpu](../../components/axcpu/src/arch/x86_64/virtualization/percpu.rs)
在指令失败时仍持有原资源。失效重试沿用同一 EPTP，绑定守卫始终在 CPU 固定区间和
MM 运行许可之内。拒绝无条件重试，AxVM 也不替其他架构假设指令可重试。

遇到不允许重试或重试仍失败的情况，`RetirementFailure` 保存绑定身份、是否加载成功、出错步骤、
首次错误和重试结果。结果会区分禁止重试、CPU 不符及重试失败。许可保持关闭，调用方拿不到执行结果。AxVM 调用 `abort`，
StarryOS 触发内核 panic，停止在原 CPU 的固定区间。这个处理不能保证其他 VM 继续工作。
[Josen-B 对卸载协议的建议](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-7942016415)
明确了执行权、CPU 绑定、控制页、映射和失败记录的保留条件。
[持续失败时的处置问题](https://github.com/rcore-os/tgoskits/issues/3462#issuecomment-7999595428)
单独涉及宿主可用性。当前停止宿主的策略仍属于实验边界，尚未获得虚拟化维护者对这一取舍的确认。
要让其他 VM 继续工作，后端还需在保留原 CPU 上下文的同时隔离故障实例。

### 3.5 用户态可见的结果

StarryOS 在安全离开硬件区间后翻译退出结果。以下行为留在前端，Axvisor 可以沿用自己的
设备和调度策略。

| 事件 | StarryOS 的处理 |
| --- | --- |
| 端口输入 | 返回 `KVM_EXIT_IO`，内核保存待完成操作的长度。下次 `KVM_RUN` 只消费一次回复，即使本次调用随后返回 `EINTR` |
| 停机 | `KVM_EXIT_HLT` 时指令指针已前进，用户态 LAPIC 下 MP 状态仍为 `RUNNABLE`，设置 `HALTED` 返回 `EINVAL` |
| 取消或信号 | 入场采样 `immediate_exit`，运行中退出依靠请求与通知。取消不得重复提交输入、执行下一条指令或丢失排队的中断 |
| 管理请求 | 中断入队仅表示已接受。槽更新成功须满足旧映射回收条件并使新版本可见。销毁同样需要等待所有相关引用退出 |

端口输入与取消的顺序见 [Linux KVM API](https://docs.kernel.org/6.18/virt/kvm/api.html#the-kvm-run-structure)
和 [x86 的 KVM_RUN 入口](https://github.com/torvalds/linux/blob/v6.18/arch/x86/kvm/x86.c#L11213-L11233)。
本版依赖宿主中断，尚无独立的最长退出时间保证。

## 4. 验收与交付

[设计讨论](https://github.com/rcore-os/tgoskits/issues/3462)区分了首版功能验证和稳定版本的要求。
共用执行层的回归、内存槽与前端的接口测试、内层 QEMU 启动分别验证不同路径。
内层 FreeRTOS 成功启动只能证明这组负载可用，不能代替 AxVisor 的整机回归或卸载故障验证。
[接口运行说明](../../test-suit/starryos/qemu/x86_64/kvm/README.md) 列出测试前提和已知限制。

### 4.1 执行机制回归

先用 AxVM 的宿主测试分别检查执行、确认和内存引用，再用实际客机检查前端行为。
下表列出各用例的观测范围，避免从模拟后端推断真实 VMX 指令已经卸载成功。

| 层次与用例 | 判定依据 | 补充验证与边界 |
| --- | --- | --- |
| 执行权 `entry_loop_stays_exclusive_after_guest_exit` | 离开客机后仍拒绝嵌套执行，原执行循环结束后允许下一次取得执行权 | [check_live_access](../../test-suit/starryos/qemu/x86_64/kvm-vmx/c/src/main.c) 在 StarryOS 上另测两个线程竞争同一 vCPU，第二次进入须返回 `EBUSY` |
| 后端绑定 `guest_exit_does_not_complete_a_failed_hardware_unload` | 退出请求命中原 CPU，离开入场区间后仍要卸载。模拟后端报错必须传出，析构不能自行重试 | 真实绑定失败时固定 CPU、拒绝接管、保留控制页 |
| 入场检查 `cancel_before_entry_and_during_reentry_preserves_host_work` | 重试不能消耗待处理的退出请求，正在运行时的请求会阻止后端内部重入 | 真实设备的通知投递失败 |
| 失败清理 `failed_entry_retires_the_binding_before_reuse` | 进入失败也须卸载一次，之后才允许重新加载 | 硬件失效指令失败 |
| 操作确认 `superseded_and_foreign_confirmations_do_not_finish_the_operation` | 换操作清除上次成功，拒绝迟到、重复、其他激活或运行代次的确认 | 同一激活内不同绑定和不同阶段的确认不可互换 |
| 软件引用 `closing_memory_keeps_backing_until_access_and_decode_leases_retire` | 关闭后拒绝新访问，已有读者阻止撤下映射。撤下后独立解码视图仍可读，最后引用释放后旧页消失 | MM 撤权、真实 EPT 失效和硬件引用 |
| [用户态 check_guest](../../test-suit/starryos/qemu/x86_64/kvm-vmx/c/src/main.c) | 输入退出后排队中断，连续两次取消并更换回复。只消费首个字节，恢复后只执行一次中断处理程序 | 跨 CPU 撤销、长时间关中断及并发销毁 |

[卸载协议测试](../../virtualization/axvm/execution/src/tests.rs) 对部分加载、每个步骤
的首次失败、连续失败和禁止重试分别注入错误，检查原序号、执行次序及重入许可。
另一个用例在加载失败后的清理阶段模拟 CPU 变化，验证不会在错误的 CPU 上重试。
测试中的 panic 仅用于取回错误记录。真实的 CPU 固定和 VMX 指令行为还须在目标上验证。

[别名与退出测试](../../os/StarryOS/kernel/src/virt/memory.rs) 覆盖两台 VM 引用同一用户页，
检查降权、解除映射和最后一个进程退出时的撤销范围。
[延迟释放测试](../../os/StarryOS/kernel/src/mm/aspace/secondary.rs) 人工设置两个 CPU 的待确认请求，
逐次检查最后一次确认及解锁前后的页引用。

### 4.2 直接接口回归

`test-suit/starryos` 保留最小 C 用例和能定位问题的模块测试。对同一输入比较 Linux
和 StarryOS 的返回值、寄存器、共享内存及失败后的状态。下表包含已实现的用例和后续验证计划。

| 行为 | 必须观察到的结果 |
| --- | --- |
| 基本运行 | 两个独立 VM 分别输出 K 和 V，检查端口往返、寄存器、CPUID、MSR 部分完成、异常投递、HLT 恢复和跨地址空间拒绝 |
| 共享页 | 两个 GPA 在一次 `KVM_RUN` 中读到相同的新值。另用两个宿主 CPU、一个客机 vCPU，让 VMM 线程和客机通过对齐序号与确认位双向交接，限定等待时间，期间不返回 VMM 重入 |
| 槽与权限 | 移动、删除、复用、只读别名、越界、重叠、申请失败和写时复制。失败时核对原配置及页内容，撤销后验证旧页不可访问 |
| 撤销与退出 | 覆盖入场前后撤销、关中断循环、信号、同时运行、I/O 完成前取消、旧代次通知、关闭最后引用。检查有界测试是否超时、是否丢请求或重复 I/O |
| 资源释放 | 反复建销和失败注入后检查引用与映射是否回到基线。对卸载失败单独验证不提前释放，禁止把超时视为正常完成 |

跨 CPU 测试要求的是外层 StarryOS 可调度两个线程，内部客机仍为单 vCPU。
采用明确的发布与获取顺序、独立的等待上限和错误标记，避免通过睡眠猜测执行时序。

### 4.3 执行入口

沿用现有 `cargo xtask` 和根文件系统准备机制，不新增常规 CI 工作流。
必须分别记录负向检查、真实客机执行和 Axvisor 回归，附上提交、用例名、环境及退出码。

- **普通环境**。当前 [标准配置](../../test-suit/starryos/qemu/standard/build-x86_64-unknown-none.toml)
  没有打开 `kvm`。[专用配置](../../test-suit/starryos/qemu/x86_64/kvm/build-x86_64-unknown-none.toml)
  打开功能后隐藏 VMX，验证打开设备返回 `ENOENT`。两者编译特性不同，保留独立负向启动。
- **嵌套 VMX 环境**。[按需运行入口](../../test-suit/starryos/qemu/x86_64/kvm-vmx/run.sh) 通过
  `cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm-vmx` 运行最小 C 用例。
  运行前记录 KVM 设备、权限及嵌套 VMX 条件。明确缺少硬件时标记跳过，不能计入通过。
  已选择且满足前提后，启动失败、设备缺失、超时、断言失败和缺少成功标记均须使外层命令失败。
- **Axvisor**。沿用 [现有检查](../../.github/ci/checks/axvisor.toml) 中的 x86_64 VMX
  `smoke`、`functional` 和 `web-ui`。共用代码变更涉及 SVM 或其他架构时，补跑相应的
  SVM 检查及受影响架构的 `vcpu_runtime`。缺少硬件的项目单独记录。

现有负向命令为 `cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm`。
`cargo xtask ktest qemu -p starry-kernel --arch x86_64 --features kvm`
覆盖槽移动冲突和 MSR 模型。两者都不能代替在嵌套 VMX 上进入客机。

### 4.4 应用与性能

简易 VMM、FreeRTOS 和原版 QEMU 6.2 的完整启动演示位于
[nested-qemu](../../apps/starry/nested-qemu/README.md)，复用镜像准备、启动和结果检查。
保留已有 RISC-V TCG 场景，新增独立选择的 x86 路径。简易 VMM 验证 `FQK` 和退出值 42，
内层 QEMU 的 `-enable-kvm` 和 `-accel tcg` 均须输出 `FQK` 并返回 85。KVM 失败不得回退。

计时逻辑单独放在 [独立基准](../../benchmarks/starry/qemu/nested-qemu/README.md)，
复用应用产物。每个负载固定同一份固件、1 个 vCPU 和 8 MiB RAM，分别测 100 万和
1000 万次队列传递。每种模式预热一次，交替各跑五次，公布包含进程创建、回收和校验的全部样本和
中位数。按 TCG 中位数除以 KVM 中位数计算加速比，重构后重新测量。

如共用执行或 MM 方案无法满足上述条件，保留独立实验记录，暂停正式能力合入。
回退时停止 VMM、关闭 `starry-kernel/kvm` 并重新构建启动，现有 Axvisor 和
`nested-qemu` 的 TCG 用法应保持可用。
