# DMA API

For the in-tree shared-page providers, see the [mapping and access contract](../../../docs/design/shared-dma.md).

`dma-api` provides typed DMA ownership primitives for drivers. The public
surface separates three different concepts that should not be mixed:

- `CoherentArray<T>` / `CoherentBox<T>`: CPU and device see the same memory
  without explicit cache maintenance. Use these for descriptor rings, command
  queues, completion queues, and controller contexts. Coherency does not
  provide ordering; drivers still need their normal barriers before doorbells
  and after completion ownership changes.
- `ContiguousArray<T>` / `ContiguousBox<T>`: owned device-address-contiguous
  DMA memory using normal CPU mapping. Use these for data buffers and buffer
  pools. CPU-only accessors are named with a `_cpu` suffix; ownership transfer
  is explicit via `prepare_for_device(range)` / `complete_for_cpu(range)` or the
  higher-level `*_for_device` / `*_from_device` helpers.
- `StreamingMap<T>`: RAII mapping of an existing caller-owned buffer. Use this
  for one transfer of a buffer not owned by `dma-api`. Explicit ownership
  transfer handles cache maintenance and bounce-buffer copy, and `Drop`
  unmaps.

The `*_for_device` and `*_from_device` helpers are convenience ownership
transfer APIs. They wrap the same synchronization operations as
`prepare_for_device(range)` and `complete_for_cpu(range)`: CPU writes are made
visible before the device runs, and device writes are made visible before CPU
reads. They do not detect device completion, place MMIO doorbells, or provide
hardware ordering barriers. Drivers still decide when a transfer is submitted
and when it has completed.

`DmaAddr` is the only portable device-visible address type. Backend-private raw
handles are split into `DmaAllocHandle` for owned allocations and
`DmaMapHandle` for streaming mappings.

Those handles are single-owner records, not copyable address tokens: they are
not `Copy`, `Clone` or comparable, and `Drop` neither releases storage nor
proves that the device stopped. A backend that allocates pages or a bounce
buffer itself passes its own release record to
`new_contiguous_physical_with_owner` / `new_with_owner` and takes it back with
`into_backend_owner` in its deallocation path, only after device access ended
(and, for a translated handle, after invalidation). A missing or foreign record
returns the handle unchanged instead of releasing it.

## 1. Device constraints

`DeviceDma` binds one device scope to its backend. Cloning or narrowing
that capability preserves its identity; constructing it again does not.
`DmaConstraints` describes what the device can address:

```rust,ignore
pub struct DmaConstraints {
    pub max_dma_addr: u64,
    pub align: usize,
    pub boundary: Option<usize>,
    pub max_segment_size: Option<usize>,
    pub max_segments: Option<core::num::NonZeroUsize>,
}
```

`max_dma_addr` is the highest reachable byte, not a bit mask. For example,
the interval `0x1000..=0x11ff` fits below `0x2fff`. Use `intersect` to narrow
constraints, `validate_range` to check the final byte, size and boundary,
and `validate_segment` to check the starting alignment as well. An
overflowing end address is never valid.

`DmaDeviceInfo` keeps a device's address domain, cache coherency, and constraints
together. Construct `DeviceDma` from that complete description and the platform
operation implementation:

```rust,ignore
let info = DmaDeviceInfo::new(
    DmaDomainId::Direct,
    coherency,
    DmaConstraints::new(max_dma_addr),
);
let dma = DeviceDma::new(info, op);
```

Use `DmaDomainId::Direct` for verified bus windows, which may have an offset.
Use `DmaDomainId::Translated(id)` only with an ID supplied by a real IOMMU
domain. `coherency` is a required device property obtained from firmware or the
bus; it is separate from address and layout constraints. Use `with_constraints`
when a specific queue or transfer has stronger requirements.

### 1.1 Migrating from 0.10

Select `ContiguousBufferPool::new_fixed` for strict preallocation or
`new_with_growth` for bounded growth. Propagate initialization errors.
Use `PreparedDma::prepare_scatter` to transfer ownership of several buffers;
`segments()` borrows the logical layout, not the payload. Use `single_segment`
for one-descriptor hardware and `try_into_cpu_buffer` for a single CPU backing.
Those conditions are different. `DeviceDma::validate_segments` checks exact
length and limits, not ownership or permissions.

Use `DmaAccessPool::new_with_limits` to bound leases, input count and concurrent
batches independently. `prepare_batch_iter` consumes borrowed inputs once.
Keep the published batch until confirmed stop. A generation alone cannot
identify an access: retain the full pool, slot and generation token.
`retire_batch_after_stop` consumes the token only on success. If it rejects a
batch, `RetireBatchError::into_parts()` returns the reason and the original
token. Return it to the issuing pool only after proving that access stopped.
Empty batches have no slot or generation (`None`) and consume no capacity.
Dropping a nonempty token never proves completion.

### Porting a driver or OS to 0.11

The core uses `no_std` with `alloc` and pointer-width atomics. `DmaAccessPool`
does not require a lock provider. Enable `pool` for `ContiguousBufferPool`.
Use `dma_api::sync` to bind the original `ax-sync` spin and context contracts
with `impl_extern_trait`. The final image supplies exactly one `SpinOps` and
one `ContextOps` implementation. Reuse existing bindings; do not register a
second provider for DMA. The IRQ-save scope already disables preemption and
local interrupts. Restore the previous context on the same CPU after unlocking.
Never sleep in the critical section. Growable pools may allocate on checkout:
use them only in task contexts that allow allocation. A fixed pool never grows.

`DmaPod` adopts `bytemuck::Pod`, not `Copy`. Use a fixed layout and derive
`Zeroable` and `Pod` for device records. Make reserved bytes explicit and
initialize them. Use integer fields for restricted values such as booleans,
then validate the protocol values after completion. Check wire offsets,
stride and endianness independently; `Pod` does not prove hardware layout.
Use a local wire representation for external types without such a guarantee.

### 1.2 Migrating from 0.9

This release intentionally replaces the legacy global-domain API instead of
keeping a second compatibility path:

- Replace `DmaDomainId::legacy_global()` and `DmaDomainId::from_raw(0)` with
  `DmaDomainId::Direct` only for devices with verified direct windows.
- Replace a nonzero raw domain value with `DmaDomainId::Translated(id)` only
  when `id` comes from a real IOMMU domain already attached to the device.
- Build one `DmaDeviceInfo` from the device domain, coherency property, and
  constraints, then call `DeviceDma::new(info, op)` for static direct backends
  or `DeviceDma::new_shared(info, op)?` for a retained backend.
- Replace public `sync_for_device` / `sync_for_cpu` calls with
  `prepare_for_device(range)` / `complete_for_cpu(range)` ownership
  transitions.

There is no automatic translation from an arbitrary legacy domain number: a
direct device and an IOMMU-translated device have different address semantics,
so callers must select the case supported by their platform.

Backends must never hand a driver a DMA address above the requested limit. For
example, a device whose constraints use `u32::MAX as u64` must only return
32-bit reachable DMA addresses. Streaming mappings may use a fast path when the
original buffer already satisfies the constraints; otherwise they should
allocate a reachable bounce buffer.

For `DmaCoherency::Coherent`, coherent allocations retain the normal contiguous
CPU mapping and explicit cache synchronization is skipped. For
`DmaCoherency::NonCoherent`, the backend creates and later removes the coherent
CPU mapping. Bounce-buffer copies occur for either property; only non-coherent
devices perform cache maintenance around those copies.

## 2. Platform backends

Implement the following four contracts on **one** `Send + Sync + 'static`
backend. It implements `DmaOp` automatically; do not add a separate
implementation. `DeviceDma` retains the backend for the lifetime of the
device resources.

| Contract | Responsibility |
| --- | --- |
| `DmaAllocation` | Own contiguous and coherent storage until the matching release. |
| `DmaStreaming` | Map an existing exclusive borrow and release the mapping and any bounce storage. |
| `DmaBinding` | Identify the domain, prove direct placement or bind pinned shared pages. |
| `DmaCache` | Report real maintenance support and synchronize access in the required direction. |

### 2.1 Failure and release

`DmaAllocation` and `DmaStreaming` are unsafe to implement: the backend must
guarantee the lifetime, layout, address translation and exclusive release of
each handle. Allocation, mapping and release each use one `Result` method.
Report `Unsupported` for missing capabilities, `NoMemory` or `NoIova` for
exhausted resources, and `MappingFailed` or `UnmapFailed` for translation
failures. A failed release does not return a reusable handle. Keep storage
quarantined whenever translation invalidation cannot be confirmed.

### 2.2 Cache support

`DeviceDma::cache_support()` distinguishes `HardwareCoherent`, `Explicit`
and `Unavailable`. A non-coherent device needs real `CacheOps` from
`DmaCache::cache_ops()` before using write-back allocations or streaming
mappings. Without them those requests fail before acquiring backend
resources. A verified non-cacheable coherent allocation remains possible.
A barrier is not cache maintenance. The default streaming sync methods
still copy bounce data for coherent devices.

## 3. Driver usage

Descriptor/control memory:

```rust,ignore
let mut ring = dma.coherent_array_zero_with_align::<Descriptor>(256, 64)?;
ring.set_cpu(0, Descriptor::new(buffer_dma));
doorbell_after_release_barrier();
```

Owned data buffers:

```rust,ignore
let mut tx = dma.contiguous_array_zero_with_align::<u8>(
    len,
    64,
    DmaDirection::ToDevice,
)?;
tx.copy_to_device_from_slice(packet);
submit(tx.dma_addr());
```

Device-written owned buffers:

```rust,ignore
let rx = dma.contiguous_array_zero_with_align::<u8>(
    len,
    64,
    DmaDirection::FromDevice,
)?;
submit(rx.dma_addr());
wait_complete();
rx.read_from_device(packet_len, consume);
```

Streaming mappings:

```rust,ignore
let map = dma.map_streaming_slice_for_device(buffer, 64, DmaDirection::Bidirectional)?;
submit(map.dma_addr());
wait_complete();
map.complete_for_cpu(0..map.bytes_len());
```

Buffer pools use `ContiguousBufferPool` and return `ContiguousBuffer` values.
They are intended for repeated owned data buffers such as network RX/TX pools
or block read buffers. Reusing a buffer does not imply that the memory is
zeroed again; callers own the content and the explicit sync points.

## 4. Choosing a primitive

Use `Coherent*` for hardware metadata whose CPU and device ownership flips
frequently and where per-transfer cache maintenance would be wrong or too
fragile: xHCI contexts and rings, NVMe SQ/CQ, network descriptor rings,
SD/MMC descriptor tables.

Use `Contiguous*` for owned payload memory that needs a contiguous
device-visible DMA address range but not an uncached CPU mapping: block data,
network pools, NVMe PRP data buffers, and accelerator input/output buffers.

Use `StreamingMap` for caller-owned buffers whose lifetime is tied to one DMA
operation: USB transfer buffers, SDHCI/DWMMC/Phytium MCI block request slices,
or any buffer allocated outside the DMA API.

## 5. Long-lived mappings and hardware access

A `DmaMapping` owns a persistent device mapping, separate from the permission
to use its DMA addresses. Create one `DmaAccessPool` per device owner and
generation. The pool checks the exact issuing generation as well as mapping
direction; a common `DmaDomainId::Direct` is not a shared device identity.
Mapped spans are checked against the device's address, alignment, segment and
boundary constraints. The driver must still validate its descriptor and
offset-specific limits.

1. Allocate a zeroed `DmaMapping` with `pool.allocate_mapping(...)`. An
   attachment provider with a real, stable zero-copy mapping may instead
   implement `DmaMappingBacking` and adopt it with `pool.import_mapping(...)`.
   The provider owns the mapping, pins the true storage, and reports its
   segments, coherency and permissions. For exclusive imports, all DMA
   mappings and CPU aliases of the same storage must share the gate.
2. Before exposing any address to hardware, call
   `pool.begin_access(&mapping, direction)` for each independent access. Store
   the returned `DmaAccessId` alongside the command or scanout usage, and
   obtain addresses from `pool.segments(&id)`. Place the device's usual
   publication/observation barriers. A `Full` result is backpressure before
   that access has been published.
3. Use `pool.retire_after_stop(&id)` only after verifying the matching hardware
   evidence. A command completion covers that command, not a persistent
   scanout. Retire scanout only after the protocol confirms that replacement,
   disable, or a verified stop prevents any further fetch. If a request was
   never published, the driver may retire it once it proves hardware could
   never observe it.
4. On teardown, close the pool before attempting device stop. If stop cannot
   be proved, `pool.quarantine()` closes admission and marks the outstanding
   records in place. Preserve this pool in an owner that outlives device
   removal. Inspect `pool.records()` for the affected IDs, mappings and
   directions and reclaim them with `retire_after_stop` only after actual
   stop/isolation, including draining already issued DMA. Do not re-create
   the pool to bypass quarantine or treat a timeout or reset request as proof.
   `pool.quarantine()` is pool-local and recoverable once hardware stop is
   confirmed (used by owned/exclusive mappings and recoverable stops). When a
   terminal fault makes a shared backing unsafe for any further CPU or device
   access, call `pool.quarantine_backings()` instead so every recorded mapping's
   shared access gate is also permanently quarantined without releasing any
   pages, IOVAs, or live leases.

Each lease covers the whole mapping. Reads of the same mapping can coexist and
share one reservation; a writer and every other mapping of the same storage are
excluded until the last lease of that epoch retires. The exception is a device
read of shared bytes, which may hold a lease beside reads of the same storage
in other mappings and pools that use the same gate. For owned and exclusively
imported mappings, leases also exclude CPU access: owned mappings use
`mapping.with_cpu_bytes(...)` when idle, and exclusive providers use their own
CPU access API under a `DmaMemoryAccess::try_cpu_access` guard. For these
mappings, cache sync gives ownership to the device before the first lease and
returns it to the CPU after the last lease. This does not guarantee contents
after device failure or replace device barriers.

A byte-exclusive epoch runs its cache transition once, because its reservation
also keeps CPU writers out. Write-back shared bytes behind a non-coherent
device clean again for every new device request, even while an earlier read
lease is still live: a userspace alias may write in between, so the new request
cannot assume the user synchronized.

The pool preallocates its slot budget for both live and quarantined accesses.
Dropping a mapping handle or losing a lease ID does not end a hardware access:
the pool retains the backing, backend, and storage reservation. If a caller
incorrectly drops a pool with outstanding records, it logs the failure and
retains those resources rather than risking use-after-free. This last-resort
path cannot be reclaimed; normal owners must move the pool to their
recoverable quarantine instead. Neither this API nor `DmaOp` can turn a
bounce mapping into a shared zero-copy attachment or retry a failed backend
unmap after the backend consumed the handle.

## 6. 支持独立 CPU 映射的共享字节

如果用户态 `mmap` 可以在 DMA 期间访问存储，就不能按排他方式导入它。
平台或操作系统可为这些字节实现同一个 `DmaMappingBacking` 契约，以
`access_model() = CpuAccessModel::SharedBytes` 声明 CPU 访问模式，再由
目标设备的代际池通过 `import_mapping(...)` 导入。后端必须持有真实存储和
长期有效的设备地址映射，报告实际权限，并用 `cpu_memory_type()` 报告这段
字节在所有 CPU 别名（含线性映射、用户态映射和可执行别名）上的真实属性：
`CpuMemoryType::WriteBack` 表示普通写回内存，
`CpuMemoryType::NonCacheable` 表示平台已批准包括线性映射在内的所有
CPU 别名都使用非缓存属性。普通 streaming 映射和 bounce 缓冲区不符合
此条件。

共享导入仍返回 `DmaMapping`。同一存储的设备映射共用一个
`DmaMemoryAccess`：设备读可以在相同存储上并行，即使来自不同映射或
不同代际池；写、CPU 独占访问和排他映射都必须独占 gate。在最后一个
读租约被证实结束前，写不能取得该存储的租约；停机无法证实时保留租约、
gate 和底层 owner。`with_cpu_bytes` 不为共享导入提供引用或切片；gate
也不控制用户态 `mmap`。CPU 与设备访问重叠时的数据一致性由上层 ABI
负责，Rust 内存安全不能依赖用户调用同步接口。

是否需要 streaming 缓存维护由后端报告的 `CpuMemoryType` 与设备一致性
共同推导，调用方不能用布尔值声明缓存策略。写回内存配非一致性设备时，
每一个新的设备读请求都要在地址发布前 clean CPU 已写字节，即使同一
mapping 的读租约仍在：合法用户态映射可以在旧租约存活时写入，新请求
不能依赖用户恰好调用同步接口。clean 只发布 CPU 写，不 invalidate——此时
可能有相容的设备读，而且 invalidate 丢掉的是尚未写到内存的 CPU 脏数据。
写租约的首次准备同样调用真实 provider，写租约退休时再交回 CPU 所有权；
设备读退休没有读回同步。写回内存配一致性设备，或用非缓存属性覆盖所有
CPU 别名时不做 streaming 维护。

字节独占的存储只在 epoch 第一次同步，因为它的租约本身排斥 CPU 写入。
gate 只约束协作的设备写者和 CPU 会话，不受 gate 约束的共享 CPU 别名仍
可能写入，内存安全与数据一致性由 provider 和上层 ABI 负责。这些钩子只
做真实缓存操作，绝不以 fence 冒充；发布和完成屏障仍由驱动负责，并按
硬件协议证明访问已结束。操作系统的隐式/显式等待策略不属于该 API。
