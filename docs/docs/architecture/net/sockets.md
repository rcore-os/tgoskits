---
sidebar_position: 4
sidebar_label: "Socket 系统"
---

# Socket 系统

`ax-net-runtime/src/inet.rs` 用 `Inet` 实现 TCP、UDP 和原始 IP 套接字。`new_in` 保存所属命名空间，绑定后通过分片编号和 `SocketId` 查找协议状态。

## 1. 同步请求

一次非阻塞尝试必须明确告知调用者是否产生了结果，否则上层重试可能造成重复发送或消费。

### 1.1 等待与重试

`immediate` 在同一次分片加锁期间提交请求。如果得到 `Pending`，立即撤回等待项并返回暂不可用。上层可以登记就绪通知后再试，协议核不会同时继续执行这次请求。

### 1.2 接收提交

`try_recv` 先用 `peek: true` 预读。写入用户缓冲区报错时直接返回，未调用 `consume`。成功后，普通 TCP 读取按实际写入长度消费，数据报按报文语义移除，`PEEK` 保留队首。带 `OOB` 的接收返回 `OperationNotSupported`。
