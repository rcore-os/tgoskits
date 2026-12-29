---
sidebar_position: 4
sidebar_label: "Socket 系统"
---

# Socket 系统

`ax-net-runtime/src/inet.rs` 用 `Inet` 实现 TCP、UDP 和原始 IP 套接字。`new_in` 保存所属命名空间，绑定后通过分片编号和 `SocketId` 查找协议状态。

## 1. 同步请求

一次非阻塞尝试必须明确告知调用者是否产生了结果，否则上层重试可能造成重复发送或消费。

### 1.1 等待与重试

`start_connect` 把 `Request::Connect` 交给所属分片。握手挂起时保存令牌，`drive` 收集完成，`connect_status` 领取结果。进程仅通过 epoll 等待时也能释放协议核里的请求槽。最后关闭套接字时会撤回尚未完成的连接或丢弃已完成的结果。

读写和接受连接通过 `Stack::try_submit` 尝试一次，和排队提交共用 `Request::execute`。暂不可用时调用方保留操作和缓冲区。阻塞调用与 Future 通过 `poll_socket_io` 在登记之后重新检查，io_uring 则由环保存仍需推进的操作。

读端关闭与连接终止有独立的就绪位。调用 `shutdown(SHUT_RD)` 或按序收到 TCP FIN 后，`Ready::read_closed` 使等待者收到 `EPOLLRDHUP` 和可读通知。读写两个方向都已关闭或传输终止时，`Ready::closed` 才触发 `EPOLLHUP`。发送缓冲区暂时满了只影响可写性。写端关闭后，写操作可以立即返回错误，因此仍报告可写。对应的 Linux 实现在 [tcp_poll](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/tcp.c#L581) 和 [datagram_poll](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/core/datagram.c#L957)。可在已有的 LTP 批次中单独运行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/epoll_wait05` 验证本地关闭读端的行为。

### 1.2 接收提交

`try_recv` 先用 `peek: true` 预读。写入用户缓冲区报错时直接返回，未调用 `consume`。成功后，普通 TCP 读取按实际写入长度消费，数据报按报文语义移除，`PEEK` 保留队首。带 `OOB` 的接收返回 `OperationNotSupported`。

## 2. 数据报与错误

`Stack` 将正常接收队列和扩展错误队列分开保存。应用可以在有数据可读的同时收到 `POLLERR`。

### 2.1 路径信息

`quoted_flow` 从 ICMP 引用的内层首片取得原始四元组。收包分片检查外层校验和与套接字匹配关系，TCP 还要检查被引用的序号仍在发送窗口中。`path_mtu` 按源和目的地址缓存较小的 MTU，十分钟后恢复到配置值。TCP 重新分段时沿用原发送序号和未确认的数据。

### 2.2 扩展错误队列

`IP_RECVERR` 和 `IPV6_RECVERR` 控制错误入队。`SO_ERROR` 只取走当前错误值。队列仍有消息时，`Ready::error_queue` 让 poll 继续报告错误。`MSG_ERRQUEUE` 取走一条记录，返回引用载荷、原目的地址和 `sock_extended_err`。本地拒绝过大的报文使用本地错误来源，不伪造远端地址。

### 2.3 回显套接字

`ping_group_range` 在每个网络空间中独立保存。创建 ICMP 数据报套接字时检查有效组和附加组，空范围拒绝访问。发送时 `Kind::Ping` 使用本地端口作为标识并重算校验和，接收时只向匹配的套接字投递回显应答。原始套接字的权限仍按所属用户空间的 `CAP_NET_RAW` 检查。
