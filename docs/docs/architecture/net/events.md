---
sidebar_position: 10
sidebar_label: "网络事件"
---

# 网络事件

同一套接字的多次状态变化可以合并。一次通知只说明需要重新检查，不能用通知次数推算待收报文数。

## 1. 通知路径

协议核通过 `pop_event` 返回套接字编号。`drive` 再调用 `readiness` 读取就绪状态，并映射到内核的 `IoEvents`。

### 1.1 订阅生命周期

`Engine::interests` 保存 `Weak<Interest>`。执行者只为仍能升级成强引用的订阅收集唤醒目标，登记表本身不会让已释放的订阅继续存活。

### 1.2 状态发布

`Interest::publish` 以 Release 顺序递增版本号，再通知等待关闭的线程。事件非空时，`ReadyBatch` 的发布者已释放分片锁和 UDP 组包锁，可以直接唤醒订阅者。TUN 和 AF_PACKET 的队列回调仍用 `defer_poll_wake` 将唤醒交给工作线程。调用者可以通过 `readiness_version` 观察变化，最终仍以实际读写结果为准。

## 2. 跟踪实际收发

`/sys/kernel/debug/tracing/events/net` 下各事件的 `id`、`format`、`enable` 分别给出编号、字段与开关。跟踪网络队列需要经过物理端口，单纯的本机回送不会触发驱动收发事件。

| 事件 | 触发位置 |
| --- | --- |
| `queue_poll_round` | 轮询组完成一次预算内处理 |
| `tx_submit` | 发送请求交给驱动 |
| `rx_publish` | 接收缓冲区交给协议侧 |
| `proto_yield` | 协议线程用完本轮预算并让出 CPU |
| `queue_rearm` | 重新启用中断时出现需要处理的结果 |
| `queue_backpressure` | 收发边界遇到背压 |

系统测试 `host-network` 先用网关应答确认链路可用，再分别验证启用和关闭状态。它会保留原有的事件开关，清理测试期间的跟踪记录。若默认组范围不允许创建 Ping 套接字，仅在打开套接字时允许当前有效组，并在发送前恢复原值。
