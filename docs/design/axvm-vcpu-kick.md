# AxVM vCPU 请求与进入协议

中断控制器保存 pending、active 与物理源身份，运行期 `RunSignals` 保存预绑定执行目标和有限 IRQ 发布状态，`VcpuSignals` 保存 guest mode、准入、退出与 unblock 请求。kick 在权威状态发布之后执行，不能代替 pending，也不能由一次线程唤醒推断等待条件成立。

## 1. 运行期能力

每个端口绑定完整 `RunId` 和目标，reset 关闭旧运行对象并建立新对象。IRQ 和硬件路径不按 VM ID 查询注册表，也不通过完整 VM 对象解析“当前 runtime”。

### 1.1 发布者

`VcpuSignalSlot` 的注册包含 `VcpuInstance`、`Arc<VcpuSignals>` 和 `ThreadWakeHandle`。控制 owner 在启动前发布整组能力，退出和 join 确认后退休；旧 callback 只能指向旧运行对象。

| 发布者 | 权威状态 | 通知入口 |
| --- | --- | --- |
| GIC / vLAPIC / vPLIC | 控制器的 pending / active | native 状态提交后 `RunSignals::kick_from_irq` |
| 通用与 LoongArch 源 | 固定容量、区分源身份的队列 | `publish_queued` 后 kick |
| 设备后台完成 | 设备持久完成记录与 work flag | `DeviceWorkPort::notify` |
| 生命周期 owner | mailbox command 与准入请求 | `VcpuPort::send` |

队列和注册都在准备阶段建立容量，hard IRQ 不动态增长。关闭准入后，旧端口返回 `SignalError::Closed`；不同运行或激活的确认不能作用于新 owner。

### 1.2 等待条件

`VcpuWait::wait_pending` 只读取自身 stop、entry admission、sticky unblock、native pending、固定队列和指定 poller 的 work。它不取得生命周期、mailbox 或设备 mutex。控制回复等待期间的 vCPU 已卸载后端，仍处理 park、stop 和取消。

`RunSignals::notify_work` 先提交 owner-independent work，再唤醒当前 poller；没有在线 poller 时 work 保持，owner 变更不会清除它。`set_poll_owner` 在指定值提交后于锁外唤醒，非指定 vCPU 不消费 work。

## 2. 进入握手

`VcpuSignals::execution` 持有共享的 `axvm_execution::Vcpu`。它通过 `Vcpu::mode()` 提供 `GuestMode`，记录 `OUTSIDE`、`IN_GUEST(cpu)` 或 `EXITING(cpu)` 三种状态。`exit_requested` 会保留在 `OUTSIDE` 期间到达的退出请求。

无论客机正常返回、进入失败，还是在最后检查时取消或重试，`axvm_execution::GuestEntry` 都会在销毁时将状态恢复为 `OUTSIDE`。此时原 CPU 可能仍在卸载后端，其他 CPU 还不能接手。

### 2.1 最后检查

进入方在 pin 与 IRQ-save 作用域内发布 mode，执行 SeqCst 屏障，然后复查准入、canonical pending 和退出请求。发布方在 canonical state 与 sticky 请求提交后执行配对屏障，再观察并认领 guest mode。

```mermaid
sequenceDiagram
    participant V as vCPU owner
    participant P as producer
    participant H as guest hardware
    V->>V: prepare / bind / Completion / native pending
    V->>V: IRQ-off / IN_GUEST / barrier
    P->>P: canonical pending / exit request / barrier
    P->>V: claim mode and conditional remote IPI
    V->>V: final request / admission / pending check
    alt request visible
        V->>V: OUTSIDE / unload / return Interrupted
    else guest admitted
        V->>H: enter guest
        H->>V: hardware exit
        V->>V: OUTSIDE / capture / unload / restore
    end
```

较早请求由最终检查观察，较晚请求观察 IN_GUEST 并留下 doorbell。Release / Acquire mode 标记本身不替代这条配对协议；设备和控制服务只在卸载及上下文恢复后调用。

### 2.2 task kick

`runtime::kick::kick_target` 在 raw guard 外发布 unblock 和退出请求，`request_exit` 原子认领 mode。outside 不发送 IPI，本地 guest 只认领退出，远端 guest 发送 IPI；线程唤醒通过预绑定 `ThreadWakeHandle` 执行。

远端请求者率先将状态改为 `EXITING` 时，`GuestMode::request_exit` 只向它返回目标 CPU。它要保留这个目标，直到通知被接受或这次进入结束。后来的请求者拿到 `None` 时，通知可能还没发出去，硬件也可能还在运行。宿主重试可合并的通知时，可以用 `GuestMode::exit_pending_on` 复查目标。相同 CPU 可能已经开始下一轮运行，因此这个快照不能用来确认某轮退出或卸载。

### 2.3 硬件解绑

`Vm::begin_run` 为一个 vCPU 创建独占的 `RunSession`。任务等待设备响应时可以保留会话和待回写的结果，但要先卸载硬件。每次调用 `RunSession::run_once` 时，`HostOps::with_pin` 固定当前 CPU，`Bindings::try_begin` 和 `CpuSet::claim` 分别检查 vCPU 和宿主 CPU 是否可用。

加载成功后，即使进入客机失败，`axvm_execution::with_bound` 也要在原 CPU 上依次完成地址转换失效（`Invalidate`）、解绑（`Unbind`）和恢复 CPU 本地状态（`Disable`），才能释放这次硬件绑定。如果 `enable` 成功而 `load` 失败，只需执行 `Disable`。

只有后端确认操作可安全重试，且 `Backend::retry_cpu` 返回原绑定 CPU 时，才允许在该 CPU 上重试失败的步骤一次。已完成的步骤不会重复执行。若不能重试或重试仍失败，该 vCPU 永久禁止重入。当前 AxVM 的 `PinnedBackend` 不支持重试或隔离，解绑失败时直接由 `retirement_failed` 停止宿主。

### 2.4 物理核关闭

AxVisor 的 `AXVM_PER_CPU` 使用静态存储，`enable_current_cpu` 在同一次 CPU 固定期间完成初始化、启用和能力发布。正常运行期间每个物理核保留自己的虚拟化状态。使用局部变量保存 `CpuState` 的宿主必须在原核显式关闭硬件。启用成功后若需回滚，也遵循同一顺序。

宿主先关闭所有相关 VM 的准入，排空绑定，并在原 CPU 仍列入 `CpuSet` 时完成所需的失效操作。`CpuState::disable` 与 vCPU 绑定共用独占租约，若仍有绑定则返回 `ResourceBusy`，保留失效目标。取得租约后撤销可用性，再通过 `HostOps::with_pin` 核对当前 CPU。错核或硬件关闭失败时保留资源并隔离该核。若直接丢弃仍在运行的状态，析构函数会保留资源并报告契约错误，避免在任务迁移后操作其他 CPU 的硬件。

## 3. 硬中断与回收

hard IRQ 路径在 canonical pending 发布后调用 `RunSignals::kick_from_irq`，该对象只有原子、短 raw 状态和预绑定目标。睡眠锁、owner mailbox、设备回调和动态注册表均不可达。

### 3.1 IRQ kick

`kick_from_irq` 立即发布 sticky 请求并执行 `request_exit` 的配对屏障。远端 guest 通过[宿主适配层](../../components/virtualization/axvm/src/host/arceos.rs)的 `ax_std::os::arceos::irq::notify_cpu` 接收不阻塞、可合并的 doorbell；其发送中状态允许 IRQ 重入，不等待另一个发送者。任务 wake 由 `RunSignalWorker` 消费预分配 bitmap 后执行。

不能只向 worker 排队而省略进入请求：native pending 可能在 `before_guest` 与最后入场检查之间到达，控制器快照还未同步，延后的 wake 也尚未执行。立即请求与 doorbell 封闭这条窗口。

### 3.2 静默确认

`IrqProducerGuard` 覆盖发布、请求和通知，`close_interrupts` 关闭新发布，`interrupts_quiet` 只有在所有 producer 退出后成立。停止顺序先关闭准入、发 stop 并 kick，再注销 producer；控制任务等待期间继续消费 vCPU 事件和 guest 请求。

`RunSignalWorker::stop` 在任务上下文 join，失败保留原句柄用于重试。控制 owner 在 vCPU、worker、timer、IRQ callback 和内存访问确认静默后才退休路由与 backing。陈旧 callback 不重新绑定未来运行。

## 4. 验证

确定性交错负责证明发布与确认规则，真实 SMP 和中断执行负责证明宿主与机器行为。两类证据各自记录，不能由其中一种替代另一种。

### 4.1 组件协议

现有 `VcpuSignals`、`RunSignals`、操作完成和 confirmation 测试覆盖 sticky outside 请求、最后检查、单次 mode claim、旧运行拒绝、固定队列源身份、持续 work 与 poll owner 交接。增强同一行为证明时确认错误实现必然失败，不使用源码关键字作为行为判据。

### 4.2 真实运行

通过项目 Axvisor SMP 入口运行 CPU_ON / pause / stop 竞争以及 timer 和块设备用例。AArch64 保留 GICv2/v3 ACK、priority drop 和 physical LR 身份；x86 分别验证 VMX/SVM 的物理 IRQ 服务点和 EOI；RISC-V 验证 PLIC claim/complete 与 owner VSEIP；LoongArch 验证物理源、路由和 ACK/EOI。没有执行的目标列为未验证。
