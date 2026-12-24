# ArceOS 有界阻塞消息队列

## 1. 需求与接口

方向二先为 ArceOS 应用提供 Rust 原生消息传递：生产者发送拥有所有权的消息，消费者按入队顺序接收，队列容量限制积压量。入口为 `ax_std::sync::MessageQueue`，实现位于 [message_queue.rs](../../components/ax-task/src/sync/message_queue.rs)。这一阶段只处理普通可睡眠任务上下文，不引入 FreeRTOS C ABI。

### 1.1 现有边界与方案选择

`ax-task::sync::Mutex` 已提供 PI 睡眠互斥，`WaitQueue::wait_until` 已用通知代际关闭条件检查到等待登记的竞态。应用可以自行组合这些能力，但重复实现容易遗漏唤醒顺序和容量检查。新增 `MessageQueue<T>` 集中维护这些不变量，并沿既有 `ax_std::sync::Mutex` 的方式通过 runtime 重新导出，不增加软件包或第二套调度机制。

`Semaphore` 也能表达可用槽位和消息数量，但它会引入两份需要在失败路径中回滚的计数；本方案直接从唯一缓冲区的长度判断条件。StarryOS 的 POSIX 消息队列持有命名空间、文件和系统调用语义，不适合反向依赖。无界通道不能限制积压；无锁环形队列则增加当前验收不需要的原子和生命周期证明。

### 1.2 调用与失败语义

`MessageQueue::new(NonZeroUsize)` 返回 `Result<Self, TryReserveError>`，创建时使用 `VecDeque::try_reserve_exact` 预分配消息缓冲。容量非零由类型保证，分配或大小溢出错误不发布半成品。`TryReserveError` 与队列在同一 `sync` 入口导出，调用方无需寻找传递依赖。

| 操作 | 行为与所有权 |
| --- | --- |
| `send(T)` | 成功后消息归队列所有；满时等待并重试 |
| `recv() -> T` | 取出最早入队的消息；空时等待并重试 |
| `try_send(T) -> Result<(), T>` | 不等待空位，满时原样归还消息 |
| `try_recv() -> Option<T>` | 不等待消息，空时返回 `None` |

所有操作都会取得内部睡眠互斥锁；`try_*` 只跳过对空位或消息的等待，不承诺锁竞争下立即返回。API 不要求 `T: Clone`，队列在 `T: Send` 时可跨任务共享，消息本身不必 `Sync`。调用方使用 `Arc` 管理共享生命周期；最后一个所有者释放队列时，缓冲中的消息自动析构。

应用启用 `ax-std` 的 `alloc` feature 后，可以通过同一个 `Arc` 共享队列。下面的发送线程在容量耗尽时等待，接收端取得消息所有权，并在结束前回收线程。

```rust
use core::num::NonZeroUsize;
use ax_std::{sync::{Arc, MessageQueue}, thread};

let queue = Arc::new(MessageQueue::new(NonZeroUsize::new(4).unwrap())?);
let producer_queue = Arc::clone(&queue);
let producer = thread::spawn(move || producer_queue.send(42_u32));
assert_eq!(queue.recv(), 42);
producer.join()?;
```

示例中的 `?` 要求外层返回能转换构造错误和线程错误的类型；实际应用也可分别处理这两处错误。队列没有断连检测，应用需要安排生产者和消费者的终止协议。

## 2. 并发与资源

`messages` 是唯一队列状态，`capacity` 在创建后不变，`not_empty` 和 `not_full` 只组织等待者。所有入队和出队均在同一 PI 互斥锁内提交；通知在锁外执行，避免持锁进入调度器唤醒路径。

### 2.1 等待和发布顺序

`send` 先调用 `try_send`，满时用 `not_full.wait_until` 检查缓冲长度，然后重新尝试发送。`recv` 对称处理。等待条件在普通任务上下文中取得消息锁，不在等待队列的内部自旋锁下运行。每次成功发送通知一个接收者，每次成功接收通知一个发送者。

```mermaid
sequenceDiagram
    participant P as 生产者
    participant Q as 消息缓冲及 PI 锁
    participant W as not_full
    participant C as 消费者
    P->>Q: 尝试入队，发现已满并释放锁
    P->>W: wait_until 检查条件并登记
    Note over P,W: 通知代际覆盖检查到登记的窗口
    C->>Q: 出队并释放锁
    C->>W: notify_one
    W-->>P: 恢复运行
    P->>Q: 重新尝试入队
```

唤醒不预留消息或空位，竞争者可能先取得资源，所以恢复后必须循环重试。虚假唤醒同样重新检查状态。消息 FIFO 由互斥锁内的 `push_back` / `pop_front` 定义；阻塞任务的优先级顺序和无饥饿保证不属于接口承诺。现有 `WaitQueue` 的通知代际与 park 握手负责防丢失唤醒，本轮不修改其实现。

### 2.2 生命周期与实时边界

消息缓冲在运行中不扩容，持锁区只移动消息，不执行消息析构或用户回调。已有等待队列可能分配等待节点；锁竞争、调度及队列满空等待没有最坏时延上界。因此“有界”表示消息容量有界，不能据此宣称硬实时或无分配阻塞。

本轮没有关闭、断连、超时或取消 API，阻塞调用必须有能推进状态的对端。共享引用确保调用期间队列仍然存活，但不保证对端存活。任务被外部强制终止时的清理由底层运行时负责，本轮没有增加额外的队列取消保证。所有方法均限普通可睡眠任务上下文；FromISR 需另行设计，不能在硬中断中调用这些方法。

## 3. 验收与兼容

本功能涉及共享并发接口和死锁风险，按高风险功能保存独立设计材料。实现和本地验证可以连续推进；合入前仍需合格领域审查人确认设计及实现，本轮不执行合并。

### 3.1 最小行为证明

[task-message-queue](../../test-suit/arceos/rust/src/task/message_queue.rs) 只通过公开队列 API 传递消息，借助现有线程句柄读取调度状态进行观测。满、空实验先确认工作线程进入真实 `Blocked` 状态，再由对端操作唤醒；5 秒局部期限只用于判失败，成功必须同时满足内容和进展断言，不用任意休眠作为同步。

同一用例还验证容量 3 下连续 128 条消息的 FIFO、两个生产者和两个消费者传递 256 条消息无丢失无重复，以及非 `Clone`、非 `Copy`、非 `Sync` 消息的返还和四次准确析构。超大缓冲申请必须返回错误。原有 mutex 和 wait-queue 用例不负责队列容量及所有权契约，所以新增一个完整功能 case；它加入既有 `general` 批次，默认批次数和启动数不增加，定向执行该 case 只启动一次。

最小运行入口使用 `cargo xtask arceos test qemu --test-group rust --arch aarch64 --test-case task-message-queue`。必须核对 `MESSAGE_QUEUE_FULL_WAKE_OK`、`MESSAGE_QUEUE_EMPTY_WAKE_OK`、FIFO/MPMC/所有权标记、`ARCEOS_TEST_END` 的通过状态和外层退出码。修改后的三个软件包使用 `cargo xtask clippy --package ax-task --package ax-std --package arceos-test-suit --jobs 2`，另执行 `cargo fmt` 和差异检查。

### 3.2 兼容与回滚

新增导出不改变现有调用方，不改调度、启动、平台或既有等待队列契约。`ax-std` 的队列入口受已有 `alloc` feature 控制；底层继续保持 `no_std` 加 `alloc`，不新增依赖。回滚只需删除新增实现、导出及测试登记，没有持久状态迁移。本设计没有延迟或吞吐量性能指标，也不把 QEMU 功能结果当作性能基准。
