# TGOSKits ivshmem 板卡迁移设计

本设计限定 issue #2720 / PR #2239 的迁移边界。应用通过各 guest OS 的设备接口访问 IVC，不接触 raw PCI/BAR、MSI-X、Message V1 ring 或 link/peer provisioning。TGOSKits 拥有设备、驱动、协议、payload 映射和生命周期；tgosimages 只使用同一份 TGOSKits 源码构建并发布 StarryOS、Zephyr 和 rootfs 产物。

运行验收收敛为三个活跃的 ivshmem 端到端目标：

| 目标 | 拓扑与判定 | 执行边界 |
| --- | --- | --- |
| `qemu/aarch64/ivshmem-mesh` | 99 台 ArceOS 客户机；`C(99,2)=4851` 个 pair、`9702` 个有向方向全部完成 Message V1 收发 | 当前 AxVisor QEMU CI |
| `qemu/aarch64/ivshmem-mix` | ArceOS、Linux、StarryOS、Zephyr 四端；6 个 pair、12 个有向方向 | 手工；需要内核匹配的 Linux KDIR/Image 与 Zephyr SDK/source |
| `orangepi-5-plus-ivshmem-benchmark` | 真实 Orange Pi 上 Zephyr producer → StarryOS consumer 的 prepared benchmark | 手工实板；需要同源、已校验的 StarryOS/Zephyr artifact |

旧的双端、三端分项 QEMU 用例不再作为活跃测试入口。本文保留的旧运行数字只用于解释历史结论，不能作为上述三个新验收目标的通过证据，也不把已移除的 QEMU 命令当作可执行入口。产品目标仍是让同一通信组内的客户机查询可见 peer、按 peer 建立独立会话，并通过 `ivc_open_peer()` 和 `ivc_list_peers()` 选择通信对象；旧 `ivc_open()` 保留双端默认语义。

## 1. 目标与当前边界

迁移涉及的设备 ABI、PCI 身份、共享状态和平台输入必须独立验收。源码存在只能证明相应层已实现，不能替代客户机运行、真实中断或实体板卡证据。

### 1.1 应用与设备 ABI

#2239 的统一应用 record 入口是公共头 [`ivc.h`](../../apps/common/ivc/include/ivc.h#L1)。它声明不透明句柄 `struct ivc` 以及 `ivc_open()`、`ivc_open_peer()`、`ivc_list_peers()`、`ivc_send()`、`ivc_recv()`、`ivc_close()`，并固定 `IVC_MAX_RECORD_BYTES = 48` 和 `IVC_MAX_TIMEOUT_MS = 60000`。Linux、StarryOS 和 Zephyr 的 C 适配器使用同一组名称和语义；ArceOS 的 safe Rust 入口保留同名 [`ivc_open()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1026)、[`ivc_send()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1056)、[`ivc_recv()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1095) 和 [`ivc_close()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1313)，并以 [`ivc_list_peers()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1008) 与 [`ivc_open_peer()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1041) 支持多 peer 选择；所有入口以类型化 `Result` 报告错误。统一流程先调用 [`IvcDevice::discover()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L199) 取得 peer 信息，再以 `ivc_open(&device)` 或 `ivc_open_peer(&device, peer_id)` 借用同一设备创建 session；`IvcDevice::open(role)` 只服务旧的跨 fragment record 流。公共头只定义应用 contract，不包含 PCI、BAR、MSI-X、MMU、Message V1 ring 或 session incarnation 的实现。

保留同一 `ivc.h` 名称和 `ivc_*` 语义比按 OS 重命名头文件更适合移植：同一份应用或示例源码只需替换目标实现并重新链接，不必维护条件编译的头名和符号名。直接公开 `axivc` Rust crate、Message V1 record 或 ring 类型会把应用绑定到内部 wire 实现，也会迫使 C 应用引入 Rust 对象模型。四端共享的是稳定的应用操作 contract，设备发现、映射所有权、通知和清理仍由各自适配层负责。

当前兼容入口 [`ivc_open()`](../../apps/common/ivc/include/ivc.h#L49) 接收一个不透明句柄输出，不接收目的 peer；多 peer profile 的新入口 [`ivc_open_peer()`](../../apps/common/ivc/include/ivc.h#L64) 按 profile 内的 peer ID 建连，查询入口 [`ivc_list_peers()`](../../apps/common/ivc/include/ivc.h#L79) 列出可寻址 slot。ArceOS 的 [`ivc_list_peers()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1008)、[`ivc_open()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1026) 和 [`ivc_open_peer()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1041) 是 `ivshmem-mesh` 的应用入口；Linux、StarryOS 与 Zephyr 适配由 `ivshmem-mix` 覆盖。两个目标都必须实际运行后才能声明对应端到端证据成立。

所有 C 调用成功返回零或正的 record 长度，失败返回负 errno；一次成功的 `ivc_send()` 发布一条完整的 `1..IVC_MAX_RECORD_BYTES` record，`ivc_recv()` 返回 `1..48` 的正长度。`timeout_ms == 0` 执行一次非阻塞尝试，`1..IVC_MAX_TIMEOUT_MS` 给出包含必要 peer handshake 的上界，负数或超过 `60000` 返回 `-EINVAL`。同一个句柄上的所有调用，包括 close，都由调用方串行化；`ivc_open()` 可以在 peer 启动前成功。

接收缓冲不足时，`ivc_recv()` 返回 `-ENOSPC`，下一条 record 保持不变且不消费。确认 session reset 后返回 `-EPIPE`，该句柄的后续操作继续报 `-EPIPE`，直到关闭并重新打开。`ivc_close()` 无论成功还是报告清理错误都消耗句柄，调用方不得重试同一个指针。

统一头不意味着四端功能完全对等。下表给出各端的设备边界和构建绑定；同一个 guest 镜像只能打包它自己的实现，避免把 Linux 静态库送入 Zephyr、把 Zephyr module 送入 StarryOS，或在 ArceOS 中重复链接另一套 session 状态。

| 端 | 设备边界与 Rust/C 入口 | 构建或链接入口 |
| --- | --- | --- |
| ArceOS | 统一路径由 [`IvcDevice::discover()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L199) 得到 role，再以 [`ivc_open(&mut device)`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L825) 借用设备；safe `ivc_*` 操作返回 `Result`，不把 errno 暴露给应用。旧分片流保留 [`IvcDevice::open(role)`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L213) | 应用依赖 [`arceos-ivshmem-pci`](../../apps/arceos/ivshmem-pci/Cargo.toml#L1)，由 Cargo 构建并链接 Rust 实现 |
| StarryOS | `/dev/axivc0` 自动选择唯一 native pair；[`ivc_open()`](../../apps/starry/ivshmem/src/starry_axivc.c#L99) 只打开 fd 并分配句柄，[`starry_axivc_payload_get()`](../../apps/starry/ivshmem/src/starry_axivc.c#L124) 才执行 payload ioctl、mmap 和 generation lease；C 应用只持有 `struct ivc` | 现有 [`apps/starry/ivshmem/Makefile`](../../apps/starry/ivshmem/Makefile#L1) 生成设备对象并链接静态应用，或链接同目标的现成实现；不发布 `libaxivc.so` |
| Zephyr | native Zephyr device 绑定 PCI/MMU/MSI-X；[`ivc_zephyr.c`](../../apps/zephyr/ivshmem/src/ivc_zephyr.c#L1) 把统一 C ABI 接到现有 `tgos_ivc_*` session | [`module.yml`](../../apps/zephyr/ivshmem/zephyr/module.yml#L1) 和 [`CMakeLists.txt`](../../apps/zephyr/ivshmem/CMakeLists.txt#L1) 构建 native module、公共头路径和 Rust static adapter；原有 tgosimages Zephyr module/sample 构建继续使用该 module |
| Linux | UIO ivshmem 适配器验证 PCI profile、映射 BAR0/BAR2、取得进程 writer lock，并在关闭时 invalidate incarnation | 既有 `liblinux_ivc.a` 通过 [`ffi.rs`](../../apps/linux/ivshmem/message-peer/src/ffi.rs#L383) 导出 `ivc_*`；[`ivc_abi_contract.c`](../../apps/linux/ivshmem/message-peer/tests/ivc_abi_contract.c#L1) 用 C11 公共头直接编译并链接静态库，不从 StarryOS 的 ioctl 接口推断行为 |

统一 `1..48` record 接口承载控制消息，不替代大块 payload。StarryOS 的 [`starry_axivc_payload_get()`](../../apps/starry/ivshmem/src/starry_axivc.c#L124) payload mapping，以及 Zephyr 的 `tgos_ivc_write_payload()`、`tgos_ivc_read_payload()` 和容量查询继续独立存在；benchmark 通过 payload 窗口传数据，再用短 record 发布 DATA/ACK 或状态。ArceOS 既有 `MessageRecordEndpoint` 仍保留跨多个 Message V1 fragment 的 record 流，[`APP_MAX_MESSAGE_LEN`](../../apps/arceos/ivc_subscriber/src/lib.rs#L16) 的 `7484` 字节及 `7424`、`7484` 边界属于既有 record 路径；已移除的分项 QEMU 用例不能再被引用为当前端到端证据。三个活跃目标只证明其各自声明的全互联或 benchmark 边界，不能据此推导任意大块 payload、分片、恢复或通知能力全部对等。

该统一接口不重写既有二进制，不修改内核 ABI，也不修改 Message V1 wire。迁移旧 Linux 源时，原来包含 `linux_ivc.h` 或调用 `linux_ivc_*` 的应用改用公共 `ivc.h` 和 `ivc_*` 后，必须重新编译并链接对应的 `liblinux_ivc.a`；仍调用旧符号的二进制不能与新库混装。既有镜像中的旧二进制继续与匹配的实现和归档一起运行。

新的 native 自动端点入口仍是 `/dev/axivc0`，提供单通道 `open`、`read`、`write`、`poll` 和 `close`。它不需要 `axivc.link`，当前只支持一个有明确设备身份的 exclusive static pair，属于当前已验收 profile。peer 未启动时 open 可以成功而数据操作返回 `EAGAIN`。旧 manager `/dev/axivc`、`axivc.link=<key>:<publisher-vm-id>` 和 v2/HVC 后端继续保留给旧 fixture，不能与新自动 pair 混用。

StarryOS payload ABI 使用 `_IOR('I', 6, 40)`，编码值为 `0x80284906`，返回五个 `u64`：`version`、`generation`、`local_offset`、`peer_offset` 和 `payload_size`。`local_offset = 0` 映射本端可写 payload，`peer_offset = 0x10000000` 映射对端只读 payload；两者初始 `mmap` 和后续 `mprotect` 都禁止写对端或增加 `PROT_EXEC`，策略检查见 [`axivc.rs`](../../os/StarryOS/kernel/src/pseudofs/dev/axivc.rs#L53) 与 [`axivc_ivshmem.rs`](../../os/StarryOS/kernel/src/pseudofs/dev/axivc_ivshmem.rs#L1)。

每个 payload mapping 通过 generation lease 保持 backing 生命周期。旧 VMA 全部拆除前，新的 `open` 返回 `EBUSY`；旧 generation 不获得新 backing。Message V1 ring 和状态页始终私有，用户态只看到页对齐协议区之后的 payload。映射决议来自设备持有的 physical range，而不是把 kernel VA 泄漏给用户态。

### 1.2 PCI 身份

AxVisor 设备以 `VID:DID = 1af4:1110` 和 vendor-specific class `ff0000` 枚举，其中 `1af4:1110` 只是与 QEMU ivshmem 保持兼容的 alias，不能单独作为绑定依据。原有 non-cacheable 路径使用 revision 1 与 transport protocol `0x4000`；revision 1 是既有预构建 Linux UIO 模块的硬要求。write-back 路径使用 revision 2 与 `0x4001`，让旧驱动在接触 BAR2 前拒绝新 profile。

严格门禁要求 capability ID `0x09`、长度 36、版本 1、magic `AXIV`、peer epoch feature、对应的 class revision/protocol 组合和 profile geometry 全部匹配。`bar2_transport()` 把策略编码为 revision 1 + `0x4000` 或 revision 2 + `0x4001`，[`policy_for_profile()`](../../drivers/ax-driver/src/pci/ivshmem.rs#L318) 只接受这两个成对值；message-lane profile 还必须携带 feature bit 1，并配置 3 至 100 个 slot 和零 common section。交叉 revision/protocol、缺少 capability 的 classic QEMU 设备、未知协议、缺失 lane feature 或错误 lane geometry 都必须在启动和探测阶段失败，见 [`ivshmem.rs`](../../drivers/ax-driver/src/pci/ivshmem.rs#L23)。

同一 link 的第一个 reservation 固定完整 profile，后续 peer 必须给出完全相同的 peer 数、common/output geometry、lane 选择和缓存策略；[`reserve_with_profile()`](../../virtualization/axdevice/src/ivshmem/link.rs#L1345) 对不一致配置返回 `LinkProfileMismatch`。write-back 只允许在 AArch64 host 上实例化，并要求管理员保证所有 managed peer 与 host 处于同一 CPU coherent domain。该检查是配置断言，不是硬件一致性探测；错误前提不会被自动降级为另一套缓存属性。

Linux 的旧 UIO adapter 仍通过 `resource2_wc` 映射 Normal-NC BAR2，只用于显式 non-cacheable 或旧 revision 1 fixture。write-back Linux 路径由 `apps/linux/ivshmem/bar2-wb` 的 out-of-tree module `ivshmem.ko` 提供，按 BDF 创建设备 `/dev/tgos-ivshmem-<BDF>`；该驱动只面向 arm64 managed CPU-coherent guest，不执行 DMA。

### 1.3 共享状态与生命周期

BAR2 第一页是只读状态页。每个 peer 的 4 字节 state entry 仍从页首开始；host 维护的 peer epoch 是独立的 little-endian `AtomicU64` 表，peer 间隔仍为 8 字节。为兼容已有 guest，profile 不超过 64 个 slot 时 epoch base 保持在 `0x100`；达到 65 个或更多 slot 时改用 `0x200`，避免 4 字节状态项与 epoch 重叠。100-slot profile 的 4 字节项止于 `0x190`，epoch 表占用 `0x200..0x520`，两者都留在同一状态页内。host 发布 epoch，guest 使用 acquire 语义读取；该表不从 guest-owned output 推导，也不允许 guest 写回，见 [`layout.rs`](../../virtualization/axdevice/src/ivshmem/layout.rs#L118)。

reset、stop 或 detach 只更新 host 状态和 epoch，不覆盖 guest-owned output。epoch 的 release-store 与 link 状态更新在 host lock 内串行；锁释放后才调用 sink，并通过合并后的单向量 MSI-X 投递通知。受影响 FD 观察到 `HUP`，后续 I/O 返回 `EIO`。

同一保留 slot 可以在 warm reset 后重新 attach。slot 一旦完全 retired，在整个 link teardown 前必须阻塞，不得复用，也不得把逻辑关闭当作 backing 已可回收。状态转移和 sink 通知顺序由 [`IvshmemLink`](../../virtualization/axdevice/src/ivshmem/link.rs#L278) 约束。

## 2. 消息与载荷

应用只传递逻辑 record 和 payload；设备层负责 Message V1、session incarnation、doorbell、MSI-X 和 ACK 生命周期。

### 2.1 owner output

每个 peer 的 output 前部是私有 Message V1 ring，页对齐区之后才是应用 payload。发送方写自己的 output，接收方只读对端 output 并在自己的 output 发布 ACK；接收方不清除发布者 output。该顺序同时约束协议页隔离和 payload 复用。

```mermaid
flowchart LR
    A[发送方本地 output: V1 + payload] -->|Message V1 DATA| B[接收方校验]
    B -->|接收方本地 output: ACK| A
    A -->|ACK 匹配后复用 payload| A
```

ACK 必须匹配 frame 类型、case、iteration、长度、checksum 和累计字节数，发送方才能复用本端 payload。ArceOS 设备 record 适配器在结束 record 前等待 `outbound_drained()`，避免只完成本地 publish 就报告成功，见 [`record.rs`](../../apps/arceos/ivshmem-pci/src/record.rs#L1)。驱动把对端 peer ID 写入 doorbell 高 16 位，低 16 位编码通知向量，当前使用向量 0。

### 2.2 benchmark 负载

benchmark 使用 256 KiB、512 KiB、1 MiB、10 MiB 四档，每档 100 次，并逐次校验确定性 payload、checksum、顺序和 total bytes。共享帧与 ACK 规则位于 [`tgos_ivc_app.h`](../../apps/zephyr/ivshmem/samples/common/tgos_ivc_app.h#L1)，Zephyr producer 和静态 Starry consumer 分别由 [`benchmark`](../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L1) 与 [`ivc_starry_bench.c`](../../apps/starry/ivshmem/src/ivc_starry_bench.c#L1) 实现。

StarryOS 接收端在 DATA 通知到达后、ACK 发出前调用 `verify_payload()`。该函数先按 chunk 用一次 `memcpy` 把 peer BAR2 快照到本地 `actual` 缓冲，随后 `tgos_ivc_verify_chunk()` 对本地缓冲区计算校验和并与确定性期望值逐字节比较。共享区由 transport capability 选择 Normal-NC 或 Normal-WB，payload 只在快照阶段读取。这个顺序利用 ACK 前发送方不能复用 payload 的协议约束，见 [`ivc_starry_bench.c`](../../apps/starry/ivshmem/src/ivc_starry_bench.c#L162) 与 [`tgos_ivc_app.h`](../../apps/zephyr/ivshmem/samples/common/tgos_ivc_app.h#L271)。

Zephyr 示例在首次写入 payload 前调用 `tgos_ivc_wait_ready()`，通过设备等待对端完成 Message V1 握手。该调用有超时，应用层的 record 和 ACK 格式保持一致。见 [Zephyr 设备接口](../../apps/zephyr/ivshmem/include/tgos_ivc.h#L38)。

旧 16 MiB benchmark 窗口只作为 before 基线。迁移后应用从设备返回的 capacity 推导可用 payload，不能假定 BAR2 或 payload 固定大小。

## 3. 应用适配

各 OS 复用同一 `axivc` Message V1 和 payload 语义，但只在各自设备边界内暴露 API；应用不复制 frame 编解码、ring layout 或 lifecycle 状态。

### 3.1 消费者职责

消费者只处理 record、payload 与 ACK；PCI、MMU、MSI-X、epoch 和 backing 生命周期由设备适配层独占。C 消费者共享 [`ivc.h`](../../apps/common/ivc/include/ivc.h#L1) 的短 record 入口，ArceOS 使用语义对应的 Rust safe API；大块 payload 和旧跨 fragment record 流继续走各自的既有路径。

| 消费者 | 设备边界与入口 |
| --- | --- |
| ArceOS | [`ivc.rs`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1008) 提供 peer 查询、按 peer 打开的 safe `ivc_*` 和 shared payload 入口，统一入口先 `IvcDevice::discover()` 再借用设备；[`record.rs`](../../apps/arceos/ivshmem-pci/src/record.rs#L1) 保留由 `IvcDevice::open(role)` 驱动的跨 fragment device record adapter |
| Linux | 公共 [`ivc.h`](../../apps/common/ivc/include/ivc.h#L1) 提供 `ivc_*` C ABI；应用链接同目标 ABI 的 `liblinux_ivc.a`，由设备客户端负责 UIO、BAR 和 Message V1 |
| Zephyr | [`module.yml`](../../apps/zephyr/ivshmem/zephyr/module.yml#L1) 提供 native Zephyr device；[`ivc_zephyr.c`](../../apps/zephyr/ivshmem/src/ivc_zephyr.c#L1) 实现统一 C ABI，[`tgos_ivc_zephyr.c`](../../apps/zephyr/ivshmem/src/tgos_ivc_zephyr.c#L1) 绑定 PCI/MMU/MSI-X |
| StarryOS | [`Makefile`](../../apps/starry/ivshmem/Makefile#L1) 使用 `aarch64-linux-musl-gcc` 生成静态 `ivc-demo` 与 `ivc-starry-bench`，并链接本镜像自己的设备实现；不发布 `libaxivc.so` |
| C samples | record 路径包含公共 `ivc.h`；需要大块 payload 时另用 [`tgos_ivc.h`](../../apps/zephyr/ivshmem/include/tgos_ivc.h#L1) 的平台 payload API |

### 3.2 Orange Pi 编译期描述

Zephyr 在编译期链接自己的 DTS，而 AxVisor 在运行时生成最终 guest FDT，两者必须分别维护。运行时输入或继承的 guest FDT 不得包含预先存在的 PCI bridge，因为 AxVisor 会在最终 guest FDT 中生成该节点；已有 bridge 必须按冲突失败。编译期 Zephyr overlay 只镜像同一资源契约，不能作为 runtime FDT 已注入 bridge 的证明。

共享描述见 [`orangepi_5_plus_rk3588_axvisor.dtsi`](../../apps/zephyr/ivshmem/samples/common/boards/orangepi_5_plus_rk3588_axvisor.dtsi#L1)，demo 与 benchmark 通过同一 overlay 引用它。该 fixture 快照仍记录 `0x0b000000` ECAM、`0x0c000000` 起的 64 MiB aperture 和 `0xfe640000` ITS0，但这些只是当前编译期输入，不是 AArch64 PCI 的固定地址契约。运行时 ECAM 与 memory aperture 的放置应消费已声明的 BAR/资源需求，并在必要时选择更大的搜索窗口以避开旧设备保留区；对应的 host 放置修复仍在进行。BDF、BAR、MSI-X vector、EventID 或 legacy IRQ 都不得视为永久固定，窗口移动或 ITS 变化后必须按最终 guest FDT 重新生成 overlay。

两份 Zephyr 示例都配置了 2 MiB 系统堆和 32 张 MMU 转换表。这个 profile 声明两个 ITS，虚拟 ITS 公布 16 位 DeviceID，因此 Zephyr 为每个 ITS 分配一张 512 KiB 设备表。GICv3 还要分配 LPI 表并满足对齐约束。MMU 转换表用于容纳 ECAM、GIC 和两片大块 BAR2 载荷区等映射。示例使用单个 MSI-X 向量，应用 Kconfig 将 IRQ 表扩展到 Zephyr ITS 分配的第一个 LPI（INTID 8192）。驱动确认 PCI host 和 MSI parent 都已就绪，并检查动态分配的 IRQ 在表内。见 [Zephyr benchmark 配置](../../apps/zephyr/ivshmem/samples/benchmark/prj.conf#L1)、[应用 Kconfig](../../apps/zephyr/ivshmem/samples/common/Kconfig#L1) 和 [Zephyr 设备适配](../../apps/zephyr/ivshmem/src/tgos_ivc_zephyr.c#L325)。

### 3.3 多客户机目标与已测边界

`bar2_smoke --three-peer` 的源码表明该测例覆盖定向 doorbell、目标状态和 mailbox 布局，属于设备层的目标路由与布局测试。未找到该具体 case 的实体板日志，因此它不能作为 `ivc_*` 或 Message V1 三客户机的运行通过记录。

| 层级 | 当前事实 | 可证明与不可证明的边界 |
| --- | --- | --- |
| host 多 peer 设备 | message-lane profile 最多配置 100 个 slot，因此每个 owner 最多面向 99 个远端 peer；旧 raw profile 仍保持 15 个 peer 和 32 MiB BAR2。[`IvshmemLink::deliver_doorbell()`](../../virtualization/axdevice/src/ivshmem/link.rs#L526) 按 target 投递，[`DoorbellEvent`](../../virtualization/axdevice/src/ivshmem/doorbell.rs#L49) 的 source 来自 host attachment；[`IvshmemDirectPlan::derive()`](../../virtualization/axdevice/src/ivshmem/plan.rs#L41) 只给 owner 写自己的 output，其他 peer output 为只读 | `ivshmem-mesh` 要求 99 台客户机同时在线并完成 9702 个有向方向；只有该用例实际通过后才能声明宽 profile 的端到端证据成立 |
| 设备层的测试范围 | [`bar2_smoke --three-peer`](../../apps/linux/ivshmem/bar2_smoke/main.c#L31) 使用测试自己的 mailbox，检查 peer 0 定向通知 peer 1、peer 2 不串收，以及共享状态和 payload 可见性，见 [`three_peer_exchange()`](../../apps/linux/ivshmem/bar2_smoke/main.c#L480) | 属于目标路由与布局测试，没有调用 `ivc_*`，也没有运行 Message V1，不能记为三方公共 API 或 Message V1 通过 |
| guest Message V1 与 ABI | [`IvshmemMessagePort`](../../virtualization/axivc/src/ivshmem/mod.rs#L264) 对应一条 per-peer lane；ArceOS 已实现 `ivc_list_peers()`、`ivc_open_peer()` 和多个 handle 并存 | `ivshmem-mesh` 负责 ArceOS 全互联；`ivshmem-mix` 负责四端适配器与公共入口组合。两者未运行时，源码实现和标准库测试不能替代系统运行证据 |

下文用 A[B] 表示 A 侧面向 B 的会话。A 与 B 的双向通信构成一组双向会话，A[B] 与 B[A] 分别写各自 host 映射的 owner output，各有 TX ring，并各自记录来自对方的接收 credit。A[B] 与 A[C] 是独立会话。A 与 B 各自持有一个面向对方的 `IvshmemMessagePort` 实例，分别承载 A[B] 与 B[A]。`ivshmem-mesh` 把该规则扩展到 99 个 peer：每个 peer 都保留 98 个远端会话身份，全部 4851 个 pair 必须分别完成正向和反向收发。

主方案复用 Message V1，为每个有向 peer pair 分配独立 ring，并保留各自的 credit、incarnation 与设备 epoch 校验状态。仅提高 `max_peers`，或给一个共享 ring 增加 destination 字段，都不足以维持现有 SPSC 读进度、背压和会话失效语义。`ivshmem-mesh` 使用同一个 `max_peers = 99` link，默认启用 lane，99 台客户机分别持有 98 个远端会话。无论分配多少 lane，host 映射仍保持 owner 写入，其他 peer 只读。

doorbell 的 BAR0 写入只携带 target 和 vector，不携带 source；source 由 host 按写入 attachment 注入。当前通知又合并到单个 Event Status 位，因此接收端不能靠 vector 判断来源。多 peer 实现必须允许一次通知对应多个就绪会话，由就绪状态或队列定位来源并扫描处理，且不能把通知合并误当成丢包或重复消息。

host 配置组成员。其他 peer 的读取范围由现有 stage2 映射决定，当前设计不承诺按组成员选择性遮蔽。队列和会话隔离不等于消息保密，默认把同组 peer 视为可信共享域。

大块 payload 的容量和寿命按会话约束。历史 raw 双 peer profile 为每端提供约 12 MiB output，并继续受 32 MiB BAR2 上限约束，不能为每个方向静态预留整份 12 MiB；该上限不约束 message-lane profile，后者的 256 MiB 规则见 3.4.3。write-back 同时覆盖显式 pair 和默认 message-lane profile；多 peer 的缓存一致性要求由管理员按整条 link 保证，pair benchmark 结果不自动成为多 peer 性能结论。

单个客户机可以并发保留面向多个 peer 的句柄。`ivshmem-mesh` 中每台 ArceOS 客户机通过 `ivc_list_peers()` 取得 99 个远端 slot，并以 99 个 `ivc_open_peer()` 句柄完成全互联。设备层仍使用一个合并 Event Status 位，接收方按各 lane 的 ring 和 epoch 判断实际进度。

以下结果属于已移除的分项 QEMU 用例，只作为历史实现证据，不再提供可复现命令：旧三 ArceOS fixture 曾观察 32 条单 lane 背压、另一条 lane 的独立 marker，以及关闭一个 peer 后的 4096 字节 descriptor 交换；旧双端 fixture 曾覆盖 ArceOS/ArceOS 和 ArceOS/Linux 长消息。这些结果不证明 `ivshmem-mesh` 的 99-peer 全互联，也不证明 `ivshmem-mix` 的四端 12 个方向。

下列历史结果只适用于旧路径，不能作为新 Message V1 多 peer 证据。BallPick 的历史 IVC 功能场景在同一次 AxVisor 启动中运行 Linux、StarryOS 和 Zephyr，依次完成 Linux 与 Zephyr、Linux 与 StarryOS、Zephyr 与 StarryOS 三组请求和应答。该场景还检查无发布者超时、Ctrl+C 主动取消，以及取消后的 `ivc latency` 恢复；这些结果继续作为旧 `/dev/axivc`、`axivc.link` 和 v2/HVC 路径的历史验收保留。

### 3.4 多 peer 镜像实现

本节记录多 peer 实现与当前证据边界。2026-11-26 的旧分项 QEMU 运行和标准库测试属于历史证据；它们证明当时实现路径的部分行为，不证明本轮收敛后的 99-peer `ivshmem-mesh`、四端 `ivshmem-mix` 或 current CI 已通过。新的 active 用例必须分别实际运行，旧日志不能改记为新拓扑的结果。

#### 3.4.1 完成边界

本轮源码已把 host profile、lane geometry、公共入口、native feature 协商和直接 payload 控制字连成实现。下表按证据类型区分已运行和尚未运行的部分，避免把同一源码树中的单测、ArceOS QEMU 和 StarryOS-Zephyr pair benchmark 混为一条路径。

| 检查点 | 当前实现 | 当前证据 |
| --- | --- | --- |
| 应用入口 | [`ivc.h`](../../apps/common/ivc/include/ivc.h#L32) 声明查询、按 peer 打开和旧 pair 打开；ArceOS Rust 与 Linux/StarryOS/Zephyr C 适配源码见 3.4.4 | `ivshmem-mesh` 覆盖 ArceOS 多 peer 入口；`ivshmem-mix` 覆盖四端组合。两项都必须运行后才能形成对应端到端证据 |
| host profile | [`LinkProfile::new_message_lanes()`](../../virtualization/axdevice/src/ivshmem/link.rs#L181) 建立无 common section、默认 Normal-WB 的 lane profile；旧 raw/pair 构造器继续默认 Normal-NC，显式策略可覆盖，应用上限为 100 个配置 slot | `ivshmem-mesh` 是 100-slot、99-active-peer 的当前 CI 目标；2026-11 的旧 3-active-peer 记录只保留为历史 smoke 结果，见 4.7、4.8 |
| PCI capability | [`axvisor_transport_capability()`](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L87) 发布 bit 0 peer epoch 和 bit 1 message lanes | ArceOS、Linux、StarryOS、Zephyr 源码均有 bit 1 校验；运行证据需分别由 `ivshmem-mesh` 与 `ivshmem-mix` 产生 |
| lane 几何 | [`IvshmemLaneLayout`](../../virtualization/axivc/src/ivshmem/lanes.rs#L86) 计算 stride、skip-owner ordinal、lane/payload range | 标准库测试覆盖几何计算；`ivshmem-mesh` 负责验证 99 个同时在线 peer 的实际 lane 和 payload range |
| native feature | [`IvshmemFeatures`](../../virtualization/axivc/src/ivshmem/mod.rs#L123) 使用 header offset 44/48 发布 bitmap 和 owning incarnation | 标准库测试通过 none、交集、未知位、旧 incarnation 和 restart |
| direct payload | [`IvshmemPayloadDescriptor`](../../virtualization/axivc/src/descriptor.rs#L9) 保存 payload-window 相对范围；header offset 64/68/72/76 保存 offset、len、seq、peer ACK | 标准库测试覆盖 ACK 后复用 credit、reset 旧 lease 失效和 restart；`ivshmem-mesh` 与 `ivshmem-mix` 必须分别验证各自拓扑中的实际收发，不能用旧 fixture 结果替代 |

现有 pair profile 继续是 StarryOS-Zephyr 的性能与兼容基线。旧三端和临时 mixed fixture 的数字只说明历史实现路径；底层 ACK、复用和重启语义仍由 AxVisor `axivc` 标准库测试提供。Zephyr 新 descriptor 的 Normal-NC 板卡历史运行和实体板卡 WB/NC 对比分别记录在 4.10、4.11，它们不能替代 `ivshmem-mesh` 或 `ivshmem-mix`。

#### 3.4.2 owner 权限与独立 lane

通信组中的每个 peer 独占自己的 output section，并在其中为每个远端 peer 预留一个 Message V1 lane。A 向 B 发送时只写 A 的 owner output 中面向 B 的 A[B] lane；B 只读映射 A 的 owner output，并从同一个 A[B] lane 原位消费。反向 B[A] 位于 B 自己的 output，由 B 写、A 只读。A[B] 与 A[C] 各有自己的 ring、cursor、credit、incarnation 和 ACK 状态，不能用一个共享 ring 加 destination 字段代替。

```mermaid
flowchart LR
    subgraph OA[A owner output, writable by A]
        AAB[A-B Message V1 lane]
        AAC[A-C Message V1 lane]
    end
    subgraph OB[B owner output, writable by B]
        BBA[B-A Message V1 lane]
        BBC[B-C Message V1 lane]
    end
    AAB -->|B readonly mapping| BRX[B consumes payload in place]
    BBA -->|A readonly mapping| AACK[A receives ACK and reclaims A-B payload]
    AAC -->|C readonly mapping| CRX[C consumes payload in place]
    OB -.->|does not grant B write access to A output| OA
```

图中每个有向 lane 只允许 owner 写，接收方不能通过 ACK 或数据消费写回发送方 output。ACK 走接收方自己的反向 lane，因而不会破坏 owner 写权限。per-peer lane 隔离的是队列、cursor 和生命周期，不是跨 peer 安全边界；在 host 授权的 ivshmem 通信组内，各 guest 可以只读映射其他 owner 的 output，组内 peer 也能看到同一通信域的共享地址。本设计不承诺跨 peer 消息保密。

[`IvshmemLaneLayout::new()`](../../virtualization/axivc/src/ivshmem/lanes.rs#L99) 把 geometry 固定为可复算的公共规则。给定 `n` 个 peer 和一个 owner output 的 `output_size`，每个远端 lane 的 stride 为 `floor((output_size / (n - 1)) / 4096) * 4096`；目标 peer 在 owner output 中的 ordinal 通过跳过 owner 得到，即 `target - (target > owner)`，lane 起点为该 ordinal 乘 stride。写入 `n=3` 的 profile 时，一台 guest 只拥有面向另外两台 guest 的两条 lane，不存在指向自身的 lane。

100-slot message-lane profile 的每个 owner output 为 `0x18c000`：99 条 lane 各占 16 KiB，合计正好铺满该 section。每条 lane 的前 12 KiB 保留给 Message V1 channel 和扩展间隙，尾部 4 KiB 是应用 payload。100 个 output 的未填充数据合计为 154.6875 MiB；加入 4 KiB 状态页后为 154.6914 MiB，向上取 2 的幂得到 256 MiB BAR2。这个尺寸描述地址容量，不表示所有 slot 同时在线。

每个 lane 的前 8448 字节保留 Message V1 channel，payload window 从 lane 内偏移 12288 字节开始，因此 8448..12288 是协议与后续扩展之间的保留间隙。[`payload_range()`](../../virtualization/axivc/src/ivshmem/lanes.rs#L165) 只接受 owner、target 位于 profile 内且二者不同的组合；page 对齐余数留在 output 尾部，不能被解释成额外 lane。设备适配必须用相同参数计算发送方和接收方 view，任何 stride、peer 数或 profile 不一致都在映射前失败。

#### 3.4.3 host profile 与 PCI 能力

Message V1 的 lane profile 是 `IvshmemPciOptions` 的当前默认选择，但 host 仍须配置 link 的 peer 数和共享区几何。省略 [`message_lanes`](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L157) 时默认为 `true`，[`profile_from_options()`](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L188) 通过 [`LinkProfile::new_message_lanes()`](../../virtualization/axdevice/src/ivshmem/link.rs#L181) 选择 lane profile；同时省略 `bar2_cache` 时使用该构造器的 Normal Inner Shareable Write-Back 默认。旧 native pair 和 raw legacy 必须显式写入 `message_lanes = false`，再通过 `LinkProfile::new()` 保持历史 Normal-NC 和旧 layout。`bar2_cache` 的显式 NC/WB override 保持原语义；显式 NC 只应在整条 link 的每个 peer 都一致选择时使用。

同一 `group_id` 的所有 guest 必须解析出完全相同的 `max_peers`、`output_size`、`common_size`、cache policy 和 lane 选择；第一次 reservation 固定 profile，后续任何差异都会在启动时失败。当前 Message V1 配置可以省略 `message_lanes` 和 `bar2_cache`，由默认值得到 lanes 与 Write-Back。message-lane profile 运行时最多接受 100 个配置 slot，每个 owner 最多有 99 个远端 lane；旧 raw 链路上限保持 15 个 peer 和 32 MiB BAR2。活跃 `ivshmem-mesh` 夹具配置 99 个 slot 并启动 99 台 ArceOS 客户机，每台与其余 98 台建立远端会话。

| profile | host 选择 | PCI feature bit 1 | 兼容目标 |
| --- | --- | --- | --- |
| 旧 native pair | 显式 `message_lanes=false`、现有 output geometry，省略 cache 时为 Normal-NC | 不发布 | 旧 `ivc_open()`、现有 Message V1 双端和已记录 benchmark 保持原语义 |
| raw legacy | 最多 15 个 peer、BAR2 不超过 32 MiB，使用既有 raw output/mailbox 布局，显式 `message_lanes=false` | 不发布 | 既有 `bar2_smoke --three-peer`、raw3 测试和旧设备语义继续可用 |
| message lanes | 省略 `message_lanes` 时默认启用；3 至 100 个配置 slot、每个 owner 99 个远端、BAR2 不超过 256 MiB、无 common section；省略 cache 时默认 Normal-WB，显式 Normal-NC 仅在整条 link 有意选择时允许 | 发布 | `ivc_list_peers()`/`ivc_open_peer()` 由 `ivshmem-mesh` 验收；该夹具配置 99 个 slot、99 台 active ArceOS 客户机，每台连接其余 98 台，运行时 profile 上限仍为 100 个 slot；旧 3-active-peer smoke 和旧三端默认策略结果仅作为历史记录，不证明 99 台客户机同时在线 |

write-back lane 依赖整条 link 的 parallel publication 假设：所有 owner output 经过同一套 CPU coherent host backing，host 与每个 managed guest 的映射都使用兼容的 Normal Inner Shareable Write-Back 属性，且共享 RAM 不存在 DMA 或 non-coherent alias。发送方以 Release 发布 ring cursor、descriptor seq 和 payload ACK，接收方以 Acquire 读取；不同 peer 可并行发布各自 owner output。该内存顺序不能修复缓存属性不一致、DMA 别名或不在同一 coherent domain 的 peer，因此仓库只检查 AArch64 host 和配置一致性，实际硬件前提由管理员负责。

显式 Normal-NC lane 仍是受支持的可选 profile，但它不复用 WB 的缓存前提，也不允许和 WB peer 混用同一 link。由于缓存策略属于完整 `LinkProfile` 的一部分，[`with_bar2_cache_policy()`](../../virtualization/axdevice/src/ivshmem/link.rs#L269) 设置的策略必须由每个 peer 精确匹配；不能逐 peer 回退，也不能在保留同一 backing 时改变属性。

AXIV PCI capability 的 feature bit 1 由 [`IVSHMEM_PCI_FEATURE_MESSAGE_LANES`](../../virtualization/axivc/src/ivshmem/lanes.rs#L8) 表示，host 在 [`axvisor_transport_capability()`](../../virtualization/axvm/src/configured/devices/ivshmem_pci.rs#L87) 中写入；bit 0 仍是既有 peer epoch。ArceOS、Linux、StarryOS 和 Zephyr 的源码都读取 bit 1，并继续校验 class revision/protocol、AXIV capability、BAR0 geometry 和 lane stride。该位只描述设备 lane profile；直接 payload 是否可用仍由 native Message V1 header 的双方 feature 交集决定。

#### 3.4.4 公共入口与选择语义

公共头把“发现关系”和“建立一条关系”拆开，应用不再假设唯一对端。`ivc_list_peers(peers, cap)` 的返回总数排除本地 slot，离线 slot 仍计入；`cap` 不足返回 `-ENOSPC` 且不写数组，`peers=NULL, cap=0` 只查询数量。`ivc_open_peer(peer_id, out)` 的 `peer_id` 是 profile 内的可寻址 slot，不是句柄局部序号；本地 slot、越界 ID 和错误指针失败，重复打开同一 lane 返回 `-EBUSY`，无 lane 能力的旧 profile 返回 `-EOPNOTSUPP`。

公共契约已经落到三端 C ABI 和 ArceOS Rust 入口。Linux C 设备发现适配已实现；历史 C ABI 契约曾输出 `ivc C ABI contract pass`。当前四端公共入口与 shared payload 的系统证据由 `ivshmem-mix` 验收，只有该用例实际运行后才能声明 6 个 pair、12 个方向通过。Zephyr 在混合硬件上的运行还要求匹配的 SDK 与 source。

| 适配面 | 实际入口 | 当前状态 |
| --- | --- | --- |
| ArceOS Rust | [`ivc_list_peers()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1008)、[`ivc_open()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1026)、[`ivc_open_peer()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1041) | `ivshmem-mesh` 的应用入口；待该目标运行后判定 |
| 共享 C ABI | [`ivc_open()`](../../apps/common/ivc/include/ivc.h#L49)、[`ivc_open_peer()`](../../apps/common/ivc/include/ivc.h#L64)、[`ivc_list_peers()`](../../apps/common/ivc/include/ivc.h#L79) | 声明已固定，供各端实现 |
| Zephyr | [`ivc_zephyr.c`](../../apps/zephyr/ivshmem/src/ivc_zephyr.c#L25) 导出 C ABI；[`tgos_ivc_list_peers()`](../../apps/zephyr/ivshmem/rust/src/lib.rs#L639) 和 [`tgos_ivc_open_peer()`](../../apps/zephyr/ivshmem/rust/src/lib.rs#L679) 管理 per-peer session | `ivshmem-mix` 目标；需要匹配的 Zephyr SDK、source 与 guest artifact |
| StarryOS | [`ivc_list_peers()`](../../apps/starry/ivshmem/src/starry_axivc.c#L142)、[`ivc_open()`](../../apps/starry/ivshmem/src/starry_axivc.c#L169)、[`ivc_open_peer()`](../../apps/starry/ivshmem/src/starry_axivc.c#L197) 通过 `/dev/axivc-peer<id>` 打开 lane | `ivshmem-mix` 目标；当前不把历史临时 fixture 结果当作新四端用例通过 |
| Linux | C 设备发现与 BAR 适配位于 [`ivshmem.h`](../../apps/linux/ivshmem/lib/ivshmem.h#L1)；Rust [FFI](../../apps/linux/ivshmem/message-peer/src/ffi.rs#L563) 导出 open/open-peer/list 和 shared payload 入口 | `ivshmem-mix` 目标；Linux Image 与 KDIR 必须匹配，模块必须由同一 KDIR 构建 |

shared payload 入口已在四端落地：ArceOS 的 [`ivc_write_shared()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1156) 与 [`ivc_read_shared()`](../../apps/arceos/ivshmem-pci/src/ivc.rs#L1252)，Zephyr 的 [`ivc_write_shared()`](../../apps/zephyr/ivshmem/src/ivc_zephyr.c#L128) 与 [`ivc_read_shared()`](../../apps/zephyr/ivshmem/src/ivc_zephyr.c#L143)，StarryOS 的 [`ivc_write_shared()`](../../apps/starry/ivshmem/src/starry_axivc.c#L307) 与 [`ivc_read_shared()`](../../apps/starry/ivshmem/src/starry_axivc.c#L384)，以及 Linux FFI 的 [`ivc_write_shared()`](../../apps/linux/ivshmem/message-peer/src/ffi.rs#L759) 与 [`ivc_read_shared()`](../../apps/linux/ivshmem/message-peer/src/ffi.rs#L804)。四端双向 shared payload 的当前端到端证据必须由 `ivshmem-mix` 产生；Zephyr 新 descriptor 的实体板数据见 4.10，但它不是四端组合证据。

旧 [`ivc_open()`](../../apps/common/ivc/include/ivc.h#L49) 继续选择双 peer profile 的唯一对端。多 peer profile 调用该入口返回 `-EDESTADDRREQ`，迫使应用显式选择；这样旧应用在显式 `message_lanes=false` 的 pair 镜像上无需修改，新应用也不能因 locale 或启动顺序把“第一个可见 peer”误当固定对端。每个 handle 只绑定一条有向会话及其反向 ACK lane，同一 guest 可以同时持有 A[B] 和 A[C] 两个 handle，没有“切换当前 peer”的共享游标。

peer 清单表示 provisioned slot，不表示对端此刻在线。`ivc_open_peer()` 可以在目标 guest 启动前成功，实际 handshake 由 `ivc_send()` 或 `ivc_recv()` 的 timeout 覆盖；目标离线时返回 `-EAGAIN`，不能伪造空 record。关闭一个 handle 只使该 lane 的 session 失效，不能改变其他 handle 的 cursor、incarnation 或 ACK 状态。`ivshmem-mesh` 必须验证任一 handle 关闭后，其余 98 个会话仍保持独立。

#### 3.4.5 native Message V1 feature 协商

旧 HVC 路径的 [`IvcRegionHeader`](../../virtualization/axivc/src/region.rs#L193) 是 32 字节 region header，继续服务既有 opaque-slot profile；它不参与 native ivshmem 的 256 字节 lane header。native Message V1 的 [`IvshmemMessageHeaderLayout`](../../virtualization/axivc/src/ivshmem/mod.rs#L53) 在偏移 44 发布 optional feature bitmap，在偏移 48 发布 bitmap-owning incarnation。magic、version、header/channel/slot geometry、incarnation、session state 和 base cursors 仍是所有 peer 必须校验的版本 1 基础字段。

`IvshmemMessagePort::attach()` 默认请求 `IvshmemFeatures::NONE`，旧 pair 保持普通 Message V1；只有通过 [`attach_with_features()`](../../virtualization/axivc/src/ivshmem/mod.rs#L381) 显式请求且 peer 也选择同一 known bit 的兼容 pair 才启用扩展。native feature bitmap 的 bit 0 是 `PAYLOAD_DESCRIPTOR`；message-lane 适配在 lane payload window 非空时请求该位，因此协商范围是一条有向 session，不会把某个 pair 的结果传播到同组其他 lane。未知 optional 位在读取时被掩除，但 base geometry/version 校验不会放宽。

```mermaid
sequenceDiagram
    participant A
    participant B
    A->>B: publish incarnation A, optional bitmap A
    B->>A: publish incarnation B, optional bitmap B
    A->>B: acknowledge B for incarnation A
    B->>A: acknowledge A for incarnation B
    Note over A,B: enabled = known(A bitmap) ∩ known(B bitmap)
    Note over A,B: restart or incarnation mismatch clears enabled
```

协商图只表达控制顺序，不改变 Message V1 frame 或 ring cursor 的发布规则。bitmap 的 owning incarnation 与当前稳定 incarnation 不一致时，该侧请求视为空；peer reset 后协商结果也不跨新 session 复用。`cargo xtask test --since 3849c7aadfe716a10f5158912e438c6c3d626ae8` 的 `axivc` 测试覆盖默认空集、双方交集、未知高位忽略、stale bitmap 和 peer incarnation 变化。optional 位是 native Message V1 的扩展空间，与 AXIV PCI capability 的 peer epoch bit 0、message lanes bit 1 是两套独立位图。

#### 3.4.6 零拷贝描述符

直接 payload 使用每条 native Message V1 lane header 的四个保留字，发送方和接收方都只访问自己已附加的 owner/peer window。控制字不携带任意 GPA、kernel VA 或 host physical address；`payload_offset` 只表示该 peer 的 payload window 内相对偏移，实际地址由接收方映射基址、固定 12 KiB 前缀和该 offset 重新计算。

| 偏移 | 字段 | 发布方与含义 |
| ---: | --- | --- |
| 64 | `payload_offset` | 发送方写入 payload window 内相对 offset |
| 68 | `payload_len` | 发送方写入非零字节长度 |
| 72 | `payload_sequence` | 发送方以 Release 发布本次单在途 descriptor 的 seq |
| 76 | `payload_ack_sequence` | 接收方在原位消费完成后以 Release 发布已确认 seq |

一个 lane 同时只有一个 outgoing descriptor。[`publish_payload()`](../../virtualization/axivc/src/ivshmem/payload.rs#L175) 先要求本地 seq 等于 peer ACK，再取得下一个非零 seq 和 bounded writer；写入 offset/len 后由 [`commit()`](../../virtualization/axivc/src/ivshmem/payload.rs#L397) 以 Release 存储 seq。接收方 [`poll_payload()`](../../virtualization/axivc/src/ivshmem/payload.rs#L216) 以 Acquire 读取 peer seq，要求它恰好是本地 ACK 加一，随后读取 offset/len、复读 seq、执行 [`validate_in_window()`](../../virtualization/axivc/src/descriptor.rs#L40) 并返回只读 [`IvshmemPayloadView`](../../virtualization/axivc/src/ivshmem/payload.rs#L439)。

```mermaid
sequenceDiagram
    participant S as sender lane
    participant R as receiver lane
    S->>S: require seq == peer ACK
    S->>S: write payload at owner base + 12288 + offset
    S->>S: store offset/len, then Release store seq
    R->>R: Acquire seq, validate expected sequence and range
    R->>R: consume owner shared window in place
    R->>R: Release store peer ACK
    S->>S: next descriptor gets send credit
```

原位消费结束后，[`release_payload()`](../../virtualization/axivc/src/ivshmem/payload.rs#L274) 核对 checked view 的 incarnation、seq、offset、len 和 peer pointer，再把该 seq 写入接收方自己的 ACK 字。发送方通过 peer ACK 才获得下一次发送 credit；仅 doorbell 已投递、本地 ring slot 空闲或接收方读取了 descriptor 都不允许复用。seq、offset、len 和 ACK 属于单个 lane 的 session，其他 peer 或重复 open 的 session 不会共享这四字。

`cargo xtask test --since 3849c7aadfe716a10f5158912e438c6c3d626ae8` 曾验证 ACK 前保持 busy、ACK 后复用以及 reset 后旧 payload lease 失效。该标准库结果仍属于传输组件证据；已移除的三端 QEMU 曾观察到关闭一条 lane 后另一条 lane 的 4096 字节 descriptor ACK，但这只是历史记录，不能替代 `ivshmem-mesh` 的全互联判定。

#### 3.4.7 内存顺序与重启失败

message-lane profile 的 BAR2 属性由整条 link 统一的 profile 决定：省略策略时使用 Normal-WB，显式 NC 比较才使用 Normal-NC。直接 payload 的顺序为：发送方完成字节写入，Relaxed 写 offset/len，Release 写 seq；接收方 Acquire 读 seq 后读取范围，消费完成后 Release 写自己的 ACK；发送方 Acquire 读 peer ACK 后才进入下一个 seq。Message V1 ring 仍用自身的 Release tail/Acquire head 发布 frame，payload 的 seq/ACK 不替代 ring cursor。

peer 重启会改变 incarnation，旧 payload lease、旧 seq 和旧 ACK 都不能跨新 session 生效。`cargo xtask test --since 3849c7aadfe716a10f5158912e438c6c3d626ae8` 曾验证 reset 后 release 返回 session change，peer restart 后旧数据被拒绝且新 session 可重新建立。当前三个活跃端到端用例都不包含 standalone VM reset；旧三端 QEMU 的背压历史不能补足该缺口。

通知合并仍可能让接收方一次被唤醒后发现多个 lane ready，因此扫描必须按每个 lane 的 owner、incarnation、descriptor 和 seq 独立判断。一个 lane 的 backpressure、stale ACK 或重启不能清除其他 lane 的 ready 状态。不同 guest 的 monotonic clock 不用于跨端比较，超时只用于本地等待上界。

#### 3.4.8 inline 路径边界

inline path 直接把应用 fragment 写入 Message V1 slot：`IvcMessageSender::try_write()` 按 `IVC_SLOT_FRAGMENT_CAPACITY` 切分输入并调用 `try_push_frame(header, fragment)`，[`IvshmemLocalChannel::write_slot_frame()`](../../virtualization/axivc/src/ivshmem/channel.rs#L273) 将 24 字节 frame header 和当前 fragment 按字写入目标 slot，再清零该 slot 的剩余字节。它不构造完整 256 字节临时 slot，也没有“先把整个 slot 放入栈，再发布”的步骤。

inline path 仍物理复制到发送方 owner ring，生命周期跟随 ring slot 和 Message V1 读进度；zero-copy path 只在 header 发布 offset/len/seq，接收方从 peer owner window 原位读取，生命周期由 peer ACK 控制。两者共用现有 Message V1 frame 和 ring 同步，但数据地址、复用条件和容量来源不同。`cargo xtask test --since 3849c7aadfe716a10f5158912e438c6c3d626ae8` 验证 direct fragment 写法和尾字节清零；本轮没有用 pair benchmark 的普通 payload API 结果替代 descriptor 路径。

## 4. 构建与验收

构建层必须把应用、协议和平台输入绑定到同一 source/ref，并在运行时按应用 marker 判定成功。缺少集成运行或实体板卡证据时，只记录对应阶段产物。

### 4.1 tgosimages

[tgosimages](https://github.com/rcore-os/tgosimages) 的板卡镜像入口 [`scripts/apps/ivshmem-board-artifacts.sh`](https://github.com/rcore-os/tgosimages/blob/main/scripts/apps/ivshmem-board-artifacts.sh) 从指定的 TGOSKits Git ref 构建 BallPick functional 和 canonical benchmark 的配套 guest 镜像。Starry 应用通过现有 app Makefile 生成或连接自己的设备实现，Zephyr firmware 通过 native module 链接 `ivc_zephyr.c` 和 Rust adapter；一个 guest 镜像只携带对应实现。BallPick client、`guest-init.c`、`guest-job.sh`、`linux-init.sh` 和 benchmark `guest-init.c` 继续保存在 TGOSKits，builder 必须从包含这些源码的 Git ref 检出。

归档目录提供 `guest/ivshmem/ballpick/{linux,starry,zephyr}` 和 `guest/ivshmem/benchmark/{starry,zephyr}`。操作者将归档中的 `guest/.` 手动复制到板卡根文件系统 `/guest/`，再由板卡 `root=/dev/mmcblk0p2 ... rootfstype=ext4` 的宿主启动使这些路径对 AxVisor 可见。TGOSKits 执行机不需要 tgosimages checkout、交叉工具链或 shell `host_prepare`。

外部 AKA 的上游是 [`bullhh/aka-rk3588` 的 `dual` 分支](https://github.com/bullhh/aka-rk3588/tree/dual)。其公开 [`f2554db`](https://github.com/bullhh/aka-rk3588/commit/f2554db4105f0f0499a11106d7dd318a159ee58f) 仍使用旧 `ivc-sdk` 接口；本地补丁将 Linux 改为链接 `liblinux_ivc.a`、StarryOS 改为 `/dev/axivc0`、Zephyr 改为使用 TGOSKits 的 `apps/zephyr/ivshmem`。该补丁尚未成为公开 AKA 产物；旧版本配置仍依赖旧接口，待迁移完成后删除，最终只保留 ivshmem。若 AKA/SDK 包装仍包含 `linux_ivc.h` 或调用 `linux_ivc_*`，迁移时同步改为公共 `ivc.h` 和 `ivc_*`，并按目标重新链接；这是一项应用源级迁移，不改变既有二进制、内核 ABI 或 Message V1 wire。

### 4.2 原生板卡用例

主工作树中的 [`ivshmem-benchmark`](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md#L1) 使用真实 Zephyr producer 和 StarryOS consumer。两台客户机从板卡根文件系统的 `/guest/ivshmem/benchmark` 启动；checked-in [`guest-starry.toml`](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/guest-starry.toml#L1) 和 [`guest-zephyr.toml`](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/guest-zephyr.toml#L1) 直接参与宿主构建，不再由本地 `prepare-assets.sh` 生成。

在 tgosimages 构建机生成归档并将 `guest/.` 复制到板卡 `/guest/` 后，从 TGOSKits 仓库根目录运行以下入口：

```sh
cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

[`board-orangepi-5-plus-ivshmem-benchmark.toml`](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/board-orangepi-5-plus-ivshmem-benchmark.toml#L1) 先等待 Zephyr 输出 producer 成功标记，再切到 StarryOS 等待完整的四档统计。该用例暂不进入 CI selector，因为它依赖的 tgosimages builder 和 artifact 变更尚未形成公开配套发布。

该 fixture 保留 native geometry：`max_peers = 3`、2 个 active peer、`common_size = 0`、message lanes 和 `output_size = 0x01406000`。两份 checked-in guest 配置省略 `message_lanes` 和 `bar2_cache`，由默认值启用 lanes 并选择 Write-Back；canonical 板卡入口不使用环境变量选择缓存策略。Starry 使用已验证的 `0x4008_0000` entry/load 和 `0x5000_0000` ramdisk；Zephyr 二进制为 bootable ARM64 Image header，在 `CONFIG_ARM_MMU` 默认配置下 entry/load 均为 `0x4000_0000`，runtime DTB GPA 固定为 `0x4700_0000`。两端必须来自同一源码状态并通过 revision/protocol 成对校验。

### 4.3 成功信号

应用自身 marker 才是运行时通过依据；进入 shell、完成配置或只看到 ready 行都不能替代。

| 路径 | 成功信号 |
| --- | --- |
| Zephyr demo | `AXIVC Zephyr-Starry pass` |
| Zephyr benchmark producer | `AXIVC Zephyr benchmark producer pass` |
| 新 Starry board benchmark | `AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400` |
| Linux C ABI | `ivc C ABI contract pass` |
| 旧 Linux/ArceOS 基线 | `linux ivc demo pass backend=ivshmem-pci`、`ivc full-duplex demo complete backend=ivshmem-pci` 或 `IVSHMEM_PCI_SUITE_PASSED` |

板卡 benchmark 等待 Zephyr 的最终 ACK 校验完成标记，再切到 StarryOS 控制台核对完整统计和进程退出状态。

### 4.4 验证状态

以下记录均早于本轮测试策略收敛；它们保留当时的运行事实，不作为本轮 `ivshmem-mesh` 或 `ivshmem-mix` 已通过的声明。

2026-11-24 已在 `OrangePi-5-Plus-1` 记录 `78970caaa` 的旧 `ivc-channel` benchmark，使用默认 image archive digest `198a132fa4a79a9e087c21ffb1f9d24f60d6422d0088312815f01e339bf46ddb`。四组发送/接收带宽（MB/s，按输出）依次为 256 KiB `963.75/672.31`、512 KiB `780.51/564.21`、1 MiB `780.11/664.06`、10 MiB `774.03/639.01`，结果为 `PASS cases=4 testTime=100 bytes=1232076800 chunks=400`。该记录保留为工作负载和硬件 before 基线，不是新 transport 的通过证明。

本次 native board fixture 使用与 StarryOS 同一批打包的 Zephyr 资产，Zephyr producer 输出 `AXIVC Zephyr benchmark producer pass`，StarryOS 随后输出 `AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400`，两侧均通过。四档发送/接收带宽（MB/s，按输出）依次为 256 KiB `113.16/3.83`、512 KiB `113.18/3.82`、1 MiB `113.14/3.82`、10 MiB `112.72/3.82`；StarryOS 报告的可用容量为 `12570624` 字节。

Starry benchmark 快照优化已在同一 Orange Pi 实体板卡复测。`verify_payload()` 对每个 chunk 仅从 Normal-NC 共享区 `memcpy` 一次，后续 checksum 和逐字节比较使用本地副本；同一四档、每档 100 次、共 400 次传输和 1232076800 字节均再次通过。四档发送/接收带宽（MB/s，按输出）依次为 256 KiB `115.85/44.25`、512 KiB `116.02/44.48`、1 MiB `116.01/44.65`、10 MiB `115.79/44.87`，最终输出 `AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400`。

前一段 native 首轮 `3.82–3.83 MB/s` 的接收结果是优化前的 Normal-NC 校验路径，不是旧 HVC 基线。实际旧 HVC 基线仍是更上面的四档 `963.75/672.31`、`780.51/564.21`、`780.11/664.06`、`774.03/639.01 MB/s` 记录；本次优化复测提升了 native 路径本身，不改变两组历史记录的含义。

2026-11-25 的「分段性能」复测在 `OrangePi-5-Plus-2` 上完成。四组均为 native ivshmem，使用相同 payload 和 hash，每组各按四档运行 100 次，各 400 次均通过。下表把 10 MiB 每轮的分段耗时取均值；接收吞吐由 StarryOS 逐轮以 `10 MiB / verify_payload` 完整计时计算后取均值，不是 DATA→ACK；端到端吞吐按 10 MiB 档 100 轮共 1000 MiB 除以端到端总耗时计算。两种吞吐统一写 MiB/s；历史日志字段仍标 MB/s，不回写旧记录。

| 配置 | 生成+checksum (ms) | Zephyr 写 (ms) | DATA→ACK (ms) | Starry BAR2 读 (ms) | 本地校验 (ms) | 接收 (MiB/s) | 端到端 (MiB/s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| NC 基线 | 61.31 | 25.37 | 229.00 | 83.63 | 142.43 | 43.77 | 31.67 |
| 字宽 checksum | 58.49 | 25.23 | 141.73 | 86.00 | 52.78 | 70.84 | 44.33 |
| NC checksum + Zephyr copy | 58.52 | 9.93 | 141.80 | 86.06 | 52.80 | 70.81 | 47.54 |
| WB 试验 | 61.38 | 18.26 | 149.40 | 3.42 | 142.96 | 67.22 | 43.64 |

Zephyr 的 `generate_and_publish()` 分开统计 chunk 生成加 checksum 与 `tgos_ivc_write_payload()` 写入，再由 `AXIVC_IVC_BENCH_TIMING role=sender` 汇总；端到端从每轮生成前开始，到最终 ACK 返回为止，见 [`main.c`](../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L32) 和 [sender timing](../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L185)。Starry 的 `verify_payload()` 分开统计 BAR2 `memcpy` 快照与本地校验，并通过 `AXIVC_IVC_BENCH_TIMING role=receiver` 汇总，见 [`ivc_starry_bench.c`](../../apps/starry/ivshmem/src/ivc_starry_bench.c#L46) 和 [receiver timing](../../apps/starry/ivshmem/src/ivc_starry_bench.c#L110)。两组时间都来自各自 guest 的 monotonic 微秒时钟；这里没有跨 guest 的单向中断延迟测量，计时读取开销包含在结果中且未扣除。

`DATA→ACK` 已包含 StarryOS 接收通知、BAR2 读、本地校验、ACK 回传和 Zephyr 收到 ACK 的时间，因此不能再次加上 Starry BAR2 读或本地校验求总；端到端则从 payload 生成开始覆盖完整轮次。Zephyr 写路径由 `copy_payload_bytes()` 在确认源、目标不重叠时使用 `ptr::copy_nonoverlapping`，重叠区间仍使用 `ptr::copy` 保留原应用缓冲语义，见 [`lib.rs`](../../apps/zephyr/ivshmem/rust/src/lib.rs#L65)。payload 的 little-endian 字节序列和 checksum 更新算法仍由 `tgos_ivc_fill_chunk()` 与 `tgos_ivc_checksum_update()` 保持原值，见 [`tgos_ivc_app.h`](../../apps/zephyr/ivshmem/samples/common/tgos_ivc_app.h#L131)。对应日志证据文件名依次为 `nc-baseline-board3.log`、`nc-opt-board.log`、`nc-fast-copy-board-retry.log` 和 `wb-baseline-board.log`。

历史 4 行表是 Normal-NC 与 write-back 的隔离试验，保留原测量含义，不把今天的默认策略回写成这些结果。write-back 生产路径必须同时使用 revision 2、`0x4001`、管理端 write-back 设置和两端匹配映射。Linux 旧 UIO adapter 仍通过 `resource2_wc` 将 BAR2 映射为 Normal-NC，只服务显式 NC 或旧 revision 1 fixture，见 [`ivshmem.h`](../../apps/linux/ivshmem/lib/ivshmem.h#L23)；WB Linux guest 使用 `apps/linux/ivshmem/bar2-wb` 的 `ivshmem.ko` 和 `/dev/tgos-ivshmem-<BDF>`，不能混用 `resource2_wc`。同一物理地址不能让两种内存属性并存，见 [Arm memory attributes](https://documentation-service.arm.com/static/63a43e333f28e5456434e18b)。

2026-11-25 的 `OrangePi-5-Plus-2` 生产路径记录 `production-wb-board.log` 在同一轮先运行默认严格生成路径的 4×100 benchmark，再运行旧口径校准。严格路径四档共 `1232076800` 字节并通过。下表只取 10 MiB 档每档 100 轮的累计时间。所有吞吐都用 100 轮共 1000 MiB 除以对应累计秒数，单位写 MiB/s。

| 严格路径分段 | 累计时间 (us) | 吞吐 (MiB/s) |
| --- | ---: | ---: |
| `generate_checksum_sum_us=5866336` | 5866336 | 170.46 |
| `bar2_write_sum_us=298280` | 298280 | 3352.55 |
| `bar2_copy_sum_us=328682` | 328682 | 3042.45 |
| `local_verify_sum_us=5303775` | 5303775 | 188.54 |
| `end_to_end_sum_us=12100035` | 12100035 | 82.64 |

严格路径最初在接收端对完整 payload 做逐字节 `memcmp` 内容比较，并由 `tgos_ivc_verify_chunk()` 重新生成期望字节和计算双方 checksum，见 [`tgos_ivc_app.h`](../../apps/zephyr/ivshmem/samples/common/tgos_ivc_app.h#L271)。10 MiB 档生成加 checksum 占端到端约 48.48%，本地完整校验约占 43.83%，两项合计约占 92.31%。因此 82.64 MiB/s 的端到端数值主要由应用生成和完整内容校验决定，不能把它解释成 BAR2 搬运能力。BAR2 写的 3352.55 MiB/s 与读快照的 3042.45 MiB/s 才对应现有分段搬运开销。

同轮旧口径校准先预生成 payload。发送计时只包含一次 `tgos_ivc_write_payload()` 批量写，记录 3949.71 MiB/s。接收计时只包含旧式原位 32-bit word sum，记录 3928.87 MiB/s。完整字节检查仍在 ACK 前完成，但不计入该接收计时。发送端从批量写开始，到接收端完整校验并由发送端收到 ACK 结束，记录 273.14 MiB/s。发送缓冲生成和发送校验准备都在这个端到端计时之外。该实验用于解释旧口径差异，不是产品应用路径。复测基本搬运应读取现有严格路径分段日志，不要把比较程序结果当作产品能力。

可构建的 `AXIVC_BENCH_PREPARED=1` 模式已在同一块 `OrangePi-5-Plus-1` 完成四档各 100 轮，正式结果记录在 `final-wb-board.log`。其中 10 MiB 档 100 轮的预生成 payload 一次批量写为 3937.51 MiB/s，接收端原位全字节核对加 32-bit 累加为 2061.68 MiB/s，从已准备 payload 写入开始到 ACK 为 1208.75 MiB/s。Starry Makefile 和 Zephyr CMakeLists 都把同一编译开关传给两端，生成严格路径默认仍关闭该模式。

prepared 模式不包含 payload 生成，批量写和上述端到端数字不能解释为包含应用生成的严格吞吐。关闭或省略 `AXIVC_BENCH_PREPARED` 时恢复普通严格生成路径。此前独立双阶段试验的 `production-fused-board.log` 记录 3952.42 MiB/s 批量写、2154.17 MiB/s 原位全字节核对加 32-bit 累加和 1245.86 MiB/s 完整往返，作为该模式收敛前的追溯数据保留，不作为当前主报口径。

最终验收使用同一套 tgosimages 应用与镜像，只改变 BAR2 缓存策略。`final-tgosimages-board.log` 记录 `OrangePi-5-Plus-1` 的 write-back 结果，`final-tgosimages-nc-prepared-board.log` 记录同型号另一块 `OrangePi-5-Plus-3` 的 non-cacheable 结果。两侧都对 10 MiB 运行 100 轮，四档累计 `1232076800` 字节均通过。payload 生成和发送端校验准备都发生在计时之前，下表只比较 prepared 搬运路径。

| 缓存策略 | 实板 | 一次批量写 (MiB/s) | 原位全字节核对加 32-bit 累加 (MiB/s) | 写至 ACK 完整往返 (MiB/s) |
| --- | --- | ---: | ---: | ---: |
| write-back | OrangePi-5-Plus-1 | 3932.30 | 2070.58 | 1210.41 |
| non-cacheable | OrangePi-5-Plus-3 | 3851.41 | 78.89 | 76.74 |

两组写入接近，write-back 的原位全字节核对加 32-bit 累加为 non-cacheable 的 26.25 倍，写至 ACK 完整往返为 15.77 倍。该对比使用相同应用和镜像，但实板分别为 `OrangePi-5-Plus-1` 与 `OrangePi-5-Plus-3`，因此倍数包含板间差异，不能解释为同一块板上的严格受控 A/B 比值。

`starry-qemu-final.log` 是已移除的 dedicated Starry 历史记录，仅用于保留当时的 10 MiB、MSI-X、映射权限、graceful close 和 forced-stop 结论。`integration-qemu5.log` 同属已移除分项套例的历史记录；它们都不能替代当前 `ivshmem-mesh` 或 `ivshmem-mix`。

host std 的 `axdevice`、`axvm` 和 `virtualization-tests` 包通过，C adapter 的 103 项检查全部通过。`images-doorbell-build.log` 记录 tgosimages 从同一份本地 TGOSKits 源码实际构建 Starry kernel、两个静态应用和两份 Zephyr firmware。11 个产物与随附清单均通过 SHA-256 检查。

在 `OrangePi-5-Plus-1` 上，两侧 BAR2 共用 backing，stage-2 映射分别授予本端读写和对端只读权限。StarryOS 打开 `/dev/axivc0` 并完成两个 payload 映射，可用容量为 12,570,624 字节。`board-benchmark-verified.log` 包含 StarryOS 的 MSI-X 事件、Zephyr 收到最终 ACK 后的通过标记、StarryOS 的 `PASS cases=4 testTime=100 bytes=1232076800 chunks=400` 和接收进程退出状态 0。板卡用例本身也通过。

正式 64 MiB BAR2 的 canonical benchmark 验证记录四个尺寸各 100 轮、共 400 次完整校验通过，10 MiB 档写至应用 ACK 的吞吐为 `1275.35 MiB/s`。这是已有的板卡验证记录，供当前设计说明引用；本次修改没有重新运行该 benchmark。

实板 benchmark 的发送生成、拷贝和校验速度为 115.25–115.52 MB/s，StarryOS 直接读取共享映射并逐字节验证的速度为 3.85 MB/s。两项指标包含应用的内容生成或校验开销。实板采用 RAM 启动的临时 `--test-root` 运行 `cargo xtask axvisor test board`。Zephyr 来自新打包产物，StarryOS 内核使用同源单 vCPU 构建，benchmark 可执行文件与打包版本逐字节一致。宿主强制停止后的路径曾由已移除的 dedicated Starry QEMU 用例验证；该历史证据不提供当前可执行命令。

Linux、StarryOS 和 Zephyr 三端的 AKA 本地补丁均已完成真实 AArch64 交叉构建，但尚未执行机器人全程实板运行。该结果只证明三端源码与当前 ABI、头文件及设备适配能够交叉编译，不能证明摄像头、NPU、机械臂、IVC 会话恢复或板卡时序已经端到端通过。

### 4.5 Linux PCI 模块验收

[tgosimages](https://github.com/rcore-os/tgosimages) 的入口 `scripts/apps/ivshmem-linux-module.sh` 把 Linux PCI 模块构建与 IVC HVC 后端拆开。既有 UIO 模式复用 [axvisor-tools](https://github.com/arceos-hypervisor/axvisor-tools) 固定提交中的 [`uio_ivshmem.c`](https://github.com/arceos-hypervisor/axvisor-tools/blob/f8233ca9fb5bc915d7d19976073d651b1d792bee/uio_ivshmem/uio_ivshmem.c) 和 [`axvisor_ivshmem.h`](https://github.com/arceos-hypervisor/axvisor-tools/blob/f8233ca9fb5bc915d7d19976073d651b1d792bee/uio_ivshmem/axvisor_ivshmem.h)，在隔离的 Kbuild 目录中发布 `uio_ivshmem.ko`；该模式拒绝意外生成的 `axvisor.ko`，因此产物不包含 IVC HVC 驱动。WB 路径通过同一入口从 tgoskits 源码构建下文所述的 `ivshmem.ko`。

该 UIO 模块曾分别使用与目标版本匹配的 x86_64 KDIR 和 Ubuntu AArch64 `5.15.0-187` KDIR 构建通过。历史隔离 QEMU 使用真实 Ubuntu 5.15 内核启动 Linux guest，initramfs 模块集只有 `uio.ko` 与 `uio_ivshmem.ko`；Linux subscriber 实际收到 `uio-msix` 中断并完成请求、数据帧和 ACK 交换。该结果证明当时的独立 PCI UIO 路径，不证明当前 `ivshmem-mix` 的四端输入已经可用。

WB Linux 路径使用 tgoskits 源码中的 `apps/linux/ivshmem/bar2-wb`，并由 tgosimages 的 `scripts/apps/ivshmem-linux-module.sh` 构建。实测入口会使用 `--tgoskits-src-dir` 指向本地源码，并按目标内核和交叉工具链输出 `ivshmem.ko`：

```sh
scripts/apps/ivshmem-linux-module.sh \
  --tgoskits-src-dir <local-checkout> \
  --kernel-build-dir <target-kdir> \
  --output-dir <module-output> \
  --cross-compile aarch64-linux-gnu-
```

`ivc-mixed-confirmed.log` 是历史三节点临时 fixture 的记录，不是当前四端 `ivshmem-mix` 的通过证据：AArch64 Linux 使用内核 `7.1.0-rc2` 和匹配 KDIR，加载 tgosimages 从 tgoskits 源码构建的改名前历史产物 `tgos_ivshmem_wb.ko`，与两台 ArceOS guest 组成三节点；Linux 与 ArceOS 完成 4 KiB 双向 shared payload 校验。该结果只证明这组内核、KDIR、module 和 guest 输入的运行，不据此承诺其他内核版本可直接加载。镜像打包必须同时包含对应 KDIR 构建的 `ivshmem.ko`，并保证 module 在 IVC 应用打开 `/dev/tgos-ivshmem-<BDF>` 前加载成功。

这里的 QEMU 结果不是实体板卡证据，也没有生成已发布镜像。legacy Normal-NC 镜像路径中的旧 `axvisor.ko` 需要替换为 `uio_ivshmem.ko`；该替换不适用于 WB 路径，WB 镜像必须打包对应 KDIR 构建的 `ivshmem.ko`。机器人实际 Linux 内核还需要用对应 KDIR 构建匹配模块，并在实体板上完成部署和验收。

### 4.6 统一接口记录

`board-final.log` 记录 `OrangePi-5-Plus-1` 的统一接口 prepared benchmark：Zephyr 和 StarryOS 两侧由 tgosimages 重新打包，两份 stage 的 `artifact-manifest.toml` 均指向同一已有 Starry kernel 产物 `guest/starry/orangepi-5-plus`，其 SHA-256 为 `277a7696305f2dfb91eb5df51a2bca6985281dce646a0f81ccb94ce456e8c2e3`。四档各运行 100 次，最终输出 `AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=100 bytes=1232076800 chunks=400`。

本轮 10 MiB 档 100 次的 `end_to_end_sum_us=824443`，写入至 ACK 吞吐为 `1212.94 MiB/s`。该口径与原始 prepared benchmark 的 `end_to_end_scope=bulk_write_plus_data_ack` 一致：不含 payload 生成和发送端校验准备，包含 Zephyr 批量写 payload、DATA 通知、StarryOS 接收并校验、ACK 回传及 Zephyr 收到 ACK；计时读取和其他计时开销包含在内且未扣除，见 [`main.c`](../../apps/zephyr/ivshmem/samples/benchmark/src/main.c#L50) 与 [`ivc_starry_bench.c`](../../apps/starry/ivshmem/src/ivc_starry_bench.c#L179)。这个数字不是接收端 checked-read 吞吐，也不能解释为包含应用生成和完整校验准备的产品吞吐。

`demo-board.log` 记录同批重打镜像上的 demo 运行，Zephyr 输出 `AXIVC Zephyr-Starry pass`，StarryOS 输出 `AXIVC Starry peer pass`，两端均通过。StarryOS 收到第一条消息时先以 `IVC_MAX_RECORD_BYTES - 1` 的缓冲区调用 `ivc_recv()`，要求得到 `-ENOSPC`；随后用完整 frame 缓冲再次接收，仍读到同一条首消息并继续校验、ACK，见 [`ivc_demo.c`](../../apps/starry/ivshmem/src/ivc_demo.c#L87)。

最终 QEMU 证据曾分为仓库回归与隔离 API 验收。`regression-qemu.log` 中两个已移除的长分片双端用例当时均为 `PASS`；`cross-api-qemu.log` 使用隔离 fixture 驱动公共 API，覆盖短缓冲 `ENOSPC`、非阻塞、49 字节发送拒绝，以及 Linux 对端关闭后的 `EPIPE`。`arceos-short-qemu2.log` 曾通过 guest cmdline 启用实际 ArceOS publisher/subscriber 的短消息模式。以上均为历史隔离验收，不构成本轮 `ivshmem-mesh` 或 `ivshmem-mix` 的通过证据。

Linux 静态库用 C11 公共头 [`ivc_abi_contract.c`](../../apps/linux/ivshmem/message-peer/tests/ivc_abi_contract.c#L13) 直接包含 `ivc.h` 并链接 `liblinux_ivc.a`，在 qemu-aarch64 运行后输出 `ivc C ABI contract pass`，证据记录在 `linux-c-contract.log`。该静态链接测例验证了声明与符号，真实收发由前面的 QEMU 日志覆盖。

### 4.7 多 peer 验证记录

当前端到端验收只保留三个目标。以下命令是执行入口，不表示本轮已经运行或通过：

| 目标 | 执行方式 | 前置条件 |
| --- | --- | --- |
| `qemu/aarch64/ivshmem-mesh` | 当前 AxVisor QEMU CI；`command` 与 `check.suite.cases` 都只登记该 ivshmem 用例 | 99 台 ArceOS guest；4851 个 pair、9702 个有向方向全部完成 |
| `qemu/aarch64/ivshmem-mix` | 手工 QEMU | Linux Image 和 kernel-matched KDIR；用该 KDIR 构建 `ivshmem.ko`；匹配的 Zephyr SDK、source 和 guest artifact |
| `orangepi-5-plus-ivshmem-benchmark` | 手工实体板 | OrangePi-5-Plus、预置并校验的同源 StarryOS/Zephyr artifact、Zephyr→StarryOS benchmark 输入 |

`ivshmem-mix` 和原生 benchmark 的输入当前没有作为已验证 CI bundle 提供，因此不把它们接入自动作业。缺少输入时应在 guest 启动前失败，不得静默跳过。标准库历史记录中的 `axivc` 37 项、`axdevice` 224 项、`axvm` 471 项以及 `all std tests passed` 只证明该次组件测试；历史三端 fixture 的背压、独立 lane 和 descriptor 结果也不能替代新的 99-peer 或四端系统验收。

### 4.8 宽 profile 验收

新的 `ivshmem-mesh` 判定不是“保留 99 个句柄但只有 3 台在线”，而是 99 台 ArceOS 客户机同时在线，每台建立面向其余 98 台客户机的会话，并完成：

- `99 × 98 / 2 = 4851` 个无向 pair；
- `99 × 98 = 9702` 个有向方向；
- 每个方向都完成可识别 peer、方向和序号的请求/应答；
- 任一未完成方向都使该 case 失败。

以下 2026-11 数据只保存旧 100-slot smoke 的历史事实：当时配置 `max_peers=100`、`detected=99`，但只启动 peer 0、64、99 三个 active peer；三台 guest 的 6 个有向方向完成 12 条 record，peer 0 的 99 个句柄中有 97 个指向 offline slot。旧 Normal-NC 记录耗时 13.51s，旧显式 WB 记录也只覆盖同样三个 active peer。这些数字不能解释成新 `ivshmem-mesh` 已通过，也不能解释成 99 台 VM 并发在线。

### 4.9 QEMU 吞吐

以下数据来自已移除的历史独立 QEMU TCG fixture，只保留吞吐含义，不提供当前运行入口。`throughput-qemu.log` 的 605 行起记录该 fixture 使用 ivshmem PCI backend、Normal-NC、`max_peers=3`、两个 active peer、sender 0 到 receiver 1。表中吞吐均为应用 payload；descriptor 每个长度运行 64 次，inline 运行 16 次，计时范围统一为 sender fill/control 到应用 ACK。

| Payload | descriptor (MiB/s) | inline (MiB/s) |
| ---: | ---: | ---: |
| 16 KiB | 15.220 | 0.202 |
| 64 KiB | 23.385 | 0.216 |
| 256 KiB | 59.161 | 0.215 |
| 512 KiB | 69.428 | — |

这些行保持发送顺序，并在应用 ACK 后结束计时；inline 的 ring record 数随 payload 增长。该表不是实体板卡结果，不能与 Orange Pi prepared write-back 或 4.10 的板卡 A/B 混用；独立本地 fixture 没有发布或替换镜像。

Orange Pi 实体板卡的 Normal-NC A/B 另见 4.10。已记录的 `1213.16 MiB/s` 继续单独标为历史 StarryOS-Zephyr write-back prepared bulk payload 基线，它不是本表 QEMU descriptor 路径的结果，也不是 4.10 的 Normal-NC inline/descriptor 结果，不代表当前 QEMU 带宽。

### 4.10 Orange Pi Normal-NC A/B

以下为历史实板记录；它不表示本轮重新运行了原生 benchmark。

`throughput-board4.log` 记录 OrangePi-5-Plus 上真实 Zephyr producer 到 StarryOS consumer 的 Normal-NC message-lane A/B。四个 case 各运行 32 次，最终两侧均通过；总字节为 `42,991,616`，与 `AXIVC Zephyr benchmark producer pass cases=4 testTime=32` 和 `AXVISOR_IVC_BENCH_RESULT=PASS cases=4 testTime=32` 一致。16 KiB inline 与 descriptor 使用相同字节生成方式和相同 payload 长度，发送端先输出 `same_class=inline+descriptor same_bytes=1 full_compare=1 result=PASS`。

| 路径 | Payload | 次数 | 发送 payload stage (MiB/s) | 接收完整校验 stage (MiB/s) | 应用 ACK 往返 (MiB/s) |
| --- | ---: | ---: | ---: | ---: | ---: |
| inline | 16 KiB | 32 | 0.22 | — | 0.21 |
| descriptor | 16 KiB | 32 | 29.64 | 1.75 | 1.65 |
| descriptor | 256 KiB | 32 | 44.55 | 5.86 | 5.80 |
| descriptor | 1 MiB | 32 | 45.61 | 5.97 | 5.95 |

所有计时行的发送端和接收端 checksum 一致，并标记 `full_compare=1`、`ack=included`、`clock=guest_monotonic_us`。应用 ACK 往返从发送 payload 开始，到接收端完整字节比较完成并回送 ACK、发送端观察到 ACK 为止；发送 payload stage 不包含接收端校验和 ACK 等待，接收完整校验 stage 则属于 ACK 往返路径，三者不能相加。1 MiB 的 `45.61` 是发送 stage，`5.97` 是包含本地完整校验的接收 stage，`5.95` 才是端到端应用 ACK 往返。

16 KiB 的 inline `0.21 MiB/s` 与 descriptor `1.65 MiB/s` 是同一数据长度的可比结果；使用日志原始字节和时间相除得到 `2,345,483 / 301,501 = 7.78` 倍，避免先舍入 MiB/s 再比较。该表属于 Orange Pi 实体板卡 Normal-NC 运行，与 4.9 的 QEMU TCG 数字以及历史 prepared write-back `1213.16 MiB/s` 分开解释。测试使用本地准备的板卡产物，没有据此发布或替换 tgosimages 镜像。

### 4.11 Orange Pi WB/NC 缓存对比

`board-wb.log` 和 `prepared-current-aperture.log` 记录同一块 `OrangePi-5-Plus-1` 上的 prepared 临时 fixture 对比。两次运行均配置 3 个 slot、2 个 active peer，使用相同的扩大测试 aperture 和 Zephyr page-table 预算；四个尺寸各运行 100 轮，共 400 次完整校验通过。下表只取 10 MiB 档，数值单位为 MiB/s。

| 缓存策略 | 记录 | 批量写 | 读+完整校验 | 写至应用 ACK |
| --- | --- | ---: | ---: | ---: |
| WB，第二次完整板卡运行 | `board-wb.log` | 3754.31 | 2241.68 | 1262.29 |
| NC，此前同路径 | `prepared-current-aperture.log` | 3635.24 | 112.72 | 108.22 |

`board-wb.log` 是同一块板卡第二次完整 WB 运行；`prepared-current-aperture.log` 是相同拓扑、扩大 aperture 和 Zephyr 页表预算下的 legacy NC 参考。两者都是 3 个配置 slot、2 个 active peer 的 prepared 临时 fixture 结果，不覆盖 100 个 active peer。旧 pair 的 `1213.16 MiB/s` 保持原义，也没有生成或发布新的 tgosimages 镜像。

## 5. 风险与回退

迁移切换依赖 tgosimages 发布新产物，以及默认 board fixture 和外部 AKA 应用切到该接口。当前没有与新的 AKA source 配套发布的归档；公开 AKA `dual@f2554db` 仍使用旧接口，因此不能把本地补丁或未发布 SHA 当作稳定发行物。

Message V1 的 lane profile 现在是默认选择；旧 native pair 和 raw3 必须显式设置 `message_lanes=false`，才能继续走原 profile 且不发布 bit 1。回退新 message-lane 镜像时，同一 link 的所有 peer 必须一起恢复显式 `message_lanes=false` 和匹配的旧 output geometry，并换回同批 guest 产物；不能让部分 peer 使用 lane、另一部分仍按 raw output 解释同一 BAR2。

缓存策略也按整条 link 迁移，而不是按单台 guest 或单个进程切换。lane 默认 WB 要求同一 link 的所有 peer 同时使用兼容的 AArch64 managed CPU-coherent 映射和同一批 revision 2 产物；需要 NC 时，必须在切换前让每个 peer 显式写入 `bar2_cache = "non-cacheable"`，并换用匹配的 revision 1 或支持 NC 的同批产物。运行中的 backing 不能原地降级，也不能把一个 WB peer 与一个 NC peer 留在同一 link；混合配置应在启动或首次 reservation 时失败，而不是继续使用部分映射。

回退 WB 时先停止整条 link，再删除默认缓存选择或显式改为 NC，恢复对应 guest 配置和 artifact，最后重新启动全部 peer。只回退 host 配置、只替换一端镜像，或让旧 `resource2_wc` Linux UIO 路径连接 WB endpoint 都会产生缓存属性不一致。该步骤保留历史 NC 结果和显式比较路径，不把回退配置重新标记为今天默认的 WB 通过证据。

optional feature 可以单独回退到空交集：双方都未启用 payload descriptor 时，base Message V1 仍可使用，但尚未 ACK 的 descriptor 订单必须按 session failure 处理，不能静默转成 inline 复制。peer 重启或 incarnation 变化会丢弃协商结果；应用需要重新 open 并重新提交消息。未知 optional 位的安全回退只覆盖 base V1，不表示未知扩展的数据布局可以被猜测或继续消费。

移除旧 HVC 和 Starry 私有 v2 的 cutover 已在隔离工作树完成实际 Linux/ArceOS 与 StarryOS/ArceOS QEMU 验证，两个用例合计 `2/2`，宿主 std 也通过。该隔离验证已证明旧代码可以从对应构建和测试集合中移除，但线上既有工作负载仍由旧配置运行。默认板卡配置仍缺少配套 artifact 和机器人真实用例，所以删除尚未合入主工作树。

回退时同步恢复旧 `ivc-channel` HVC 后端、历史应用和对应归档。BallPick 三客户机请求/应答、取消和延迟场景继续作为历史兼容基线；旧基线也继续用于记录迁移前的板卡行为。

本节新增设计不重写上述历史段落，也不把旧的 pair benchmark、raw3 smoke 或 BallPick 结果转记为 message-lane 证据。本轮没有发布、上传或替换镜像。
