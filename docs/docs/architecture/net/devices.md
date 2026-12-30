---
sidebar_position: 5
sidebar_label: "多设备实现"
---

# 多设备实现

设备能力取决于具体硬件和协商结果。检查发送路径时应同时看驱动声明的能力和实际提交的 `TxSubmitOptions`。

## 1. 驱动适配

`drivers/ax-driver/src` 的网卡适配负责协商功能、分配中断并把设备交给[队列运行时](./queue-napi-runtime.md)。

### 1.1 VirtIO 队列与传输

`drivers/net/virtio-net` 负责网卡协议。接收、发送和控制三个方向复用 `ax-virtio-queue` 的分离式队列。PCI 网卡和声卡共用 `ax-virtio-pci`，MMIO 使用 `virtio-drivers` 的传输实现。板级代码提供设备对应的 DMA 域、中断资源与 CPU 数量。

[virtio-spec](https://docs.rs/virtio-spec/0.5.0/virtio_spec/) 定义了分离式队列的描述符、可用环和已用环，也定义了网卡包头、特性位与控制命令。直接描述符和间接表使用同一份编码。驱动在 CPU 端只保留空闲链、提交边界和槽位角色，回收时无需信任设备可见的地址和长度。队列内存仍由设备自己的 DMA 域分配，复位确认前不会交还给系统。

网卡、VSOCK、块设备和 GPU 使用同一个队列实现。它接收每台设备的 `DeviceDma`，并把可在中断中访问的几个状态字与轮询线程独占的描述符表分开。[virtio-drivers 0.13 的 Hal](https://docs.rs/virtio-drivers/0.13.0/virtio_drivers/trait.Hal.html) 通过静态方法分配队列内存，无法直接传入这个设备对象。[rust-vmm 的 virtio-queue](https://github.com/rust-vmm/vm-virtio/blob/main/virtio-queue/README.md) 用于设备模拟端。

现代设备同时提供 `VIRTIO_NET_F_MQ` 与 `VIRTIO_NET_F_CTRL_VQ` 时，驱动读取 `max_virtqueue_pairs`，在设备上限和 CPU 数量中取较小值。第 `i` 对的收发队列编号分别是 `2i` 和 `2i + 1`。控制队列编号固定为设备上限的两倍。只协商一对时无需发送切换命令，传统 MMIO 也走单队列路径。

多队列设备启动时提交一次 [VirtIO 1.3 的队列对设置命令](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html)。完成项必须返回一个值为零的状态字节。设备拒绝、长度错误或一秒内没有应答均使启动失败。超时本身没有撤销设备对 DMA 的访问权，释放前仍需确认复位。

`ax-driver` 为每对队列分别建立轮询组。PCI 探测先为每对队列保留一个 MSI-X 向量，在启用队列前写入并读回映射，完成中断注册后解除屏蔽。无法分配时保留多对队列，共享 INTx 中断。PCI 通知地址在探测时解析，提交描述符后无需再次选择队列。

仅在协商到 `VIRTIO_NET_F_CSUM` 时保留 `VIRTIO_NET_F_HOST_TSO4` 和 `VIRTIO_NET_F_HOST_TSO6`。每条在途发送链占用独立的一致性 DMA 头部槽位，`header_slots` 记录映射，允许乱序完成。能力声明本身无法证明某次传输使用了卸载。

`ax-virtio-vsock` 使用 [virtio-spec 的套接字头](https://docs.rs/virtio-spec/0.5.0/virtio_spec/vsock/index.html)，分别管理接收、发送和事件队列。连接状态与对端剩余接收额度由一个工作线程维护。只有发送队列和对端窗口都有空间时，套接字才可写。对端关闭发送方向后，应用先读完已到达的数据再收到 EOF。连接关闭后的复位应答仍消耗一次轮询预算，驱动不会再回送复位。

网卡和 VSOCK 的平台适配共用 `RegisterGate`。每台设备有独立的寄存器访问保护，硬中断只尝试一次。中断确认、队列通知和设备复位需要访问寄存器，报文复制、协议处理与分配内存都在保护范围之外。

### 1.2 RTL8125 中断

`net/realtek.rs` 对 RTL8125B 修订号 `0x05` 尝试分配 22 个 MSI-X 表项，只发布 RX 0/1、TX 16/18 和链路 21，启用两对 RSS 队列。`PciIrqLease` 分配失败时退回单队列 INTx。分配成功后缺少中断源或 RSS 配置失败则返回探测错误。

RTL8125B 发送普通 IPv6 TCP 和 UDP 报文时，驱动先填入包含传输层长度的伪首部和。硬件从这个值继续计算，漏掉它会让对端丢弃连接请求和数据报。TCP 握手包也经过这条路径。

发送 TCP 超长报文时，IPv4 使用 Giant Send v2 描述符的第 26 位，IPv6 使用第 25 位。两者都写入 TCP 头部偏移和 MSS。IPv6 还要把负载长度置零，以源地址、目标地址和协议号计算校验和种子，设备按每个分段的实际长度补全校验和。驱动先检查整帧，拒绝时保留原始报文。参考 Linux v7.4 的 [r8169 发送路径](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/ethernet/realtek/r8169_main.c#L4994) 和 [IPv6 校验和准备](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/include/net/ip6_checksum.h#L65)。

### 1.3 非对称队列

默认的 RTL8125B 配置提供两条接收队列和两条发送队列。`ax-driver/rtl8125-single-tx` 保留两条接收队列，仅启用一条发送队列。`rd-net` 按实际存在的方向准备 DMA 资源。硬件无法接受聚合发送时，路由器仍保有原始 MSS 报文，可以逐包提交。
