<h1 align="center">axivshmem</h1>

<p align="center">AxVisor 客户机间通信的共享内存协议辅助库</p>

<div align="center">

[![Crates.io](https://img.shields.io/crates/v/axivshmem.svg)](https://crates.io/crates/axivshmem)
[![Docs.rs](https://docs.rs/axivshmem/badge.svg)](https://docs.rs/axivshmem)
[![Rust](https://img.shields.io/badge/edition-2024-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](./LICENSE)

</div>

[English](README.md) | 中文

# 介绍

`axivshmem` 在 ivshmem 设备上实现无分配的 Message V1 消息队列、会话握手和共享载荷。每对客户机都可以双向收发消息。客户机适配层负责发现设备、映射内存、处理中断和等待。

# ivshmem Output Region

每个 ivshmem peer 提供自己的可写 output section，并以只读方式映射对端的
output section。每个 section 的前 8192 字节构成消息通道：256 字节原子 header
后接 31 个按 256 字节对齐的 slot。该通道恰好占满两个 4 KiB 页且内部没有空洞，
因此按页对齐的 lane 步长不会在通道与 payload 之间留下空隙。owner 只在自己的
section 中写 TX tail、RX head 和 slots；对端 section 只原子读取对应字段和 slots。

双方各自调用 `begin_session`，再用 `poll_handshake` 推进握手。状态到达 `Ready` 后，调用 `try_connect` 并用 `into_parts` 拆出收发端点。使用端点期间应一直持有对应的 `IvshmemMessagePort`。

`begin_session` 发布非零 incarnation；同一 backing 重启时从旧值递增且拒绝回绕到
零。`begin_session_with_epoch` 还会发布设备层的 slot epoch，因此对端把
incarnation 重置回 1 时仍能被识别为不同会话。双方确认稳定的「incarnation +
对端 epoch」后，`try_connect` 才返回 Message V1 endpoints。之后每次
producer/consumer 操作都会核对双方 incarnation、相互确认、双方已发布 epoch 以及
两个 ring 的游标窗口；对端重启或游标损坏时返回 `IvshmemMessageTransferError::SessionLost`
或 `IvshmemMessageTransferError::CursorOutOfRange`，不会把旧游标或 slot 当作新会话，也不会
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

# 非阻塞 API

先开始消息，再反复传入尚未消费的 input 后缀：

```rust
# use axivshmem::{IvshmemMessageTransferError, IvshmemMessageSender};
fn send_step(
    sender: &mut IvshmemMessageSender<'_>,
    payload: &[u8],
    consumed: &mut usize,
) -> Result<bool, IvshmemMessageTransferError> {
    let progress = sender.try_write(&payload[*consumed..])?;
    *consumed += progress.consumed();
    // published_slots() 非零时，客户机 glue 可以批量 notify 一次。
    Ok(progress.is_complete())
}
```

ring 满时，`try_write` 返回零进度并保留发送状态，调用方可以等待后重试。因此一条
消息可以同时大于单个 slot 和其 ring 的全部在途 slots（每条 lane 有 31 个）。

receiver 可以在不消费 `FIRST` 的情况下检查不可信 metadata：

```rust
# use axivshmem::{IvshmemMessageTransferError, IvshmemMessageReceiver};
fn receive_step(
    receiver: &mut IvshmemMessageReceiver<'_>,
    output: &mut [u8],
) -> Result<bool, IvshmemMessageTransferError> {
    let progress = receiver.try_read(output)?;
    // 只把 output[..progress.written()] 追加到应用 sink。
    Ok(progress.is_complete())
}
```

一个 slot fragment 不会被拆开消费。如果第一个可用 fragment 放不进 output，API
返回 `BufferTooSmall`，且不推进 ring head。应用因资源策略拒绝消息时，可用
`try_discard` 释放其 slots。需要应用级原子可见性的调用方，应自行暂存流式输出，
直到观察到 `LAST` 再提交。

# 兼容性与限制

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
- `PeerEpochTracker`、`MessageRecordEndpoint`、`RecordProgress` 统一从 `axivshmem`
  导出，各客户机适配层共用一个 epoch tracker 与一套 record 流接口，不再依赖
  其他应用 crate。

# 开发验证

使用 workspace 的 `xtask` 流程进行验证。活跃的端到端目标是
`qemu/aarch64/ivshmem-mesh`、只接受已准备输入的 `qemu/aarch64/ivshmem-mix`，以及
Orange Pi 上的原生 Zephyr→Starry benchmark。当前 AxVisor QEMU CI 只选择
`ivshmem-mesh`；它构建 99 台 ArceOS 客户机，必须覆盖全部 4851 个 peer pair 和
9702 个有向方向。

```bash
cargo fmt
cargo xtask test
cargo xtask clippy --package axivshmem
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mesh
```

`ivshmem-mix` 同时运行 ArceOS、Linux、Starry 和 Zephyr 四个 peer，并检查
全部 6 个 pair 的双向通信。由于当前 CI 没有经过验证并随仓库提供的配套输入，
它先保留为手工用例。运行前必须提供 Linux guest 的 Image 和完全匹配的 KDIR，
用该 KDIR 构建同一内核可加载的 `ivshmem.ko`，并提供与目标架构匹配的 Zephyr
SDK、Zephyr source 及与当前源码状态一致的 guest artifact。输入缺失或版本
不匹配时必须在启动客户机前失败：

```bash
cargo xtask axvisor test qemu --arch aarch64 \
  --test-case qemu/aarch64/ivshmem-mix
```

原生板卡 benchmark 需要真实 Orange Pi 5 Plus 以及经过校验的 Starry/Zephyr
配套 artifact。由于所需 tgosimages 产物和 runner 输入尚未进入当前 CI 矩阵，
该用例保持手工执行：

artifact 布局和校验要求见[原生 benchmark 输入契约](../../../tests/benchmarks/axvisor/board-orangepi-5-plus/ivshmem-benchmark/README.md)。

# 许可证

本项目采用 Apache License 2.0 许可证。详情见 [LICENSE](./LICENSE)。
