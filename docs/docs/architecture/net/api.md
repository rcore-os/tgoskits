---
sidebar_position: 8
sidebar_label: "对外接口"
---

# 对外接口

协议核的 `Stack::submit` 接收拥有自身数据的 `Request`。连接、发送、接收和接受连接分别返回 `Outcome::Connected`、`Sent`、`Received` 和 `Accepted`。

## 1. 提交契约

`ax-operation` 定义通用的 `Submission` 和 `SubmitError`。协议核使用单个栈内有效且不重复分配的 `RequestId` 令牌，调用者必须连同所属栈一起保存。

### 1.1 已受理

`Complete` 直接交付结果。`Pending` 表示请求进入等待队列，之后用 `take_completion` 取走结果。只有仍在等待的请求才能由 `cancel` 取回。取消返回空值时应检查完成队列，避免重复提交已经执行的操作。

`submit_until` 使用和 `advance` 同一时基的绝对毫秒截止时间。等待中的请求按套接字建立索引，数据到达、握手推进或释放发送槽时只激活相关请求。到期索引独立于就绪通知。一个请求已产生结果时，后续取消不能取回它。超时完成保留原请求和缓冲区。

### 1.2 未受理

`Busy` 在等待与未领取结果的总数达到容量、或序号耗尽时返还请求。`Rejected` 同时返还请求和错误。领取积压结果能释放队列容量，无法解决序号耗尽。

## 2. 裸机事件循环

调用方提供堆、时钟、设备和等待机制。只需要 IPv4 数据报时，可以关闭默认特性并启用 `ipv4,udp`。以下命令在支持指针宽度原子操作的 Cortex-M4 上检查协议核。

```sh
cargo check -p ax-net --target thumbv7em-none-eabi --no-default-features --features ipv4,udp
```

先按堆大小配置 `Config` 的 `sockets`、`queue` 和 `reassemblies`。`fragment_bytes` 限制重组数据及头部，`output_bytes` 限制等待发送的 IP 报文，`socket_buffer_bytes` 限制每个套接字的单向缓冲区。还要为队列节点、路由及调用方交给挂起请求的缓冲区预留空间。默认值面向主机。以下循环一次只推进有限个定时器和请求，假设设备提供已去除链路层头部且确认发给本机的 IP 包。

```rust
fn step(stack: &mut ax_net::Stack, now_ms: u64, input: Option<&[u8]>) -> Option<u64> {
    stack.advance(now_ms, 8);
    if let Some(ip) = input {
        let _ = stack.ingress(ip);
    }
    stack.advance(now_ms, 8);
    stack.next_deadline()
}
```

循环外还要做三件事。

1. 仅在驱动有可用发送槽时调用 `pop_packet`。发送暂时繁忙时，由调用者保留已取出的包。
2. 用 `pop_event` 找出需要重新检查的套接字，再用保存的令牌领取完成结果。事件可合并，同一事件可能对应多个完成。短写时只把 `Sent(n)` 报告的前缀计入已发送字节。
3. 在收到新帧、发送槽释放或到达 `next_deadline` 的绝对毫秒时刻时再次运行。已到期的时限要立即再处理。没有时限时仍需监听设备事件。

启用 TCP 时，在建立连接前通过 `seed_tcp` 传入平台熵。默认种子用于可重复的模拟。TGOSKits 在平台提供引导熵时为每个命名空间选用独立的 ChaCha20 流。无引导熵的平台退回单调时钟种子，无法保证初始序列号不可预测。
