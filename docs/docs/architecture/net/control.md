---
sidebar_position: 3
sidebar_label: "控制面"
---

# 控制面

同名接口可以出现在不同网络命名空间。查询和修改前先选定 `NetworkNamespace`，避免把另一个空间的接口编号交给当前路由表。

## 1. 接口与路由

`InterfaceId` 兼作 Linux ifindex。接口名可以更改，`DeviceBinding` 用稳定编号标识绑定设备。

### 1.1 地址变更

`set_interface_ipv4` 和 `remove_interface_ipv4` 根据接口编号把命令交给所属工作线程。调用者等待自己的回复，工作线程在更新设备和路由后返回结果。失败会传回原始错误，成功后可以用 `ipv4_config` 回读指定接口。

`add_ipv6_address` 和 `del_ipv6_address` 一次更新静态地址及其直连前缀。`ipv6_addresses` 还列出已生效的自动配置地址。网关路由的首选源字段不授予地址所有权。邻居请求经校验后，只有目标属于该接口时才应答。撤销地址后必须重选依赖它的源地址，找不到同一接口、同一作用域的替代地址时撤掉相应路由。

### 1.2 出站选择

`add_route`、`del_route` 修改 IPv4 路由。`add_ipv6_route`、`del_ipv6_route` 接受 IPv6 前缀、可选网关和优先级。发送时 `select_route_for_source` 按目的地址选最长前缀，检查源地址是否属于出接口，再把报文和下一跳交给该接口的工作线程。

`routes` 返回网络前缀形式的路由表，`lookup_route` 按目的地址和可选的出口查询单条结果。Starry 的 `RTM_GETROUTE` 区分这两种请求，单条查询返回选定的出口、首选源地址和可选网关。当前只处理单表单播路由，查询中接受 UID，不按 UID 选择策略表。诊断 IPv4 邻居可另查 `arp_entries`。

### 1.3 链路删除与请求确认

Starry 按 Linux v7.4 的 [rtnl_dellink](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/core/rtnetlink.c#L3695-L3746) 选择接口。`RTM_DELLINK` 优先使用正的接口编号，其次使用 `IFLA_IFNAME`。缺少选择条件返回 `EINVAL`，找不到接口返回 `ENODEV`。当前支持删除本网络命名空间里的 TUN 和 TAP，未开放物理网卡、设备组或跨命名空间删除。

工作线程先注销旧设备并唤醒原队列的读取者，再允许新设备使用同一名称。与 [tun_ring_recv](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/tun.c#L2319-L2354) 一致，已经进入等待的读取返回 `EFAULT`，删除后重新发起的读取返回 `EBADFD`。删除后，原文件的写入和向量写入也返回 `EBADFD`。一次向量写入的各段拼成一个报文。原文件可以重新挂接，早先的读取不会转到新队列。

一次 Netlink 发送可以包含多条请求。Starry 按 [netlink_rcv_skb 与 netlink_ack](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L2512-L2600) 逐条处理，以四字节对齐进入下一条。只有请求交给协议处理器。要求确认时，成功确认仅带原消息头。出错时默认附带原请求，开启 `NETLINK_CAP_ACK` 后也只带消息头。两种只带头部的确认都设置 `NLM_F_CAPPED`，保留头部记载的原始长度。

### 1.4 Netlink 端口与投递

每个网络命名空间按协议和端口号登记套接字。显式绑定和首次发送共用这张表。自动绑定先尝试进程号，冲突时按 [netlink_autobind](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L798-L842) 在小于 −4096 的负数区间选取起点。只加入组不会分配端口。组播排除发送者和单播目标，目标为零时也排除尚未绑定的订阅者。可对照 [do_one_broadcast](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L1440-L1462)。

用户向用户发送设备事件时，接收队列按报文长度和队列项占用计费。空队列可接收一条超过接收额度的报文。后续空间不足时，非阻塞发送返回 `EAGAIN`，阻塞发送等待可用空间。按 [netlink_unicast](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L1351-L1393) 的流程，发送者每次唤醒后都重新查询目的端口。接收者已关闭且端口未重新绑定时返回 `ECONNREFUSED`。单独上调 `SO_RCVBUF` 不通知等待者。[接收操作](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/net/netlink/af_netlink.c#L2005-L2019)会通知等待者，`MSG_PEEK` 触发复查但保留原报文和额度。这里只对齐可观察的队列行为，Starry 的报文开销与 Linux 的 `skb->truesize` 不同。组播和内核回复使用尽力投递，未实现拥塞通知和分段续传。

## 2. 独立运行的主机

`ax_net::route` 和 `ax_net::neighbor` 不依赖内核调度器。裸机和内核运行时可以用相同的路由表与邻居状态机。

### 2.1 路由更新

`RouteTable::with_limit` 预留固定数量的规则。查找依次比较最长前缀、较小的度量和插入顺序。替换地址或自动配置路由前先核对所需槽位，容量不足时旧配置保持可用。

### 2.2 邻居解析

每个逻辑接口持有一份 `neighbor::Cache`。当队首数据缺少目标 MAC，`resolve` 通过回调提交 ARP 或邻居请求。提交失败不消耗探测次数。`ingress` 校验应答并更新可达时限。单个缓存按 IP 区分邻居，同一地址在不同 VLAN 上复用时需要分别创建逻辑接口与缓存。
