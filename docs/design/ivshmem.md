# AxVisor ivshmem PCI 共享内存通信设计

本文说明 AxVisor 中 `ivshmem-pci` 虚拟设备及其上层协议 `axivshmem` 的整体架构、内存隔离模型、通知机制、双层生命周期防串扰设计以及各客户机操作系统的适配边界。

## 1. 设计动机与整体心智模型

### 1.1 为什么从旧 IVC 迁移到 ivshmem-pci

早期基于 `hvc #0` 的旧版 IVC 方案存在四项结构性限制，难以扩展到多客户机和异构操作系统场景：

| 维度 | 旧版超调用方案（`ivc-channel`） | 现行 `ivshmem-pci` 方案 |
| --- | --- | --- |
| **设备发现** | 私有空壳 MMIO 节点 + `hvc #0` 超调用 | 标准 PCIe ECAM 枚举 + Vendor Capability `0x09`（`AXIV`）自描述 |
| **内存隔离** | 收发双方对同一块共享页均拥有 Stage-2 `R+W` 权限 | **单写多读（SWMR）**：状态页全局只读，每个 Output 区仅所有者可写、其余端只读 |
| **拓扑与扩展** | 固定双端（1 对 1）通道 | 同一通信组支持最多 `100` 个槽位（默认开启 per-peer lane），或兼容 `1..=15` 槽位的 raw 模式 |
| **防串扰语义** | 缺少会话与 VM 生命周期代际识别 | 宿主 `peer_epoch`（64 位）+ 协议 `incarnation`（32 位非零）双层握手校验 |
| **中断投递** | 虚拟有线中断脉冲 | 客户机自主配置 BAR1 MSI-X 表项，经虚拟 ITS 投递定向消息中断（亦支持纯轮询） |

### 1.2 核心设计原则

理解整套系统只需抓住四条核心不变量：

1. **控制面走 Trap，数据面走直映**：配置空间、BAR0（门铃与事件寄存器）和 BAR1（MSI-X）由 AxVisor 拦截模拟；BAR2 共享内存直接映射进客户机 Stage-2 页表，日常收发消息和大载荷**不触发 Hypervisor Trap**。
2. **任何共享通信字节最多只有一个写者（Single-Writer Principle）**：除了可选的兼容 `common` 区外，状态表由宿主独占写入，各端 Output 区严格由所属 `peer_id` 独占写入。写者写本地、读者读远端，无需跨 VM 互斥锁，也杜绝了一个故障或恶意客户机破坏对端队列状态。
3. **两层生命周期分离**：Hypervisor 只关心**设备槽位**是否被重启或易主（`peer_epoch`），协议库 `axivshmem` 只关心**应用通道**是否关闭重开（`incarnation`），两者正交配合。
4. **结构与发现解耦**：宿主与客户机不靠“猜 BAR2 大小”推断拓扑，而是通过 PCI Capability `0x09`（`AXIV`）与 BAR0 只读几何寄存器显式传递 `max_peers`、`output_size`、`common_size`、`bar2_cache` 和特性位图。

### 1.3 四层架构与职责边界

```mermaid
flowchart TB
    subgraph GuestA["客户机 A (ArceOS / StarryOS / Zephyr / Linux)"]
        AppA["应用层 (ivshmem.h / Rust API)"]
        AdaptA["OS 适配层 & PCI 驱动 (ax-driver / ko / uio)"]
        ProtoA["axivshmem 协议层 (Message V1 + Payload)"]
        AppA --> AdaptA --> ProtoA
    end

    subgraph GuestB["客户机 B"]
        AppB["应用层"]
        AdaptB["OS 适配层 & PCI 驱动"]
        ProtoB["axivshmem 协议层"]
        AppB --> AdaptB --> ProtoB
    end

    subgraph AxVisor["Hypervisor (AxVisor)"]
        AxVM_A["axvm: IvshmemPciFunction A\n(DirectPlanManager + MsixDoorbellSink)"]
        AxVM_B["axvm: IvshmemPciFunction B\n(DirectPlanManager + MsixDoorbellSink)"]
        Link["axdevice: IvshmemLink\n(槽位生命周期 / 门铃路由 / peer_epoch)"]
        Backing["SharedBarBacking\n(物理连续宿主内存页)"]
        AxVM_A <--> Link
        AxVM_B <--> Link
        Link --> Backing
    end

    AdaptA <-->|"BAR0 Trap (门铃/状态)\nBAR1 Trap (MSI-X) / vITS 中断"| AxVM_A
    AdaptB <-->|"BAR0 Trap / BAR1 Trap / vITS 中断"| AxVM_B
    ProtoA <-->|"BAR2 Stage-2 直映\n(State RO, Out_A RW, Out_B RO)"| Backing
    ProtoB <-->|"BAR2 Stage-2 直映\n(State RO, Out_A RO, Out_B RW)"| Backing
```

各层代码的明确职责如下：

- **`axdevice::ivshmem`（机制与资源层）**：`IvshmemLinkRegistry`、`IvshmemLink`、`IvshmemMemoryLayout`、`IvshmemDirectPlan`、`IvshmemRegisters`、`SharedMemory`。负责通信组注册表、槽位预留与回收、BAR2 静态切片计算、Stage-2 直映权限规划、门铃路由与 `peer_epoch` 推进。完全独立于具体 OS 和虚拟中断控制器。
- **`axvm::configured::devices::ivshmem_pci`（Hypervisor 设备适配层）**：`IvshmemPciModel`、`IvshmemPciFunction`、`MsixDoorbellSink`。负责解析客户机 TOML 配置、接入 `ResolvedDeviceGraph`、随 `Command.MemorySpace` 与 BAR 重定位更新 Stage-2 页表，以及把门铃/代际事件经虚拟 ITS 注入目标客户机。
- **`axivshmem`（`#![no_std]` 协议层）**：实现零堆分配的 `Message V1` SPSC 环形消息队列（`256 B` 槽位、`31` 槽）、`incarnation` 四步握手、多端 lane 切分（`IvshmemLaneLayout`）及可选的大载荷描述符（`IvshmemPayloadSession`）。
- **客户机驱动与适配层**：探测 PCI 设备并校验 `AXIV` 能力，按协商策略映射 BAR0/BAR2，管理中断或轮询，向上提供统一接口（公共 C ABI [`ivshmem.h`](../../apps/common/ivshmem/include/ivshmem.h) 或 Rust 接口）。

---

## 2. 共享内存布局与 Stage-2 权限隔离

### 2.1 BAR2 的四段静态分区

同一 `group_id` 内的所有客户机共享同一块宿主物理内存 `SharedMemory`，但它们各自的 PCI 总线可以为 BAR2 分配不同的客户机物理地址（GPA）。组内偏移统一相对于各自 BAR2 基址计算：

```text
BAR2 基址 + 0x0000  ┌──────────────────────────────────────────────────────────┐
                    │ State Table (固定 1 页 = 4 KiB)             [全局只读 RO] │
                    │   0x000 .. 4*max_peers : 各端 BAR0 STATE 镜像 (u32)       │
                    │   0x200 .. +8*max_peers: 各端 peer_epoch 计数 (u64 LE)   │
BAR2 基址 + 0x1000  ├──────────────────────────────────────────────────────────┤
                    │ Common 区 (common_size, 可选, 4 KiB 对齐)   [全局读写 RW] │
                    │   注: 开启 message_lanes 或 Write-Back 时必须为 0         │
+ 0x1000 + C        ├──────────────────────────────────────────────────────────┤
                    │ Peer 0 Output 区 (output_size, 4 KiB 对齐)                │
                    │   Peer 0: RW  |  其他 Peer: RO                           │
+ 0x1000 + C + S    ├──────────────────────────────────────────────────────────┤
                    │ Peer 1 Output 区 (output_size, 4 KiB 对齐)                │
                    │   Peer 1: RW  |  其他 Peer: RO                           │
                    │   ...                                                    │
sections_size       ├──────────────────────────────────────────────────────────┤
                    │ Reserved 尾区 (填充到 2 的幂次 bar2_size)     [未映射/Fault] │
                    └──────────────────────────────────────────────────────────┘
```

其中 $C = \text{common\_size}$、$S = \text{output\_size}$，槽位 $p \in [0, \text{max\_peers})$ 的关键偏移如下：

- **状态项偏移**：$4 \times p$（只读镜像各端写入 BAR0 `STATE` 寄存器的值）
- **代际项偏移**：$\text{0x200} + 8 \times p$（所有拓扑统一以 `0x200` 为基址，无需按节点数分支）
- **Output 区偏移**：$\text{0x1000} + C + p \times S$

### 2.2 为什么拆成 `sections_size` 和 `bar2_size`？

PCI BAR 地址解码器要求窗口大小必须是 **2 的幂次**（最小 `64 KiB`，raw 模式上限 `32 MiB`，`message_lanes` 模式上限 `256 MiB`）。但实际有效区段总长只有：

$$\text{sections\_size} = \text{0x1000} + C + \text{max\_peers} \times S$$

如果直接按 `bar2_size` 分配物理内存，100 个客户机的配置就会白白浪费大量连续物理页。因此 `IvshmemLink` 做了解耦：

1. **物理分配按 `sections_size`**：`SharedMemory` 只向宿主申请精确覆盖有效区段的连续物理页（例如 100-peer 典型配置约 `154 MiB`，而非 `256 MiB`）。
2. **Stage-2 映射按 `IvshmemDirectPlan`**：只为 `StateTable`、`Common`（若非零）和每个 `Output(p)` 从 `SharedMemoryGrant` 派生 `MappingLease`，**Reserved 尾区刻意保持未映射**。任何客户机越界访问 Reserved 尾区都会立即触发 Stage-2 缺页异常，而不会静默读写到邻近内存。

### 2.3 最关键的读写模型：写本地 Output，读远端 Output

初学者最容易困惑的问题是：**既然 B 只有 A Output 区的只读权限，B 怎么告诉 A “我已经收完消息，你可以复用槽位了”？**

答案是：**消息流和确认流各自写在发送该信息的一方自己的 Output 区里**。以 A、B 双向通信中“A 发送消息给 B”为例：

```mermaid
sequenceDiagram
    autonumber
    participant A as Peer A (写 Out_A, 读 Out_B)
    participant OutA as BAR2: Out_A (A=RW, B=RO)
    participant OutB as BAR2: Out_B (A=RO, B=RW)
    participant B as Peer B (写 Out_B, 读 Out_A)

    Note over A,OutA: A 写入数据与发送游标
    A->>OutA: 1. 将 Message V1 帧写入 Out_A[tx_tail] 槽位
    A->>OutA: 2. Release 原子更新 Out_A.tx_tail += 1
    A-->>B: 3. 写 BAR0 DOORBELL 通知 B (经 AxVisor 投递)

    Note over B,OutA: B 只读消费数据，写本地确认游标
    B->>OutA: 4. Acquire 读取 Out_A.tx_tail 与对应槽位数据
    B->>OutB: 5. Release 原子更新 Out_B.rx_head += 1 (归还 credit)

    Note over A,OutB: A 观察 B 的 Output 回收发送槽位
    A->>OutB: 6. Acquire 读取 Out_B.rx_head，确认可复用槽位
```

可以看到：

- **A 是 `Out_A` 的唯一写者**：负责写发送槽位和 `tx_tail`（发给 B 的数据），也负责写 `Out_A.rx_head`（针对 B 发给 A 的反向流量所做的确认）。
- **B 是 `Out_B` 的唯一写者**：负责写 B 的发送槽位/`tx_tail`，以及针对 A 流量的消费游标 `Out_B.rx_head`。
- 双方即使只拥有对端 Output 区的只读权限，也能完成全双工的背压控制、credit 回收、握手互认与大载荷确认。

### 2.4 Stage-2 直映的动态生命周期

绑定、MemorySpace 切换、BAR 重定位、peer reset/leave 和 teardown 均由 `GuestMappingPort` 在授权的 aperture 内向 VM control owner 提交 lease 变更。PCI trap 的发起 vCPU 将未完成的 exit 交给控制流程，不持锁等待自身暂停；成功确认再发布 Guest 可见 BAR/Command 状态。失败不得提前报成功，切根或失效不确定时关闭准入、持有旧/新租约，直到真实退休。详情见 [Stage-2 资源授权与退休](axvisor-stage2-ownership.md)。

---

## 3. PCIe 接口、发现协议与事件通知

### 3.1 PCI 设备身份与 `AXIV` 能力结构

为使标准 PCI 枚举器能够唯一识别并安全准入，设备暴露以下固定 PCI 头信息：

- **Vendor ID / Device ID**：`0x1af4` / `0x1110`（沿用标准 ivshmem ID 作为兼容锚点）
- **Class Code**：`0xff0000`（Vendor-specific）
- **Revision ID**：`3`（**强制要求 `3`**；历史 revision `1`/`2` 把缓存策略硬编码在版本号中，现行驱动一律拒绝）

设备通过 PCI Capability List 挂接一条 ID 为 `0x09`（Vendor-Specific）、版本为 `2`、总长 `36` 字节的 **`AXIV` 传输能力结构**，所有跨端驱动只需解析该结构即可完成完整自检：

| Capability 相对偏移 | 大小 | 字段 | 说明 |
| --- | ---: | --- | --- |
| `0x00` | 1 B | `cap_id` | 固定 `0x09`（Vendor Capability） |
| `0x01` | 1 B | `next_ptr` | 下一条 PCI Capability 偏移 |
| `0x02` | 1 B | `length` | 固定 `36` 字节 |
| `0x03` | 1 B | `version` | 固定 `2` |
| `0x04` | 4 B | `magic` | 小端 `0x5649_5841`（ASCII `"AXIV"`） |
| `0x08` | 2 B | `protocol` | `0x4000` = Normal Non-Cacheable；`0x4001` = Normal Inner Shareable Write-Back |
| `0x0a` | 2 B | `reserved` | 必须为 `0` |
| `0x0c` | 4 B | `features` | Bit 0：`PEER_EPOCH`；Bit 1：`MESSAGE_LANES`；Bit 2：`DOORBELL_BITMAP` |
| `0x10` | 4 B | `epoch_base_offset` | State Page 内代际表基址，固定 `0x200` |
| `0x14` | 4 B | `epoch_stride` | 相邻代际项步长，固定 `8` |
| `0x18` | 4 B | `common_size` | `common` 区字节数 |
| `0x1c` | 4 B | `output_size` | 单个 peer Output 区字节数 |
| `0x20` | 4 B | `max_peers` | 通信组槽位总数 |

### 3.2 三段 BAR 窗口与 BAR0 寄存器

| PCI BAR | 属性 | 用途 |
| --- | --- | --- |
| **BAR0** | 4 KiB 不可预取 MMIO | 控制、几何查询、门铃写入与事件状态（独占 1 个 4 KiB 页，避免 Linux UIO 映射暴露邻近 BAR） |
| **BAR1** | MSI-X BAR | MSI-X Table 与 PBA（当前固定 `1` 个中断向量） |
| **BAR2** | 2 的幂次、Prefetchable | Stage-2 直映共享内存窗口 |

BAR0 仅接受 **4 字节对齐的 32 位读写**（未定义对齐偏移读返回 `0`、写忽略；非对齐或越界访问返回错误）：

| BAR0 偏移 | 权限 | 名称 | 语义说明 |
| --- | --- | --- | --- |
| `0x00` | RO | `ID` | 本端槽位号 `peer_id` |
| `0x04` | RO | `MAXIMUM_PEERS` | 本通信组总槽位数 `max_peers` |
| `0x08` | RW | `INTERRUPT_CONTROL` | Bit 0 控制本端事件中断通知使能，其余位恒为 `0` |
| `0x0c` | WO | `DOORBELL` | 写入 `(target_peer_id << 16) | vector`（当前仅支持 `vector = 0`）；读返回 `0` |
| `0x10` | RW | `STATE` | 写入本端状态值，宿主同步发布到 BAR2 State Table 的 `4 * peer_id` 位置 |
| `0x14` | RW1C | `EVENT_STATUS` | Bit 0 = 收到数据门铃；Bit 1 = 某对端 `peer_epoch` 发生变化。**写 1 清零** |
| `0x18` | RO | `COMMON_SIZE` | `common` 区字节数 |
| `0x1c` | RO | `OUTPUT_SIZE` | 单端 `output` 区字节数 |
| `0x40..0x4c` | RW1C | `DOORBELL_SOURCE_BITMAP[0..3]` | 128 位门铃来源位图（覆盖最多 100 个槽位）：来源 `src` 对应 `word[src / 32]` 的 `bit (src % 32)`，**写 1 清零** |

> **为什么需要 `DOORBELL_SOURCE_BITMAP`？**
> 在 100 节点 Mesh 拓扑中，如果每次收到门铃中断都要遍历扫描 99 个远端 Output 区的游标，开销很大。有了这 4 个来源位图字，接收端只需读取位图即可精准获知“哪几个 peer 刚刚敲了门铃”，且来源身份由宿主根据发起写入的端点上下文自动填充，**发送方无法伪造来源位**。

### 3.3 门铃路由与 MSI-X 中断投递链路

```mermaid
flowchart LR
    A["Peer A 写 BAR0 0x0c\n(target << 16 | 0)"] --> B["IvshmemPciFunction\n附带真实 source = Peer A"]
    B --> C{"IvshmemLink::deliver_doorbell\n校验 vector=0 / target 在线"}
    C -->|"无效/离线"| Drop["按规范静默忽略\n(限频日志)"]
    C -->|"有效"| Sink["Target MsixDoorbellSink"]
    Sink --> Reg["置位 B BAR0:\nEVENT_STATUS.DOORBELL\nDOORBELL_SOURCE[A]"]
    Reg --> Pend["置位 B BAR1:\nMSI-X PBA Pending[0]"]
    Pend --> Gate{"B 的 INTERRUPT_CONTROL[0]==1\n且 MSI-X Enable & Unmasked?"}
    Gate -->|"否"| Wait["保留 Pending 位\n待 Unmask/Enable 时重投"]
    Gate -->|"是"| ITS["MsiEndpoint::signal_table\n经 vITS 注入 LPI 到 Guest B"]
```

**并发与防丢事件契约**：

- 多次连续门铃或状态变更会**合并（Coalesce）**成一次 `EVENT_STATUS` 置位和一次 MSI-X Pending，这符合共享内存无锁通知语义。
- **消费者必须遵守“先写内存序屏障 → 先 W1C 清除 BAR0 事件/来源位图 → 再检查共享环游标与 `peer_epoch`”的顺序**（类似 Linux 轮询后端的 `W1C then recheck`）。若顺序颠倒（先查内存再清状态位），窗口期新到达的门铃会被错误清除而导致漏唤醒。
- 当中断暂被屏蔽（如 `INTERRUPT_CONTROL=0` 或 MSI-X Masked）时，事件依然安全记录在 `EVENT_STATUS` 与 MSI-X PBA 中；一旦客户机重新打开使能或解除掩码，`MsixDoorbellSink::redeliver_pending()` 会自动补投挂起中断。

---

## 4. 双层生命周期与防串扰设计（`peer_epoch` vs `incarnation`）

在真实多虚拟机运行中，通信断连有两种完全不同粒度的场景：**虚拟机重启/替换**，以及**同一虚拟机内应用进程重启或通道重建**。`ivshmem` 将两者明确拆为两层：

| 对比维度 | 设备槽位代际 `peer_epoch` | 协议通道代际 `incarnation` |
| --- | --- | --- |
| **所有权** | **Hypervisor（`IvshmemLink`）独占写入** | **Guest 协议层（`IvshmemMessagePort`）独占写入** |
| **存放位置** | BAR2 State Table `0x200 + 8 * p`（64 位 LE，初始为 `1`） | Lane Header `0x18`（32 位非零）及 `0x34..0x38`（写入观测到的 `local_epoch`） |
| **何时递增** | 1) 端点 `reset`；2) 该槽位最后一个 `PeerReservation`/`PeerAttachment` 释放退出 | 同一个 backing 上重新调用 `begin_session()` / `begin_session_with_epoch()` |
| **跨休眠保留** | **是**。即使整个链路所有 VM 退出再重建，`link` 仍记住递增后的 `peer_epoch`（不回退） | 否。VM 重建或槽位清空后，`incarnation` 可能从 `1` 重新开始 |
| **通知方式** | 宿主清理该槽位后，向同组其余在线端推送 `EVENT_STATUS.PEER_EPOCH` | 写在本端通道头，由对端在轮询/读路径通过 `Acquire` 原子加载发现 |

### 4.1 为什么两者缺一不可？

1. **只靠 `incarnation` 不够**：假设 Peer B 崩溃退出并由一个新的 VM 实例 B' 接管同一个 `peer_id`。新 VM B' 内存是干净的，它第一次启动时 `incarnation` 仍从 `1` 开始，这与旧 B 死前的值可能一模一样！如果没有宿主递增 `peer_epoch`（且 `axivshmem` 在通道头发布 `local_epoch` 并在每次收发时校验对端 `peer_epoch` 未变），Peer A 就无法察觉对端已经换了新虚拟机，从而把旧环里的脏游标当成有效状态。
2. **只靠 `peer_epoch` 也不够**：如果 Peer B 内部的用户态进程只是退出重连（或调用了 `close` 再 `open`），VM 本身并未重启或复位 PCI 设备，`peer_epoch` 不会变化。此时需要由 `axivshmem` 递增 `incarnation`（禁止回绕到 `0`），让对端立刻识别旧会话失效并重新握手。

### 4.2 槽位回收流程（宿主侧）

当某端 VM 关闭或释放最后一个持有槽位的所有权句柄时，`IvshmemLink` 按严格顺序执行回收：

1. 由 VM control owner 确认该端旧 Stage-2 BAR2 映射退休，关闭并排空该端访问后再分离 `PeerAttachment`。尚未确认时保留槽位和 backing，不进入清零。
2. [`IvshmemLink::release_slot()`](../../virtualization/axdevice/src/ivshmem/link.rs) 在链路锁内将槽位标记为正在回收，清除 `State` 表项并保留共享内存引用。槽位在此阶段不可预约，也会阻止链路提前回收。
3. 释放链路锁，再清零该槽位的整段 `Output(p)`。共享内存的访问锁每次只保护一页清零，不会为整段输出区关闭本地中断。
4. 清零成功后重新取得链路锁，递增并发布 `peer_epoch`，再将槽位置为 `Vacant`。下一任 peer 不会读到前任遗留数据；清理失败不开放复用。
5. 向组内其余仍在线的客户机发送 `peer_epoch_changed` 事件（置位其 `EVENT_STATUS.PEER_EPOCH` 并触发 MSI-X）。
6. 最后一个预留、挂载、映射 lease 和有效访问均已退休时，销毁链接并由 `SharedMemory` owner 归还物理页。无法确认退休则保留，不以 registry 移除为释放依据。

---

## 5. `axivshmem` 传输协议：Lane 切分、Message V1 与大载荷

### 5.1 两种通道组织模式：`message_lanes` vs `raw`

- **多端 Lane 模式（`message_lanes = true`，默认）**：
  - 适用于 **`3..=100` 个 peer**，要求 `common_size == 0`。
  - 每个所有者 `owner` 的 `output_size` 会被均匀切分给其余 `max_peers - 1` 个远端，并向下对齐到 `4 KiB` 得到 **`lane_stride`**（必须 $\ge \text{8192 B}$）。
  - 映射规则：按远端 `target` 升序排列并**跳过 `owner` 自身**。即当 `target < owner` 时占第 `target` 份，当 `target > owner` 时占第 `target - 1` 份。
  - **严格准入**：通过 `IvshmemMessagePort::attach_lane()` 挂载时，传入的本地和远端切片长度必须**精确等于 `lane_stride`**，防止误把整个 Output 区当成单条 lane 挂载而踩坏邻近槽位通道。
- **双端 / Raw 模式（`message_lanes = false`）**：
  - 宿主底层支持 `1..=15` 个槽位，四类标准客户机适配层（`ivshmem.h` / Rust adapter）目前仅对双节点（`max_peers = 2`）开放该模式，此时整个 `Output` 区即是一条双向会话的单边半区。

### 5.2 单条 Lane 内部布局（零空洞 8 KiB 通道 + Payload 窗口）

无论在多端 Lane 模式还是双端模式下，每一条单向可写半区都遵循完全相同的内存布局：

```text
偏移 0x0000 ┌──────────────────────────────────────────────────────────────┐
            │ 256 B 原子控制头 (IvshmemMessageHeaderLayout, 256B 对齐)     │
            │   0x00..0x14: magic(0x49565348), version(2), 几何自检字段     │
            │   0x18..0x20: incarnation, peer_incarnation, session_state   │
            │   0x24..0x28: tx_tail, rx_head                               │
            │   0x2c..0x38: features, feature_incarnation, local_epoch(64) │
            │   0x40..0x4c: payload_offset, payload_len, seq, ack_seq      │
偏移 0x0100 ├──────────────────────────────────────────────────────────────┤
            │ 31 个 Message V1 槽位 (31 × 256 B = 7936 B)                  │
            │   每个槽位: 24 B 帧头 + 最多 232 B 分片载荷                   │
偏移 0x2000 ├──────────────────────────────────────────────────────────────┤
            │ Direct Payload 共享载荷窗口 (从 8192 B 到 lane_stride 末尾)   │
            │   (通道恰好占满 2 个 4 KiB 页，与页对齐的 Payload 之间零空洞)  │
            └──────────────────────────────────────────────────────────────┘
```

### 5.3 会话四步握手与断线判定

`IvshmemMessagePort` 通过双端各自修改自己控制头中的 `incarnation`、`peer_incarnation` 与 `session_state` 完成去中心化无锁握手：

1. **发布（`begin_session_with_epoch`）**：选定非零递增 `incarnation`（写入当前 `local_epoch` 与请求的 `features`），将本地状态置为 `SEEKING(1)`，此时本地状态为 `WaitingForPeer`。
2. **发现并互认（`poll_handshake`）**：读到对端合法的 `SEEKING` 或 `ACKNOWLEDGED` 头及非零 `peer.incarnation` 后，将对端代际写入本端 `peer_incarnation`，并把本端 `session_state` 升为 `ACKNOWLEDGED(2)`。
3. **双边确认就绪**：当且仅当本端观测到**对端同样把 `peer_incarnation` 指向本端、处于 `ACKNOWLEDGED(2)`、且双方 `tx_tail`/`rx_head` 游标窗口匹配**时，状态进入 `Ready`。
4. **连接与运行时持续守卫**：调用 `try_connect()` 拆出收发端点（并锁定当前 `peer_epoch` 快照）。之后每一次发送、接收或载荷操作都会校验：
   - 本端与对端的 `incarnation` 未改变；
   - 对端仍处于 `ACKNOWLEDGED` 状态；
   - 对端发布的 `local_epoch` 与连接时快照一致；
   - 双端环游标差值不超过 `IVSHMEM_RING_CAPACITY (31)`。
   任何一项破坏立即返回 `SessionLost`，上层必须丢弃旧端点并关闭句柄（C ABI 返回 `-EPIPE`）。

### 5.4 两条数据通路的分工

#### 通路 A：Message V1 环形队列（控制面 / 短消息 / 流式分片）

- 每槽 `256` 字节，包含 `24` 字节小端序帧头（`version=1`、`flags=FIRST|LAST|ABORT`、`header_len=24`、`fragment_len`、`message_id`、`message_len`）和最多 `232` 字节数据分片。
- **非阻塞流式分片**：支持发送大于 `31 × 232 B` 的任意长度消息。环满时 `try_write()` 返回进度 `0` 且保留发送中上下文（禁止消息交错），等待对端推进 `rx_head` 后继续续传。
- **公共 C ABI 记录语义（`ivshmem.h`）**：在 Message V1 之上提供定界记录封装 `ivshmem_send()` / `ivshmem_recv()`，单条记录长度为 `1..=48` 字节（`IVSHMEM_MAX_RECORD_BYTES`）。接收端可先预览帧头尺寸，若传入缓冲区不足，返回 `-ENOSPC` 且**不推进 `rx_head`**（记录保留在环内供下次扩大缓冲读取）。

#### 通路 B：Direct Payload 共享载荷窗口（大块数据零拷贝）

当双方都在 `features` 中开启 `IvshmemFeatures::PAYLOAD_DESCRIPTOR`（bit 0）且 `lane_stride > 8192` 时可用，专门服务于图像/张量/批量基准数据等大载荷传输：

1. **获取发送额度（Credit）**：写端检查 `payload_sequence == peer.payload_ack_sequence`（当前只允许 1 个在途载荷，需严格按序号推进）。未确认则返回 `Busy` / `-EAGAIN`。
2. **原地写入并发布**：写端调用 `publish_payload()` / `ivshmem_write_shared()`，在**本端** Payload 窗口 `[0x2000 + offset .. +len]` 直接原地填充字节，随后更新本地头部的 `payload_offset`、`payload_len` 与递增后的 `payload_sequence`。
3. **原地读取并释放**：读端校验对端新发布的严格递增序号与边界后，通过只读视图 `IvshmemPayloadView` / `ivshmem_read_shared()` 原地消费数据（Rust 侧绝不暴露 `&[u8]`/`&mut [u8]` 给裸共享内存，防止编译器重排序/非原子撕裂，统一通过有界 `read_bytes`/`write_bytes` 访问；C 回调指针仅在当次调用栈内有效），最后在**本端**写入 `payload_ack_sequence = sequence` 归还额度。

### 5.5 公共 C ABI 错误码契约

| 返回值 | 含义与上层应对策略 |
| --- | --- |
| `-EDESTADDRREQ` | 当前设备配置有多个远端（`max_peers > 2`），不能使用 `ivshmem_open()`，须先调用 `ivshmem_list_peers()` 再按槽位调用 `ivshmem_open_peer(peer_id)`。 |
| `-EAGAIN` | 握手尚未完成、发送环满/载荷额度未归还，或限时内无新消息到达；属于可重试状态，且未发布的数据不会被部分提交。 |
| `-ENOSPC` | `ivshmem_recv()` 传入缓冲小于待读取记录长度；原记录仍在队列中，扩大缓冲区重试即可。 |
| `-EPIPE` | 对端退出、设备复位或会话失效；当前句柄已被锁定，必须关闭旧句柄后重新 `open` 建立新会话。 |

---

## 6. 缓存一致性策略与四端客户机适配

### 6.1 `write-back` vs `non-cacheable`

创建 link 时由 `SharedMemoryRequest` 提交大小、对齐和内存类型。Host provider 通过现有 `ax-mm::SharedBuffer` 提供实际持有 WB 页或动态 NC owner 的 `SharedMemory`，不从裸帧重造 owner。属性不匹配立即拒绝，不回退。所有 peer 共用这一属性，`IvshmemDirectPlan` 只从真实 grant 派生，PCI capability 报告已确认的实际类型。修改属性须先退休旧 link。

Host 和遵守协议的 Guest 的有效内存属性必须相容。Stage-2 NC 本身并非对任意 ARM Stage-1 的属性强制；flush 或 doorbell 不能修复冲突别名。保留现有 raw-byte/atomic 访问方式，不为 Guest 并发写构造独占 Rust 引用。协议值如下：

| 策略 | `AXIV` 协议号 | 默认适用场景 | 硬件与拓扑约束 |
| --- | --- | --- | --- |
| **`write-back`** | `0x4001` | `message_lanes = true` 默认 | **仅支持 AArch64 宿主**；要求 `common_size == 0`；宿主与所有客户机必须处于同一 Inner Shareable 一致性域并全部采用 Normal Inner Shareable WB 映射 |
| **`non-cacheable`** | `0x4000` | `message_lanes = false` 默认 | 客户机必须使用 **Normal Non-Cacheable** 映射（禁止 Device 内存属性，因为协议依赖 32 位原子指令及非对齐访问语义） |

> **为什么 `write-back` 要求 `common_size == 0`？**
> `common` 区允许多个客户机同时写入。在 Write-Back 模式下，多写者共享同一缓存行会产生严重伪共享与跨核缓存行乒乓；且规范规定单写多读模型已能满足所有通信需求，因此直接从配置校验层面禁止 WB 与非零 `common_size` 并存。

### 6.2 客户机 OS 适配层实现差异

| 客户机 | 发现与映射路径 | 通知与同步方式 |
| --- | --- | --- |
| **ArceOS** | `ax-driver` 的 `pci::ivshmem` 通过 `rdrive` 探测唯一端点，由 `take_single_endpoint()` 移交寄存器与 BAR2 物理范围及策略；应用层由 `apps/arceos/ivshmem-pci` 封装为安全接口。 | 支持 MSI-X 中断绑定（`PciIrqLease`）与轮询回退。 |
| **StarryOS** | 内核驱动挂载 `/dev/ivshmem`（管理节点）与 `/dev/ivshmem*`（peer/auto 节点）；通过 `ioctl`（`IVSHMEM_LIST_PEERS`、`IVSHMEM_PAYLOAD_INFO`、`IVSHMEM_SHARED_ARG`）及受限 `mmap` 暴露给用户态，内核在 `mmap` 与操作时校验 `peer_epoch` 租约与本端写/对端只读权限。 | 硬中断仅通过原子变量收集 `EVENT_STATUS` 与来源位图，交由延迟服务唤醒 `PollSet`；C 应用链接 `starry_ivshmem.c` 实现 `ivshmem.h`。 |
| **Zephyr** | 编译期设备树中的 ECAM、PCI 内存窗口与 ITS 资源必须与 AxVisor 的 `ResolvedDeviceGraph` 对齐；`tgos_ivshmem_zephyr.c` 负责 PCI 绑定、MMU 映射与 MSI-X 挂接，`ivshmem_zephyr.c` 实现公共 C ABI。 | 通过 Zephyr 原生 MSI-X IRQ 唤醒线程或轮询。 |
| **Linux** | 用户态链接 `liblinux_ivshmem.a`：通过 sysfs 校验 `class=0xff0000`、`rev=3` 与 `AXIV v2`。**NC 模式** mmap sysfs `resource2_wc`（配合 `uio_ivshmem.ko` 收 MSI-X 中断或轮询）；**WB 模式**必须通过专用内核模块 [`ivshmem.ko`](../../apps/linux/ivshmem/bar2-wb/ivshmem.c) 提供的 `/dev/tgos-ivshmem-<BDF>` 获取 arm64 `Normal Inner Shareable WB` 映射，严禁回退使用 `resource2_wc`。 | `message_lanes` 多端默认使用带门铃与来源位图的轮询后端；双端 NC 演示使用 `uio_ivshmem.ko` 验证真实用户态 MSI-X 中断。 |

---

## 7. 配置契约、验证矩阵与排查指引

### 7.1 客户机 TOML 配置契约

同一通信组内所有客户机必须配置相同的 `group_id`、`max_peers`、`common_size`、`output_size`、`message_lanes` 与 `bar2_cache`，并分配互不重复的 `peer_id`（`0..max_peers`）：

```toml
[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
group_id = 9
peer_id = 0
max_peers = 4
output_size = 0x18000
# 以下字段可省略，省略时的默认值：
# common_size = 0
# message_lanes = true
# bar2_cache = "write-back"   # message_lanes=true 时默认 write-back；false 时默认 non-cacheable
```

以该配置为例：`output_size = 96 KiB` 均分给其余 `3` 个远端，每条定向 lane 步长为 `32 KiB`（前 `8 KiB` 为 Message V1 通道，后 `24 KiB` 为载荷窗口）；State Table（`4 KiB`）+ 4 个 Output 区共 `0x61000` 字节（物理分配），向上取整到 2 的幂次 `bar2_size = 0x80000`（512 KiB PCI BAR 窗口）。

### 7.2 核心验证入口

- **QEMU 99 端全网状压力测试（CI 主入口）**：验证 99 个 ArceOS 客户机两两全连通（4851 个双向 pair、9702 条有向通道）的初始化、数据交换与确认回收：
  ```sh
  cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mesh
  ```
- **QEMU 四 OS 异构互通（手工用例，需配套 Linux/Zephyr/StarryOS 镜像产物）**：验证 ArceOS、Zephyr、StarryOS、Linux 四个客户机两两双向互通：
  ```sh
  cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mix
  ```
- **Orange Pi 5 Plus 实板基准测试**：验证 Linux ↔ Zephyr 双向大载荷零拷贝传输与带宽：
  ```sh
  cargo xtask axvisor test board \
    --board orangepi-5-plus --test-case ivshmem-benchmark \
    --board-type OrangePi-5-Plus
  ```

### 7.3 分层排查定位路径

遇到故障时，按“**PCI 枚举 → BAR2 映射 → 协议/通知**”三步自底向上排查：

| 故障现象 | 根因层 | 重点核对项 |
| --- | --- | --- |
| 客户机找不到设备或驱动拒绝探测 | PCI 枚举 / 固件配置层 | 1) 是否挂载到对应架构 PCI 根总线；2) Revision 是否为 `3`、`AXIV` 能力版本是否为 `2`；3) Zephyr 编译期 DTS 中的 ECAM/PCI 窗口是否覆盖实际分配的 BAR2 大小。 |
| 设备已枚举，但读写 BAR2 触发缺页/异常 | BAR2 / Stage-2 映射层 | 1) 客户机是否开启了 PCI `Command.MemorySpace`；2) 是否误写只读区（State Table / 对端 Output）或越界访问 Reserved 尾区；3) Linux WB 模式是否遗漏加载 `ivshmem.ko` 而误用了 `resource2_wc`。 |
| BAR2 可正常访问，但握手超时或收发无响应 | 协议状态 / 中断通知层 | 1) 同组各端 `group_id`/`max_peers`/`output_size`/`message_lanes` 是否完全一致；2) `peer_epoch` 是否因对端重启而递增（触发 `-EPIPE`）；3) 中断模式下 `INTERRUPT_CONTROL[0]`、MSI-X 使能及“先 W1C 清 `EVENT_STATUS`/来源位图再查共享内存”顺序是否正确。 |
