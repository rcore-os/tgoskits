# AxVisor ivshmem 实现总览

AxVisor 的 `ivshmem-pci` 虚拟设备让同一通信组内的客户机通过共享内存交换消息和载荷。宿主分配共享页并控制各客户机的写权限。客户机通过 PCI 发现设备，经共享环发送消息，并用门铃通知对端。应用通过各操作系统的 ivshmem 接口打开会话。

## 1. 设备与共享内存

虚拟机清单中的 `group_id` 选择共享链路，`peer_id` 选择链路中的本端槽位。同一链路的设备各有私有 PCI 寄存器，它们的 BAR2 映射指向同一组宿主物理页。`IvshmemPciModel` 将设备接到目标机型的默认 PCI 根总线，当前运行依赖 AArch64 提供的虚拟 ITS 消息中断控制器。[设备模型](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs)

### 1.1 整体架构

图中取同一通信组的两个客户机，展示从应用到共享页的路径。`axvm` 把每个客户机的 PCI 端点与 `axdevice` 管理的共享链路接起来。每个客户机内的适配层建立 BAR 映射并接入 `axivshmem`，由 `axivshmem` 管理应用使用的会话。

```mermaid
flowchart TB
    subgraph A["客户机 A"]
        AppA["应用"] --> GuestA["客户机适配与 axivshmem 会话"]
    end
    subgraph B["客户机 B"]
        AppB["应用"] --> GuestB["客户机适配与 axivshmem 会话"]
    end
    subgraph Host["AxVisor"]
        PciA["A 的 PCI 端点"]
        PciB["B 的 PCI 端点"]
        Link["axdevice 共享链路"]
        Mem["BAR2 共享页：状态与各端输出区"]
    end
    GuestA <-->|"BAR0 / BAR1"| PciA
    GuestB <-->|"BAR0 / BAR1"| PciB
    PciA <-->|"门铃与事件"| Link
    PciB <-->|"门铃与事件"| Link
    Link -->|"分配共享页、管理代际"| Mem
    GuestA <-->|"BAR2：写 A、读 B"| Mem
    GuestB <-->|"BAR2：写 B、读 A"| Mem
```

客户机直接读写 BAR2 中的消息和载荷。BAR0 用于敲门铃与查看待处理事件，BAR1 中的 MSI-X 表用于配置中断投递。中断可用时，AxVisor 经目标客户机的虚拟 ITS 投递 MSI-X。轮询后端也可以读取事件寄存器和协议状态来推进会话。[设备资源与中断](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs) · [轮询后端](../../apps/linux/ivshmem/lib/backend_polling.c)

### 1.2 PCI 接口

客户机枚举 PCI class `0xff0000`、revision `3` 的设备，并读取版本为 `2` 的厂商能力 `AXIV`。该能力描述 BAR2 几何、状态页代际布局和传输特性。`protocol = 0x4000` 表示 Normal-NC，`0x4001` 表示 Normal-WB。特性位 0、1、2 分别表示 `peer_epoch`、可选的 `message_lanes` 和 `doorbell_bitmap`。[PCI 探测](../../drivers/ax-driver/src/pci/ivshmem.rs)

| PCI 窗口 | 用途 |
| --- | --- |
| BAR0 | 本设备的寄存器页，提供槽位号、共享区几何、状态和门铃。 |
| BAR1 | MSI-X 表和待处理位图（PBA），供客户机设置消息中断。 |
| BAR2 | 可预取的共享内存窗口，包含状态页、可选 common 区和各槽位的输出区。 |

BAR0 是一页 4 KiB 的独立寄存器空间。客户机读取槽位号和区域大小，写门铃给对端，并读取本端待处理事件。[寄存器定义](../../virtualization/axdevice/src/ivshmem/registers.rs)

| BAR0 偏移 | 作用 |
| --- | --- |
| `0x00`、`0x04` | 读取本端 `peer_id` 和整组的 `max_peers`。 |
| `0x08` | `INTERRUPT_CONTROL` 的 bit 0 控制通知使能。 |
| `0x0c` | 写门铃。高 16 位是目标 `peer_id`，低 16 位是向量，当前支持向量 `0`。 |
| `0x10` | 读取或写入本端状态。宿主将写入值发布到 BAR2 状态页的本端状态项。 |
| `0x14` | `EVENT_STATUS` 的 bit 0 表示数据门铃，bit 1 表示 `peer_epoch` 变化。写 1 清除对应位。 |
| `0x18`、`0x1c` | 读取 common 区和单个输出区的字节数。 |
| `0x40`、`0x44`、`0x48`、`0x4c` | 数据门铃来源位图。来源 `peer_id` 对应第 `peer_id / 32` 个字中的第 `peer_id % 32` 位，写 1 清除对应位。 |

宿主根据发起写入的端点确定来源。目标槽位离线、超出配置范围或向量不受支持时，门铃被忽略。对在线目标，事件先记入 BAR0，再进入 MSI-X 待处理状态。通知使能、MSI-X 使能和屏蔽状态共同决定何时投递中断。多个通知可以合并，客户机应检查共享环游标和 `peer_epoch` 来判断实际进度。[门铃路由](../../virtualization/axdevice/src/ivshmem/link.rs) · [中断投递](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs)

### 1.3 BAR2 布局与访问权限

`LinkProfile` 根据 4 KiB 状态页、可选 common 区和每个槽位的输出区计算 BAR2 的幂二窗口。窗口最小为 64 KiB，lane 配置最大为 256 MiB，raw 配置最大为 32 MiB。`SharedBarBacking` 只为实际区间分配物理页。`IvshmemDirectPlan` 按区间建立二阶段页表映射，因此 BAR2 末尾的对齐填充没有共享页支撑。[链路配置](../../virtualization/axdevice/src/ivshmem/link.rs) · [映射计划](../../virtualization/axdevice/src/ivshmem/plan.rs)

| BAR2 区间 | 客户机权限与内容 |
| --- | --- |
| 状态页 | 所有客户机只读。每槽 4 字节状态项从页首开始，每槽 8 字节的 `peer_epoch` 从 `0x200` 开始。 |
| common 区 | 配置了这一段时，同组客户机均可读写。启用 message lanes 或选择 WB 时必须将其设为零。 |
| 各槽位的输出区 | 所有者可读写，其余客户机只读。消息、消费游标和确认均由各自的所有者写入。 |

`IvshmemPciFunction` 根据当前 BAR2 地址和 PCI Command 的 `Memory Space` 位管理映射。客户机关闭该位时，宿主撤销 BAR2 映射。重新开启或重定位 BAR 时，宿主按当前地址和解码状态更新映射。[区间权限](../../virtualization/axdevice/src/ivshmem/layout.rs) · [PCI 映射管理](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs)

以 `S = output_size`、`C = common_size` 计，槽位 `p` 的输出区从 BAR2 偏移 `0x1000 + C + p × S` 开始，占 `S` 字节。状态项的偏移为 `4 × p`，代际项的偏移为 `0x200 + 8 × p`。这些偏移相对于 BAR2 基址，各客户机仍使用自身 PCI 总线分配的 BAR 地址。[共享内存布局](../../virtualization/axdevice/src/ivshmem/layout.rs)

### 1.4 槽位生命周期

`IvshmemLinkRegistry` 为每个组管理共享链路和槽位预留。运行端持有预留，退出时先撤销 BAR2 映射，再分离端点。最后一个预留释放后，`IvshmemLink` 清理该槽位的状态项和输出区、递增 `peer_epoch`，再将槽位归还为 `Vacant`。对端据此识别失效会话，同号重建的客户机可以在清理后接管槽位。[链路与槽位管理](../../virtualization/axdevice/src/ivshmem/link.rs)

宿主在设备复位时也会清除状态项并更新代际，此时槽位仍由当前客户机持有。普通应用关闭并重开一条 lane 时，Message V1 用协议头里的会话代际（`incarnation`）识别新旧会话。宿主 `peer_epoch` 记录设备槽位的生命周期，协议 `incarnation` 记录这个设备上各条会话的生命周期。[槽位复位](../../virtualization/axdevice/src/ivshmem/link.rs) · [会话状态](../../virtualization/axivshmem/src/ivshmem/mod.rs)

## 2. 消息与应用接口

`axivshmem` 在共享输出区上实现 Message V1 的会话、消息环和载荷描述符。设备发现、页表映射和通知由客户机适配层负责。采用这种分工后，各客户机可以使用同一套环布局和会话语义。[axivshmem 协议包](../../virtualization/axivshmem/README_CN.md)

### 2.1 通道与会话

启用 `message_lanes` 时，`IvshmemLaneLayout` 在每个本端输出区为每个远端划出一条独立 lane。每条 lane 的前 8192 字节包含 256 字节协议头和 31 个 256 字节槽。共享载荷窗口从偏移 8192 开始，大小取决于 lane 步长。双节点配置也可以关闭 lanes，以各自的整个输出区建立一条会话。[lane 布局](../../virtualization/axivshmem/src/ivshmem/lanes.rs) · [Message V1 布局](../../virtualization/axivshmem/src/ivshmem/mod.rs)

每个所有者的 lane 按远端 `peer_id` 递增排列，跳过本端槽位号。一对客户机的双向会话占用两条 lane，每端的输出区各有一条。以 A 发给 B 为例，发送槽和发送游标在 A 的 lane，B 对这些消息的消费游标在 B 的 lane。发送方根据对端发布的消费进度判断哪些槽可以复用。[lane 定位](../../virtualization/axivshmem/src/ivshmem/lanes.rs) · [共享环实现](../../virtualization/axivshmem/src/ivshmem/channel.rs)

`IvshmemMessagePort::begin_session()` 发布本端会话代际，双方各自确认对端代际后，`IvshmemSessionState` 进入 `Ready`。下图展示会话就绪后，一条普通记录的发布与消费顺序。图中的 BAR2 参与者代表两端直接访问的一组共享页。[会话实现](../../virtualization/axivshmem/src/ivshmem/mod.rs)

```mermaid
sequenceDiagram
    participant A as 发送端 A
    participant Mem as BAR2 共享页
    participant B as 接收端 B
    A->>Mem: 写 A 的消息槽，再发布发送游标
    A-->>B: 通过 AxVisor 敲门铃
    B->>Mem: 读取 A 的发送游标和已发布消息
    B->>Mem: 在 B 的输出区更新消费游标
    A->>Mem: 读取 B 的消费游标，确认可复用的槽
```

接收端由中断唤醒或主动轮询环。协议检查双方会话代际，如果本端或远端代际变化、对端撤回确认，旧会话随之失效。应用关闭旧句柄并重新打开，由收发操作推进下一轮握手。[会话状态判定](../../virtualization/axivshmem/src/ivshmem/mod.rs)

### 2.2 应用记录与共享载荷

公共 C ABI `ivshmem.h` 提供 `ivshmem_list_peers()` 和 `ivshmem_open_peer()`，分别用于查询可寻址的远端槽位和按槽位打开会话。双端应用可用 `ivshmem_open()`。`ivshmem_send()` 和 `ivshmem_recv()` 交换 1 至 48 字节的完整应用记录。收发调用的超时包含握手，确认会话失效后返回 `-EPIPE`。[应用接口](../../apps/common/ivshmem/include/ivshmem.h)

需要传输大块数据时，双方按会话协商载荷描述符功能。`ivshmem_write_shared()` 获得发送额度后在本端载荷窗口写入数据，再发布偏移、长度和序号。`ivshmem_read_shared()` 校验描述符，消费载荷并在本端输出区确认。发送方收到确认后可以复用载荷窗口。Rust 的 `IvshmemPayloadWriter::write_bytes()` 和 `IvshmemPayloadView::read_bytes()` 提供有界访问。[载荷协议](../../virtualization/axivshmem/src/ivshmem/payload.rs) · [C 载荷接口](../../apps/common/ivshmem/include/ivshmem.h)

`ivshmem_list_peers()` 包含尚未上线的可寻址槽位，`ivshmem_open_peer()` 可以先返回句柄，收发调用再等待握手。C ABI 的 `timeout_ms = 0` 表示尝试一次，正值最多为 `60000`。同一个句柄上的调用应串行执行，载荷回调中的共享内存指针只在当次回调内有效。[句柄和超时契约](../../apps/common/ivshmem/include/ivshmem.h)

| 应用侧返回值 | 如何处理 |
| --- | --- |
| `-EDESTADDRREQ` | 当前配置有多个远端槽位，选择目标后调用 `ivshmem_open_peer()`。 |
| `-EAGAIN` | 握手、发送额度或待接收数据在限时内未就绪，可按应用的超时策略再次尝试。 |
| `-ENOSPC`（接收记录） | 下一条记录仍在队列中，扩大接收缓冲后再次读取。 |
| `-EPIPE` | 会话已失效，关闭并重开。若错误发生在发布之后，应由应用按自身的消息语义判断是否重发。 |

### 2.3 客户机适配

各适配层负责把 PCI 资源、缓存属性和通知接到 Message V1 会话。应用通过该平台的入口访问共享环和载荷。

| 客户机 | 应用入口与设备职责 |
| --- | --- |
| ArceOS | `IvshmemDevice::discover()` 探测端点，Rust `ivshmem_*` 接口提供槽位查询、会话和载荷操作。[ArceOS 适配](../../apps/arceos/ivshmem-pci/src/ivshmem.rs) |
| StarryOS | 内核通过 `/dev/ivshmem*` 提供会话，并限制载荷 `mmap` 的范围和权限。C 适配层实现 `ivshmem.h`。[内核设备接口](../../os/StarryOS/kernel/src/pseudofs/dev/ivshmem.rs) · [C 适配](../../apps/starry/ivshmem/src/starry_ivshmem.c) |
| Zephyr | `tgos_ivshmem_zephyr.c` 绑定 PCI、MMU 和 MSI-X，`ivshmem_zephyr.c` 提供公共 C ABI。[设备驱动](../../apps/zephyr/ivshmem/src/tgos_ivshmem_zephyr.c) · [C 适配](../../apps/zephyr/ivshmem/src/ivshmem_zephyr.c) |
| Linux | 应用链接 `liblinux_ivshmem.a`。消息 lane 通过轮询推进会话。WB 由 `ivshmem.ko` 提供 `/dev/tgos-ivshmem-<BDF>` 映射，NC 通过 PCI sysfs `resource2_wc` 映射 BAR2。[Linux 适配](../../apps/linux/ivshmem/lib/backend_polling.c) · [WB 模块](../../apps/linux/ivshmem/bar2-wb/ivshmem.c) |

Linux 双端中断演示使用 `message_lanes = false` 和 `bar2_cache = "non-cacheable"`。该配置通过 `uio_ivshmem.ko` 把 PCI MSI-X 事件交给用户态，`linux-ivshmem-subscriber` 要实际收到中断并完成消息交换。`tgosimages` 从同一 TGOSKits 提交取得所需模块和订阅程序源码，再用镜像配套的 Linux 构建目录编译模块。[订阅程序的中断判定](../../apps/linux/ivshmem/message-peer/src/main.rs) · [NC 双端会话装配](../../apps/linux/ivshmem/message-peer/src/ivshmem.rs)

## 3. 配置与运行

为同一通信组配置客户机时，每台客户机的 `[[devices.virtual]]` 条目选择 `model = "ivshmem-pci"`。组内各端使用相同的 `group_id`、槽位总数、区域几何、lane 设置和缓存策略，各用一个唯一的 `peer_id`。[配置解析](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs) · [四端配置示例](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/configs/peer-0.toml)

### 3.1 拓扑与缓存策略

`peer_id` 的取值为 `0..max_peers`，上界不含。`output_size` 是每个槽位的输出区大小，必须是正的 4 KiB 倍数。`common_size` 默认是零，配置非零值时也必须按 4 KiB 对齐。[`IvshmemPciOptions`](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs) · [`LinkProfile`](../../virtualization/axdevice/src/ivshmem/link.rs)

| 配置项 | 当前规则 |
| --- | --- |
| `message_lanes = true` | 默认配置，允许 `3..=100` 个槽位。将 `output_size` 平均分给 `max_peers - 1` 个远端，再向下对齐到 4 KiB，得到的 lane 步长须至少为 8192 字节。`common_size` 必须为零。 |
| `message_lanes = false` | 四类客户机适配只接纳双节点。宿主的 raw 共享区可配置 `1..=15` 个槽位，供使用该布局的客户机访问。 |
| `bar2_cache` | 可显式设为 `"write-back"` 或 `"non-cacheable"`。省略时，lane 配置使用 WB，raw 配置使用 NC。 |

WB 要求 AArch64 宿主、零 common 区，以及组内客户机在同一 CPU 一致性域内采用兼容的 Normal Inner Shareable WB 映射。Linux 的 WB 客户机应从 `ivshmem.ko` 获取 BAR2 映射。Zephyr 编译时设置的 ECAM、PCI 内存窗口和 ITS 应与 AxVisor 分配给该虚拟机的资源匹配，PCI 内存窗口要容纳实际规划的 BAR。[Linux 映射选择](../../apps/linux/ivshmem/lib/discovery.c) · [平台配置约束](../../.agents/skills/arch-platform-porting/SKILL.md)

### 3.2 四端配置示例

QEMU 的 `ivshmem-mix` 为四个客户机分别设置 `peer_id = 0`、`1`、`2`、`3`。下面是 `peer_id = 0` 的条目，其余三台客户机在各自清单中使用相同的组和几何。省略的 `message_lanes`、`common_size` 和 `bar2_cache` 分别采用 `true`、`0` 和 `write-back`。[ArceOS 客户机清单](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/configs/peer-0.toml)

```toml
[[devices.virtual]]
id = "ivshmem0"
model = "ivshmem-pci"
group_id = 9
peer_id = 0
max_peers = 4
output_size = 0x18000
```

每个输出区是 96 KiB，分成三个 32 KiB 的 lane。每条 lane 前 8 KiB 用于协议头和消息槽，剩余 24 KiB 是该方向的载荷窗口。状态页和四个输出区共占 `0x61000` 字节，PCI 分配的 BAR2 窗口向上取整为 `0x80000` 字节。窗口大小决定 PCI 地址空间需求，载荷大小由 lane 步长决定。[四端用例配置](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/README.md) · [窗口大小计算](../../virtualization/axdevice/src/ivshmem/link.rs)

### 3.3 运行入口

仓库提供跨操作系统互通、多端拓扑和板卡载荷三类入口。各入口的配置定义客户机镜像、设备资源和成功判定。

| 用例 | 覆盖行为与入口 |
| --- | --- |
| QEMU `ivshmem-mix` | ArceOS、Zephyr、StarryOS 和 Linux 四端互发数据并确认。[用例说明](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/README.md) |
| QEMU `ivshmem-mesh` | 生成 99 个 ArceOS 客户机，检查每端与其余 98 端的数据和确认交换。[拓扑生成](../../test-suit/axvisor/qemu/aarch64/ivshmem-mesh/prepare-vms.py) · [用例定义](../../test-suit/axvisor/qemu/aarch64/ivshmem-mesh/tests/ivshmem-mesh.toml) |
| Orange Pi 5 Plus `ivshmem-benchmark` | Linux 发出共享载荷，Zephyr 读完并原样回传，Linux 收回后全量校验。记录 Linux 的发送和接收带宽。 [板卡基准说明](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md) |

从仓库根目录通过 `cargo xtask` 运行 QEMU 用例。混合用例需要含 `ivshmem-mix/` 产物的平台镜像包，网状用例会从当前源码构建 ArceOS 客户机。两者可按需单独运行。[镜像输入与执行方式](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/README.md) · [持续集成入口](../../.github/ci/checks/axvisor.toml)

```sh
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mix
cargo xtask axvisor test qemu --arch aarch64 --test-case qemu/aarch64/ivshmem-mesh
```

混合用例要求每个客户机输出 `IVSHMEM_PAIRWISE_PASS`，其中 `rx=3 ack=3`。网状用例要求每端 `rx=98 ack=98`。[四端判定](../../test-suit/axvisor/qemu/aarch64/ivshmem-mix/README.md) · [网状判定](../../test-suit/axvisor/qemu/aarch64/ivshmem-mesh/tests/ivshmem-mesh.toml)

板卡用例从同批镜像启动 Zephyr 与 Linux，使用 `ivshmem_write_shared()` 和 `ivshmem_read_shared()` 在两个方向交换完整载荷。按板卡说明准备镜像、设备树和板上文件后，从仓库根目录运行以下命令。 [板卡准备与判定](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

### 3.4 常见排查入口

先确认设备能被枚举，再检查 BAR2 是否可访问，最后检查会话和通知。这样可以判断问题发生在 PCI 与内存映射阶段，还是发生在对端握手或传输阶段。

| 表现 | 优先核对 |
| --- | --- |
| 找不到设备或驱动拒绝绑定 | 核对客户机清单、PCI 根总线、revision `3` 和 `AXIV` 版本 `2`。Zephyr 同时核对编译期和运行时的 PCI 资源。[PCI 探测](../../drivers/ax-driver/src/pci/ivshmem.rs) · [平台配置约束](../../.agents/skills/arch-platform-porting/SKILL.md) |
| 已枚举但 BAR2 无法访问 | 核对 `Memory Space`、BAR 放置、访问区间及输出区所有者。Linux WB 客户机还应确认 `ivshmem.ko` 已绑定且使用对应字符设备。[映射计划](../../virtualization/axdevice/src/ivshmem/plan.rs) · [Linux 映射选择](../../apps/linux/ivshmem/lib/discovery.c) |
| 设备已就绪但收发超时 | 核对 `group_id`、槽位号和匹配的几何，确认对端打开了对应 lane。检查 `peer_epoch` 和双方游标，使用中断时再核对 MSI-X 配置和门铃来源位图。[槽位管理](../../virtualization/axdevice/src/ivshmem/link.rs) · [会话状态](../../virtualization/axivshmem/src/ivshmem/mod.rs) |
