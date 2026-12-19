# StarryOS 的 x86_64 KVM 设备

Linux 上的 KVM 可以加速外层 StarryOS。要让 StarryOS 里的
`qemu-system-x86_64 -enable-kvm` 也使用硬件执行客机指令，内层 QEMU 需要在
StarryOS 打开 `/dev/kvm`，创建虚拟机并取回退出原因。本设计让一个简单的
用户态虚拟机监控器（VMM）和原版 QEMU 6.2 通过同一设备启动同一份 32 位
FreeRTOS 内核。

方案在 [#3462](https://github.com/rcore-os/tgoskits/issues/3462) 讨论，尚待虚拟化和
内存管理领域的维护者确认。当前只用于可信实验环境。合入前尤其需要审查 VMX
绑定期间的 CPU 所有权、客机内存的复制语义和用户态中断控制器的适用范围。

## 1. 运行路径

外层 Linux 通过嵌套 VMX 向 StarryOS 提供 Intel 虚拟化能力。内层 VMM 装载固件、
模拟设备，StarryOS 检查调用者、管理内存并进出客机。一次 `KVM_RUN` 可以包含
多次硬件进入和退出，遇到需要 VMM 处理的事件或错误才返回用户态。

### 1.1 复用范围

已有的 [nested-qemu](../../apps/starry/nested-qemu/README.md) 在 x86_64 上用 TCG
运行 RISC-V 内核。这里需要验证 x86 硬件执行和
StarryOS 的 KVM 接口，单独改变外层 QEMU 配置或转发到 Linux 的设备都无法验证这条路径。

[AxVM 的 VmxVcpu](../../virtualization/axvm/src/arch/x86_64/policy/vmx/vcpu.rs)
已有中断控制器和设备访问策略，配合 [Axvisor 的执行模型](./axvm-host-application-boundary.md)
由专门的任务管理虚拟机。内层 QEMU 自己持有设备状态，在发起系统调用的线程上
等待 I/O 退出。直接接入整套 AxVM 需要协调两处设备状态，还要在执行任务和
VMM 线程之间传递退出结果、用户地址空间与取消请求。

因此复用 [ax-cpu 的硬件接口](../../components/axcpu/src/arch/x86_64/virtualization/mod.rs)。
`PerCpu` 管理当前 CPU 的 VMX 启停，`Vcpu` 管理 VMCS 绑定、寄存器切换和
扩展状态，`EptPointer` 校验二级页表根。Linux ABI、描述符、用户复制和退出处理
留在 [StarryOS 设备层](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/mod.rs)。
Axvisor 的启动流程和设备模型保持不变。

### 1.2 设备与描述符

默认构建关闭 `starry-kernel/kvm`。启用后，x86_64 的 `kvm::available()` 检查
VMX、固件授权、EPT 和 unrestricted guest 支持，满足条件才注册字符设备
`/dev/kvm`（10, 232）。内核不改写固件的 VMX 授权。创建 vCPU 时会再次探测。

接口采用 [Linux v6.18 KVM API](https://docs.kernel.org/6.18/virt/kvm/api.html)
的原生 x86_64 布局。`Descriptor::ioctl` 按描述符类型分发请求。
`KVM_GET_API_VERSION` 返回 12，`KVM_CHECK_EXTENSION` 查询具体能力和上限，
未知能力返回 0，未知命令返回 `ENOTTY`。

| 描述符 | 创建和使用条件 | 生命周期 |
| --- | --- | --- |
| 系统 | `Kvm::open_file` 建立独立会话，保留列表长度探测所需的 `E2BIG` | 关闭后已创建的 VM 仍可运行 |
| VM | `KVM_CREATE_VM` 只接受类型 0，要求初始用户命名空间的 `CAP_SYS_ADMIN`，权限不足返回 `EPERM` | `Vm` 保存创建者的地址空间标识、内存槽和中断状态，vCPU 持有 `Arc<Vm>` |
| vCPU | 只允许 ID 0，描述符安装成功后才置 `State::created`，同一 VM 再次创建返回 `EEXIST` | 关闭 VM 描述符不影响 vCPU，关闭 vCPU 后已有运行区映射仍持有页引用 |

VM 和 vCPU 的 ioctl 都先由 `Vm::check_owner` 比较 `AddressSpaceId`。
例如子进程通过 `fork` 继承描述符后，跨地址空间操作返回 `EIO`。
这个检查只约束控制操作，VMM 仍须保护共享映射和描述符，避免将其交给不可信进程。

## 2. 内存所有权

运行区和客机 RAM 有不同的可见性。VMM 与内核共享运行区来交换退出原因和端口数据。
客机 RAM 则在一次 `KVM_RUN` 内按需复制，VMM 应在调用返回后再读写。

### 2.1 运行区

`KVM_GET_VCPU_MMAP_SIZE` 返回两页大小。VMM 从偏移 0 共享映射 vCPU，第一页
存放 `kvm_run`，第二页传输端口数据。`Descriptor::shared_mapping` 将页引用交给
`SharedMapping`，最后一个引用释放后才回收内存。`RunArea` 按固定偏移访问字节，
不信任用户写回的偏移和长度。端口输入大小由内核的 `pending_input` 保存，
在下次 `KVM_RUN` 开始时把数据合入客机寄存器。

### 2.2 客机内存槽

直接把用户地址翻译成物理地址后交给硬件，需要确保映射变化、写时复制和回收期间
页面始终有效。这里采用 [Memory](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/memory.rs)
持有的私有页，EPT 只指向这台 VM 分配的页。代价是每次返回 VMM 都要同步脏页。

`Memory::update` 校验页对齐、地址范围、重叠和容量。每台 VM 最多 32 个槽，
合计 256 MiB，`KVM_SET_TSS_ADDR` 预留的三页不得与槽重叠。长度为零表示删除。
改变已有槽的长度、用户地址或标志要先删除再登记。校验通过才清空旧 EPT 和页缓存，
失败保留原配置。单台上限不限制所有 VM 的总内存占用。下图以一次 `KVM_RUN`
为例，页的导入和写回都在解除硬件绑定之后进行。

```mermaid
flowchart TD
    A["KVM_RUN"] --> B["绑定 vCPU，校验 EPT 并进入客机"]
    B --> C["VM 退出，解绑 vCPU"]
    C --> D{"退出原因"}
    D -->|EPT 访问| E["检查槽和权限，首次访问复制 4 KiB"]
    E -->|成功| B
    D -->|内核已处理| B
    D -->|交回 VMM 或发生错误| F["清除 EPT 叶项并尝试写回脏页"]
    E -->|失败| F
    F --> G["返回用户态"]
```

`Memory::fault` 在客机停止后通过 `vm_read_slice` 读入整页。首次写入才标脏并
开放 EPT 写权限。访问槽外地址或写只读槽返回 `EFAULT`，没有通用 MMIO 仿真。
`ax-cpu` 每次进入前执行 INVEPT。即使运行出错，返回前也会调用 `Memory::flush`
清除叶项，逐页用 `vm_write_slice` 写回脏页。下一次运行重新导入，能看到 VMM
在两次调用之间对 RAM 的修改。

写回失败时已复制的内容保留，未完成的页不会自动重试，写回错误优先返回。
此时客机寄存器可能已前进，VMM 应停止该实例并从已知初始状态重建。运行期间
禁止并发修改、撤销或重映射客机 RAM。两个槽即使指向同一用户页，也不保证别名一致性。

## 3. 硬件执行边界

创建 vCPU 时分配控制页和扩展状态。每次进入客机时，
[IntelCpu::with_bound](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/vmx.rs)
禁止抢占、保存并关闭本地中断，在当前 CPU 上依次执行 VMXON、绑定 VMCS、
运行、VMCLEAR 和 VMXOFF。恢复宿主调度环境后才允许分配内存、访问用户页
或等待锁。硬件绑定期间 vCPU 不能迁移。

### 3.1 指令与寄存器

`configure` 设置 VMCS 控制位，`run_bound` 将硬件退出转交给 `Cpu::run`。
控制位语义见 [Intel SDM 卷 3C，表 25-5 和 25-6](https://cdrdv2-public.intel.com/774497/326019-sdm-vol-3c.pdf#page=16)。
支持范围限于实模式和 32 位保护模式下的实验负载。

| 对象 | 处理方式 |
| --- | --- |
| MSR | 主控制位 28 可置位时启用 `ax-cpu` 的全 1 位图。该位不可用时，处理器对 `RDMSR` 和 `WRMSR` 无条件退出。两种路径均禁止直通 |
| CR0、CR3、CR4 | CR0 只开放 PE 位供客机切换模式，其余位及 CR4 由掩码和读影子约束。CR3 属于客机，访问内存还要经过 EPT |
| CPUID、扩展状态 | 按 VMM 配置的 CPUID 表应答。运行中的扩展状态由 `GuestXstate` 管理，FPU 接口只支持首次运行前的复位值 |
| 端口 | 无条件截获，普通 1、2、4 字节访问返回 `KVM_EXIT_IO`，串操作和重复操作返回 `EOPNOTSUPP` |
| 其他退出 | 请求截获调试寄存器访问、RDPMC、NMI 和异常。硬件允许时截获 WBINVD。未处理的退出通过 `KVM_EXIT_UNKNOWN` 和硬件原因交给 VMM |

[Model::emulate_msr](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/model.rs)
只接受 TSC、PAT 和三项 SYSENTER。值和时钟偏移保存在各自的 vCPU 中。
本实现限制 SYSENTER 的值为 32 位，超过范围的地址不能导入。
这比 [Linux 处理 SYSENTER 地址的规则](https://github.com/torvalds/linux/blob/v6.18/arch/x86/kvm/x86.c#L1859-L1874) 更窄。
遇到不支持的索引或值，保留故障指令地址，先于待投递的中断注入 `#GP`。
用户态批量 `KVM_GET_MSRS` 和 `KVM_SET_MSRS` 返回已完成的项数，VMM
需要比较返回值和请求项数。部署时还需评估硬件是否支持 WBINVD 截获，以及
多台 VM 同时运行对宿主内存的影响。

### 3.2 中断与停机

QEMU 使用 `kernel-irqchip=off`。本地 APIC 和唤醒策略由 VMM 管理。客机执行
`HLT` 后指令指针前进，`KVM_RUN` 返回 `KVM_EXIT_HLT`，MP 状态保持
`RUNNABLE`。`KVM_SET_MP_STATE` 只接受 `RUNNABLE`，设置 `HALTED` 返回
`EINVAL`。这对应 Linux v6.18 的
[用户态 LAPIC 停机处理](https://github.com/torvalds/linux/blob/v6.18/arch/x86/kvm/x86.c#L11646-L11665)
和 [MP 状态校验](https://github.com/torvalds/linux/blob/v6.18/arch/x86/kvm/x86.c#L12165-L12187)。

[Interrupts](../../os/StarryOS/kernel/src/pseudofs/dev/kvm/irq.rs) 接受直接中断
和最多 32 条固定投递到 APIC ID 0 的边沿 MSI 路由。路由表整表校验后替换，
MSI 向量范围为 16 到 255。仅保留一个待投递向量，未消费时重复排队返回
`EEXIST`。客机可以接收中断时才注入，若投递期间发生 EPT 缺页，保留向量重试。
路由能力不包含内核 PIC、IOAPIC 或 LAPIC。

### 3.3 并发与取消

除 `KVM_INTERRUPT` 外，vCPU 上的 `Descriptor::ioctl` 尝试独占 vCPU，
竞争时返回 `EBUSY`。运行线程随后持有
`Vm::state` 直到写回结束，内存槽更新需要等待。中断排队单独使用
`Vm::interrupts`，锁不跨越硬件执行。其他线程可以排队，下一次进入时才检查，
没有跨 CPU 立即唤醒保证。

`immediate_exit` 在调用开始时检查。进入循环后，宿主外部中断通过
Pin-based 控制位 0 触发退出，即使客机清除了 `RFLAGS.IF` 也有效。解绑后
`Cpu::run` 再检查信号和任务退出请求，必要时返回 `EINTR`。这里依赖宿主
定时器等外部中断能够送达，未设置独立的 VMX 抢占定时器，无法保证最长响应时间。

VM 进入失败时记录 `KVM run` 或 `KVM bad entry`，先解除绑定，再向调用者返回
`EIO`。若 VMCLEAR 或 VMXOFF 失败，
已无法确认硬件是否还在引用控制页，当前处理是触发内核 panic。部署前需评估
这一失败对整台 StarryOS 的影响，当前没有 CPU 热拔插、在线迁移或故障后续跑能力。

## 4. 验证与回退

按 [用例说明](../../test-suit/starryos/qemu/x86_64/kvm/README.md) 区分普通
QEMU 环境和有嵌套 VMX 的机器。`cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/kvm`
隐藏 VMX，打开设备应返回 `ENOENT`。
`cargo xtask ktest qemu -p starry-kernel --arch x86_64 --features kvm` 独立
验证内存槽和 MSR 模型。这两条路径都无法覆盖真实硬件进入和 EPT 写回。

有嵌套 VMX 时运行 [nested/run.sh](../../test-suit/starryos/qemu/x86_64/kvm/nested/run.sh)。
最小程序检查端口往返、内存写回、中断投递、HLT 后恢复、MSR 访问和异常投递。
客机关中断循环时，`SIGALRM` 应让 `KVM_RUN` 返回 `EINTR`，之后仍能恢复执行。
简易 VMM 检查保护模式段状态和
FreeRTOS 队列测例。内层 QEMU 分别使用 `-enable-kvm` 和 `-accel tcg`，两组
每次都应输出 `FQK` 并以 85 退出。KVM 初始化失败直接判错。

性能比较固定同一份固件、1 个 vCPU 和 8 MiB RAM，分别用 100 万次和 1000 万次
队列传递观察短、长负载。每种模式预热一次，交替运行五次，记录从创建进程到
回收进程的单次耗时和中位数。短负载下，启动、硬件切换与按页复制的成本可能
抵消计算时间的收益，不能由正确性标记推断加速比。

回退时停止 VMM，关闭 `starry-kernel/kvm` 后重新构建并启动 StarryOS。该实现
没有持久化的 VM 状态或磁盘格式变更。依赖设备的用户程序需要显式选择 TCG
或停止运行。
