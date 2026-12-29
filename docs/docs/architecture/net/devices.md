---
sidebar_position: 5
sidebar_label: "多设备实现"
---

# 多设备实现

设备能力取决于具体硬件和协商结果。检查发送路径时应同时看驱动声明的能力和实际提交的 `TxSubmitOptions`。

## 1. 驱动适配

`drivers/ax-driver/src` 的网卡适配负责协商功能、分配中断并把设备交给[队列运行时](./queue-napi-runtime.md)。

### 1.1 VirtIO 发送

`virtio/net.rs` 仅在协商到 `FEATURE_CSUM` 时保留 `FEATURE_HOST_TSO4` 和 `FEATURE_HOST_TSO6`。每条在途发送链占用独立的一致性 DMA 头部槽位，`header_slots` 记录映射，允许乱序完成。能力声明本身无法证明某次传输使用了卸载。

### 1.2 RTL8125 中断

`net/realtek.rs` 对 RTL8125B 修订号 `0x05` 尝试分配 22 个 MSI-X 表项，只发布 RX 0/1、TX 16/18 和链路 21，启用两对 RSS 队列。`PciIrqLease` 分配失败时退回单队列 INTx。分配成功后缺少中断源或 RSS 配置失败则返回探测错误。

### 1.3 非对称队列

默认的 RTL8125B 配置提供两条接收队列和两条发送队列。`ax-driver/rtl8125-single-tx` 保留两条接收队列，仅启用一条发送队列。`rd-net` 按实际存在的方向准备 DMA 资源。硬件无法接受聚合发送时，路由器仍保有原始 MSS 报文，可以逐包提交。
