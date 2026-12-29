---
sidebar_position: 2
sidebar_label: "总体架构"
---

# 总体架构

在 `components/net` 目录下，`ax-net` 只处理协议状态，`ax-net-runtime` 负责把协议状态接入内核。这样可以直接用指定的时间和报文重现丢包、重传与超时。

## 1. 状态归属

`Stack` 通过可变借用串行更新。调用方提供单调毫秒时间、投递本地 IP 包，并取回待发包及事件。协议核无需启动调度器或探测设备。

### 1.1 为什么按端口分片

运行时为每个 `NetworkNamespace` 分配独立的 `NetControl`、`Service` 和多个 `Engine`。相比所有连接共用一把锁，不同分片可以并行。相比按完整四元组分配，本地端口取模能让监听者、已接受连接和 TIME_WAIT 记录留在一起。代价是同一热门端口仍会争用一把锁。

### 1.2 替换与回退

`ax-net-buffer` 提供共享报文片段，`components/base/ax-operation` 定义提交结果，内核适配保留在运行时和 Starry。当前没有在线切换协议核的接口。若需回退整个迁移，应一并恢复依赖、驱动接口和系统调用适配，重新构建并按[测试入口](./testing.md)复核。
