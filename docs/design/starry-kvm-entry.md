# StarryOS 的 KVM 设备与 x86 双后端执行机制

同一份用户程序在 Intel 和 AMD 上应能打开同一个设备，创建一台 VM，登记内存，再创建 vCPU。两份旧实现分别注册了字符设备 10:232，直接合并会让设备号、运行页和退出处理都有两个所有者。E 从 [#3463 的 ba129a18](https://github.com/gytgyt0213/tgoskits/tree/ba129a18/os/StarryOS/kernel/src) 迁移已验证的调用方，按 [#3543 分工](https://github.com/rcore-os/tgoskits/issues/3543#issuecomment-8031188960) 收敛成一个入口，F 在同一套设备与会话之上接入 AMD SVM 和四级 NPT。

## 1. 谁负责什么

这次的难点是一次调用跨过两个生命周期。例如，客户机从端口读一个字符，内核必须先回到用户态等答案。此时物理 CPU 早已解绑，虚拟 CPU 还记得这条指令没有完成。

### 1.1 从设备到后端

用户态只看见一套文件描述符。设备负责校验，Starry 持有调用任务与内存授权，共享执行层限定硬件使用区间。数据按下图移动。

```mermaid
flowchart TD
  Q[用户 VMM / QEMU] --> S[系统 fd 10:232]
  S --> V[VM fd 与 slot]
  V --> F[vCPU fd 与共享 RunArea]
  F --> R[KVM_RUN]
  R --> D[Starry HostVm 与 Runner]
  D --> C[axvm-execution 运行会话]
  C --> X[VMX 或 SVM]
  V --> M[用户页授权与二阶段页表]
  D --> M
  X -->|卸载后交回 VmExit| R
```

图中的两条路径在 `Runner` 汇合。它在授权有效期间让 vCPU 进入硬件。返回用户态以后，硬件已经解绑，尚未完成的读写留在设备层。各层按这个边界分工。

- [A #3596](https://github.com/rcore-os/tgoskits/pull/3596) 提供唯一的 Linux 编号和布局。用类型和字段偏移访问共享页，去掉原来内核里的 abi.rs。A 不依赖 Starry。
- [C #3627](https://github.com/rcore-os/tgoskits/pull/3627) 持有独占会话、每核租约、退出和卸载顺序。[D #3668](https://github.com/rcore-os/tgoskits/pull/3668) 处理地址空间、授权、固定 CPU 和撤销。沿用 D 的整表撤销，首版以回收可证明为先。
- E 管文件、slot、运行页、用户参数、errno 和设备策略。`virt::x86::Machine` 在创建 VM 时通过 `detect_backend` 确定 `Engine::Vmx` 或 `Engine::Svm`，vCPU 只能由该 VM 创建。F 沿用同一份设备、`Pending` 待完成记录和测试，在 `virt/x86/nested.rs` 中由 EPT 与 NPT 共用 4 KiB 二阶段页表适配，并在 `virt/x86/npt.rs` 与 `virt/x86/svm.rs` 中要求宿主同时提供嵌套分页（`NP`）与下一条指令地址保存（`NRIPS`），补充四级 NPT 客户机物理地址宽度上界、VMCB 12 位段属性、非零客户机 ASID、`PerCpu` 的 `EFER.SVME` 与 `VM_HSAVE_PA` 生命周期以及 `exit_int_info` 事件重注入。

### 1.2 取舍与权限

只使用 TCG 无法验证嵌套硬件执行。让 QEMU 各自识别两套设备需要改用户程序，给 Starry 嵌入整个 AxVisor 又会引入独立调度和设备管理。保留调用线程驱动的方式，每次硬件退出后可处理信号和缺页。代价是每次进出都需重新绑定和失效，性能优化单列。

默认不启用 kvm。没有可用后端时不注册节点。每次创建 VM 都检查调用者在初始用户命名空间的管理权限，继承的系统 fd 不能绕过检查。VM 和 vCPU 操作核对进程地址空间身份。vCPU fd 保留 VM，mmap 保留独立页引用，最后一个 fd 关闭不能提前回收仍映射的页。

### 1.3 设备接口与验证位置

系统 fd 来自 `open("/dev/kvm")`，VM 和 vCPU fd 只能由上一级创建。下表的请求名省略 `KVM_`。布局来自 [kvm-uapi](../../drivers/interface/kvm-uapi/src/lib.rs)，测试函数来自[同一份用户程序](../../tests/system/starry/qemu/x86_64/kvm-vmx/c/src/main.c)。

| fd 和请求 | A 提供的类型或返回值 | E 如何验证 |
| --- | --- | --- |
| 系统 GET_API_VERSION、GET_VCPU_MMAP_SIZE | API 12、运行页总长度 | main 检查参数、版本、映射长度 |
| 系统和 VM CHECK_EXTENSION | 能力编号和数值 | main、check_guest 检查未知能力返回 0 |
| 系统 CREATE_VM、VM CREATE_VCPU | 文件描述符 | check_create_permission、check_guest 检查创建权限、关闭时机与重复创建 |
| 系统 GET_SUPPORTED_CPUID、vCPU GET/SET_CPUID2 | KvmCpuid2Header、KvmCpuidEntry2 | configure_cpuid 配置后由客户机读取 |
| 系统 GET_MSR_INDEX_LIST、vCPU GET/SET_MSRS | KvmMsrListHeader、KvmMsrsHeader、KvmMsrEntry | main 探测长度，check_msr_state 检查部分成功和非法 PAT |
| VM SET_USER_MEMORY_REGION | KvmUserspaceMemoryRegion | check_memory、check_live_access、check_pair 核对撤权和回滚 |
| VM SET_TSS_ADDR | 三页预留区的起始地址 | `check_guest` 验证最高合法起点 `0xffffd000`，再高一页返回 `EINVAL` |
| VM SET_GSI_ROUTING、IRQ_LINE | KvmIrqRoutingHeader、KvmIrqRoutingEntry、KvmIrqLevel | check_guest 验证固定 MSI 路由和更新失败回滚 |
| VM 和 vCPU ENABLE_CAP | KvmEnableCap | check_guest 检查空指针和未实现的能力 |
| vCPU INTERRUPT | KvmInterrupt | check_irq_range 验证向量 0、8、15、255 和越界值 256，check_guest 验证实际投递 |
| vCPU SET_SIGNAL_MASK | KvmSignalMaskHeader | check_run_mask 验证空指针、非法长度、坏地址、挂起信号和原掩码恢复 |
| vCPU GET/SET_MP_STATE | KvmMpState | check_resume 检查用户态控制器下的 RUNNABLE |
| vCPU GET/SET_REGS、GET/SET_SREGS | KvmRegs、KvmSregs | guest_at、check_resume 和简易 VMM 核对停机现场 |
| vCPU GET/SET_FPU | KvmFpu | 只接受首次进入前的复位状态，尚无运行后导入导出支持 |
| vCPU RUN、mmap | KvmRun、KvmSyncRegs、KvmExitIo、KvmExitMmio | check_guest、check_mmio 检查分段、单次补全、非法掩码和退出顺序 |

首版仅用于可信实验环境。每台 VM 支持一个 vCPU 和 32 个页对齐内存槽。可写槽合计最多 256 MiB，只读槽（`KVM_MEM_READONLY`）单独合计最多 4 MiB。只开放用户态中断控制器，支持直注和投给 CPU 0 的固定 MSI，同一时间只保留一个待投递向量。只同步通用寄存器。MMIO 解码限实模式下绝对偏移与 AL、AX、EAX 之间的 MOV。没有通用设备指令模拟、实时 FPU 状态迁移或任意 64 位操作系统兼容性保证。

## 2. 虚拟处理器的运行与退出

一次端口读可能跨过两次 `KVM_RUN`。如果上一轮发出了输入请求，用户填入 `0x5a` 并设置 `immediate_exit`，下一次调用应把 `0x5a` 放进目标寄存器，再返回 `EINTR`。此后即使改写共享页也不能重放这次读。

### 2.1 等待和补全

C 的 RunSession 存活于一次 ioctl 内。跨两次调用的待补全信息由 vCPU 独占状态保管。把答案只留在 Runner 中会在 ioctl 返回时丢失，保留整个 Runner 又会让线程持有地址空间借用。两种后端都用下面的顺序。

1. 独占 vCPU，并发调用返回 `EBUSY`。入口只采样一次 `immediate_exit`，同时读入中断窗口请求和寄存器掩码。未知位优先返回 `EINVAL`，保留待补全记录。
2. 加载并清除已支持的脏寄存器组，再检查用户态中断控制器提供的 `cr8`。无效 `cr8` 不回滚已消费的通用寄存器，也不消费待完成的读。
3. 从 vCPU 的私有记录取回类型、位置和宽度。只有读操作从共享页接收数据。跨页还剩下一段时先发布新退出，整条指令补全后才推进 RIP。
4. 没有更早的错误或后续分片时，才按入口采样值决定是否返回 `EINTR`。进入前检查信号，共享层发布物理 CPU 并复查请求。固定期间不睡眠、不访问用户指针。
5. 客户机实际运行并退出后，VMX 与 SVM 趁控制块仍绑定在原 CPU 上，先确认中断投递结果并保存停机现场，再解码退出原因。未进入客户机、进入失败或投递被打断时，原中断仍留在队列里。
6. `Runner::run_on` 完成失效、卸载和关停后，`Session::step` 先移除本次确认投递的中断，再返回执行结果。即使解码返回 `EOPNOTSUPP`，用户态也能读到最新的段寄存器，恢复执行时不会重放中断。
7. 按返回路径写回中断状态、标志、`cr8`、`apic_base` 和用户请求的寄存器组。共享页不能转成 Rust 结构体引用，用户改写退出原因和偏移也不能改变内核读取位置。

[信号掩码](https://github.com/torvalds/linux/blob/v6.12/virt/kvm/kvm_main.c#L4580-L4603) 由 vCPU 独占保存。空指针清除覆盖，非空时先检查 4 字节头部的长度是否为 8，再复制紧随其后的 8 字节。长度错误返回 `EINVAL`，用户内存不可读返回 `EFAULT`，原设置均保留。设置全零掩码让挂起信号在运行期间可见，清除覆盖则沿用调用线程自己的掩码。线程信号管理器始终去除 SIGKILL 和 SIGSTOP。无论正常退出、立即退出或执行失败，返回用户态前都先恢复原掩码。

用户态从内核提供的 `data_offset` 找到端口缓冲区。输入时只填写该处的数据。MMIO 的 `len` 是[当前分片的有效字节数](https://github.com/rcore-os/tgoskits/pull/3596#discussion_r5072323530)，取值 1 到 8。首版解码的实模式 MOV 最宽 4 字节。从 0x6ffd 读 4 字节时，先在 0x6ffd 交付 3 字节，再在 0x7000 交付最后 1 字节。每次只读写 `data[..len]`，工作进度保存在内核里。

执行顺序依据 [Linux v6.12 的 KVM API](https://docs.kernel.org/6.12/virt/kvm/api.html)、[x86 KVM_RUN 实现](https://github.com/torvalds/linux/blob/v6.12/arch/x86/kvm/x86.c#L11519-L11579) 和 [A 的复审要求](https://github.com/rcore-os/tgoskits/pull/3596#pullrequestreview-6525268959)。

对 [SVM 接入方的问题](https://github.com/rcore-os/tgoskits/pull/3668#issuecomment-8126902646)，E 把 `Option<Pending>` 放在设备层的 vCPU 里。D 的 `Runner` 保持一次调用的借用范围。F 只需返回带端口、宽度和下一条指令地址的退出，或带 GPA 和访问类型的二阶段缺页。公共层从已卸载的状态解码，统一完成写回。后端不能在上报读取时提前推进 RIP。

### 2.2 客户机异常与中断

客户机执行 `UD2` 时，应由自己的无效指令异常处理程序接管。[VMX 配置](../../kernels/starry/src/virt/x86/vmx.rs)只在 `EXCEPTION_BITMAP` 中保留机器检查异常。这样普通异常会查找客户机的中断向量表或中断描述符表。读取不支持的 MSR 走另一条路径，`run_bound` 保留出错的指令地址，在下一次进入时注入 `#GP`。两种路径都由 `check_resume` 核对客户机从栈中取出的故障地址。

在 IF 为 0 时执行 `STI; HLT`，处理器拦截 HLT 时，STI 对下一条指令的中断屏蔽还在。内核模拟完成 HLT 后，这段屏蔽就应结束。此时若用户态排入中断，客户机恢复时应先处理中断，再执行 HLT 后的第一条普通指令。

[`State::complete_instruction`](../../kernels/starry/src/virt/x86/mod.rs) 在 HLT、CPUID、INVD/WBINVD、成功模拟的 MSR 和最后一段 PIO/MMIO 完成时推进 RIP，并解除 STI 或 MOV SS 的临时屏蔽。中间分片、解码失败、等待投递的 `#GP` 和用户态单独改写寄存器都不经过这个入口。

I/O 补全后可能立即退出，此时 VMCS 或 VMCB 尚未绑定。写回运行页以及 VMX 与 SVM 注入中断都检查最新的 IF、临时屏蔽和待投递异常。写回 `ready_for_interrupt_injection` 还要求中断槽为空。下次进入前，VMX 与 SVM 先将已解除的指令级中断阴影同步回硬件控制块，再决定是否注入。

硬件退出原因也从同一入口传给用户态。`X86Exit::Unknown` 保留 64 位原始值，写入 `KvmExitHw::hardware_exit_reason` 时可以容纳 SVM 的完整退出码。

### 2.3 变更内存与异常退出

slot 更新先检查对齐、上限、冲突和权限，再经 D 准备新的映射。失败时不发布新布局。宿主撤权后旧根作废，重入前重新向 MM 申请授权。属于 RAM 的权限错误不能作为 MMIO 交给用户模拟。关闭 VM 或进程退出时按照 D 的顺序先等硬件卸载，再释放页。

请求退出、离开客户机、原核卸载完成、允许回收是四个不同的时点。后端明确允许的步骤最多原核重试一次。若无法证明硬件已停止引用旧根，宁可停止宿主也不能让析构归还仍被使用的页面。具体限制须在送审时说明。

## 3. 如何验收

先通过小程序验证 KVM 接口，再用原版 QEMU 验证实际对接。程序要检查寄存器、输出、退出原因和进程状态。仅看到设备节点或启动画面不足以验收。

### 3.1 共同测试

[接口测试](../../tests/system/starry/qemu/x86_64/kvm/README.md) 和 [FreeRTOS 启动](../../apps/starry/nested-qemu/README.md) 各自给出复跑命令。两人使用相同的用户态操作和断言。无硬件、无权限、无嵌套支持分别记录。Linux 对照只覆盖通用语义，Starry 特有的创建权限另测。

| 场景 | 需要看到的结果 |
| --- | --- |
| 默认关闭、硬件缺失、权限不足 | 节点不可用或创建被拒绝 |
| 端口和 MMIO 读写 | 只消费一次，立即退出不执行下一条，跨段优先发布，非法掩码先返回 EINVAL |
| 跨页的双字读写 | 先读后写，均依次报告 3 字节和 1 字节，核对地址、内容、EAX 和 RIP |
| 同一页映射两个 GPA | 不退出客户机也能从两处读回 0x5a |
| 撤权、重映射、slot 移动失败、并发运行 | 不使用旧权限，授权恢复后继续，失败保留旧布局，竞争者得 EBUSY |
| 两台 VM、关闭 fd、信号和退出 | 状态独立，无关 VM 可继续，运行能被信号打断，页引用按所有者释放 |
| 单 vCPU FreeRTOS | 简单 VMM 和显式 -enable-kvm 的 QEMU 都获得预期结果，不允许退回 TCG |

### 3.2 交接与回滚

E 使用 A 的接口、C 的执行会话和 D 的内存管理。F 已在 `virt::x86` 下接入 `svm::Cpu` 与 `npt::Npt`，使用 `tests/system/starry/qemu/x86_64/kvm-svm/run.sh` 和 `apps/starry/nested-qemu/run.sh --kvm` 在 AMD 主机上执行第 3.1 节的同一份单 vCPU 用例及 FreeRTOS 负载。G 再按相同的验收项对照两个后端。多 vCPU 和内核中断控制器由 H 单独验证，性能优化由 I 基于 G 的结果对照。

需要撤回设备时，关闭 `starry/kvm` 并重新构建。C、D 的执行和内存管理接口仍可独立使用。当前没有需要迁移的持久化客户机快照。
