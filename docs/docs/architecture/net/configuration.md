---
sidebar_position: 9
sidebar_label: "配置参考"
---

# 配置参考

先区分协议核的资源上限与设备配置。修改一个 `Stack` 的默认值会影响使用默认配置创建的每个分片。

## 1. 配置边界

`ax-net/src/lib.rs` 的 `Config::default` 设定 MTU 为 1500、套接字数为 4096、队列容量为 1024、重组项数为 32。运行时的 `namespace::stack` 另传种子并初始化时间。

### 1.1 功能选择

`ax-net/Cargo.toml` 默认选择 `full`。其中 `dhcpv4` 引入 IPv4、UDP 和 `edge-dhcp`，`dns` 引入 UDP 和 `domain`。`smp` 为多个监听副本提供共享容量，关闭后单栈直接检查自己的子连接数。`offload` 控制接收批次中的 TCP 聚合。两者都会启用 TCP。只用 IPv4 和 UDP 的事件循环不需要这两个特性。

<a id="23-接口匹配"></a>

### 1.2 接口匹配

运行时的 `NetworkConfig` 通过 `InterfaceMatcher` 按探测顺序、MAC 或驱动名匹配设备。多张同型号网卡可能共享驱动名。需要稳定选中其中一张时，可用 `ByMac`。
