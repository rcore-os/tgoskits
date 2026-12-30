---
sidebar_position: 3
sidebar_label: "队列级 NAPI 运行时"
---

# 队列级 NAPI 运行时设计

`ax-net-runtime/src/queue_runtime` 将硬件中断和队列轮询绑定到指定 CPU。这里的 NAPI 指中断触发、按预算轮询的处理方式。

## 1. 队列所有权

`PreparedNetPollGroup` 将硬件队列工作交给所属执行者。队列的 CPU 归属由中断亲和性决定，协议分片按连接四元组或 UDP 端口索引选择。

### 1.1 中断与轮询

`PollGroupState` 区分已调度和轮询中等状态。`STATE_MISSED` 记录并发到达的工作。执行者受 `QUEUE_BUDGET` 和 `CPU_ROUND_BUDGET` 约束，重新启用中断时还要检查 `NetRearmResult`。

同一设备和中断源的多个处理函数按驱动发布顺序合并注册。共享 INTx 时，VirtIO 的第一个处理函数读取并确认中断，随后每个处理函数都检查自己的完成队列。即使已有队列命中也要继续检查其余队列。中断侧的 `RingInterrupt` 只保留队列内存和中断状态的访问权，描述符分配、回收仍由轮询线程执行。

### 1.2 缓冲区交接

`SpscProducer` 与 `SpscConsumer` 在队列执行者和协议侧之间交接缓冲区令牌。接收侧通过 `RxBufferRecycler` 归还缓冲区。排查积压时可用 `NetQueueIdentity` 区分设备和队列，再看对应的 `NetQueueStats`。

### 1.3 控制、统计和关机

启动时，`NetworkQueueRuntime::publish` 把每个已发布接口的控制端交给对应的 `DeviceHandle`。路由器分配设备时，端口和控制端一起交给工作线程。Axvisor 等调用方通过接口所属线程的命令队列切换接收过滤模式，设备之间无需共享服务锁。统计查询通过只读的 `QueueDirectory` 找到各轮询组的弱引用。查询期间只读取原子计数，快照中不同字段可能来自不同时间。

关机所需的线程句柄和队列资源单独保存。只有 `shutdown_network` 能取走一次。每个控制端在工作线程退出时回到预留的槽位，保留中断门的所有权。协议线程全部退出后才停队列执行者，同步中断并确认 DMA 停止。线程无法汇合或设备停机无法确认时，保留仍可能被访问的资源并向引导器报告失败，禁止继续交接内存。

## 2. 检查队列是否在工作

在流量开始前后分别读取 `/sys/kernel/debug/net_queue`，按设备和组比较 `rx_packets` 和 `tx_submitted`。前者统计接收帧，后者统计驱动接受的发送提交。配合对端收到的序号验证端到端传输。无硬件哈希报告时，不能从 `rx_rss` 为零推断其他接收队列空闲。

各组有独立向量时，比较 `owner_cpu`、`last_irq_cpu` 和 `last_poll_cpu`。共享线路只提供一个中断亲和域，多个队列都在工作也可能显示同一个 CPU。
