# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Added allocation-free Message V1 framing with nonblocking fragmented send,
  receive, discard, and abort state machines.
- Added explicit protocol errors for malformed frames, inconsistent message
  metadata, output-buffer exhaustion, and transfer aborts.
- Added streaming, malformed-input, long-message, SPSC concurrency, and
  ArceOS full-duplex coverage.
- Added `IvshmemMessagePort`, an owner-writable/peer-read-only ivshmem
  transport that reuses Message V1 with incarnation-based session validation.
- Added `IVSHMEM_RING_CAPACITY` (31) and `IVSHMEM_MESSAGE_CHANNEL_SIZE` (8192),
  `IvshmemMessagePort::attach_lane`, `begin_session_with_epoch`, `Drop`
  invalidation, and the bounded `write_bytes`/`fill_bytes`/`read_bytes` payload
  accessors that replace the former slice callbacks.
- Added `PeerEpochTracker`, `MessageRecordEndpoint`, and `RecordProgress` so every
  guest adapter shares one epoch tracker and one record-streaming trait.

### Changed

- Changed ring storage into opaque 256-byte slots and moved Request/Ack plus
  application sequence semantics out of `axivc` payload transport.
- Upgraded the shared region layout from v2 to v3. This is intentionally
  incompatible with v2 peers; the publish/subscribe/notify HVC ABI is unchanged.
- Migrated the ArceOS publisher and subscriber demos to application-owned
  Request/Ack/Data payloads with strict sequence, length, and body validation
  across fragment, ring-capacity, and backpressure boundaries.
- Upgraded the ivshmem message channel to layout version 2: a 256-byte header
  plus 31 slots fills two 4 KiB pages with no internal hole, and the lane
  payload offset moves from 12288 to 8192.
- Reduced hot-path validation to one session check per send or receive call and
  removed the unused tail zero-fill from slot publication.
- Session validation now also compares the published epochs and both ring
  cursor windows, and reports `SessionLost`/`CursorOutOfRange` instead of an
  empty-looking ring.

### Removed

- Removed the fixed 48-byte `IvcProducer`/`IvcConsumer` API and
  `IvcMessageKind` application protocol from the transport crate.
- Removed `IvshmemPayloadView::with_bytes` and
  `IvshmemPayloadWriter::with_bytes_mut`, which built `&[u8]`/`&mut [u8]` over
  memory another virtual machine writes.

### Compatibility

- 共享内存布局采用 256 字节 slot，每个 ring 包含 32 个槽位，region 总大小为
  17152 字节；两个 ring 的偏移为 256、8704，各占 8448 字节。region layout 版本
  从 v2 升级到 v3，与旧 v2 固定 Request/Ack slot 格式不兼容；通信双方在升级或
  回滚时必须使用一致的 region 版本和布局参数，仅版本相同不足以保证兼容。
- ivshmem message 通道使用 layout 版本 2：256 字节 header + 31 个 slot 恰好占满
  两个 4 KiB 页，payload 偏移从 12288 改为 8192。版本 1 的对端会被明确拒绝。

## [0.1.1](https://github.com/rcore-os/tgoskits/compare/axivc-v0.1.0...axivc-v0.1.1) - 2026-09-09

### Added

- feat(StarryOS)：Enhance axivc IVC char devices and improve ioctl handling ([#2214](https://github.com/rcore-os/tgoskits/pull/2214))

### Fixed

- *(repo)* remove redundant Cargo manifest declarations ([#2297](https://github.com/rcore-os/tgoskits/pull/2297))

## [0.1.0] - 2026-07-15

### Added

- Initial `axivc` crate for AxVisor inter-VM shared-memory communication.
- Added fixed shared-memory region layout and two SPSC message rings.
- Added request and acknowledgement message helpers.
- Added peer-event wait helpers for IRQ wakeup with bounded fallback polling.
- Added English and Chinese README files, Apache-2.0 license text, and crate
  local ignore rules.
