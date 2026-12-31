---
sidebar_position: 4
sidebar_label: "Socket 系统"
---

# Socket 系统

`ax-net-runtime/src/inet.rs` 用 `Inet` 实现 TCP、UDP 和原始 IP 套接字。`new_in` 在创建时保存命名空间和地址族。接受连接的子套接字沿用监听端的地址族。绑定后通过分片编号和 `SocketId` 查找协议状态。

原始 IP 套接字在创建成功前就按协议号登记到分片零。即使应用还没调用 `bind`、`poll` 或 `recv`，符合条件的报文也能入队。后续 `bind` 只改本地地址过滤条件，保留原来的接收队列。用 `getsockname` 查询时，端口字段给出协议号，不占用 TCP 或 UDP 端口。

Starry 从 `socket` 的 `domain` 选择地址族。ArceOS 的 POSIX 入口也接受 `AF_INET` 和 `AF_INET6`，Rust 入口在尝试每个候选地址时分别创建套接字。返回地址时，调用方给出的长度只限制可以复制多少字节，输出长度仍为完整的地址大小。这样，调用方只给出两个字节也能读取地址族并为第二次查询分配空间。

## 1. 同步请求

一次非阻塞尝试必须明确告知调用者是否产生了结果，否则上层重试可能造成重复发送或消费。

### 1.1 等待与重试

`start_connect` 把 `Request::Connect` 交给所属分片。握手挂起时保存令牌，`drive` 收集完成，`connect_status` 领取结果。进程仅通过 epoll 等待时也能释放协议核里的请求槽。最后关闭套接字时会撤回尚未完成的连接或丢弃已完成的结果。

`Inet` 通过 `Stack::try_submit` 尝试接受连接，通过 `try_send` 和 `try_recv` 尝试收发。暂不可用时调用方保留操作和缓冲区。阻塞调用与 Future 通过 `poll_socket_io` 在登记之后重新检查，io_uring 则由环保存仍需推进的操作。

ArceOS 的 POSIX 与原生 Rust 调用共用 `ax_net_runtime::blocking`。同步调用沿用同一个 Future 完成登记和重试，超时覆盖整个等待过程。`MSG_DONTWAIT` 只改变这一次操作，`MSG_PEEK` 允许查看数据报后再接收它。Starry 仍可为同一个就绪协议选择可中断的等待方式。

读端关闭与连接终止有独立的就绪位。调用 `shutdown(SHUT_RD)` 或按序收到 TCP FIN 后，`Ready::read_closed` 使等待者收到 `EPOLLRDHUP` 和可读通知。读写两个方向都已关闭或传输终止时，`Ready::closed` 才触发 `EPOLLHUP`。发送缓冲区暂时满了只影响可写性。写端关闭后，写操作可以立即返回错误，因此仍报告可写。对应的 Linux 实现在 [tcp_poll](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/tcp.c#L581) 和 [datagram_poll](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/core/datagram.c#L957)。可在已有的 LTP 批次中单独运行 `cargo xtask starry test qemu --arch x86_64 -c qemu/system/ltp-syscalls/epoll_wait05` 验证本地关闭读端的行为。

多次接收要区分有效载荷与写入结果。`IORING_OP_RECV` 收到零长度数据报或流的 EOF 时结束请求，结果为零，所选缓冲区留给下一个请求。`IORING_OP_RECVMSG` 还会把 `io_uring_recvmsg_out` 写入选定的缓冲区，因此即使载荷为空，完成项也包含缓冲区编号和结果头的长度。接收或接受连接已经成功而完成队列已满时，把实际结果交给溢出队列，清除 `IORING_CQE_F_MORE`，避免重复消费。参见 Linux v7.4 的 [多次接收完成](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/net.c#L921-L959) 和 [接收缓冲区回收](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/io_uring/net.c#L1307-L1325)。

### 1.2 接收提交

`Inet::try_recv` 先用 `Stack::peek` 预读，再释放分片锁并写入调用方提供的缓冲区。写入失败时不调用 `consume`。成功后，普通 TCP 读取按实际写入长度消费，数据报按报文移除，`MSG_PEEK` 保留队首。带 `MSG_OOB` 的接收返回 `OperationNotSupported`。

Starry 的 `Socket::recv_to_user` 先提供内核暂存区，待运行时返回后再复制到用户地址。因此，最后一步用户复制失败时，协议栈可能已经消费了数据。

### 1.3 管道拼接

管道向 TCP 或 UDP 套接字执行 `splice` 时，`Pipe::splice_with` 每批最多取 16 个页区间。它用 `ax_net_buffer::Packet` 保存页引用和起止位置，只从管道消费套接字已经接受的字节。管道继续写入共享的尾页时先复制，避免改写已交给套接字的数据。

`SPLICE_F_NONBLOCK` 约束管道一侧，套接字一侧仍遵循自身的非阻塞设置。套接字暂不可写时，`Socket::splice_from_pipe` 先释放管道锁再等待。已经传出部分数据时，返回实际字节数。可对照 Linux 7.4 的[管道到套接字路径](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/fs/splice.c#L722-L841)。

UDP 的 `SPLICE_F_MORE` 与普通发送的 `MSG_MORE` 可以合用。`UdpCork` 保留先前的目的地址和数据，直到一次不带追加标志的发送将它们组成一个数据报。重试时只退回本次追加的部分。TCP 的 `send_tcp_packet` 把已接受的页区间放入发送队列。队列已有 1024 个分片时，新数据改为复制追加以限制元数据开销。两条路径在组装线包时仍可能复制数据。

### 1.4 最后关闭

`SO_LINGER` 作用于套接字的最后一个引用。只关闭一个重复描述符不会提前结束连接。`setsockopt` 要求完整的 `struct linger`，将非零开关归一为 1。关闭开关时保留原有秒数。`getsockopt` 按调用者提供的长度返回可容纳的前缀。接受连接时继承监听套接字的设置。

对已连接的 TCP 流，启用选项后有两种关闭方式。

| 秒数 | 最后释放时的行为 |
| --- | --- |
| 零 | `Stack::abort_tcp` 尝试发送复位，对端可观察到 `ECONNRESET`。已经执行 `shutdown(SHUT_WR)` 时保留有序关闭 |
| 正值 | `Inet::wait_for_fin` 发起关闭，在分片锁外等待数据和 FIN 得到确认或期限到达。设置 `O_NONBLOCK` 也适用 |

退出中的任务或内核工作线程释放最后文件引用时，Starry 跳过正值等待。负秒数没有模拟 Linux 按时钟节拍进行的饱和换算。应用应使用非负秒数。相关依据为 Linux 7.4 的[选项处理](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/core/sock.c#L1405-L1425)、[退出路径](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/af_inet.c#L440-L443)和[TCP 关闭](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/tcp.c#L3206-L3243)。

### 1.5 快速确认

`TCP_QUICKACK` 读取的是当前交互模式的反值。设置为零时允许等待应用回复并捎带确认，非零时退出这一模式。已建立连接或收到对端半关闭时，若已有待发确认，就按[读取完成时的检查](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/tcp.c#L1575-L1625)判断队列和窗口是否允许立即确认。只有走过这一分支，偶数参数才会恢复交互模式。连接过程和后续数据交换都可能改变读回值，详见 [__tcp_sock_set_quickack](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/tcp.c#L3707-L3722)。

### 1.6 本地报文与虚拟机连接

Unix 数据报、有序分组和 Netlink 的单条发送上限为读回的 `SO_SNDBUF` 减去 32 字节，超过时返回 `EMSGSIZE`。Unix 记录占用发送方额度，`MSG_PEEK` 保留记录和额度，消费后通知等待发送者。对应实现见 [unix_dgram_sendmsg](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/unix/af_unix.c#L2146-L2151) 与 [netlink_sendmsg](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L1886-L1904)。

VSOCK 握手时收到[对端复位](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/vmw_vsock/virtio_transport_common.c#L1476-L1505)，阻塞连接直接返回 `ECONNRESET`。非阻塞连接先返回 `EINPROGRESS`，完成时报告可写与错误，首次读取 `SO_ERROR` 取得复位原因，后续读取返回零。

## 2. 数据报与错误

`Stack` 将正常接收队列和扩展错误队列分开保存。应用可以在有数据可读的同时收到 `POLLERR`。

### 2.1 路径信息

`quoted_flow` 从 ICMP 引用的内层首片取得原始四元组。收包分片检查外层校验和与套接字匹配关系，TCP 还要检查被引用的序号仍在发送窗口中。`path_mtu` 按源和目的地址缓存较小的 MTU，十分钟后恢复到配置值。TCP 重新分段时沿用原发送序号和未确认的数据。

### 2.2 扩展错误队列

`IP_RECVERR` 和 `IPV6_RECVERR` 控制错误入队。`SO_ERROR` 只取走当前错误值。队列仍有消息时，`Ready::error_queue` 让 poll 继续报告错误。`MSG_ERRQUEUE` 取走一条记录，返回引用载荷、原目的地址和 `sock_extended_err`。本地拒绝过大的报文使用本地错误来源，不伪造远端地址。

### 2.3 回显套接字

`ping_group_range` 在每个网络空间中独立保存。创建 ICMP 数据报套接字时检查有效组和附加组，空范围拒绝访问。发送时 `Kind::Ping` 使用本地端口作为标识并重算校验和，接收时只向匹配的套接字投递回显应答。原始套接字的权限仍按所属用户空间的 `CAP_NET_RAW` 检查。

### 2.4 数据报半关闭

UDP 的 `shutdown` 同时影响收发和就绪通知。未连接时调用返回 `ENOTCONN`，但 `Inet::shutdown` 仍记住所关闭的方向，稍后绑定时也会应用该状态。调用本身不会自动绑定端口。

`SHUT_RD` 保留队列中的数据报，之后到达的匹配数据报仍可读取。队列为空时，阻塞接收返回零，非阻塞接收返回 `EAGAIN`。因此 `POLLIN` 并不保证有一份数据报。`SHUT_WR` 后发送返回 `EPIPE`，两个方向都关闭才报告 `POLLHUP`。对应 Linux 7.4 的[关闭处理](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/af_inet.c#L899)和[UDP 接收](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/udp.c#L2035)。
