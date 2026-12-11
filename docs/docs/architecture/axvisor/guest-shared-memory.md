---
sidebar_position: 8
sidebar_label: "客户机共享内存通信"
---

# Axvisor 客户机共享内存通信

本文说明 Axvisor 客户机共享内存通信的实现方式、组成部件和一次通信的过程。文中以同一 Axvisor 宿主上的客户机 A 和 B 为例，说明各端的写入权限、接收端识别可读数据的依据，以及通知与回收机制。

本文详述 [Axvisor 架构概览](./overview.md) 中的 VM 间共享内存机制。设备如何注册和分配资源见[模拟设备框架](./emulated-devices.md)，清单格式见[客户机配置](./guest-configuration.md)，设备访问和中断的通用路径见[设备运行时与中断](./device-runtime.md)。

## 1. 背景与基本原理

宿主将同一组物理页以不同权限映射给同组客户机，因此正常的帧与载荷访问无需由 Hypervisor 逐条转发。下文说明宿主、客户机适配层和应用的职责。

### 1.1 共享内存与访问权限

客户机不能直接使用另一台客户机的地址读取数据。采用 Hypervisor 转发时，每条消息均需经过宿主的转发路径。Axvisor 的 `ivshmem-pci` 设备将同一块宿主物理内存以不同权限映射到同组客户机，正常读取或写入帧与载荷时无需退出到 Hypervisor。

共享该内存的同宿主端点集合称为**通信组**，由 `group_id` 标识。组内每个端点占用一个以 `peer_id` 标识的**槽位**；分配给该槽位的区域称为**输出区**（`Output`）。在各输出区中，每个端点仅对本端输出区有写权限，可以读取其他端点的输出区；出站数据、入站消费进度和确认均由各端点写入本端输出区。状态表由宿主写入；如配置了公共区 Common，同组客户机均可读写该区域。

可将输出区类比为带编号的发件箱：A 将数据写入自己的输出区，B 读取 A 的输出区，并在本端输出区记录已消费的位置。该类比仅说明访问和记录方式。实际读取时，宿主无需搬移数据，B 直接读取共享页，消费进度以数值记录在内存中；同组其他端点也可读取这些输出区，读取权限并不限定于指定接收端。

### 1.2 参与者与职责

宿主通过 `IvshmemLink` 管理通信组和槽位，分配共享页，并通过 Stage-2（宿主为 VM 设置的第二阶段地址转换）强制实施访问权限；宿主还模拟 PCI 设备并投递虚拟中断。客户机适配层发现设备、按设备要求映射内存，并通过中断或轮询驱动 `axivshmem` 协议核心；协议核心负责握手和收发。应用通过适配层接口发送短记录或访问大块载荷，无需直接设置页表、操作通知寄存器或维护发送与消费进度。

## 2. 整体架构

本章说明虚拟 PCI 设备的数据、控制和通知路径，以及设备发现与共享内存映射的启用条件。PCI 设备通过 BAR（基址寄存器）描述其地址窗口；A 和 B 各枚举一个 PCI 功能，使用各自的 BAR 地址，但 BAR2 的有效区指向同一份宿主后备内存。

### 2.1 数据、控制与通知路径

**门铃**是 BAR0 上用于通知对端的写入口；**MSI-X** 是设备通过消息发出中断的机制；**虚拟 ITS** 将此类中断路由到客户机。下图中，**数据**经 BAR2 直接映射（简称直映），**控制**由设备模型处理，**通知**由宿主链路校验目标并路由，再由接收端设备记录事件、维护待决位并尝试投递中断。待决位仅表示存在尚待投递的通知；客户机在被唤醒或主动轮询时检查共享区。

```mermaid
flowchart LR
    subgraph GA ["客户机 A"]
        AA["应用 A"] --> DA["适配层 A"] --> PA["axivshmem 协议核心 A"]
    end
    subgraph HOST ["Axvisor 宿主"]
        PCI["PCI 根桥与配置分派"]
        FA["设备模型 A：IvshmemPciFunction"]
        FB["设备模型 B：IvshmemPciFunction"]
        L["共享资源层：IvshmemLinkRegistry 与 IvshmemLink"]
        SINK["接收端设备：MsixDoorbellSink 检查在线和投递条件"]
        PB0["MsixState：B 的 MSI-X 待决状态"]
        ITS["虚拟 ITS"]
        RAM["同一块 SharedBarBacking"]
        PCI --> FA
        PCI --> FB
        L -->|"管理后备内存"| RAM
        FA -->|"通知：门铃"| L
        L -->|"校验目标并路由到 B 的接收端"| SINK
        FB --- SINK
        SINK -.->|"记录事件并维护待决位"| PB0
        SINK -->|"有待决且门控允许时尝试 signal_table"| ITS
    end
    subgraph GB ["客户机 B"]
        AB["应用 B"] --> DB["适配层 B"] --> PC["axivshmem 协议核心 B"]
        WAKE["B 被中断唤醒，或主动轮询"]
        WAKE -->|"检查事件与共享区"| DB
    end
    DA -->|"控制：PCI 配置"| PCI
    DB -->|"控制：PCI 配置"| PCI
    DA -->|"控制：BAR0 和 BAR1"| FA
    DB -->|"控制：BAR0 和 BAR1"| FB
    PA <-->|"数据：BAR2 直映，不退出到 Hypervisor"| RAM
    PC <-->|"数据：BAR2 直映，不退出到 Hypervisor"| RAM
    ITS -.->|"若中断使 B 唤醒"| WAKE
```

图示通知方向为 A 到 B，反向通知的处理过程相同，发送端与接收端互换。宿主通过设备图规划 PCI 地址和中断等资源：`IvshmemPciModel::requirements()` 申报资源需求，`build()` 接入 `IvshmemPciFunction`。`DirectPlanManager` 负责安装或更新直映；图中的数据路径仅在直映安装后可用。各窗口的职责如下：

- **BAR0：设备控制**。模拟状态与事件寄存器，用于读取本端身份和布局参数、写入门铃及确认事件。
- **BAR1：中断配置与待决状态**。模拟 MSI-X 表与待决位数组（PBA），当前支持一个向量。
- **BAR2：共享数据**。有效区通过 Stage-2 直映，包含状态表、各端输出区和可选 Common。

### 2.2 分层职责

下表列出应用所依赖的四层实现。前两层位于宿主，后两层位于客户机。代际是区分当前实例与旧实例的编号。设备可访问而应用尚不能通信时，需要进一步检查客户机协议和适配层；枚举成功不等同于通信就绪。

| 层 | 职责与实现入口 |
| --- | --- |
| 宿主共享资源 | `IvshmemLinkRegistry` 按组管理链路，`IvshmemLink` 管理槽位、共享内存和代际。[链路实现](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/link.rs) |
| 虚拟 PCI 设备 | `IvshmemPciModel` 申报 PCI 功能、BAR 和消息中断资源；`IvshmemPciFunction` 接入寄存器、直映和通知。[设备模型](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/configured/devices/ivshmem_pci.rs) |
| 客户机协议 | `axivshmem` 管理握手、消息环和载荷确认，不负责 PCI 枚举或操作系统中断接线。[协议核心](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/mod.rs) |
| 客户机适配 | 驱动与操作系统适配层验证设备、映射窗口、处理中断或轮询，向应用提供 Rust 接口或[公共 C ABI](https://github.com/rcore-os/tgoskits/blob/dev/apps/common/ivshmem/include/ivshmem.h)。 |

当前 Axvisor 的设备接入依赖 AArch64 提供的 PCI 根桥与虚拟 ITS。轮询不依赖 MSI-X 唤醒应用，但仍需为设备规划 PCI 根桥和消息中断资源。客户机操作系统的适配范围与 Axvisor 的宿主架构范围是两个维度。

默认消息域由 [AArch64 VM 规划](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/arch/aarch64/vm_plan.rs#L34) 从 VGICv3 的 ITS 接线取得。即使 PCI 根桥可用，缺少消息域的设备图也不能实例化该端点。VGICv2 与轮询的组合不能替代所需的消息域。

### 2.3 设备发现与映射启用

端点通过 PCI 根桥枚举，不是独立的设备树 MMIO 节点。客户机应检查 PCI class `0xff0000`、revision `3` 和 vendor capability `0x09` 中的 `AXIV v2`，从能力字段获取布局参数、缓存协议和特性。`0x1af4:0x1110` 仅为兼容标识，不能据此直接绑定通用 Linux 或 QEMU ivshmem 驱动。

枚举到端点只证明 PCI 配置路径可用；要直接访问 BAR2，还需完成映射安装。

[`DirectPlanManager`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L408) 分别跟踪 BAR 地址、PCI 内存解码开关（`Command.MemorySpace`，控制是否允许访问内存地址窗口）及已安装的 Stage-2 映射计划。关闭内存解码只撤销映射，仍保留 BAR 地址。下表列出直映生命周期中的事件及其影响。

| 事件 | 对 BAR2 直映的影响 |
| --- | --- |
| `notify_bar_assignment()` | 记录绑定时的 BAR2 地址和 plan，按当前解码状态决定是否安装。 |
| `command_changed()` | MemorySpace 打开时安装当前 plan，关闭时撤销映射但保留地址。 |
| `notify_bar_relocated()` | 按 `PciBarRevision` 忽略过时通知；以 `Stage2Remap::update()` 事务替换需要更新的映射。 |
| `reset()` | 恢复上电时的 BAR plan；由复位后的 PCI Command 决定是否安装。 |
| `stop()` | 通过 `close()` 先关解码、再撤销映射。撤销失败保留 plan 记录供重试；成功才将端点置为离线。 |

BAR 重定位改变的是客户机物理地址，不改变组内 Output 的偏移。端点复位还会清除本端寄存器与 MSI-X 状态，清除本槽位的状态字并推进 epoch，不清空整个共享后备区。

## 3. 共享内存布局与访问权限

本章以最小双端配对为例说明 BAR2 布局和访问权限，再介绍多端布局、通道容量与 PCI 窗口的计算方法。

### 3.1 双端布局与权限

**示例：双端 raw 配对。** 配置 `max_peers = 2`、`message_lanes = false`，A 占用槽位 `0`，B 占用槽位 `1`。raw 配对不按远端切分输出区；每端将整个本端输出区用作单向半区。宿主 raw 模式允许 `1..=15` 个槽位；此处的客户机适配使用 `max_peers = 2` 配对。下图按相对于 BAR2 基址的地址顺序列出各区段。两台客户机的基址可以不同，各区段的相对偏移相同。

```mermaid
flowchart LR
    ST["State Table：A 和 B 都只读，宿主发布"] --> C["Common：可选，A 和 B 都可读写"]
    C --> OA["Output(0)：A 可读写，B 只读"]
    OA --> OB["Output(1)：A 只读，B 可读写"]
    OB --> R["Reserved：若有尾区，无后备、无直映"]
```

图中箭头表示地址排列顺序，不表示数据传输方向。A 在 `Output(0)` 中写入 A→B 的数据，并记录本端对 B→A 的消费进度；B 在 `Output(1)` 中执行对应操作。因此，两个方向可同时收发（全双工），无需写入对端输出区。

布局由 `IvshmemMemoryLayout` 计算，映射由 `IvshmemDirectPlan` 按访问者槽位生成。每台客户机使用本端的 BAR2 地址访问相同的宿主物理页，不能将对端的 BAR2 地址用作本端地址。`Bar2Section::allows_write()` 根据访问者确定区段是否可写。精确偏移见第 8 章。

记 `N = max_peers`（槽位数）、`C = common_size`（Common 大小）、`S = output_size`（每端输出区大小）。宿主仅为有效区 `sections_size = 0x1000 + C + N * S` 分配后备内存；PCI 窗口取覆盖有效区的最小二次幂，且不小于 `0x10000`。若访问 Reserved 尾区进入 PCI 仿真回退路径，读取返回零，写入被忽略；无直映不意味着客户机必然收到某种异常。

链路激活时以有效区大小请求 `SharedBarBacking`，由[宿主分配适配](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/host/shared_backing.rs)提供连续宿主物理页。`LinkProfile` 检查的是整个 PCI 窗口的上限：raw 为 `0x0200_0000`（`32 MiB`），lane 模式为 `0x1000_0000`（`256 MiB`），该上限不适用于单个 Output 的大小。

`peer_epoch` 是宿主用来区分同一槽位不同设备生命周期的代际编号。Release（发布）保证相关写入先于进度或状态的发布；读方通过 Acquire（获取）读到对应的发布值后，即可观察此前的写入。

写入 `BAR0.STATE` 时，设备更新本端寄存器，随后通过 `IvshmemLink::publish_state()` 以 Release 写入表项。宿主也以 Release 写发布 `peer_epoch`，再向其他在线端点发出变化通知。寄存器和状态表不是同时更新的镜像；其他客户机要以共享表项为准，并结合协议头判断会话。

输出区的粒度是单写多读：写权限限制各端点只能修改本端输出区，不提供组内读隔离。

### 3.2 多端布局与 lane 划分

**lane** 是输出区内发往一个远端的单向半区。默认的 `message_lanes` 模式允许 `3..=100` 个槽位，每个输出区为其他槽位各分配一条 lane。**示例：** 在四端组中，槽位 `1` 的输出区按远端 `0`、`2`、`3` 的顺序排列；槽位 `2` 的输出区另设一条发往 `1` 的 lane。两个方向的 lane 由各自的所属端点写入，无需另设跨端写权限。

在 lane 模式下，步长为 `output_size` 除以 `max_peers - 1` 后向下对齐到 `4 KiB` 的结果，且至少为 `8 KiB`。[`IvshmemLaneLayout`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/lanes.rs) 以相同方式定位本端和远端半区。每条 lane 的前 `0x2000` 字节用于控制头和消息环，剩余空间用于共享载荷窗口。

[`IvshmemLaneLayout::lane_range()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/lanes.rs#L167) 对每个所有者单独编号：目标槽位小于所有者时，目标号就是半区索引；目标号较大时减一；本端本身没有 lane。对齐后 Output 末尾可能存在未分配给 lane 的空间。该空间属于 Output，不同于 BAR2 无后备内存的 Reserved 尾区。

### 3.3 容量与窗口计算

宿主仅为 `sections_size = 0x1000 + C + N * S` 分配内存；`bar2_size = max(0x10000, next_power_of_two(sections_size))` 为 PCI 窗口大小。两者的差值是 Reserved 尾区大小，不属于可用空间。

**示例：最小双端配对。** 半区由控制头、消息环及可选的共享载荷窗口组成。控制头和消息环合计 `256 B + 31 × 256 B = 0x2000` 字节（`8 KiB`）。示例中每端输出区恰为 `8 KiB`，因此可以收发短记录，但共享载荷窗口大小为零。

无 Common 时，双端配对需要 `4 + 2 × 8 = 20 KiB`（`0x5000`）宿主后备内存。向上取二次幂得到 `32 KiB`，仍小于最小 PCI 窗口，因此 BAR2 窗口为 `64 KiB`（`0x10000`）。第 6 章使用此配置演示短记录收发。

**示例：四端布局。** 每端输出区为 `96 KiB`（`0x18000`）。下表按远端数量计算 lane 大小，再计算组的后备内存和 PCI 窗口。

| 项目 | 推导 |
| --- | --- |
| 每个 Output 的 lane 数 | `N - 1 = 4 - 1 = 3`。 |
| lane 步长 | `align_down(S / (N - 1), 0x1000) = align_down(0x18000 / 3, 0x1000) = 0x8000`。 |
| 每条 lane 的载荷窗口 | `0x8000 - 0x2000 = 0x6000`（`24 KiB`）。 |
| 实际后备内存 | `0x1000 + 0 + 4 × 0x18000 = 0x61000`。 |
| PCI BAR2 窗口 | `max(0x10000, next_power_of_two(0x61000)) = 0x80000`。 |

四端示例中，`0x8000` 是单条 lane 的大小（`32 KiB`），`0x80000` 是整个组的 BAR2 窗口大小（`512 KiB`）。半区内有可用于载荷窗口的空间，并不表示共享载荷功能已启用；双方仍需按第 4 章协商该特性。

## 4. 数据发布与回收

本章以 A 向 B 发送短记录为例，说明帧的写入、发布、通知与回收，并区分消息环和大块载荷的回收规则。示例假定双方已完成握手；会话建立过程见第 5 章。

### 4.1 写入、发布与回收

**示例：短记录收发。** 沿用第 3 章的最小 raw 配对，A 向 B 发送一条 4 字节的示例记录，内容为 `ping`。双方已完成握手，A→B 的环为空，A 的 `tx_tail` 和 B 的 `rx_head` 均为 `0`。记录由一帧承载，包含帧头和 4 字节数据。

环形队列由固定数量的消息槽组成。游标记录逻辑进度，到达环末尾后继续使用开头的物理槽。`tx_tail` 表示本端的发送发布位置，`rx_head` 表示本端对入向环的消费位置。下图的箭头由发起操作的客户机指向访问对象。除门铃通知外，跨端箭头均表示读取对端输出区，不涉及跨端写入。

```mermaid
sequenceDiagram
    participant A as 客户机 A
    participant B as 客户机 B
    A->>A: 在自己的输出区写入 ping 帧
    A->>A: 以 Release 发布本端 tx_tail 从 0 到 1
    opt 使用门铃的后端
        A-->>B: 经 BAR0 提示查看共享区
    end
    B->>A: 以 Acquire 读到 A 的 tx_tail 为 1
    B->>A: 从 A 的输出区读取 ping 帧
    B->>B: 以 Release 发布本端 rx_head 从 0 到 1
    A->>B: 以 Acquire 读到 B 的 rx_head 为 1，回收消息槽
```

A 的 `tx_tail` 为 `1` 而 B 的 `rx_head` 为 `0` 时，有一帧尚未消费。B 将 `rx_head` 发布为 `1` 后，A 读到两者相等，即可复用第一个消息槽。

1. A 在本端 `Output(0)` 中写入帧，再以 Release（发布）更新 `tx_tail`，并按需写入门铃。
2. B 只读 A 的 `Output(0)`。B 以 Acquire（获取）读到新的 `tx_tail` 后，按已发布的进度读取帧。Release 与读到对应发布值的 Acquire 配合，保证 B 能观察到发布之前的帧写入。
3. B 完成消费后，在本端 `Output(1)` 中以 Release 推进 `rx_head`。A 以 Acquire 读到该进度后才可复用相应消息槽，以免覆盖 B 尚未读完的帧。B→A 使用另一方向的环，遵循相同规则。

[`try_write()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/message/sender.rs#L139) 报告本次写入进度。Message V1 适合短消息、控制记录和流式分片，一条消息可以跨多个槽；环满时暂停写入分片。调用方保留发送上下文，待对端推进 `rx_head` 后继续发送；同一方向不可交错发送第二条消息。帧头的长度字段不表示消息大小无上限，分片容量也不是 `ivshmem_send()` 的短记录上限。Message V1 帧版本、半区控制头和 PCI `AXIV` 能力是不同层次。

环形回绕表示复用有限的槽地址，消息分片则使用多个槽承载同一条消息。`cursor_windows_match()` 对两个方向分别用 32 位回绕减法计算尚未消费的槽数，差值必须不超过 `IVSHMEM_RING_CAPACITY`（`31`）。**示例：** 满环表示 `31` 个已发布的槽尚未消费，不表示当前消息已完整发送。

### 4.2 通知机制

门铃提示 B 检查共享区；轮询模式下，B 定期主动检查。下图区分事件记录、有条件的中断投递和客户机对共享区的复查。有事件或存在待决位，不意味着当时一定会送达中断。

发送端发布共享数据后，可按需写入门铃。`IvshmemPciFunction` 从发起写入的 attachment 确定来源，`IvshmemLink::deliver_doorbell()` 校验向量、槽位和目标是否在线。门铃值本身没有供调用方自报的源地址。

```mermaid
flowchart TD
    subgraph ROUTE ["宿主链路：核验并路由"]
        A["A 发布数据后写入 DOORBELL"] --> B{"组已激活、目标已接入且向量合法"}
        B -->|"否"| X["不向接收端路由"]
        E["宿主发布对端代际变化"] --> F["只路由到其余已接入端点"]
    end
    subgraph DEVICE ["接收端设备：记录与尝试投递"]
        O{"接收端仍在线"}
        O -->|"否"| OFF["忽略该事件"]
        O -->|"是"| D["记录相应事件，门铃还记录来源"]
        D --> P["设置待决位 0；已置位的通知可合并"]
        P --> G{"有待决且通知使能，MSI-X 已使能且未掩码"}
        T["使能、解除掩码或新事件"] -->|"再次检查"| G
        G -->|"否"| H["本次不投递，已有待决位保留"]
        G -->|"是"| I["取 MSI-X 表项，经虚拟 ITS 尝试发出信号"]
        I -->|"失败"| R["恢复待决位"]
        I -->|"成功"| S["宿主信号调用成功，不代表 B 已处理"]
    end
    subgraph GUEST ["客户机 B：适配层检查"]
        J["收到中断并被唤醒"] --> W["按后端策略确认事件或清理提示"]
        K["主动轮询"] --> W
        W --> Q["重新检查环游标、代际和载荷确认"]
    end
    B -->|"是"| O
    F --> O
    S -.->|"若 B 被中断唤醒"| J
```

[`MsixDoorbellSink::redeliver_pending()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L717) 先检查 `INTERRUPT_CONTROL`，再由 [`MsixState::vector_blocked()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/pci/msix.rs#L285) 检查 MSI-X Enable、Function Mask 和局部 Vector Mask。门控允许且有待决位时，接收端设备从 `MsixState` 取表项，通过消息资源调用 `signal_table()` 尝试注入。注入失败恢复待决位；使能、解除掩码或下一次事件都可以触发再次检查。多次通知可以合并，不能用中断次数计数消息。宿主报告信号成功只说明调用成功，不说明客户机已运行处理路径。

清除策略由适配层决定。W1C 指写 1 清对应位、写 0 不改变该位。**示例：** [Linux 后端](https://github.com/rcore-os/tgoskits/blob/dev/apps/linux/ivshmem/lib/backend_polling.c)轮询时按 `EVENT_STATUS` 中已观察到的事件位执行 W1C；UIO 中断路径读取中断计数后，按固定掩码清除门铃和对端代际两类事件位，再重新使能中断。[Zephyr 后端](https://github.com/rcore-os/tgoskits/blob/dev/apps/zephyr/ivshmem/src/tgos_ivshmem_zephyr.c)既有按固定掩码重置事件的路径，也有按已观察位清除的路径。来源位图可用于优先检查可能有待处理数据的远端，清除提示前不必读取该位图。

无论采用何种清除策略，清理提示后都必须复查共享区的环游标、代际和载荷确认，避免漏掉与清除并发的新工作。数据与消费进度仍以共享区为准。

### 4.3 大块数据与发送额度

**发送额度**（credit）表示本方向的共享载荷窗口可再次写入。Direct Payload 适用于不宜拆分到多个消息槽的数据（示例：图像）。双方均协商 `PAYLOAD_DESCRIPTOR` 且半区具有载荷空间时，才可使用该机制。[载荷实现](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/payload.rs) 以序号管理额度：每个方向最多允许一个在途载荷，与消息环空槽数无关。

`commit()` 发布窗口内偏移与长度，而非客户机地址；描述符数据写入后，序号以 Release 发布。接收端以 Acquire 读取序号，判断是否存在新的描述符，并验证序号和边界。**示例：** 下图展示 A 向 B 发送载荷的时序。协议不限定为此方向，反方向的额度独立。

```mermaid
sequenceDiagram
    participant A as 客户机 A
    participant B as 客户机 B
    A->>B: 读取 B 的 payload_ack_sequence
    opt 本端序号等于对端确认
        A->>A: publish_payload 取得写视图
        A->>A: 填充本端载荷窗口
        A->>A: commit 发布偏移、长度与新序号
        B->>A: poll_payload 读序号并校验描述符
        B->>A: 读 A 的共享载荷
        B->>B: release_payload 写本端确认
        A->>B: 读取确认后恢复发送额度
    end
```

A 的 `payload_sequence` 等于 B 的 `payload_ack_sequence` 时，A 才能通过 `publish_payload()` 取得写入视图。A 填充本端窗口后，以 `commit()` 发布描述符；B 通过 `poll_payload()` 检查描述符并读取 A 的窗口，处理完成后通过 `release_payload()` 写入本端确认。消息环的 `rx_head` 一次推进可以回收多个已消费槽；共享载荷确认则归还该方向的一个载荷发送额度。

序号不等时，`publish_payload()` 报告 `Busy`，不能覆盖尚未确认的载荷。`poll_payload()` 看到序号为零或等于已确认值时没有新载荷；期望的是已确认值之后的下一个序号。递增使用溢出检查，序号回绕不产生新的发送额度。这里协商的 `PAYLOAD_DESCRIPTOR` 是通道特性的 bit 0，不是 PCI AXIV 的 `PEER_EPOCH` 位。

此机制允许直接访问共享窗口。应用在共享窗口与私有缓冲区之间传递数据时仍可能发生复制。公共 C ABI 的共享载荷回调只在该次回调中借用指针，回调返回后不得继续使用该指针。

## 5. 会话建立与代际管理

本章说明如何识别当前设备和通道实例、检查双方是否就绪，以及宿主如何回收槽位。BAR2 可访问仅表明地址可用，不代表其中的通道状态属于当前会话。

### 5.1 两类代际

`peer_epoch` 由宿主写入 State Table，区分同一槽位的设备生命周期；`incarnation` 由客户机在本端通道头发布，为非零 32 位代际，区分通道重建。

**示例：** 如果新 VM 接替 B 并占用原槽位，新端点的 `incarnation` 可能仍从 `1` 开始，A 需通过 `peer_epoch` 识别设备更换。如果仅 B 的应用关闭后重新打开，设备的 `peer_epoch` 可能不变，A 需通过 `incarnation` 识别通道重建。两类代际不可相互替代。

### 5.2 握手过程

`IvshmemMessagePort` 的握手确认两端是否均认可对端当前的通道代际。每端只写入本端控制头。**示例：** 下图展示 A 先认可 B 的一种握手顺序。图示的端点先后不是协议要求；B 也可以先启动并先认可 A。

```mermaid
sequenceDiagram
    participant A as 客户机 A
    participant B as 客户机 B
    A->>A: begin_session_with_epoch 发布 SEEKING
    B->>B: begin_session_with_epoch 发布 SEEKING
    A->>B: poll_handshake 读取稳定的 B 通道头
    A->>A: 写本端 peer_incarnation 与 ACKNOWLEDGED
    B->>A: poll_handshake 读取稳定的 A 通道头
    B->>B: 写本端 peer_incarnation 与 ACKNOWLEDGED
    loop A 和 B 各自重复调用 poll_handshake，直到本端 Ready 或失效
        A->>B: 读 B 的 ACKNOWLEDGED、认可代际和游标
        A->>A: 用本端与 B 的游标检查两个方向
        B->>A: 读 A 的 ACKNOWLEDGED、认可代际和游标
        B->>B: 用本端与 A 的游标检查两个方向
    end
    opt A 本地已 Ready
        A->>A: try_connect 再次检查，通过后取得收发端点
    end
    opt B 本地已 Ready
        B->>B: try_connect 再次检查，通过后取得收发端点
    end
```

握手各阶段的操作及完成条件如下：

1. **发布**：两端各自调用 `begin_session_with_epoch()`。[`publish_session()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/channel.rs#L148) 先使旧头无效，再准备本端代际、设备 epoch、特性和游标，最后以 Release 发布 `SEEKING`。
2. **认可**：`poll_handshake()` 读到合法、稳定的对端头（非零 `incarnation`，处于 `SEEKING` 或 `ACKNOWLEDGED`）。认可新的远端通道时，`acknowledge_peer()` 重置本端游标，把读到的远端代际写进本端的 `peer_incarnation`，然后以 Release 发布 `ACKNOWLEDGED`。该调用返回 `WaitingForPeerAcknowledgement`，表示本端尚未就绪。
3. **确认就绪**：两端独立地反复调用 `poll_handshake()`。确认对端头是 `ACKNOWLEDGED`、认可本端当前代际，而且双向游标都在有效窗口，本地 API 才返回 `Ready`。`Ready` 不是写入共享控制头的状态。
4. **取得端点**：各端用 `try_connect()` 再次检查握手，通过后取得收发端点；之后继续检查适用的会话约束，不能把握手成功当成永久有效。

[`poll_handshake()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/mod.rs#L585) 可能报告等待对端（`WaitingForPeer`）或等待互认（`WaitingForPeerAcknowledgement`），因此，单次确认（ACK）不足以证明两端均已就绪。双向游标检查分别比较本端 `tx_tail` 与对端 `rx_head`、对端 `tx_tail` 与本端 `rx_head`；互认但窗口失效时报告 `SessionLost`。

BAR2 共享状态表由操作系统适配层读取，`try_connect()` 不直接读取该表。运行中若观察到本端变化、远端变化或互认失效，应放弃旧上下文；遇到已失效的应用句柄，要关闭后重开，不将旧游标套用到新会话。

### 5.3 槽位回收与链路退役

宿主通过 [`PeerSlot`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/link.rs#L495) 管理槽位。配置阶段持有 `PeerReservation`，端点构建时从预约取得 `PeerAttachment`；解除 attachment 不会自动取消预约。下图描述宿主槽位状态，不是客户机写入 `STATE` 的取值；图中的 `Reserved` 也不同于第 3 章同名的 BAR2 尾区。槽位进入 `Releasing` 后，必须完成旧输出区清理并发布新的 `peer_epoch`，才可重新预约。

```mermaid
stateDiagram-v2
    [*] --> Vacant
    Vacant --> Reserved: 预约槽位
    Reserved --> Attached: 接入设备实例
    Attached --> Reserved: 分离当前 attachment
    Reserved --> Releasing: 释放最后所有权并清状态表项
    note right of Releasing: 锁外逐页清零一次；清零或发布失败时保持 Releasing，不可复用
    Releasing --> Vacant: 清零成功，重新上锁并发布新 peer_epoch
```

`Attached` 在实现中还保存 attachment generation，用来校验当前绑定。复位可以在不换槽位的情况下清除 State 并发布新 epoch；分离与最后释放也可推进 epoch，不能依靠变化次数推断 VM 退出次数。

为防止新端点接管仍含旧数据的槽位，`IvshmemLink::release_slot()` 按以下顺序回收：

1. 在链路锁内标记槽位为 `Releasing`，清除该槽位的 State 表项。
2. 释放链路锁，只对这次回收逐页清零该槽位的 Output 一次。槽位在此期间仍不可预约。
3. 清理成功后重新上锁，递增并发布 `peer_epoch`，再置为 `Vacant`。清零或新 `peer_epoch` 发布失败都保持 `Releasing`，不能复用；再次释放停留在该状态的槽位不会重试清零。

槽位替换的代际隔离只在同一个仍存续的 `IvshmemLink` 内成立，不保证链路对象销毁后重新建组或宿主重启时延续。客户机适配层结合 State Table 的快照和协议头判断会话是否仍有效；发现代际失配时，应丢弃旧端点并重新握手。

槽位可复用与链路可退役的条件不同。`maybe_deactivate()` 仅在没有 attachment 且所有槽位均为 `Vacant` 时，将 `LinkState` 由 `Active` 切换为 `Inactive` 并取出当前 backing；存在 `Releasing` 槽位时不得退役。

`LinkTable::prune_idle_entry()` 随后检查链路是否闲置且无额外强引用，再从注册表移除记录。释放路径在锁外清零退役 backing；槽位可预约、链路退役和表项移除分别有各自的条件。只有引用使原链路对象继续存续时，才可在后续 backing 上延续该对象的 epoch。

## 6. 配置与客户机接入

本章按端点声明、设备映射和会话打开的顺序说明客户机接入，并列出覆盖双端与多端通信的验证入口。PCI 地址和 MSI-X 由设备图规划，无需写入客户机清单。

### 6.1 端点配置

同组端点的 `group_id`、`max_peers`、`common_size`、`output_size`、`message_lanes` 和 `bar2_cache` 的有效值必须匹配，`peer_id` 在 `[0, max_peers)` 内且不重复。`max_peers` 是槽位容量，不要求所有槽位同时在线。

**示例：最小双端 raw 配对。** 下方为 A 的客户机清单中的设备配置。B 加入同一组时使用相同配置，仅将 `peer_id` 改为 `1`。这只是完整 VM 清单中的设备配置片段，两端还需提供可用的操作系统适配层。

```toml
[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
group_id = 9
peer_id = 0
max_peers = 2
output_size = 0x2000
common_size = 0
message_lanes = false
bar2_cache = "non-cacheable"
```

上述最小 raw 配置适用于第 4 章内容为 `ping` 的短记录示例。多远端通信需另建一组，或将原组所有端点统一切换至 lane 配置；同一组不得混用两种配置。

**示例：四端 lane 配置。** 以下片段来自[四端用例清单](https://github.com/rcore-os/tgoskits/blob/dev/test-suit/axvisor/qemu/aarch64/ivshmem-mix/configs/peer-0.toml)，其余端点的 `peer_id` 分别为 `1`、`2`、`3`。

```toml
[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
group_id = 9
peer_id = 0
max_peers = 4
output_size = 0x18000
```

上述六项分别定义 VM 内设备标识 `id`、设备模型 `model`、所属组 `group_id`、本端槽位 `peer_id`、槽位容量 `max_peers` 和每个输出区的大小 `output_size`。可通过 `common_size` 指定公共读写区大小，通过 `message_lanes` 选择是否按远端划分 lane，通过 `bar2_cache` 指定 BAR2 缓存属性。示例中这三项未显式配置，分别采用默认值 `0`、`true` 和 `"write-back"`。

[`IvshmemLinkRegistry::reserve_with_profile()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/link.rs#L1578) 在首次预约时确立 `LinkProfile`；后续预约若几何、模式或缓存值不同会被拒绝。通用配置不要求填满槽位；上方四端示例的另外三台 VM 使用同一个 profile，分别配置不同的槽位号。字段的类型和全部约束见第 8 章。

### 6.2 缓存属性与内存映射

客户机 Stage-1（第一阶段地址转换）映射必须与 Stage-2 的 BAR2 内存属性兼容。应根据 `AXIV` 能力中的协议值选择映射，仅凭 PCI revision 或 BAR 地址范围不足以确定缓存属性。下文以 WB 表示 `write-back`，以 NC 表示 `non-cacheable`。

| 配置 | 协议值 | 部署条件 |
| --- | --- | --- |
| `write-back` | `0x4001` | lane 模式默认值。当前仅允许 AArch64 宿主，且 `common_size` 必须为 `0`。需要平台提供一致性域，并采用匹配的 Normal Inner Shareable WB 映射；这不是驱动自动探测的结果。 |
| `non-cacheable` | `0x4000` | raw 模式默认值。AArch64 客户机使用 Normal Non-Cacheable，不能将 BAR2 映射成 Device 内存，协议依赖正常内存的原子访问语义。 |

`common_size` 和 `output_size` 都必须是 `4 KiB` 的倍数，且 `output_size` 必须为正。非零 Common 既不能与 lane 模式并用，也不能与 `write-back` 并用。

`bar2_cache` 改变的是 BAR2 数据区映射契约，不是 BAR0、BAR1 的模拟方式。部署时要分别检查宿主 Stage-2 与各客户机 Stage-1 的设置；有一端使用不兼容的属性时，不能把异常的游标或握手现象直接归因于通知。

### 6.3 客户机适配层

各客户机使用同一设备协议，但枚举、映射、通知和用户态接口由各自的适配层实现。选择适配层时，应同时核对客户机操作系统与该 VM 的 BAR2 缓存配置。

| 客户机 | 发现与映射 | 通知与对上接口 |
| --- | --- | --- |
| ArceOS | [共享 PCI 驱动](https://github.com/rcore-os/tgoskits/blob/dev/drivers/ax-driver/src/pci/ivshmem.rs)及 [ArceOS 适配](https://github.com/rcore-os/tgoskits/blob/dev/apps/arceos/ivshmem-pci/src/arceos.rs)提供接入入口；适配有 `discover()` 与 `discover_auto()`。 | 可使用 MSI-X 或轮询；[Rust 会话适配](https://github.com/rcore-os/tgoskits/blob/dev/apps/arceos/ivshmem-pci/src/ivshmem.rs)对接协议核心。 |
| StarryOS | [内核适配](https://github.com/rcore-os/tgoskits/blob/dev/os/StarryOS/kernel/src/pseudofs/dev/ivshmem.rs)按 profile 提供 `/dev/ivshmem` 和 `/dev/ivshmem-peer<N>`；通过 `ioctl` 与受限 `mmap` 对接用户态。 | 内核把设备事件交给会话和等待者，用户态通过 [C 适配](https://github.com/rcore-os/tgoskits/blob/dev/apps/starry/ivshmem/src/starry_ivshmem.c)使用公共接口。 |
| Zephyr | 编译期设备树的 ECAM、PCI 内存窗口和 ITS 接线须与运行时规划匹配。[Zephyr 驱动](https://github.com/rcore-os/tgoskits/blob/dev/apps/zephyr/ivshmem/src/tgos_ivshmem_zephyr.c)负责枚举、验证能力与 MMU 映射。 | 支持 MSI-X 唤醒或轮询，由 [C 适配](https://github.com/rcore-os/tgoskits/blob/dev/apps/zephyr/ivshmem/src/ivshmem_zephyr.c)向应用提供接口。 |
| Linux | 用户态经 [sysfs 发现与校验](https://github.com/rcore-os/tgoskits/blob/dev/apps/linux/ivshmem/lib/discovery.c)选择设备。NC 使用 `resource2_wc`；WB 用[配套 `ivshmem.ko`](https://github.com/rcore-os/tgoskits/blob/dev/apps/linux/ivshmem/bar2-wb/ivshmem.c)提供的 `/dev/tgos-ivshmem-<BDF>`，不回退到 `resource2_wc`。 | 四端用例使用[轮询后端](https://github.com/rcore-os/tgoskits/blob/dev/apps/linux/ivshmem/lib/backend_polling.c)，使用门铃与来源位图；公共 C 接口由客户机适配实现。 |

StarryOS 的[会话层](https://github.com/rcore-os/tgoskits/blob/dev/os/StarryOS/kernel/src/pseudofs/dev/ivshmem_session.rs)会对共享映射检查会话代际和读写方向；设备节点不是任意 BAR2 读写入口。Zephyr 的设备树描述的是 PCI 枚举资源，不需要把 ivshmem 端点再声明成独立 MMIO 设备。

### 6.4 公共 C ABI

[公共头文件](https://github.com/rcore-os/tgoskits/blob/dev/apps/common/ivshmem/include/ivshmem.h)定义了连接、短记录和共享载荷回调接口。

**示例：通过公共 C ABI 收发短记录。** 此流程使用第 6.1 节的最小 raw 配对重现第 4 章内容为 `ping` 的短记录，仅为流程示意，不是可编译的示例。

1. **打开。** A、B 分别调用 `ivshmem_open()` 选择唯一远端。打开操作不等待握手完成；后续收发调用在各自的超时内推进握手。
2. **发送与消费。** A 调用 `ivshmem_send()` 发布一条 4 字节的示例记录，内容为 `ping`；B 调用 `ivshmem_recv()` 读取这 4 字节。空环的发送和消费进度各从 `0` 推进至 `1`，分别写入 A 和 B 各自的输出区。B 可发送应用级应答以检查反向发送；此应答不是回收消息槽所需的确认。短记录的长度范围为 `1..=48 B`，与 Message V1 分片容量不同。
3. **关闭。** 两端用 `ivshmem_close()` 关闭句柄；若会话失效并返回 `-EPIPE`，关闭旧句柄再重新打开。

多远端通信使用 lane 配置。`ivshmem_list_peers()` 列出已配置的远端槽位（可能离线），`ivshmem_open_peer()` 打开指定远端。raw 配对不提供可按槽位打开的 lane；多远端配置不能使用无目标的 `ivshmem_open()`。

最小 raw 配置的 `8 KiB` 半区已全部用于控制头和消息环，只演示短记录。启用共享载荷需要增大半区，且双方在会话中协商 `PAYLOAD_DESCRIPTOR`。A 调用 `ivshmem_write_shared()` 等待发送额度，由 `fill` 填充窗口；写成功仅表示描述符已提交。B 调用 `ivshmem_read_shared()` 等待入向描述符，由 `consume` 处理借用视图；读成功表示回调已返回且已确认收到的描述符。此确认归还第 4.3 节所述的发送额度。

`timeout_ms = 0` 表示尝试一次不阻塞，正值的上限为 `60000` 毫秒。共享载荷调用的超时只覆盖握手和等待额度或描述符；同一调用线程同步运行的 `fill`、`consume` 不计入超时，因此超时不是整次共享调用的耗时上限。同一连接上的调用由应用串行化，回调借用的指针不得在回调返回后使用。调用返回错误不代表对端一定未观察到数据；只有接口明确保证未发布，才能据此决定是否重发。

### 6.5 验证用例

在仓库根目录可用以下命令选择 QEMU 用例：smoke 面向基本发布与订阅，mesh 面向 `99` 个 ArceOS 客户机的两两消息和确认，[mix](https://github.com/rcore-os/tgoskits/blob/dev/test-suit/axvisor/qemu/aarch64/ivshmem-mix/README.md) 面向 ArceOS、Zephyr、StarryOS、Linux 四端的两两通信。

下表按用例列出拓扑、覆盖点与仓库根目录命令的选择项。这些是验证入口，不是运行结果。

| 用例 | 拓扑 | 用例覆盖点 | 命令选择项 |
| --- | --- | --- | --- |
| [QEMU smoke](https://github.com/rcore-os/tgoskits/blob/dev/test-suit/axvisor/qemu/aarch64/ivshmem-smoke/README.md) | 两个 ArceOS 客户机、raw 配对 | `48 B` 请求和应答、最后一条消息、关闭后重新打开检查。 | `--test-case qemu/aarch64/ivshmem-smoke` |
| [QEMU mesh](https://github.com/rcore-os/tgoskits/blob/dev/test-suit/axvisor/qemu/aarch64/ivshmem-mesh/tests/ivshmem-mesh.toml) | 99 个 ArceOS 客户机 | 各端完成与 98 个远端的消息和确认；不等于验证 100 端上限。 | `--test-case qemu/aarch64/ivshmem-mesh` |
| [QEMU mix](https://github.com/rcore-os/tgoskits/blob/dev/test-suit/axvisor/qemu/aarch64/ivshmem-mix/tests/ivshmem-mix.toml) | 四类客户机各一个 | 各端与三个远端通信；StarryOS 另有权限断言。 | `--test-case qemu/aarch64/ivshmem-mix` |
| Orange Pi 5 Plus 板卡基准 | Linux 发起，Zephyr 暂存并回显 | 共享载荷往返，Linux 做完整内容校验。 | `--board orangepi-5-plus-ivshmem-benchmark` |

smoke 和 mesh 从当前检出的工作树构建 ArceOS；mix 的 ArceOS 端也从当前检出的工作树构建，另外三个客户机使用由测试工具取得的预制镜像包（managed bundle）。

```bash
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-smoke
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mesh
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mix
```

这三个用例均在 [Axvisor 普通 CI job](https://github.com/rcore-os/tgoskits/blob/dev/.github/ci/checks/axvisor.toml) 中声明。真实硬件上可按 [Orange Pi 5 Plus 板卡用例说明](https://github.com/rcore-os/tgoskits/blob/dev/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md) 准备配套镜像、模块和应用，再运行 Linux 发起、Zephyr 回显、Linux 全量校验的往返基准。

```bash
cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

应按待排查的路径选择用例：smoke 覆盖短记录和会话重开，mesh 覆盖远端数量增大后的两两通信，mix 覆盖跨客户机适配与权限，板卡基准覆盖实际硬件上的共享载荷回显。各用例的检查路径不同，不能相互替代。

板卡用例将完整内容比较与计时分开。Zephyr 的暂存与回显也说明：协议允许直接访问共享页，并不等于整个应用往返过程不发生复制。

## 7. 排查方法

本章说明如何区分设备发现、BAR2 访问、会话建立和应用唤醒问题。排查按依赖顺序逐层进行；中断次数不能用来判断数据是否已发布或被消费。

### 7.1 分层排查流程

下图从设备枚举开始，按 BAR2 访问、会话状态和通知递进；应先处理最早出现的异常。各判断项将共享区进度与中断唤醒分开检查。

```mermaid
flowchart TD
    A{"PCI 枚举成功且 AXIV 校验通过"} -->|"否"| X["检查 PCI 根桥、客户机资源、驱动识别及 revision 和 AXIV"]
    A -->|"是"| B{"BAR2 有效区属性和权限正确"}
    B -->|"否"| Y["检查 MemorySpace、缓存模式与访问区段"]
    B -->|"是"| C{"双方已互认代际且游标有效"}
    C -->|"否"| Z["检查同组配置、槽位和旧句柄"]
    C -->|"是"| D{"共享区有进度但应用未唤醒"}
    D -->|"是"| N["检查通知使能、掩码及 W1C 后的复查"]
    D -->|"否"| E{"收发是否仍停滞"}
    E -->|"是"| R["检查收发游标或载荷确认是否推进"]
    E -->|"否"| OK["未发现收发停滞，结束排查"]
```

若能轮询到新帧而中断模式下应用未唤醒，应检查接收端事件和 MSI-X 门控；若帧尚未发布，应检查会话、环容量或发送额度（credit）。

### 7.2 现象与检查项

`AXIV` 能力匹配仅表示设备发现成功。下表按异常出现的阶段列出首要检查项，依次涉及实际映射、会话代际与通知门控。

| 现象 | 首要检查项 |
| --- | --- |
| 未枚举到端点，或驱动拒绝绑定 | PCI 根桥是否就绪，revision 和 `AXIV` 能力是否匹配，Zephyr 的 PCI 资源是否覆盖实际分配的 BAR。 |
| 已枚举，但 BAR2 不能按预期访问 | `Command.MemorySpace` 是否开启，是否写了状态表、对端 Output 或 Reserved 尾区，Linux WB 是否使用了配套模块。 |
| BAR2 可访问，但握手或收发停滞 | 同组参数和槽位是否正确，代际变化后有无重开句柄；中断模式下检查 `INTERRUPT_CONTROL`、MSI-X 使能和掩码，以及 W1C 后是否复查游标与代际。 |

## 8. 参考

本章汇总运行时 BAR0 寄存器、PCI 发现阶段公布的 AXIV 设备能力，以及半区控制头和 Message V1 帧头等共享内存格式。各层的版本号和特性位应按对应格式解释。

### 8.1 BAR0 寄存器

BAR0 是 `0x1000` 字节的控制页，由 [`IvshmemRegisters`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/registers.rs) 与 PCI 端点共同处理，只接受对齐的 32 位访问。未定义的对齐偏移读零、写忽略；`RW1C` 表示可读，写 1 清除对应位，写 0 不改变该位。

| BAR0 偏移 | 宽度 | 属性 | 寄存器与语义 |
| --- | --- | --- | --- |
| `0x00` | 4 B | RO | `ID`：本端槽位号。 |
| `0x04` | 4 B | RO | `MAXIMUM_PEERS`：配置的槽位容量。 |
| `0x08` | 4 B | RW | `INTERRUPT_CONTROL`：仅 bit 0 有效，控制本端事件通知。 |
| `0x0c` | 4 B | WO | `DOORBELL`：高 16 位是目标槽位，低 16 位是向量，仅支持 `0`；读取返回零。 |
| `0x10` | 4 B | RW | `STATE`：本端状态字，写入后由宿主发布到 State Table。 |
| `0x14` | 4 B | RW1C | `EVENT_STATUS`：bit 0 表示门铃，bit 1 表示对端代际变化。 |
| `0x18` | 4 B | RO | `COMMON_SIZE`：Common 的字节数。 |
| `0x1c` | 4 B | RO | `OUTPUT_SIZE`：每个 Output 的字节数。 |
| `0x40`、`0x44`、`0x48`、`0x4c` | 各 4 B | RW1C | `DOORBELL_SOURCE_BITMAP`：来源 `p` 对应第 `p / 32` 个字的 bit `p % 32`，位只表示至少到过一次。 |

BAR0 事件状态与 BAR1 的 MSI-X 待决位是不同层的状态。清除事件状态不会消费消息，也不会归还载荷额度。

### 8.2 AXIV 能力

与控制寄存器不同，PCI vendor capability 描述冻结的布局和属性。下表偏移相对于该能力起点，多字节字段为小端，字段由 [`axvisor_transport_capability()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L73) 序列化。

| AXIV 偏移 | 宽度 | 属性 | 字段与语义 |
| --- | --- | --- | --- |
| `0x00` / `0x01` | 各 1 B | RO | `cap_id = 0x09`；`next_ptr` 指向 PCI 能力链下一项。 |
| `0x02` / `0x03` | 各 1 B | RO | `length = 36`（字节）；`version = 2`。 |
| `0x04` | 4 B | RO | `magic = 0x5649_5841`，字节序列为 `AXIV`。 |
| `0x08` / `0x0a` | 各 2 B | RO | `protocol`：NC 为 `0x4000`，WB 为 `0x4001`；保留字段为 `0`。 |
| `0x0c` | 4 B | RO | `features`：bit 0 `PEER_EPOCH`，bit 1 `MESSAGE_LANES`（按配置），bit 2 `DOORBELL_BITMAP`。 |
| `0x10` / `0x14` | 各 4 B | RO | `epoch_base_offset = 0x200`；`epoch_stride = 8`（字节）。 |
| `0x18` / `0x1c` / `0x20` | 各 4 B | RO | `common_size`、`output_size`（字节）；`max_peers`（槽位数）。 |

### 8.3 半区控制头

[`IvshmemMessageHeaderLayout`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/ivshmem/mod.rs#L56) 对控制头的位置做编译期断言。下表用半区相对偏移表示各字段的位置，每个字段占一个 32 位字；64 位 `local_epoch` 分成低、高两个字。

| 半区偏移 | 控制字段 | 用途 |
| --- | --- | --- |
| `0x00` / `0x04` | `magic` / `version` | 半区格式标识 `0x4956_5348` 与版本 `2`。 |
| `0x08` / `0x0c` | `header_size` / `channel_size` | 控制头宽度与头加消息环的总宽度。 |
| `0x10` / `0x14` | `slot_size` / `slot_count` | 槽大小与槽数。 |
| `0x18` / `0x1c` | `incarnation` / `peer_incarnation` | 本端通道代际与本端已认可的远端通道代际。 |
| `0x20` | `session_state` | `0` 未发布或无效，`1` SEEKING，`2` ACKNOWLEDGED。 |
| `0x24` / `0x28` | `tx_tail` / `rx_head` | 本端发送位置与本端对入向环的消费位置。 |
| `0x2c` / `0x30` | `features` / `feature_incarnation` | 请求的协议特性与特性所属的本端代际。 |
| `0x34` / `0x38` | `local_epoch_lo` / `local_epoch_hi` | 传给协议层的本端设备代际。 |
| `0x3c` | 保留字 | 不作协议字段使用。 |
| `0x40` / `0x44` / `0x48` / `0x4c` | `payload_offset` / `payload_len` / `payload_sequence` / `payload_ack_sequence` | 本端载荷描述符和序号，以及本端对入向载荷的确认。 |
| `0x50` / `0x54` / `0x58` / `0x5c` | 保留字 | 不作协议字段使用。 |

### 8.4 Message V1 帧头

控制头用于整个半区，而 [`message/frame.rs`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axivshmem/src/message/frame.rs) 为每个消息槽定义独立的 Message V1 帧头。下表改用槽内偏移，多字节量均为小端。

| 槽内偏移 | 宽度 | 帧字段及含义 |
| --- | --- | --- |
| `0x00` | 1 B | `version = 1`，帧版本。 |
| `0x01` | 1 B | `flags`：bit 0 `FIRST`、bit 1 `LAST`、bit 2 `ABORT`。 |
| `0x02` | 2 B | `header_len = 24`，帧头字节数。 |
| `0x04` | 4 B | `fragment_len`，本帧的分片字节数。 |
| `0x08` | 8 B | `message_id`，标识分片所属消息。 |
| `0x10` | 8 B | `message_len`，声明整条消息的字节数。 |

### 8.5 配置键

[`VirtualDeviceRequest`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvmconfig/src/lib.rs#L622) 读取 `id`、`model`，其余字段由 [`IvshmemPciOptions`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L124) 解释。类型列为实现中的类型；同组比较的是填入默认值以后得到的有效 profile。

| 键 | 类型 | 默认值 | 约束 |
| --- | --- | --- | --- |
| `id` | 字符串 | 必填 | VM 内的设备标识；非空，只允许 ASCII 字母、数字与 `-`、`_`、`.`、`@`，不作为跨 VM 对接键。 |
| `model` | 字符串 | 必填 | 此设备使用 `ivshmem-pci`。 |
| `group_id` | `u32` | 必填 | 相同的值进入同一个共享组。 |
| `peer_id` | `u16` | 必填 | 必须小于 `max_peers`，同组不可重复。 |
| `max_peers` | `u16` | 必填 | lane 模式 `3..=100`；raw `1..=15`。 |
| `common_size` | `u64` | `0` | 字节数，为 `4 KiB` 的倍数；lane 模式或 WB 必须为零。 |
| `output_size` | `u64` | 必填 | 每个 Output 的字节数，是 `4 KiB` 的正整数倍，还须满足 lane 步长及组窗口上限。 |
| `message_lanes` | 布尔 | `true` | `false` 选择 raw；lane 模式按每个远端留出一个半区。 |
| `bar2_cache` | 字符串 | lane 为 `"write-back"`；raw 为 `"non-cacheable"` | 只接受这两个值；WB 还受宿主架构和部署条件限制。 |

### 8.6 公共 C ABI 错误语义

不同错误分别对应等待、修正参数或更换会话等处理方式，不应统一按超时重试。

| 返回值 | 典型情形与处理 |
| --- | --- |
| `-EDESTADDRREQ` | 多端 profile 不可用无目标的 `ivshmem_open()`，改用 `ivshmem_open_peer()`。 |
| `-EBUSY` | lane 已打开，或仅支持一个会话的实现已有连接。 |
| `-EOPNOTSUPP` | profile 没有可按 peer 寻址的 lane，或当前会话未协商共享载荷特性（按调用区分）。 |
| `-EAGAIN`（短记录） | 到时仍未完成握手、没有环空槽或没有可接收的记录；发送返回此错误时没有发布记录。 |
| `-EAGAIN`（共享载荷） | 到时仍未完成握手，或未取得发送额度或入向描述符；写端不调用 `fill`、不提交描述符，读端不调用 `consume`、不确认载荷。 |
| `-ENOSPC` | 接收缓冲区装不下合法短记录，记录保留；枚举时也可表示槽位数组容量不足。 |
| `-EINVAL` / `-EMSGSIZE` | 参数不合法（如自身槽位或超时越界）；短记录超过上限时发送返回 `-EMSGSIZE`。 |
| `-EPIPE` | 已确认会话失效；停止使用旧句柄，以 `ivshmem_close()` 关闭后重开。 |

来自底层接口的零长度或超长记录与公共 ABI 不兼容。接收时后端可能返回 `-EMSGSIZE`，也可能关闭会话并返回 `-EPIPE`；这种记录不保证保留，不同于合法记录因接收缓冲区不足而返回 `-ENOSPC`。

### 8.7 BAR2 布局与权限

以各自的 BAR2 基址为零，记 `N = max_peers`、`C = common_size`、`S = output_size`，`p` 为槽位号。区间均为左闭右开。布局由 [`IvshmemMemoryLayout`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/layout.rs) 计算，二阶段权限由 [`IvshmemDirectPlan`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/plan.rs) 按访问者槽位生成。

| 区段 | 偏移与范围 | 客户机权限 |
| --- | --- | --- |
| State Table | `[0x0000, 0x1000)`；槽位状态（小端 32 位）在 `4 * p`，`peer_epoch`（小端 64 位）在 `0x200 + 8 * p` | 所有客户机只读，由宿主发布 |
| Common | `[0x1000, 0x1000 + C)`；`C = 0` 时没有此区 | 存在时，所有同组客户机可读写 |
| Output(p) | `0x1000 + C + p * S` 起，长 `S`；按 `p` 排列 | 槽位 `p` 可写，其他客户机只读 |
| Reserved | `[sections_size, bar2_size)` | 无后备内存、无 Stage-2 直映 |

[`IvshmemDirectPlan::derive()`](https://github.com/rcore-os/tgoskits/blob/dev/virtualization/axdevice/src/ivshmem/plan.rs#L41) 把同一区段偏移分别加到当前 VM 的 BAR2 GPA 和共享后备 HPA。以下仍以 A、B 为访问者，组规模不限于两端。

| 观察对象 | A 的视图 | B 的视图 |
| --- | --- | --- |
| A 的 Output | 写 A→B 的数据，也写 B→A 的消费进度。 | 读 A→B 的数据，也读 B→A 的消费进度。 |
| B 的 Output | 读 B→A 的数据，也读 A→B 的消费进度。 | 写 B→A 的数据，也写 A→B 的消费进度。 |
| State Table | 只读，观察宿主发布的槽位状态和代际。 | 同样只读，不随访问者槽位改变。 |
| Common（非零时） | 可读写；不属于 A 独有的区域。 | 同样可读写；不能套用 Output 的单写规则。 |

### 8.8 半区布局

控制头与消息环相邻，合计 `0x2000` 字节；剩余空间可用作载荷窗口。

| 半区起始偏移 | 内容 |
| --- | --- |
| `0x0000` | `256 B` 控制头，`incarnation` 位于 `0x18`，`tx_tail` 和 `rx_head` 分别位于 `0x24` 和 `0x28`。 |
| `0x0100` | `31` 个 `256 B` 消息槽，每槽包含 `24 B` 的 Message V1 帧头和最多 `232 B` 的分片数据。 |
| `0x2000` | 有剩余空间时，作为可协商的共享载荷窗口。 |

### 8.9 术语速查

以下名称分别标识宿主的组与槽位、客户机的通道，以及传输时可用的额度。槽位已预约、设备已在线和应用已可收发是三个阶段。

| 术语 | 含义 |
| --- | --- |
| 通信组 | `group_id` 标识的同宿主共享资源；组内各端采用相同的布局和缓存配置。 |
| 槽位 | 组内由 `peer_id` 标识的位置；有配置不代表已经在线。 |
| Output | 各槽位独占写权限的共享区；其他端点只读。 |
| lane | 发往一个远端的单向半区；同一对端的两个方向分属两个 Output。 |
| `peer_epoch` | 宿主发布的槽位代际，区分设备生命周期。 |
| `incarnation` | 客户机在通道头发布的代际，区分通道重建。 |
| credit | 共享载荷的发送额度；接收方确认后归还，与消息环空槽数无关。 |

## 9. 适用范围与常见误解

本章界定本文所述机制的适用范围，并澄清常见误解。通信仅限**同一 Axvisor 宿主上的同组客户机**；客户机操作系统适配与宿主 PCI、消息域资源应分别确认。

### 9.1 设备与部署

端点互通要求宿主提供设备和消息域，且客户机使用兼容的驱动识别并映射设备。

- **轮询与消息域要求。** 轮询无需通过中断唤醒应用，但构建设备仍要求 PCI 根桥和消息域。
- **PCI ID 与驱动兼容性。** `0x1af4:0x1110` 是兼容标识，设备必须由理解 `AXIV v2` 和本协议的适配层接入。
- **客户机适配与宿主架构。** 四类客户机适配不代表存在四种宿主架构接线。当前接线要求第 2 章说明的 AArch64 与 VGICv3 ITS 资源。

### 9.2 数据、通知与生命周期

以下各项分别界定通知、访问权限、数据传输和对象生命周期的保证；一层的行为不构成对其他层的保证。

- **通知与消息进度。** 通知可以合并，不能按通知数量推导消息数量。应以环游标、代际和载荷确认为共享区进度的依据。
- **lane 与组内访问权限。** Stage-2 以输出区为粒度约束写入；同组端点可读取其他端点的整个输出区。lane 只用于布局划分，也不限制端点改写本端输出区。
- **直映与数据复制。** 直映省去正常数据访问中的 Hypervisor 转发；应用或适配层仍可能在共享窗口与私有缓冲区之间复制数据。板卡用例中的 Zephyr 暂存与回显不属于全程零拷贝。
- **代际的延续范围。** `peer_epoch` 只在仍存续的 `IvshmemLink` 对象内延续，不保证跨新链路对象或宿主重启延续。
- **传输大小与额度。** 分片不改变传输边界；帧、短记录、载荷窗口和额度分别受各自约束。
- **验证入口与性能结论。** 用例覆盖点说明检查范围，不构成运行结果或性能数据。
