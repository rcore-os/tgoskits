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

### 1.2 缓冲区交接

`SpscProducer` 与 `SpscConsumer` 在队列执行者和协议侧之间交接缓冲区令牌。接收侧通过 `RxBufferRecycler` 归还缓冲区。排查积压时可用 `NetQueueIdentity` 区分设备和队列，再看对应的 `NetQueueStats`。
