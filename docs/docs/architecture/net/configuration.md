---
sidebar_position: 9
sidebar_label: "配置参考"
---

# 配置参考

先区分协议核的资源上限与设备配置。修改一个 `Stack` 的默认值会影响使用默认配置创建的每个分片。

## 1. 配置边界

`ax-net/src/lib.rs` 的 `Config::default` 设定 MTU 为 1500、套接字数为 4096、队列容量为 1024、重组项数为 32。独立运行时，回环路径初始沿用配置的 MTU。TGOSKits 的 `namespace::stack` 另传种子、初始化时间，并按照 [Linux 回环设备的默认值](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/loopback.c#L205) 将每个网络空间的 `lo` 设为 65536 字节。

通过 `SIOCSIFMTU` 或路由 Netlink 修改回环 MTU 时，运行时会更新本空间各分片，清掉旧的回环路径缓存，在上限降低时重新划分 TCP 在途数据的分段。已连接的 UDP 套接字通过 `IP_MTU` 读取当前上限。回环设备支持 68 至 65536 字节，TUN 和 TAP 的队列仍受 1500 字节帧缓冲区限制。IPv4 报文还受 16 位总长度字段限制。

### 1.1 功能选择

`ax-net/Cargo.toml` 默认选择 `full`。其中 `dhcpv4` 引入 IPv4、UDP 和 `edge-dhcp`，`dns` 引入 UDP 和 `domain`。`smp` 为多个监听副本提供共享容量，关闭后单栈直接检查自己的子连接数。`offload` 控制接收批次中的 TCP 聚合。两者都会启用 TCP。只用 IPv4 和 UDP 的事件循环不需要这两个特性。

<a id="23-接口匹配"></a>

### 1.2 接口匹配

运行时的 `NetworkConfig` 通过 `InterfaceMatcher` 按探测顺序、MAC 或驱动名匹配设备。多张同型号网卡可能共享驱动名。需要稳定选中其中一张时，可用 `ByMac`。
