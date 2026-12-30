# 实时虚拟化的资源所有权与执行边界

本文记录 PR #3285 的重构契约。需要同时控制宿主任务竞争、客户机中断投递和设备后端等待。原始性能对照使用相同板卡和负载，保留 UART 压力作为独立变量。

## 1. 宿主任务与 CPU 资源

调度策略控制执行优先级，CPU 放置控制运行位置。执行扩展继续由上层经 `ThreadSpec.execution` 和 `ThreadExtension` 提供。三个维度分别校验，ArceOS、Starry 和 Axvisor 共用任务生命周期。

### 1.1 调度域与 CPU 预算

`TaskSystem` 在启动时建立固定分区。普通 CPU 构成共享域，独占池中每个 CPU 拥有一个单核域。各域复用 `RootDomain`，分别维护在线状态、Deadline 准入、RT 周期预算和负载均衡。运行队列继续由物理 CPU 持有。常规调度从 CPU 或线程的固定归属查找对应域。

空池对应一个共享域。池内 CPU 不增加共享域的容量，Deadline 的 affinity 需要覆盖本域在线 CPU。跨域优先级继承沿用原有策略，并保留原 Deadline donor 的记账归属。CPU hotplug 只能改变所属域的可用状态。

### 1.2 CPU 租约与配置迁移

宿主的 `exclusive_cpu_pool` 使用逻辑 CPU 编号。客户机的 `exclusive_vcpus` 使用 vCPU 索引。现有 `phys_cpu_ids` 仍按平台拓扑解析。单核 affinity 本身是共有资源上的放置限制。

任务系统是唯一的 CPU 租约颁发者。VM 准备阶段一次取得全部资源，再通过一次性许可创建对应线程。线程阻塞或客户机 CPU_OFF 时保留 VM 的租约。停止 VM 后，待运行线程退休和定时器、中断回调完成，再释放租约。未完成的清理保留所有权，尝试重新获取时返回明确错误。普通宿主任务和设备中断投递到 housekeeping，必要的本地定时器和控制 IPI 按各自契约运行。

## 2. 中断与设备执行

`arm_vgic` 维护 GIC 架构状态。AxVM 的 AArch64 层组合当前 CPU 证明、定时器快照和硬件列表寄存器。虚拟设备通过既有设备服务发布事件。

### 2.1 VGIC 状态与物理应答

Distributor 发布全局配置，SPI/LPI 各持有唯一 IRQ 记录，各 vCPU 持有本地 SGI/PPI、列表寄存器及投递索引。控制面锁先于 vCPU 投递锁，vCPU 投递锁先于共享 IRQ 锁。同类锁按 vCPU ID 或 INTID 递增。外部通知在释放 raw lock 后执行。

投递索引以已登记的中断身份定位节点，用优先级位图找到候选。补充列表寄存器按槽数和实际变化处理。改路由时，已应答的 Active 由原所有者完成，未应答的 Pending 才迁到新目标。撤销电平只清除 Pending 分量。

### 2.2 入客事务与设备后端

vCPU 执行者持有 CPU pin 和本地 IRQ exclusion。入客事务装载列表寄存器、执行客户机、回收硬件状态，再与双路定时器电平统一提交。物理应答在该 CPU 上完成或显式移交。发生装载或回收错误时，只有确认回滚后才允许重新入客。WFI 等待通过现有可重启定时器发布带世代的完成状态，在 park 前重查。

`start_threaded_irqs` 在发布分发表前通过 `complete_housekeeping_set` 检查所有配置的 housekeeping CPU 是否在线。若有 CPU 离线，初始化返回 `TaskError::NotReady`，待 CPU 上线后可以重试。所有工作线程创建成功后才发布表。工作线程各自固定到一个 CPU，调度器的 `threads_allow_cpu_offline` 会拒绝让没有其他可运行位置的线程失去该 CPU。

块设备扩展队列时，`BlockRuntimeOps::worker_cpu` 把队列槽位映射到 housekeeping CPU。块设备 IRQ 使用 `IrqPlacement::Default`，由框架选择 housekeeping 集合中的合法目标。一个中断可通知多个队列，各工作线程保留自己的 CPU 绑定。

Starry 修改内核指令时，`stop_machine` 必须让每个在线 CPU 暂停并同步指令缓存。调度器按 `KernelStop` 线程的单核亲和性选择目标调度域，普通线程仍受共享域限制。AArch64 的 `perf::cpu_worker` 只为共享核初始化 PMU，溢出中断也只登记到这些 CPU。

普通设备 IRQ 通过有界 top-half 发布工作，由 housekeeping 处理。IRQ 登记项持有队列节点，发布时无需分配。SPI 在原 CPU 的线程完成回调后解除 Active，LPI 在控制器完成应答后记录消息次数，由同一所有者处理。物理 UART 接收使用已登记的 hard handler，在有限批次内收走硬件 FIFO 的数据，再由现有串口线程处理后续 I/O。串口 IRQ 和线程均留在 housekeeping。PL011 与 16550 的 MMIO 修改虚拟寄存器和 FIFO，再通知现有 console worker。worker 在前端锁外完成格式化及宿主 I/O。FIFO 满时保留合法提交的数据及对应状态，消费后通知可写空间。

## 3. 验证与对照

先执行短测，再比较实板计时。各阶段使用 PR 评论列明的验收条件。

### 3.1 正确性

`cargo xtask test --since origin/dev` 验证被影响的软件包。通过有序握手验证租约争用、跨域 PI、中断重路由及后端暂缓。GICv2 和 GICv3 的 QEMU 用例分别验证对应的寄存器和 vCPU 生命周期。

`cargo xtask arceos test qemu -g rust --arch aarch64 -c task-cpu-lifecycle` 在 CPU 1 离线期间检查完整集合不可用。重新上线后启动分发器，检查绑定的工作线程阻止再次下线，再用软件注入 `DeferredActivation::Message`，确认回调在 CPU 1 上运行。该用例不触发物理 SPI 或 LPI。

`cargo xtask starry test qemu --arch aarch64 -c qemu/exclusive-affinity` 在四核虚拟机上将 CPU 2 设为独占核。用户程序直接调用 `sched_getaffinity`，检查初始掩码为 `0xb`。用 `sched_setaffinity` 同时请求 CPU 1 和 2 后，只能读回 CPU 1。单独请求 CPU 2 应返回 `EINVAL`，原掩码保持不变。

### 3.2 性能

固定板号、CPU 和客户机镜像，并记录时钟、模式、IRQ 路由和所有负载。至少比较裸机 Linux RT、dev、旧 PR 以及新 Shared 和 Exclusive。报告每轮均值、分位数、峰值、超限和 deadline miss。串口压力分别由其他 vCPU、其他 VM 和测速 vCPU 产生。追踪由每 CPU 固定容量缓冲记录，在采样结束后导出，统计丢失记录及追踪开销。

### 3.3 追踪记录

AArch64 构建可启用 `rt-trace`。在 Axvisor shell 执行 `rt-trace start 100` 后开始采样。每个 CPU 先保留最近事件，硬定时器回调迟到或记录的临界区超过 100 微秒时，再保留 128 条事件并冻结该 CPU 的缓冲区。省略阈值会保留循环记录。采样结束后执行 `rt-trace stop /tmp/rt-trace.txt`，文件记录计数器频率、各 CPU 的覆盖和冻结丢弃计数，以及定时器、IRQ、VGIC、WFI 和串口事件。事件行包含计数器、事件名、两个事件参数及耗时。锁事件记录 vCPU ID 或 INTID、等待时间以及等待与持锁时间之和。补充 LR 的事件记录 vCPU ID、实际检查次数、选中数、回退数和耗时。vCPU 执行事件标记入客前所在 CPU，迁核事件另带上次执行的 CPU。普通构建不包含这些记录代码。

完整验收和回归矩阵见 [PR #3285 实施方案](https://github.com/rcore-os/tgoskits/pull/3285#issuecomment-7612191760)。
