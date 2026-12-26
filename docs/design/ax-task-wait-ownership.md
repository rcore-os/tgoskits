# 调度器等待登记与资源交接

[议题 #3346](https://github.com/rcore-os/tgoskits/issues/3346) 要求同一线程在策略改变、超时和远端通知并发发生时，只能由一次有效的等待取得资源。本文以 `5656c59f6e` 为迁移基线。实现位于 [ax-task](../../components/runtime/ax-task/src/sync/mod.rs)，CPU 分区与中断归属见 [#3285](https://github.com/rcore-os/tgoskits/pull/3285)。两个改动各自保留独立的验证范围。

## 1. 等待语义

线程的调度策略决定谁先获得处理器，`WaitOrder` 决定对象先选择谁。默认的 `Fifo` 保留登记顺序。显式选择 `Priority` 才会跟随有效调度属性变化，长期有高优先级任务到达时，低优先级任务可能饥饿。两种顺序都不改变亲和性、CPU 租约或准入额度。

### 1.1 排序与期限

[排序索引](../../components/runtime/ax-task/src/sync/wait/index.rs)用一条侵入式链表记录到达顺序。优先队列额外把同一节点放进红黑树，按 `SchedulingUrgency` 和原始序号排序。Deadline 比较绝对调度期限，FIFO 和 RR 按实时优先级排序，同值等价。Fair 各模式同级，nice 只影响普通运行队列。链表插入和按节点删除为 O(1)。红黑树的最小节点可直接读取，摘取、插入和重排为 O(log N)。

[策略事务](../../components/runtime/ax-task/src/sched/system/thread_sched/policy_state.rs)在改变准入量之前检查调度时钟与相对期限之和。对于睡眠任务，新建的 `DeadlineJobState::Inactive` 只保存比较期限。此时没有活动作业、补充事件和可用运行预算。唤醒激活时由 CBS 建立真实作业。普通超时使用 `MonotonicDeadline`，周期应用的下一次释放由应用维护。四者不可互换。

### 1.2 不同的交接结果

[Semaphore](../../components/runtime/ax-task/src/sync/semaphore.rs) 的 `Permits` 在对象锁下维护可用数、预留数和排队人数。可用数与预留数之和不能超过容量。登记入队时排队人数加一，授予或取消时减一。计数和索引在同一对象锁下更新，优先级变化只调整顺序。排队人数为零时，释放许可直接增加可用数，无需获取索引锁。只有从到达链摘下的节点才持有直接授予的资源。等待期间发生的普通中断和超时只可取消仍在链上的登记。

```mermaid
stateDiagram-v2
    [*] --> Queued: 登记
    Queued --> Granted: up 摘取并预留
    Queued --> Cancelled: 取消先摘取
    Granted --> Consumed: 原接收者确认
    Granted --> Returned: 接收者异常放弃
    Returned --> Granted: 交给下一位
    Returned --> Available: 无人等待
```

`Acquisition::drop` 将放弃的预留直接转交或归还，避免再次执行 `up` 造出额外许可。发布前碰巧得到的许可也要预留到 park 取消成功。无所有者的信号量不传播优先级捐赠。

[WaitQueue](../../components/runtime/ax-task/src/sync/wait_queue.rs) 只通知重新检查条件。单次通知跳过已取消、退出或暂时无法投递的登记。失败项在选择结束后重新登记，防止反复选择同一项。广播先记住到达序号上界，重入等待的任务不延长当前广播。外部条件队列仍使用 `WaitQueueWakeToken`，同一个 park 不再登记第二条内部队列。

[PI 互斥锁](../../components/runtime/ax-task/src/sync/mutex/mod.rs)保留原来的所有者、等待链和逐锁捐赠。有限等待通过 `pi_park_current_once` 安装同一代次的计时器。已交接时获取成功，否则通过 `pi_wait_try_cancel` 撤回对应登记。用户可以区分 `Interrupted`、`TimedOut` 和 `Task` 错误。跨域等待仍可能受到对方预算和调度延迟影响。

## 2. 锁序与生命周期

[WaitRegistration](../../components/runtime/ax-task/src/sync/wait/registration.rs)在任务上下文分配，持有稳定的索引和线程唤醒能力。反向的 `WaitBinding` 只持弱引用，等待者直到解绑后才释放强引用。对象按需分配索引，未竞争的信号量操作无需建立节点。锁序按操作划分，避免在对象锁内回调调度器。

### 2.1 发布与重排

每个操作只拿需要的锁。表中的箭头表示持锁期间允许的嵌套，最后一列说明哪些操作必须移到锁外。

| 路径 | 嵌套顺序 | 释放后执行 |
| --- | --- | --- |
| 登记 | 线程绑定（仅 Priority）→ 对象状态 → 索引 | 安装计时器并提交 park |
| `up` 有排队者 | 许可状态 → 索引槽 → 索引 | 按摘取时的代次唤醒 |
| `WaitQueue::notify` | 首次持发布锁 → 索引槽 → 索引，后续摘取只取索引槽 → 索引 | 仲裁通知、投递和失败项重新登记 |
| 取消 | 对象状态 → 索引 | 单独取绑定锁并核对节点身份 |
| 调度属性改变 | 调度器所有者 → 线程绑定 → 索引 | 释放索引后允许新的选择 |
| 中断交接 | FIFO 对象锁内摘取，释放后单独投递和入回收链 | 任务工作线程释放生产者引用 |

[有效属性发布](../../components/runtime/ax-task/src/thread/handle/policy.rs)由策略更新、PI 链更新、CBS 回调、切出、唤醒和带宽恢复路径共用。写者在序号变奇数前完成取锁，队列选择在偶数发布后才可观察新的排序。登记时持有同一绑定锁读取稳定字段。已摘取的节点不重排。选择者无需读取线程的序列锁。没有登记时不进入对象索引。

以信号量为例，`WaitRegistration::publish` 在绑定锁内读取有效紧急度，再持对象锁检查许可并入队。若更新策略的一方先拿到绑定锁，登记会读取新值。若登记先完成，更新方会从绑定中取得同一节点。`WaitRegistration::rekey` 返回索引锁守卫，`publish_effective_schedule` 持有它直到以 `Release` 写回偶数序号。若 `Permits::assign` 或取消先摘走节点，`Index::rekey` 看到到达链已断开，直接返回。`Acquisition::drop` 在对象锁外按节点身份解绑，再投递转交的许可。这样，更新方不必反向取得许可状态锁，选择者也不必等序号变偶数。

### 2.2 硬定时器与等待排序

[时钟中断](../../components/runtime/ax-task/src/thread/current/park.rs)进入 `on_clock_event` 后，CBS 补充预算可能改变休眠线程的绝对调度期限。此时线程不在运行队列里，仍可能排在优先级信号量上。检查锁序时需要区分以下三次取锁。

1. [领取硬事件](../../components/runtime/ax-task/src/sched/system/cpu/local/owner_deadline.rs)时，`claim_due_hard_timer_step` 在计时器队列锁下取出事件，返回时释放该锁。
2. [处理到期事件](../../components/runtime/ax-task/src/sched/system/task_system/deadline/expiry.rs)时，`service_expired_scheduler_deadline` 短暂持有运行队列锁取得线程强引用。释放后，`service_expired_deadline_cbs` 再锁定线程调度状态并核对登记与归属。
3. [刷新期限](../../components/runtime/ax-task/src/sched/system/task_system/deadline/registration.rs)时，`refresh_owner_deadline_timers_locked` 在调度状态锁内开启 `OwnerRqTxn`。更新 CBS 和零滞后计时器后先释放计时器队列锁，再由 `reconcile_due_owner_deadline_locked` 更新休眠线程的基础实体。发布时使用当前有效实体，保留 PI 捐赠者的排序权。若有效键变化，按运行队列 → 线程绑定 → 等待索引的顺序提交。

`service_due_hard_timers` 会排空本次采样时刻已到期的硬事件。`claim_due_hard_timer_step` 在没有硬事件可领取后才把 `budget` 用于软事件。单个节点重排的 O(log N) 只描述索引操作。要给出中断耗时上界，还需约束同次到期的硬事件数、回调重装和锁等待时间。若改由工作线程处理重排，必须把有效属性发布与索引更新一同移交，避免选择者看到旧队首与新策略。

### 2.3 唤醒与回收

[线程生命周期](../../components/runtime/ax-task/src/thread/state.rs)把普通 park 代次与通知标志放在同一原子状态内。计时器和延后投递携带生成时的代次。旧事件不能唤醒后一次等待。无关唤醒后，信号量保留登记序号并在对象锁下更新 park 代次。条件等待使用通知版本关闭检查条件到登记之间的窗口。外部登记先取得可能睡眠的条件锁，失败时先撤销 park 再清理。

FIFO 的 `try_down` 和 `up` 保留中断能力。硬中断摘取的生产者引用交给当前 `TaskSystem` 的 `RetiredWaiters`，由 [回收线程](../../components/runtime/ax-task/src/runtime/service/reclaim.rs)分批释放。优先队列操作只允许任务上下文。需要从中断发放多个许可时，设备应保存有容量上限的完成记录，使用 `IrqWaitCell` 通知固定线程。通知可合并，完成记录必须逐项确认。此接口不提供同步的优先级中断交接。

`KernelStop` 禁止一般资源等待，但 CPU 停机服务必须能在没有命令时休眠。[CpuStopper](../../kernels/starry/src/stop_machine.rs)独占一个事件单元，由固定的 `IrqWorkerWaiter` 消费。命令先写入再通知。该路径保留调度上下文校验，不向普通队列开放停机线程。

执行器、Starry 用户任务和固定中断工作线程都有自己的通知来源。[直接等待](../../components/runtime/ax-task/src/thread/current/park.rs)先校验阻塞条件，再准备 park 并复查通知状态。准备前到达的通知由复查捕获，准备后到达的通知由当前代次接收。该路径不创建临时条件队列。工作线程在计时器安装失败时也撤销中断登记。

## 3. 迁移与验收

迁移复用调度器已有的任务、计时器和运行队列。删除信号量原有独立等待实现、条件队列的线性选择路径、纯定时休眠的临时队列和重复引入生命周期源码的测试。共享接口按实际调用方划分。

### 3.1 调用方

普通调用方继续使用 `Semaphore::new` 和 `WaitQueue::new`。需要优先交接的调用方用 `with_order`，有容量限制的对象用 `Semaphore::with_order_bounded`。旧的调用点应检查 `try_down` 和 `up` 的错误。

| 使用方 | 接口与边界 |
| --- | --- |
| ArceOS 周期应用 #3271 | `ax_sleep_until(AxTimeValue) -> ApiResult<bool>` 越界返回错误，首次样本早于目标返回 true，到期直接返回 false |
| PI 上层 #3165 | `lock_interruptible_until(Option<MonotonicDeadline>, predicate)` 在提前唤醒后沿用原期限 |
| 策略设置 #3352 | 继续调用 `ThreadHandle::set_policy`，由调度器检查准入 |
| Axvisor | 使用同一线程调度器，固定服务事件与 CPU 分区分开管理 |

### 3.2 Linux 用户态边界

对照版本为 Linux 7.1 的 `8cd9520d35a6`。编号按 x86_64 列出。Starry 的用户等待保留自己的键、掩码和信号语义。表中列出验证入口，执行结果以对应提交的测试日志为准。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| futex 202 | [waitwake.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/kernel/futex/waitwake.c) | 比较用户值，按键和掩码唤醒并返回实际数量 | `sys_futex` → `ResolvedFutex::wait_nofault_until` | 保留桶与 requeue，重停前检查信号，取消和唤醒以 CAS 仲裁 | `task/futex/axtests/repark.rs` |
| futex WAIT_BITSET_PRIVATE 202 | [waitwake.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/kernel/futex/waitwake.c#L671-L679) | 在同一进程地址空间内按地址登记，保存等待掩码 | `sys_futex` → `wait_nofault_until` → 桶内等待记录 | 每个线程单独保存掩码 | 历史 `futex-requeue` 依次登记掩码 1 和 6；该用例已退出 |
| futex REQUEUE_PRIVATE 202 | [requeue.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/kernel/futex/requeue.c#L76-L99) | 更换等待键时保留掩码 | `sys_futex` → `ResolvedFutex::requeue_to` → 目标桶 | 原登记随键迁移 | 两次迁移各返回 1，随后在目标地址选择 |
| futex WAKE_BITSET_PRIVATE 202 | [waitwake.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/kernel/futex/waitwake.c#L155-L200) | 零掩码返回 EINVAL，只唤醒掩码相交的等待者 | `sys_futex` → `ResolvedFutex::wake` → `collect_futex_wakes` | 在摘除前检查交集，按实际选中数返回 | [历史系统用例](https://github.com/rcore-os/tgoskits/blob/07e010fd01bb09c1d280a5695dbc926a4de8f45b/tests/system/starry/qemu/standard/system/ipc/futex-requeue/src/main.c)（已退出）先用 8 检查不相交，再用 4 唤醒第二人，确认返回后用 1 唤醒第一人 |
| fcntl 72 | [locks.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/locks.c) | 阻塞记录锁可被信号中断 | `sys_fcntl` → 文件锁等待 → `wait_if_impl` | 保留锁冲突判断和信号处理 | `qemu/system/sigkill-fcntl-race` |
| epoll_wait 232 | [eventpoll.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/fs/eventpoll.c) | 等待事件、期限或信号 | `sys_epoll_wait` → 事件等待 → `wait_if_impl` | 事件顺序由 epoll 管理 | `qemu/system/sigkill-epoll-race` |
| msgrcv 70 | [msg.c](https://github.com/torvalds/linux/blob/8cd9520d35a6c38db6567e97dd93b1f11f185dc6/ipc/msg.c) | 按消息类型匹配，信号可终止阻塞 | `sys_msgrcv` → `recv_wait_queue.wait_if` | 不修改消息选择和错误映射 | `qemu/system/sigkill-sysv-msg-race` |

### 3.3 验证与回滚

宿主入口 `cargo xtask test --since 5656c59f6e` 运行生产状态机测试。宿主没有可运行的内核，测试二进制触及操作系统能力会立即失败。真实调度由 ArceOS 的 `general`、Starry 的 `axtest_kernel` 和 `qemu/system` 验证。关注旧代次投递、定时器故障、优先级升降、二值容量、停机服务启动和信号中断后再次休眠。

[#3399](https://github.com/rcore-os/tgoskits/pull/3399) 在联合树 `022093b60b` 加入 PI 重排用例后，开启 lockdep 运行 x86_64 四核的 PI 互斥锁、等待队列、远端唤醒、睡眠和内核计时器五项测试，均通过。完整 `general` 在文件页路径触发同类锁告警，基线也能复现。上述五项没有证明所有远端控制、迁移与 CBS 到期交错均已覆盖。

回滚时同时撤销调度器与调用方接口变更，保留独立的信号和旧代次修复及其回归。无需改变用户 ABI 或磁盘格式。

### 3.4 实板性能对照

[#3399 的 Orange Pi 5 Plus 1 号板记录](https://github.com/rcore-os/tgoskits/pull/3399)包含两组不同提交的实验。各组均以 `5656c59f6e` 为基线，取三轮有效均值的中位数。要判断回退发生在哪段调用链，应分开看用户态往返和内核原语。

| 被测路径 | 被测提交 | 基线 → 被测值（ns） | 归因边界 |
| --- | --- | ---: | --- |
| 普通线程同核 futex | `94d5989be5` | 30,515 → 31,354 | [Starry futex](../../kernels/starry/src/task/futex.rs) 用自己的桶登记和选人，不经过 Priority 树 |
| 普通线程同核绝对定时唤醒 | `94d5989be5` | 61,059 → 63,919 | 包含系统调用和重新调度，尚无分段耗时 |
| 无竞争 FIFO 信号量获取与释放 | `d94b3f8f58` | 917 → 863 | `Permits::assign` 通过排队人数跳过空索引，优化仅适用于信号量 |

复测时先在同板、同核、同频和相同负载下重跑无插桩 `full20`。单独用插桩轮次区分登记到 park 提交、唤醒选中到入运行队列、入队到恢复执行三段，记录分配次数、锁等待和持锁时长。原始 `full20` 缺少 p99.99，Linux RT 值沿用冻结记录。三轮变化尚不足以判断统计显著性。

[#3285 的客户机对照](https://github.com/rcore-os/tgoskits/pull/3285)在 2 号板独占模式、同一虚拟机其他 vCPU 加压时，对 `17a320056b` 和叠加 `94d5989be5` 的联合树 `022093b60b` 各测三轮，每轮 500 万样本。p99.99 中位数分别为 39 和 41 µs。联合树早于信号量优化，且 8 小时串口压力测试已取消。最终版本还需单独测量跨域 PI、IRQ 经工作线程唤醒实时线程的延迟，以及共享和独占模式下的混合负载干扰。
