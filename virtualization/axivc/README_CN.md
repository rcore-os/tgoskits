<h1 align="center">axivc</h1>

<p align="center">AxVisor 客户机间通信的共享内存协议辅助库</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axivc.svg)](https://crates.io/crates/axivc)
[![Docs.rs](https://docs.rs/axivc/badge.svg)](https://docs.rs/axivc)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 介绍

`axivc` 是一个 `#![no_std]` 共享内存协议 crate，用于 AxVisor 已把同一
IVC channel 映射给 publisher 和 subscriber 之后。它提供：

- 两个互相独立的单生产者、单消费者方向；
- 通过 Release/Acquire 发布的固定大小 opaque slot ring；
- Message V1 编码、校验、分片、重组和中止；
- 支持消息大于整个 ring 的非阻塞 partial-progress API；
- 基于 owner-only ivshmem output region 和 session incarnation 握手的双工传输；
- 用于 IRQ 唤醒和有界 fallback polling 的对端事件辅助类型。

Hypercall、GPA 映射、IRQ 注册、阻塞等待、通知和应用协议仍属于客户机
OS glue。Request/Ack 类型和应用 sequence 应编码在 payload 中，不是传输层字段。

# 分层

```text
应用 payload（RPC、Request/Ack、文件块等）
IvcMessageSender / IvcMessageReceiver（Message V1 slots）
IvcRegion 中的 opaque SPSC rings
IvshmemMessagePort（本端可写 TX / 对端只读 RX region）
AxVisor HVC 映射和客户机 notify glue
```

ring 不解释 slot；Message frame 编解码也不依赖 hypercall 或具体 runtime。

# ivshmem Output Region

每个 ivshmem peer 提供自己的可写 output section，并以只读方式映射对端的
output section。每个 section 的前 8192 字节构成消息通道：256 字节原子 header
后接 31 个按 256 字节对齐的 slot。该通道恰好占满两个 4 KiB 页且内部没有空洞，
因此按页对齐的 lane 步长不会在通道与 payload 之间留下空隙。owner 只在自己的
section 中写 TX tail、RX head 和 slots；对端 section 只原子读取对应字段和 slots。

```rust
# use axivc::{IvshmemMessageError, IvshmemMessagePort};
unsafe fn connect<'a>(
    local_output: *mut u8,
    local_len: usize,
    peer_output: *const u8,
    peer_len: usize,
) -> Result<axivc::IvcEndpoints<'a>, IvshmemMessageError> {
    // SAFETY: 设备层提供一致、非重叠映射，且本端是该 output 的唯一 writer。
    let mut port = IvshmemMessagePort::attach(local_output, local_len, peer_output, peer_len)?;
    // SAFETY: 本函数调用方保证上一代 endpoint 已全部停止。
    unsafe { port.begin_session() }?;
    port.try_connect()
}
```

`begin_session` 发布非零 incarnation；同一 backing 重启时从旧值递增且拒绝回绕到
零。`begin_session_with_epoch` 还会发布设备层的 slot epoch，因此对端把
incarnation 重置回 1 时仍能被识别为不同会话。双方确认稳定的「incarnation +
对端 epoch」后，`try_connect` 才返回 Message V1 endpoints。之后每次
producer/consumer 操作都会核对双方 incarnation、相互确认、双方已发布 epoch 以及
两个 ring 的游标窗口；对端重启或游标损坏时返回 `IvcMessageError::SessionLost`
或 `IvcMessageError::CursorOutOfRange`，不会把旧游标或 slot 当作新会话，也不会
伪装成空 ring。端口仍持有会话时，`Drop` 会将其置为失效。PCI discovery、BAR
映射、doorbell、State 变化和非一致内存维护仍由设备层/OS 负责。

# Message V1

每个 256 字节 slot 以手工 little-endian 编码的 24 字节 header 开始：

| Offset | 大小 | 字段 |
|---:|---:|---|
| `0x00` | 1 | version（`1`） |
| `0x01` | 1 | `FIRST`、`LAST`、`ABORT` flags |
| `0x02` | 2 | header 长度（`24`） |
| `0x04` | 4 | fragment 长度 |
| `0x08` | 8 | 传输层 message ID |
| `0x10` | 8 | 完整 payload 长度 |
| `0x18` | 最多 232 | fragment bytes |

同一消息的 frames 必须连续。sender 自动分配非零传输 ID、填写 flags 和长度，
并禁止消息交错。receiver 会拒绝未知 version/flags、非法长度、变化的 ID 或总长度，
以及不正确的 `LAST` 边界。

共享 region layout 版本为 **3**，与旧 v2 固定 Request/Ack slot 格式不兼容。
v2/v3 peer 会明确互拒；publish/subscribe/notify HVC ABI 保持不变。

# 非阻塞 API

先开始消息，再反复传入尚未消费的 input 后缀：

```rust
# use axivc::{IvcMessageError, IvcMessageSender};
fn send_step(
    sender: &mut IvcMessageSender<'_>,
    payload: &[u8],
    consumed: &mut usize,
) -> Result<bool, IvcMessageError> {
    let progress = sender.try_write(&payload[*consumed..])?;
    *consumed += progress.consumed();
    // published_slots() 非零时，客户机 glue 可以批量 notify 一次。
    Ok(progress.is_complete())
}
```

ring 满时，`try_write` 返回零进度并保留发送状态，调用方可以等待后重试。因此一条
消息可以同时大于单个 slot 和其 ring 的全部在途 slots（HVC ring 为 32，ivshmem
lane 为 31）。

receiver 可以在不消费 `FIRST` 的情况下检查不可信 metadata：

```rust
# use axivc::{IvcMessageError, IvcMessageReceiver};
fn receive_step(
    receiver: &mut IvcMessageReceiver<'_>,
    output: &mut [u8],
) -> Result<bool, IvcMessageError> {
    let progress = receiver.try_read(output)?;
    // 只把 output[..progress.written()] 追加到应用 sink。
    Ok(progress.is_complete())
}
```

一个 slot fragment 不会被拆开消费。如果第一个可用 fragment 放不进 output，API
返回 `BufferTooSmall`，且不推进 ring head。应用因资源策略拒绝消息时，可用
`try_discard` 释放其 slots。需要应用级原子可见性的调用方，应自行暂存流式输出，
直到观察到 `LAST` 再提交。

# 客户机流程

1. 通过 `axhvc` publish/subscribe，并映射返回的 GPA。
2. publisher 在任一角色 attach 前，对每个全新的 channel generation 只调用
   一次 `unsafe { region.initialize() }`。
3. subscriber 先校验 `channel_header_matches`，再等待
   `protocol_header_matches` 成功。
4. 每个角色只调用一次 `publisher_endpoints` 或 `subscriber_endpoints`。
5. 用 `IvcEndpoints::into_parts` 拆分，并把 sender/receiver 移交给各自任务。
6. 发布 slots 或释放 ring capacity 后通知对端；无进度时等待或轮询。

publisher 现在使用共享的 `&IvcRegion` 映射，因此初始化把唯一性要求表达为
unsafe 调用方契约，不再要求独占 `&mut IvcRegion`。Axvisor 的新 backing 在发布前
已经整体清零并写入 host header，但这不代表 guest 协议初始化已经完成。
subscriber 可以在 publisher 初始化期间轮询原子协议元数据，但必须观察到最终
Release magic 后才能 attach。

只有所有地址空间中的 endpoint 与在途 slot 操作都已停止，并且新的 attach 或
过期 readiness 结果不可能与 reset 竞争时，才允许再次初始化。只丢弃本地
endpoint 或清除 magic 不能证明该条件。unsafe 初始化与 attach 契约共同阻止 reset
与 producer/consumer 对同一 `UnsafeCell` slot bytes 发生竞争。

# 兼容性与限制

- 当前每个 HVC channel 只允许一个 publisher 和一个 subscriber，因为两个
  ring 都是单生产者、单消费者。多 peer 支持由
  [tgoskits#1238](https://github.com/rcore-os/tgoskits/issues/1238) 跟踪，后续需要
  引入版本化的 per-peer 内存布局。
- `IVC_SLOT_SIZE` 为 256 字节，`IVC_SLOT_FRAGMENT_CAPACITY` 为 232 字节，
  `IVC_RING_CAPACITY` 为 32；每个 slot 按 256 字节对齐。
- `IvcRegion` 总大小为 17152 字节，两个 ring 的偏移为 256 和 8704；每个
  `IvcRing` 大小为 8448 字节，slots 从 ring 内偏移 256 开始。
- Message V1 不支持消息交错、重传、乱序重排，也不进行分配。
- 通信双方必须使用相同的 region 布局和 slot 参数，仅 region 版本相同不足以保证兼容。
- ivshmem message layout 版本 2 每个 peer output pair 支持一个 SPSC lane；
  lane 通道为 8192 字节（`IVSHMEM_MESSAGE_CHANNEL_SIZE`），包含
  `IVSHMEM_RING_CAPACITY` = 31 个 slot，payload 窗口固定从字节 8192
  （`IVSHMEM_LANE_PAYLOAD_OFFSET`）开始，因此 16 KiB lane 步长会得到 8 KiB
  payload 窗口。
- 多 peer 配置使用 `IvshmemMessagePort::attach_lane` 准入：传入长度必须恰好等于
  `IvshmemLaneLayout::lane_stride`，否则拒绝，避免把整个 owner output 当作单条
  lane 挂载。
- 直接 payload 只能通过有界的健全方法访问（`IvshmemPayloadWriter::write_bytes`、
  `fill_bytes`、`IvshmemPayloadView::read_bytes`）；任何 API 都不会对 peer 可见
  内存交出 `&[u8]` 或 `&mut [u8]`，`as_ptr` / `as_mut_ptr` 仍为 C 零拷贝调用方的
  unsafe 入口。对端只读视图要求平台提供 32 位原子操作及小尺寸 Relaxed 原子读
  只读内存保证；Acquire 采用 Relaxed load 后接 Acquire fence。PCI BAR、doorbell、
  MSI-X、映射和 State 生命周期不属于本次协议。
- `PeerEpochTracker`、`MessageRecordEndpoint`、`RecordProgress` 统一从 `axivc`
  导出，各客户机适配层共用一个 epoch tracker 与一套 record 流接口，不再依赖
  其他应用 crate。

# 开发验证

使用 workspace 的 `xtask` 流程进行验证。活跃的端到端目标是
`qemu/aarch64/ivshmem-mesh`、只接受已准备输入的 `qemu/aarch64/ivshmem-mix`，以及
Orange Pi 上的原生 Zephyr→StarryOS benchmark。当前 AxVisor QEMU CI 只选择
`ivshmem-mesh`；它构建 99 台 ArceOS 客户机，必须覆盖全部 4851 个 peer pair 和
9702 个有向方向。

```bash
cargo fmt
cargo xtask test
cargo xtask clippy --package axivc
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mesh
```

`ivshmem-mix` 同时运行 ArceOS、Linux、StarryOS 和 Zephyr 四个 peer，并检查
全部 6 个 pair 的双向通信。由于当前 CI 没有经过验证并随仓库提供的配套输入，
它先保留为手工用例。运行前必须提供 Linux guest 的 Image 和完全匹配的 KDIR，
用该 KDIR 构建同一内核可加载的 `ivshmem.ko`，并提供与目标架构匹配的 Zephyr
SDK、Zephyr source 及与当前源码状态一致的 guest artifact。输入缺失或版本
不匹配时必须在启动客户机前失败：

```bash
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

原生板卡 benchmark 需要真实 Orange Pi 5 Plus 以及经过校验的 StarryOS/Zephyr
配套 artifact。由于所需 tgosimages 产物和 runner 输入尚未进入当前 CI 矩阵，
该用例保持手工执行：

```bash
AXIVC_BENCH_ARTIFACT_DIR=/path/to/ivc-stage \
  cargo xtask axvisor test board \
  --board orangepi-5-plus-ivshmem-benchmark \
  --board-type OrangePi-5-Plus
```

artifact 布局和校验要求见[原生 benchmark 输入契约](../../benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)。

# 许可证

本项目采用 Apache License 2.0 许可证。详情见 [LICENSE](./LICENSE)。
