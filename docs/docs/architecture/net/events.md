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

`Interest::publish` 以 Release 顺序递增版本号，再通知等待关闭的线程。事件非空时，`ReadyBatch` 的发布者已释放分片锁和 UDP 组包锁，可以直接唤醒订阅者。TUN 的队列回调仍用 `defer_poll_wake` 将唤醒交给工作线程。调用者可以通过 `readiness_version` 观察变化，最终仍以实际读写结果为准。
