---
sidebar_position: 9
sidebar_label: "配置参考"
---

# 配置参考

先区分协议核的资源上限与设备配置。修改一个 `Stack` 的默认值会影响使用默认配置创建的每个分片。

## 1. 配置边界

`ax-net/src/lib.rs` 的 `Config::default` 设定 MTU 为 1500、套接字数为 4096、队列容量为 1024、重组项数为 32。独立运行时，回环路径初始沿用配置的 MTU。TGOSKits 的 `namespace::stack` 另传种子、初始化时间，并按照 [Linux 回环设备的默认值](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/loopback.c#L205) 将每个网络空间的 `lo` 设为 65536 字节。

修改回环 MTU 需要目标网络空间的网络管理权限。`SIOCSIFMTU` 接受零至 `INT_MAX` 的值，负值返回 `EINVAL`。`NetworkNamespace::set_interface_mtu` 把修改应用到本空间各分片，清除旧的回环路径缓存。降低 MTU 且新值至少为 68 字节时，`Stack::set_loopback_mtu` 重新划分 TCP 在途数据的分段。接口的 MTU 保留配置值。路径 MTU 还受报文长度字段限制。IPv4 的总长度最多为 65535 字节，IPv6 的有效载荷最多为 65535 字节，加上固定首部为 65575 字节。因此默认回环接口上的 `IP_MTU` 为 65535，`IPV6_MTU` 为 65536。TUN 和 TAP 当前允许的 MTU 为 68 至 1500 字节。

设置成功后还应检查地址和路由。回环 MTU 低于 1280 字节时，运行时停用 IPv6 回环地址。低于 68 字节时还会移除 IPv4 地址，此前已连接的 UDP 套接字向该 IPv4 回环地址发送也会收到 `ENETUNREACH`。仅调大 MTU 不会恢复默认地址。恢复到足够大的值后，需要将接口置为关闭再重新启用。可对照 Linux 7.4 的[设备校验](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/core/dev.c#L10135)、[IPv4 地址处理](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv4/devinet.c#L1587-L1639)和[IPv6 地址处理](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/ipv6/addrconf.c#L3712)。

### 1.1 功能选择

`ax-net/Cargo.toml` 默认选择 `full`。其中 `dhcpv4` 引入 IPv4、UDP 和 `edge-dhcp`，`dns` 引入 UDP 和 `domain`。`smp` 为多个监听副本提供共享容量，关闭后单栈直接检查自己的子连接数。`offload` 控制接收批次中的 TCP 聚合。两者都会启用 TCP。只用 IPv4 和 UDP 的事件循环不需要这两个特性。

`ax-net-runtime` 启用 `socket`，让 `Options` 携带收发超时、关闭等待和接收附加信息等主机策略。TCP 被动打开时先按 SYN 确定接口和握手参数。最后一个 ACK 校验通过后，协议核为子连接保存当时的监听选项，再处理同一报文里的数据。此后修改监听端的选项，只影响后续完成握手的连接。`accept` 和 `accept4` 都从队列取出已独立的子连接。无需套接字接口的设备可以关闭 `socket`，省去每个端点的这部分状态。

裸机裁剪以 `ax-net` 协议核为单位。以直接收发 IPv4 数据报的设备为例，关闭默认特性后选择 `ipv4,udp`，输入应为已去掉链路层头部并确认发往本机的 IP 包。需要二层以太网处理时再启用 `ethernet`，需要分片重组时另选 `fragmentation`。这些功能开关不提供 Starry 的文件描述符、网络命名空间或 `io_uring`。

协议核使用 `no_std` 和 `alloc`。目标需支持指针宽度原子操作，并由调用方提供堆、单调毫秒时钟、设备和等待机制。默认的 `fragment_bytes`、`output_bytes` 和 `socket_buffer_bytes` 分别为 2、4 和 16 MiB，最后一项限制单个套接字的单向缓冲区。这些是上限，不能相加当作实际堆占用。还应为挂起请求的缓冲区和队列节点留出空间。有关定时推进、发送槽和 TCP 种子，参见[裸机事件循环](./api.md#2-裸机事件循环)。

<a id="23-接口匹配"></a>

### 1.2 接口匹配

运行时的 `NetworkConfig` 通过 `InterfaceMatcher` 按探测顺序、MAC 或驱动名匹配设备。多张同型号网卡可能共享驱动名。需要稳定选中其中一张时，可用 `ByMac`。

### 1.3 IPv6 地址何时可用

通过 `RTM_NEWADDR` 给支持邻居发现的多播接口添加地址时，工作线程先发出源地址为 `::` 的邻居请求。地址在等待期间带有 `IFA_F_TENTATIVE`，不会被选为源地址，显式绑定也会返回 `EADDRNOTAVAIL`。探测发出一秒后仍未发现冲突，工作线程才发布地址。发现重复时，永久地址保留待定标志，并增加 `IFA_F_DADFAILED`。可以通过 `RTM_GETADDR` 检查这两种结果。

需要跳过探测时，调用方可指定 `IFA_F_NODAD`。同时提供 `IFA_FLAGS` 属性和 `ifaddrmsg.ifa_flags` 字段时，前者优先。内核直接调用 `NetworkNamespace::add_ipv6_address` 会跳过探测。要等待探测结果，调用 `configure_ipv6_address` 时把 `no_dad` 设为 `false`。

### 1.4 名称解析

`NetworkConfig::default_dns_servers` 和接口的 `dns_servers` 都接受 IPv4 与 IPv6 服务器。服务器的地址族只决定查询如何送达。通过 IPv6 服务器也可以查询 A 记录。

`dns_query_for` 可以限定结果的地址族。未指定时，解析器先发出 A 和 AAAA 查询，按事务编号和问题匹配响应。答案按 IPv4、IPv6 的顺序返回。有效的空答案结束该项查询。丢包时仅重试未完成的查询，最多两轮。若 UDP 响应带有截断标志，解析器向同一服务器发起 TCP 查询。所有步骤共用一个截止时间，默认五秒。截止时若已有一类地址可用，调用者仍能收到它。
