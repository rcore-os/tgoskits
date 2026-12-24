# ArceOS 有界阻塞消息队列

## 1. 需求与接口

本设计为 ArceOS 提供容量固定的 Rust 原生有界阻塞 MPMC 消息队列 `MessageQueue<T>`：生产者按任务上下文发送拥有所有权的消息，消费者按入队先后顺序接收。实现位于 [message_queue.rs](../../components/runtime/ax-task/src/sync/message_queue.rs)，并在 `ax_task::sync`、`ax_runtime::task::sync` 与 `ax_std::sync`（受已有 `alloc` feature 控制）同时导出 `MessageQueue`、`WaitOrder` 与 `TryReserveError`。

### 1.1 方案选型与并发契约

此前仅使用 `WaitQueue` 通知条件虽能通过通知代际避免“先通知后入队”的丢唤醒窗口，但唤醒本身不预留资源：例如容量为 1 时，已就绪的接收者在恢复运行前，新来的任务仍可能通过 `try_recv` 抢走唯一消息（满队列释放槽位同理）。即便调整 `WaitQueue` 的唤醒顺序也无法关闭这个抢占窗口。

因此，本方案沿用 [等待所有权设计](ax-task-wait-ownership.md) 与 [Semaphore](../../components/runtime/ax-task/src/sync/semaphore.rs)，采用“**两个有界计数信号量 + 一个 PI 互斥锁保护的唯一消息缓冲**”：

- `slots`：`Semaphore::with_order_bounded(n, n, order)`，管理可用空位及阻塞发送者。
- `items`：`Semaphore::with_order_bounded(0, n, order)`，管理可取消息及阻塞接收者。
- `messages`：`Mutex<VecDeque<T>>`，在 `MessageQueue::with_order` 中调用 `try_reserve_exact(n)` 一次性预分配容量。
- `capacity`：`NonZeroUsize` 作为逻辑容量唯一权威（对零大小类型 ZST 尤其关键，不以 `VecDeque::capacity()` 推断容量）。

保持 `ax-task` 与 StarryOS POSIX IPC、驱动私有通道解耦，不修改调度器，不引入新 crate、额外 CI job 或第二套队列/等待实现。

### 1.2 构造、导出与调用语义

```rust
use core::num::NonZeroUsize;
use ax_std::{
    sync::{Arc, MessageQueue, TryReserveError, WaitOrder},
    thread,
};

// 1. 默认 FIFO 等待顺序（按登记先后授予许可）
let fifo_queue = Arc::new(MessageQueue::new(NonZeroUsize::new(4).unwrap())?);

// 2. 显式 Priority 等待顺序（随有效调度紧急度动态排序）
let prio_queue = Arc::new(
    MessageQueue::with_order(NonZeroUsize::new(4).unwrap(), WaitOrder::Priority)?,
);

let producer_queue = Arc::clone(&prio_queue);
let producer = thread::spawn(move || producer_queue.send(42_u32));
assert_eq!(prio_queue.recv(), 42);
producer.join()?;
# Ok::<(), ax_std::StdError>(())
```

- 仅要求 `T: Send` 即可通过 `Arc<MessageQueue<T>>` 跨任务共享，不要求 `T: Clone`、`Copy` 或 `Sync`。缓冲中尚未接收的消息随队列析构一并释放。
- 构造时只接受 `NonZeroUsize` 与确定性初值（`slots = n/n`、`items = 0/n`），缓冲分配失败原样返回 `TryReserveError`。
- **与 Linux RT 对照及边界**：
  - 对照 [Linux `ipc/mqueue.c`](https://codebrowser.dev/linux/linux/ipc/mqueue.c.html#690)：Linux POSIX MQ 在登记时按消息优先级/任务 `prio` 排队并可走 `pipelined_send`/`pipelined_receive` 直接投递指定消息；PREEMPT_RT 并未要求普通内核等待队列统一按优先级排队。ArceOS 本队列始终保持消息按 `push_back`/`pop_front` 的 FIFO 顺序交接，不引入消息优先级，只通过 `WaitOrder` 控制等待者的许可授予顺序。
  - `WaitOrder::Fifo` 按到达登记顺序授予许可；`WaitOrder::Priority` 使用调度器动态有效紧急度（`Deadline` 按绝对期限、`FIFO/RR` 按实时优先级、然后 `Fair`，同级按原到达序号），策略调整、外部 PI 捐赠提升/撤销与 `Deadline` 更新统一交给既有 `WaitSet::rekey` 路径处理。选择后不撤销已授许可；长期有高优先级到达可能造成低优先级饥饿。
  - 对照 [Linux RT 锁与信号量边界](https://docs.kernel.org/locking/locktypes.html#semaphores-and-preempt-rt)：只有内部 `messages: Mutex` 具有所有者和优先级继承（PI），`slots` 与 `items` 两个无所有者信号量**不向生产者或消费者传播优先级捐赠**。从获许可到加锁之间、解锁到 `up` 发布之前均可被抢占；容量大于 1 时其他任务仍可使用其余许可，先获许可不保证先取得消息锁、先完成或绑定到某一条特定消息。因此本接口不保证最坏执行延迟，也禁止在硬中断上下文（无 `FromISR`）调用。

## 2. 许可交接与两层回滚

### 2.1 许可守恒与操作路径

系统中每个许可遵循“**空位 → 发送在途 → 消息 → 接收在途 → 空位**”闭环。任一时刻，两侧 `available + reserved` 与尚未发布到对端的在途许可总和恒等于逻辑容量 `n`（并发瞬时不保证两侧 `available` 之和等于 `n`；静止且无预留时 `items = len`、`slots = n - len`）。直接交接单位始终是一个许可（沿用 `Permits::assign` 的 `reserved` 与按 `park generation` 唤醒），`try_down` 只消耗 `available`，无法抢走已为唤醒任务预留的许可。

```mermaid
stateDiagram-v2
    [*] --> 空位: 初始 slots = n, items = 0
    空位 --> 发送在途: slots.down / try_down 取得空位许可
    发送在途 --> 空位: 移动前异常退出，Drop 对 slots.up 归还
    发送在途 --> 消息: Mutex 内 push_back 且 commit_to(items)
    消息 --> 接收在途: items.down / try_down 取得消息许可
    接收在途 --> 消息: 移动前异常退出，Drop 对 items.up 归还
    接收在途 --> 空位: Mutex 内 pop_front 且 commit_to(slots)，锁外 slots.up 发布
```

四条公开路径统一按“**公开入口 → 共用发送/接收路径 → 私有 `Transfer` 许可守卫**”组织，阻塞与尝试路径仅在获取源许可处分叉（不执行“先 `try` 再 `down`”或“先 `down` 再 `try_send`”的二次扣减）：

| 方法 | 上下文检查与源许可获取 | PI Mutex 内唯一操作 | 解锁后发布 |
| --- | --- | --- | --- |
| `send(T)` | `slots.down()`（内部校验阻塞上下文） | `assert!(len < n); push_back(value)` | `items.up()` |
| `try_send(T)` | 先 `validate_blocking_context()`，再 `slots.try_down()` | 同 `send`（`Ok(false)` 原样退回 `T`） | `items.up()` |
| `recv() -> T` | `items.down()`（内部校验阻塞上下文） | `pop_front().expect(...)` | `slots.up()` |
| `try_recv() -> Option<T>` | 先 `validate_blocking_context()`，再 `items.try_down()` | 同 `recv`（`Ok(false)` 返回 `None`） | `slots.up()` |

注意：`try_send` 与 `try_recv` 必须先调用 `validate_blocking_context()` 再调用 `try_down()`，因为 FIFO `Semaphore::try_down()` 本身允许硬中断，队列必须先拒绝硬中断上下文，防止先扣减许可再被内部睡眠 `Mutex` 拒绝。等待 `down()` 期间发生的取消竞争由 `Semaphore::Acquisition::finish/Drop` 处理，队列本身不补 `up()`。

### 2.2 私有 `Transfer` 守卫与失败模型

源许可成功后立即构造私有、不可复制且 `!Send` 的 `Transfer` 守卫，并声明在 `messages.lock()` 之前：

1. **移动前（`pending = Some(source)`）**：若发生提前返回或可展开 panic，`Mutex` 若已加锁则先解锁，随后 `Transfer::drop` 调用 `source.up()` 归还源许可一次；发送值由调用路径持有。
2. **移动后（`commit_to(destination)`）**：消息入队/出队完成后立即执行不可失败的指针切换，将待发布目标改为对端信号量；释放互斥锁后，正常路径由 `Transfer::finish()`（经 `pending.take()`）调用 `destination.up()` 一次，若跳过 `finish` 同样由 `Drop` 唯一发布对端一次，绝不回补源信号量或重复移动消息。
3. **Fail-fast 原则**：`up()` 返回 `CountOverflow` 或上下文错误、以及 `down()`/`try_down()` 的 `Err(...)` 属于调度前置条件或内部不变量破坏，均立即携带操作名 panic，不静默吞错或补偿。若进程配置为 `panic=abort` 或被强杀跳过栈析构，不承诺 `Drop` 恢复。

## 3. 验收与兼容

### 3.1 最小行为证明

[task-message-queue](../../tests/system/arceos/common/rust/src/task/message_queue.rs) 已接入既有 `general` 批次，复用 `task/rt_support.rs` 绑核/阻塞观测辅助函数并在 `tests/system/arceos/common/rust/Cargo.toml` 显式声明所需 `ax-task/fault-injection` 与 `ax-std/alloc` 依赖，保证单独运行 `--test-case task-message-queue` 可独立构建。覆盖范围包括：

- **基础契约与所有权**：`NonZeroUsize::MAX` 构造失败、容量 1 满/空真实 `Blocked` 唤醒、非 `Clone`/`Copy`/`Sync` 消息所有权退回与 4 次精确析构（`MESSAGE_QUEUE_FULL_WAKE_OK`、`MESSAGE_QUEUE_EMPTY_WAKE_OK`、`MESSAGE_QUEUE_OWNERSHIP_OK`）。
- **ZST 与逻辑容量**：零大小类型与反复填满/排空验证，确保严格按 `n` 而非 `VecDeque::capacity()` 计数（`MESSAGE_QUEUE_ZST_CAPACITY_OK`）。
- **保序与 SMP MPMC**：128 条字符串 FIFO 保序（`MESSAGE_QUEUE_FIFO_OK`）；2 生产者 × 2 消费者 256 条消息并发无丢无重、有界进度等待及后续满空闭环（`MESSAGE_QUEUE_MPMC_OK`）。
- **双向等待排序与外部 PI 重排**：容量 1 空/满双方向验证 `WaitOrder::Fifo`、`WaitOrder::Priority`、阻塞后升降优先级与同级按原序号保序（全部按唯一消息 ID 判定，`MESSAGE_QUEUE_ORDER_OK`）；外部 PI `Mutex` 持有者在队列上等待并被高优先级捐赠重排及撤销后重排（`MESSAGE_QUEUE_PI_REORDER_OK`）。
- **不可抢占已授许可（防插队）**：同 CPU 低优先级等待者登记阻塞后，高优先级控制任务执行 `send + try_recv` 必得 `None`，反向执行 `recv + try_send` 必原样退回，且验证唤醒时刻目标尚未完成（`MESSAGE_QUEUE_RESERVATION_OK`）。
- **两层回滚验证**：借助 `ax-task/fault-injection` 私有钩子测试同一 `Transfer` 守卫在移动前提前退出恢复源许可、移动后跳过 `finish` 走 `Drop` 仅发布对端一次，并复验完整填满/排空与析构次数（`MESSAGE_QUEUE_ROLLBACK_OK`）。

### 3.2 兼容与回滚

新增与重导出接口（`MessageQueue`、`WaitOrder`、`TryReserveError`）不改变已有调用方、调度器或既有信号量/互斥锁契约。回滚只需删除 `message_queue.rs`、对应导出与 `task-message-queue` 测试成员，无持久状态迁移。
