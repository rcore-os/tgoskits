# 全局中断注册与迁移

[议题 #3526 的实施清单](https://github.com/rcore-os/tgoskits/issues/3526#issuecomment-7982483903) 要求同一条全局中断线路上的所有动作共享一个生效目标。以双控制器串口为例，维护线程留在启动核，硬件可以在另一颗核上投递。注册失败时，原有使用者的目标和收包能力都必须保留。修改目标前还要等旧生产者退出，才能维持串口接收队列的单生产者约束。

## 1. 选核与控制权

设备持有一次注册的 `IrqHandle`。`IrqId` 只标识线路，硬件认领则继续由控制器负责。用裸编号写亲和性会绕过同线其他动作的约束，用写操作测试可达性还会提前改变被屏蔽来源的配置。因此设备只提交请求，平台只接收确定的路由操作。

### 1.1 策略与结果

[请求类型](../../components/runtime/irq-framework/src/types.rs)把 `IrqPlacement` 保存在每个 `Action` 上。`Fixed` 是硬约束，`Prefer` 要求单一目标并允许回退。`Default` 在没有额外限制时可使用平台默认配置。控制器可达性、housekeeping、启动和共享规则见[平台契约](../docs/architecture/platform/contract.md#全局中断选核)。

[描述符](../../components/runtime/irq-framework/src/descriptor.rs)的 `global_affinity` 保存实际的 `IrqAffinity`。`Any` 无法证明投递到单个 CPU，已有这种路由时只有 `Default` 可以直接共享。`irq_affinity(handle)` 返回当前结果，调用者无需从首选 CPU 或域号猜测。`IrqScope::PerCpu` 继续按目标 CPU 的本地使能位工作。

### 1.2 句柄与共享

`Registry::request` 分配不复用的动作编号。同一 `IrqId` 上被释放的句柄不能操作后继动作，来自其他注册表的句柄也不能匹配。`Registry::set_affinity` 复核句柄，临时替换调用者的要求，再检查其余动作。任一其他 `Fixed` 所有者仍约束整条线路。若只剩偏好请求，线路也不能退回多目标。

`ax_irq::set_local_irq_enabled` 只接受当前 CPU 的本地中断，用于性能监控 PPI 和虚拟化维护中断等不能经远程 IPI 的控制路径。旧 `axklib` 的 `irq_set_enable` 保留符号与参数，受管全局设备必须使用句柄。x86 虚拟机转发租约在平台边界控制宿主 GSI 的屏蔽和完成，普通设备无法通过 HAL 改写同一条全局线路。

每次共享追加都检查作用域、`ShareMode` 和 `hard_handler`。已有的固定目标优先于新观察者的偏好。追加沿用当前目标，只有使能需求变化时才操作线路。每个动作仍独立选择是否允许重入。固件重复解析同一条 x86 ACPI 路由时保持原配置，已经绑定逻辑叶的物理入口不能再用作第二个控制身份。

本地中断由接收它的 CPU 直接分发。`ax_irq::request_irq` 在安装任何 `PerCpu` 动作前调用[平台校验](../../components/platform/ax-plat/src/irq.rs) `validate_percpu`，初始禁用的动作也要检查。AArch64 上只允许直接投递的 GIC SGI 和 PPI。ITS 的逻辑叶即使编号为 0，也没有对应 SGI 的物理控制器身份。来源不匹配时返回 `InvalidIrq`，平台无法判定时返回 `Unsupported`。

`publish_threaded` 的单个队列节点只保存首个工作线程的 CPU。全局 `Message` 可以在不同 CPU 上到达，由该线程按计数逐次处理。逐核动作需要保留每次投递的接收 CPU，因此框架在立即分发分支之后、修改队列或在途计数之前拒绝逐核消息入队，返回 `Unsupported`。

[线程化分发](../../components/runtime/irq-framework/src/registry/dispatch.rs)只为同一回调链的 `Message` 累加次数。假设 A 收到消息 M1，工作线程还没取走它。如果此时追加 B，之后的 M2 会沿用 M1 的链头，导致 B 漏收。注册事务在同一次加锁期间检查待取消息并安装动作。只要还有一条待取消息，追加就返回 `Busy`，即使新动作初始禁用也一样。工作线程取走最后一条消息后即可追加，旧调用仍只遍历旧链。

注册按值接收请求。遇到 `Busy` 时，本次没有装入动作，调用方应释放本次临时资源，允许工作线程排空队列，再在任务上下文中重新构造请求。持续积压时重试仍可失败。持锁自旋或让工作线程等待自身都会阻碍排空。

## 2. 控制事务

[注册表入口](../../components/runtime/irq-framework/src/registry/mod.rs)把注册、迁移、使能、禁用、释放和待启动目标的激活交给同一描述符。把设备访问和同步等待放进元数据锁会阻挡正在退出的分发者。只在控制器里加锁又无法阻止 CPU 在选核和发布之间下线。因此[事务](../../components/runtime/irq-framework/src/registry/transaction.rs)在元数据锁下预留，锁外执行硬件操作。

### 2.1 修改与发布

`Change` 有三个状态。`Idle` 接受修改，`Updating` 保护这次操作所需的目标，`Faulted` 保存没有完成的恢复步骤。相同 IRQ 的其他变更在预留期间返回 `Busy`。候选查询、准备动作和扩容在锁外完成。复验时若其他线路耗尽了预留容量，只在锁外重新准备。描述符按 `IrqId` 排序，待处理队列使用稳定编号，表扩容或插入不会改变队列指向。

`close_global_target` 在同一锁内检查生效和预留目标。首次接管尚未取得旧硬件状态时，暂时保护所有可能的旧接收者，随后用控制器快照收窄。不能排除多核投递的 `Any` 会阻止相关的下线。处理器下线钩子不进入设备注册表，也不访问寄存器。

`AutoEnable::Yes` 的全局动作在同一次注册事务内启用。`AutoEnable::No` 首次接管时保持屏蔽。延迟到次核启动的来源通过 `desired` 与 `applied` 的差异记录未完成的启用，禁用、释放和回滚都重新核对这一差异。如果旧目标在临时目标发布期间上线，恢复路径会补做这次激活。

逐核注册按 CPU 判断是否首次接管。[本地快照](../../components/runtime/irq-framework/src/registry/transaction/lines.rs)在预留期间合并全部未摘除动作的 CPU 集合，包含暂时禁用的动作。`snapshot_local` 只在锁外读取新覆盖且在线的核，把结果同时写入 `undo.before` 和 `applied`。控制器不支持读回时沿用已记录的状态。首个动作仍临时屏蔽原先开启的线路，禁用注册完成时再恢复。共享追加只在安装后落实新增的使能需求，禁用追加不会关闭预先开启的线路。

### 2.2 分发排空

[分发入口](../../components/runtime/irq-framework/src/registry/dispatch.rs)在元数据锁下取得动作链表头并增加 `in_flight`。硬中断不分配内存，不查设备表。入队时取得的计数一直保留到回调与控制器确认结束。

[交接流程](../../components/runtime/irq-framework/src/registry/transaction/drain.rs)先屏蔽硬件。此时 CPU 可能已经认领中断，还没有增加 `in_flight`。注册表保留当前有效动作的分发资格，等同步调用越过原接收 CPU 的硬件入口。固定目标只同步对应的 CPU。`Any` 覆盖所有在线可达 CPU，包括 housekeeping 以外的接收者。无法逐个寻址时，按平台在线集合保守同步。尚未首次上线的 CPU 没有旧认领。入口同步成功后，注册表在锁内关闭这一代的分发准入，再在锁外等待计数归零。

x86 的同步 IPI 可以越过优先级更低的设备中断。对 IOAPIC 线路，`synchronize_entry` 先读回重定向表项，确认已屏蔽、没有正在发送的中断，也没有尚待 EOI 的电平中断。随后释放控制器锁，在原接收 CPU 的 LAPIC 上按表项中的向量检查 IRR 和 ISR。任一位仍置位就返回 `Busy`。前向迁移或释放因此中止时，旧动作仍能处理该中断，调用者可以在 EOI 后重试。回滚已开放的临时路由时若无法排空，保留故障状态供恢复。

首次注册在安装动作前排空原线路。释放最后一个全局动作时，`free` 在同一次预留下排空旧入口和已有分发，再解绑动作。即使线路已禁用也要同步，防止旧认领交给同号的新回调。仍有其他共享者时只撤回指定动作，其他已启用的共享者继续接收中断。每 CPU 中断仍分别控制使能位。

首次接管、迁移、释放和故障恢复都可能等待远端入口。调用者需要能响应来自其他 CPU 的同步请求，且不能持有处理器依赖的锁。`ax_irq::set_affinity` 在关闭本地中断时拒绝迁移。多核运行时的 `wake-ipi` 与 `ipi` 共用通知入口，确认硬件边沿后先处理调度工作，再处理已经排队的同步调用。同步超时时保持旧目标，恢复原使能状态。

回调在既有遍历者退出后由锁外析构。旧硬件认领仍由原来的控制器和上下文完成。直接分发与立即执行的硬中断都标记 IRQ 上下文。任务态分发使用固定工作线程的调度器身份检查，防止工作线程同步等待自身。普通任务在同一个 CPU 上仍可发起迁移。

## 3. 失败与恢复

[恢复实现](../../components/runtime/irq-framework/src/registry/transaction/recovery.rs)保留变更前的目标、使能位、已触碰的线路和需要撤回的动作。`IrqOps::global_state` 从控制器取得能用于恢复的状态。写入前若不能取得所需快照，返回错误并释放预留。无目标修改的平台默认路径仍可使用可恢复的使能状态。

### 3.1 回滚顺序

每次尝试启用全局线路前，事务先记录可能接收该次投递的 CPU。正向入口同步失败且目标未变时，旧动作保持可分发，事务按快照恢复使能。若迁移到 CPU1 后启用写入报错，CPU1 可能已经认领中断。回滚先屏蔽线路，让 CPU1 处理已认领的事件，再等待已入队的分发完成。随后才能恢复并读回 CPU0 的目标，发布原路由，恢复使能。恢复使能失败时同样要排空 CPU0。只有正常提交才替换调用者的请求策略。

`IrqError::Quarantined` 阻止同线控制操作。`irq_fault(irq)` 给出 `cause`、`recovery` 和 `mask_error`。屏蔽结果未知或入口同步超时时，事务保留两端 CPU 和待同步集合。迁移中仍有效的动作可以处理当前目标的旧认领。失败注册要撤回的回调立即停用，存储保留到入口和在途分发都排空。只有这两步完成后，单独恢复旧路由失败才允许释放临时 CPU。`retry_irq_recovery(irq)` 继续上次未完成的步骤，沿用当时的准入状态。

逐核线路只串行化控制操作。CPU1 上的使能失败时，先禁用失败动作，再关闭仍需补偿屏蔽的核。CPU0 上既有的共享动作仍可接收中断。离线跳过或共享后无需写硬件的核保持原准入。

`must_mask` 记录仍需屏蔽的线路，`touched` 记录尚未恢复到快照的线路。旧回调就绪后，每个核在解除屏蔽前单独恢复准入。写入报错可能已经使硬件生效，因此立即关闭该核准入并再次屏蔽。恢复成功的核同时退出两个集合，其他核重试时不会再动它。

### 3.2 硬件差异

各后端在已有的域和控制器边界上提供快照。一次硬件写入成功之后才能提交对应的控制器状态。不同硬件的恢复条件不能互换。

| 后端 | 恢复依据与限制 |
| --- | --- |
| PLIC | `SourceConfig` 保存成功配置的 context 与使能状态。用同一份冻结拓扑反查逻辑 CPU。读回目标位，仅逆转当次实际修改的位，避免覆盖同字其他来源。恢复 `Any` 需要真正恢复该实例的目标集合 |
| APLIC 与 IMSIC | 首次使能后，已发布的消息不能用屏蔽操作收回。只能继续使用已绑定的目标。配置写入被拒后，`RestorePending` 强制重写和校验模式及目标 |
| GICv2 与 GICv3 | 从 SPI 的目标位或亲和性寄存器反查。GICv3 修改目标前先确认屏蔽写入已经完成。标准 SPI 的寄存器上界见 [Arm GICD_IROUTER](https://support.arm.com/documentation/ddi0601/2024-06/External-Registers/GICD-IROUTER-n---Interrupt-Routing-Registers) |
| ITS | `MOVI` 后对原目标和可能的新目标完成 `SYNC`，超时则保留尚未确认的目标供补偿写入 |
| x86 IOAPIC 与 MSI-X | 读取实际重定向项。PCI 租约拥有 MSI-X 表，已经开放的向量不能只修改消息生成器来迁移 |
| LoongArch | 确认 PCH 和 EIO 两级使能状态一致，局部失败按父级原状态回滚。LIO 使用与 CPU 接口共享的已提交快照 |

PLIC 在原上下文完成已迁移的请求时，先将优先级置零，临时打开原目标位，写入 EOI 后再清位并恢复优先级。普通宿主认领遇到写入被拒时，在同一个来源锁内重试一次。仍然失败时，原端口用预分配的来源记录保留上下文、EOI 进度和待恢复的优先级，宿主释放锁后报告该 IRQ。只有完成前的故障才允许补写 EOI。

后续屏蔽或配置先恢复该来源。宿主查询状态或转交所有权前也要检查恢复结果，失败时返回控制器错误，其他来源仍可独立操作。没有后续控制请求时，端口保留记录，不在硬中断里无限重试。客户机的 `try_complete` 失败仍将令牌交还给调用者，端口不接管活跃令牌。

在 x86 上，旧 MSI-X 消息可能还在目标 LAPIC 的等待队列中，软件尚未取得向量。PCI 租约先屏蔽并读回表项，再关闭物理向量和逻辑路由，等已有分派退出。向量可能换过目标，提供者在每次开放前记录接收 CPU。回收时释放提供者锁，在这些 CPU 上分别检查 IRR 与 ISR。仅收到处理器间中断的回执仍可能漏掉低优先级消息。

确认结果只属于原分配。所有目标都已清空时才允许复用。目标离线、检查超时或屏蔽失败时保留分配并报告，代价是可用向量减少。未开放过的向量可以直接回滚。正常中断分派无需执行跨核检查。

### 3.3 验证范围

[框架集成测试](../../components/runtime/irq-framework/tests/std_sim/)在真实 `Registry` 上用可控的控制器操作和线程同步覆盖迁移、共享、下线、排空与恢复。硬件边界使用 [ArceOS Rust 套件](../../tests/system/arceos/qemu/rust/suite.toml)和 Starry 的 `qemu/riscv64-serial-irq`。宿主的故障注入无法替代板卡上的真实多控制器收发。

旧的 `irq_context_pin_contract` 只搜索源码中的旧守卫名。对应检查由已有的 `task-ipi` 批次承担，远端硬调用在同一 `CpuPin` 下核对目标 CPU 和上下文位，再与普通查询比较。发送端分别从开启、关闭中断的状态发起调用并检查返回状态。AArch64 的 `task-cpu-lifecycle` 还检查立即执行与工作线程分发的上下文差异，验证前者在回调期间置位、离开后复原，后者不能同步等待自身。

本次迁移改变仓内 Rust 调用方式，外部设备、固件和客户机 ABI 保持不变。回退时需同时恢复请求构造、注册表、平台调用方和测试，避免把旧版分别注册和启用的流程接到新事务上。

## 4. RISC-V 直通中断的完成权

宿主可以有多片 PLIC。当前客户机只使用一个虚拟 PLIC，物理端支持一片可唯一确定的 PLIC，或监管者 APLIC 与 IMSIC。以 K3 网卡为例，客户机读取虚拟 PLIC 来源 133，宿主根据设备树中对应 APLIC 的 phandle 和触发方式设置真实线路。客户机 hart 编号只用于虚拟拓扑，物理接收核取自已经校验的启动 vCPU 亲和性。

### 4.1 绑定与交接

[固件解析](../../components/virtualization/axvm/src/boot/fdt/core/parser.rs)用宿主树验证设备路径、寄存器和中断父节点，排除宿主独占资源，再验证客户机端的唯一 PLIC 和来源范围。APLIC 的第二个说明符单元决定电平极性或边沿方向。单元缺失、跨域同号混用、另一片物理控制器或多个虚拟 PLIC 都会在开放投递前被拒绝。详见[设备树身份](axvisor-fdt-identity.md)。

[设备规划](../../components/virtualization/axvm/src/arch/riscv64/irq/physical.rs)把控制器 phandle 对应的 `DeviceId` 与实际监管者域的所有者核对，保存完整 `IrqId` 和物理触发方式。单独用来源号查表会把不同控制器上的同号中断当成同一设备。只有域和编号都已验证，来源号才可以用作固定数组的下标。

[全局线路预留](../../components/runtime/irq-framework/src/registry/transaction/lease.rs)只接受没有动作且硬件已屏蔽的线路。即使最后一个共享动作已经禁用，也必须先注销。旧 CPU 可能已认领中断却还未进入注册表，因此 `reserve_global` 会同步所有在线可达 CPU 和原固定目标，覆盖 housekeeping 集合之外的接收者。同步失败时保留原路由，成功后由唯一的 `GlobalIrqReservation` 保护新接收核和原固定目标。

凭证只提供入口同步和显式归还。归还时删除本次新建的空描述符，已有描述符则恢复空闲并记录全局线路已屏蔽。此过程不写控制器，遗漏归还会继续占用线路。

[GuestIrqLease](../../components/runtime/ax-irq/src/registry/riscv64_hv.rs)只有在持有注册表预留时才向平台借出 `GuestIrqControl`。普通调用者无法仅凭 `IrqId` 执行绑定、使能、屏蔽或撤销。[控制器](../../platforms/common/somehal/src/arch/riscv64/guest.rs)在同一个设备守卫内复验归属。已由宿主配置或启用的来源即使当前屏蔽也拒绝借出。单独屏蔽空闲线路不会改变所有权。

绑定时，控制器先检查来源，再取得槽，最后提交归属。槽忙或身份分配失败时，来源保持原状，调用方可以直接归还预留。成功后，`GuestIrqLease` 在同一份所有权记录中保存凭证、槽和以下阶段。

| 租约阶段 | 允许的操作和失败处理 |
| --- | --- |
| `Reserved` | 尚未激活，可直接解绑。全组通过域、用途、接收核和阶段检查，并分配好路由数组，才准备写入 |
| `NeedsMask` | 在平台批处理前整组进入。即使写到中途报错，仍逆序尝试屏蔽全部线路。失败的线路留在本阶段 |
| `NeedsSync` | 屏蔽成功后同步接收核的入口。超时只重试同步 |
| `Quiet` | 入口已同步。未完成的认领仍可阻止解绑，失败时保留原绑定，允许迟到的 EOI 完成后再试 |

解绑成功后立即归还凭证，旧租约不再持有槽。再次屏蔽、同步或归还都不会触碰后继绑定，旧对象也不能再激活。[AxVM 宿主测试](../../components/virtualization/axvm/src/arch/riscv64/irq/physical/tests.rs)使用相同的租约和注册表，在模拟控制器上注入故障。

[平台槽](../../components/runtime/ax-irq/src/registry/riscv64_hv/slot.rs)每次绑定都分配新身份。`HostIrqBinding` 标识完整来源、接收核和这次绑定，`HostSlotLease` 允许归还空槽，`ExternalClaimToken` 代表一次不可复制的完成权。实际认领留在 [axplat-dyn](../../platforms/axplat-dyn/src/irq/riscv64_hv.rs) 的唯一静态槽数组。身份或代际耗尽时拒绝复用。客户机拒收已签发令牌时，平台在本地完成该请求。失败时原槽保留完成责任，在撤销绑定前重试，期间不会转交宿主动作。

同一来源在前一次物理请求未归还时再次被硬件认领，无法安全判断哪一份认领可以完成网关请求。`HostClaimSlot` 将这两份认领保留到平台复位，不签发第二个令牌，也禁止前一令牌写 EOI。这个异常与 APLIC 已在途的第二条边沿不同，后者由控制器重新置位，仍然只移交一个完成权。

### 4.2 认领与并发完成

[投递状态](../../components/virtualization/axvm/src/arch/riscv64/irq/physical/delivery.rs)由每个来源的路由锁保护。硬中断只检查签发槽、注册身份及代际，将令牌从 `Idle` 放入 `Pending`，然后在锁外唤醒固定工作线程。静态路由保留通知对象的强引用直到读者退出，硬中断无需分配、查找虚拟机或回收最后一个引用。

| 状态 | 完成权所在位置 | 后续动作 |
| --- | --- | --- |
| `Pending` | 路由 | 工作线程取走，或由停机路径排空 |
| `Injecting` | 注入者栈 | 在 vPLIC 发布 pending 后，提前到达的 EOI 只置一次标记 |
| `Delivered` | 路由 | 客户机结束活动来源或停机时取走 |
| `Completing` | 完成者栈 | 完成成功恢复 `Idle`，失败保留同一令牌 |
| `Retry` | 路由 | 拒绝后继令牌，等待重试 |

[PLIC 规范的中断网关与完成规则](https://docs.riscv.org/reference/plic/_attachments/riscv-plic.pdf)要求完成前一请求后才转发下一次请求。写完成寄存器会立刻开放下一次投递。[完成路径](../../platforms/axplat-dyn/src/irq/riscv64_hv.rs)在固定目标 CPU 上关本地中断，依次完成物理事务、归还槽和发布[客户机路由](../../components/virtualization/axvm/src/arch/riscv64/irq/physical/routes.rs)的空闲状态。本地可直接执行，远端通过同步 IPI 进入同一个操作。控制器写入和客户机回调期间均不持有路由锁或槽锁。同步调用未送达或控制器写入失败时，原令牌仍可重试。

原始上下文已屏蔽时，[物理认领](../../drivers/intc/riscv_plic/src/claim.rs)临时压低优先级，确认原使能位可用，再写完成寄存器。如果此后清位或恢复优先级失败，认领对象记录已完成的硬件写入，仅重试清理。若新的控制操作已成功恢复非零运行优先级，新目标接管已有配置，旧认领不能撤销它。控制路径的回滚位图仅在任务侧使用，认领和完成路径不分配内存。

[APLIC 完成路径](../../platforms/common/somehal/src/riscv_aia/guest.rs)先屏蔽物理来源，再移交完成权。已送达 IMSIC 的第二条边沿可能在此时被取出，需重设 APLIC 待处理位。电平来源在完成时重新采样。每次物理认领只向虚拟 PLIC 发布一次待处理请求，避免虚拟和物理网关同时维持同一电平。来源退休后，迟到的消息和确认都不能重新开放投递。

### 4.3 批量启用与失败恢复

[启动顺序](../../components/virtualization/axvm/src/arch/riscv64/irq/physical.rs)先取得整组租约，再安装路由、启动工作线程、开放入口，最后使能来源。逐个申请并立即开启会使批次后半段的错误永久消耗前半段可用的设备。APLIC 在屏蔽期间校验全组的模式和目标寄存器。失败时逆序撤销已尝试的来源。未能读回 Inactive 的来源停在 `ResetPending`，重试屏蔽时再次检查，确认前禁止交接。PLIC 的使能写入可能失败，`Activating` 标识已触碰且需要排空的前缀。所有写入成功后才提交设备归属。

### 4.4 停机与复查

停机先关闭入口，逆序屏蔽所有线路并记录首个错误。全部屏蔽成功后才同步宿主目标，检查路由读者和正在执行的完成者。工作线程退出后排空每一份认领，清除虚拟输入和活动状态，最后逆序撤销路由和槽。硬件仍有延期认领时，撤销返回 `Busy` 并保留原绑定。启动失败也走同一停机流程。回滚失败时，`Lifecycle::Retained` 保存剩余资源，调用方同时获得原错误和回滚错误。控制面可以重试 `IrqExitPending`。处理完中断只能证明线路已静默，设备仍可能访问内存。

只转交 PLIC 输入、由宿主始终控制设备且客户机无物理 I/O 授权时，`InterruptOnly` 允许回到原屏蔽配置。下一次启动创建新通知对象，避免工作线程继续使用上一轮的等待者。`AssignedDevice` 代表客户机可以控制实际设备。此类来源退休后必须隔离到平台复位。未取得 DMA 停止证明时，宿主继续保留内存和设备映射并拒绝重启、删除与重复分配。回退代码前应先停机并复位平台，不能跨版本复用活动令牌。

[驱动测试](../../tests/system/arceos/qemu/drivers/APLIC.md)使用双核 APLIC/IMSIC 和 PLIC 加 VirtIO RNG，检查延迟确认、拒收、恢复和退休。Axvisor 的 [APLIC 直通](../../tests/system/axvisor/qemu/riscv64/aplic-passthrough/)和 [PLIC 直通](../../tests/system/axvisor/qemu/riscv64/plic-passthrough/)还要验证 Linux 客户机的磁盘 I/O、管理请求结果和 DMA 隔离。真实 GMAC 和 UFS 的验收按 [K3 板测说明](../../tests/system/axvisor/board/bananapi-k3/README.md)单独执行。

[宿主交叉测试](../../components/virtualization/axvm/src/arch/riscv64/irq/physical/tests.rs)控制读者、注入和完成交错，验证旧槽、错误域、重复 EOI、部分启用与重试。[双核运行测试](../../components/virtualization/axvm/tests/vcpu-runtime/README.md)复用已有启动批次，分别验证 RISC-V 的真实外部中断与 AArch64 管理重试。QEMU 的仿真控制器在输入重新拉高时置 pending，测试在 EOI 前、后分别触发新的请求，详见 [SiFive PLIC 后端](https://github.com/qemu/qemu/blob/master/hw/intc/sifive_plic.c)和 [Goldfish RTC 后端](https://github.com/qemu/qemu/blob/master/hw/rtc/goldfish_rtc.c)。
