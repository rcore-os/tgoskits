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

网卡与 VSOCK 通过 `negotiate_split` 复位并协商特性。开机探测发生在可睡眠调度之前，平台在读到非零状态后忙等 1 毫秒才再次读寄存器。这里的间隔只控制读取频率，读到零才允许写入特性。发现设备失效立即停止提交。停机时先同步中断，再请求复位并确认状态归零。以上流程不改变块设备的复位策略。

现代设备同时提供 `VIRTIO_NET_F_MQ` 与 `VIRTIO_NET_F_CTRL_VQ` 时，驱动读取 `max_virtqueue_pairs`，在设备上限和 CPU 数量中取较小值。第 `i` 对的收发队列编号分别是 `2i` 和 `2i + 1`。控制队列编号固定为设备上限的两倍。只协商一对时无需发送切换命令，传统 MMIO 也走单队列路径。

启动时只提交一次 [VirtIO 1.3 队列对设置命令](https://docs.oasis-open.org/virtio/virtio/v1.3/virtio-v1.3.html)。驱动保留命令、响应缓冲区和描述符，未完成时返回 `Pending`，执行者让出 CPU。收到长度为一字节且值为零的应答后才开放数据面。设备拒绝、错误长度或设备故障使启动失败。参考 Linux v7.4 [控制队列的提交与完成](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/virtio_net.c#L3607-L3660)。

`ax-driver` 为每对队列建立一个轮询组。PCI 先按队列对分配独立 MSI-X 向量，向量不足时尝试共享 MSI-X，再尝试 INTx。三种路由保留相同的队列数。驱动在启用队列前写入并读回向量映射，注册中断后才打开设备中断门。队列通知地址在探测时解析。参见 Linux v7.4 [PCI 中断路由选择](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/virtio/virtio_pci_common.c#L526-L551)。

仅在协商到 `VIRTIO_NET_F_CSUM` 时保留 `VIRTIO_NET_F_HOST_TSO4` 和 `VIRTIO_NET_F_HOST_TSO6`。每条在途发送链占用独立的一致性 DMA 头部槽位，`header_slots` 记录映射，允许乱序完成。能力声明本身无法证明某次传输使用了卸载。

`ax-virtio-vsock` 使用 [virtio-spec 的套接字头](https://docs.rs/virtio-spec/0.5.0/virtio_spec/vsock/index.html)，分别管理接收、发送和事件队列。连接状态与对端剩余接收额度由一个工作线程维护。只有发送队列和对端窗口都有空间时，套接字才可写。对端关闭发送方向后，应用先读完已到达的数据再收到 EOF。连接关闭后的复位应答仍消耗一次轮询预算，驱动不会再回送复位。

网卡和 VSOCK 的平台适配共用 `RegisterGate`。每台设备有独立的寄存器访问保护，硬中断只尝试一次。中断确认、队列通知和设备复位需要访问寄存器，报文复制、协议处理与分配内存都在保护范围之外。

### 1.2 RTL8125 中断

`net/realtek.rs` 为 RTL8125B 修订号 `0x05` 申请 22 个 MSI-X 表项，启用 RX 0/1、TX 16/18 和链路 21，配置两条 RSS 接收队列。向量分配失败时使用单队列 INTx，已分配却缺少中断源或设置 RSS 失败时返回错误。中断注册完成后再打开 PCI 总线主控。停机时先关闭接收入口，等待 FIFO 排空并复位。时序参照 Linux v7.4 [r8169 的停机与清理](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/ethernet/realtek/r8169_main.c#L4775-L4806)。本项目的 RTL8125B 多队列映射另经 Orange Pi 5 Plus 验证。

RTL8125B 发送普通 IPv6 TCP 和 UDP 报文时，驱动先填入包含传输层长度的伪首部和。硬件从这个值继续计算，漏掉它会让对端丢弃连接请求和数据报。TCP 握手包也经过这条路径。

发送 TCP 超长报文时，IPv4 使用 Giant Send v2 描述符的第 26 位，IPv6 使用第 25 位。两者都写入 TCP 头部偏移和 MSS。IPv6 还要把负载长度置零，以源地址、目标地址和协议号计算校验和种子，设备按每个分段的实际长度补全校验和。驱动先检查整帧，拒绝时保留原始报文。参考 Linux v7.4 的 [r8169 发送路径](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/drivers/net/ethernet/realtek/r8169_main.c#L4994) 和 [IPv6 校验和准备](https://github.com/torvalds/linux/blob/87b69755cfd30f028f8f8822a7f1ea88036f7d88/include/net/ip6_checksum.h#L65)。

### 1.3 非对称队列

默认的 RTL8125B 配置提供两条接收队列和两条发送队列。`ax-driver/rtl8125-single-tx` 保留两条接收队列，仅启用一条发送队列。`rd-net` 按实际存在的方向准备 DMA 资源。硬件无法接受聚合发送时，路由器仍保有原始 MSS 报文，可以逐包提交。
