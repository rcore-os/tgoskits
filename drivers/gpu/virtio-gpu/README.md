# virtio-gpu

Focused, `no_std` VirtIO GPU protocol core for TGOSKits.

This crate carries only the virtio-gpu control protocol that the current display stack drives: the
2D display/framebuffer path and the virgl 3D path (capset, context, `RESOURCE_CREATE_3D`,
`TRANSFER_*_HOST_3D`, `SUBMIT_3D` and `RESOURCE_CREATE_BLOB`). Upstream `virtio-drivers` ships a
fuller GPU driver; EDID, the cursor queue and the multi-scanout helpers are intentionally left out
because nothing in this workspace calls them and the display stack above this crate owns those
semantics.

Transport access, virtqueue handling and DMA mapping are not reimplemented here. The device is built
on the published `virtio-drivers = 0.13.0` surface (`Hal`, `Transport`, `VirtQueue`, the config-space
macros and `Error`); this crate adds the domain types, the wire encoding and the response
validation. The base protocol has no dependency on `rdif-display`; the optional `render` feature adds
managed VirtIO resources and the native display transaction implementation. Neither mode depends
on `rdrive`, StarryOS, ArceOS or the Linux DRM UAPI.

Response handling is strict. Every control response first has its reported length checked against the
receive buffer: an oversized response returns `ResponseTooLarge`, a response too short for its type
returns `InvalidResponse`, and only the bytes the device actually wrote are parsed, so stale
receive-buffer contents never leak into a response or into a `GET_CAPSET` blob.

Blob resources are validated against the negotiated feature set before any command is sent. A plain
`GUEST` blob needs only `VIRTIO_GPU_F_RESOURCE_BLOB`; `HOST3D` and `HOST3D_GUEST` also need VIRGL.
Guest-backed blobs must supply non-empty backing whose lengths are each non-zero and sum to at least
the blob size, `HOST3D` blobs must carry no guest backing, and `USE_CROSS_DEVICE` is rejected with
`Unsupported` because this crate neither negotiates `VIRTIO_GPU_F_RESOURCE_UUID` nor implements
`RESOURCE_ASSIGN_UUID`.

Negotiated capabilities are tracked separately, not inferred from one another. `has_virgl`,
`has_resource_blob` and `has_context_init` each report the actual negotiation result, and `ctx_create`
rejects a non-zero `context_init` with `Unsupported` unless `VIRTIO_GPU_F_CONTEXT_INIT` was
negotiated, leaving the legacy `context_init == 0` VIRGL path intact.

Device-configuration interrupts are decoded in the core: `ack_interrupt` reads `Config.events_read`,
reports a display change only when `VIRTIO_GPU_EVENT_DISPLAY` is pending, and clears that bit through
`Config.events_clear`. An unreadable events register conservatively reports a display change and a
failed clear is ignored, so the interrupt is never dropped from the IRQ path.

The code derives from `rcore-os/virtio-drivers` and keeps its MIT license (see `LICENSE`).

## 显式资源退休（`render`，#3170）

托管资源、上下文及完成类型的入口是 `virtio_gpu::render`。`legacy_display` 仅供
Starry 的 DRM 和启动 framebuffer 在迁移期间继续使用；新显示调用方使用
`rdif_display::transaction`。

`render::VirtIoGpuDevice::begin_resource_teardown` 是供运行时接线的入口，不更改默认注册、旧 MAP/UNMAP
或旧 `release_buffer` 回调，也不依赖启用事务显示。调用方先阻止新访问并确认 GEM/PRIME/VMA、
render、context 和显示引用已退出；对于已经成功 MAP 的 Blob，移入**使实际 BAR 槽不能复用**的
分配 guard（例如原 `BarSlot`），不能只传 offset。若未接受，错误随原请求返回，调用方仍须保留
guard 并在锁外安排重试或停机；`DeviceLost` 本身不授权释放。

接受后原 handle 从资源表移除，同一 owner 持有 backing 和 BAR guard。事务最多保留 32 条记录，
含已完成未领取的记录。任务上下文推进 `UNMAP_BLOB`（有 BAR 映射）→ `DETACH_BACKING`
（有显式 backing attachment）→ `UNREF`；`CREATE_BLOB` 内联的 guest backing 不单独 detach，
仍保留到 UNREF。每一步只在该命令自己的成功响应后推进；队列满只重试尚未发送的步骤，
不会重发已接受的命令。提交后在 IRQ/进度通知和截止时间调用事务显示 `service`，或在未启用事务
显示时调用 `service_resource_teardowns`。有新接受的请求即需调度，不能只等硬件 IRQ。

- 默认按 VirtIO 规范使用 `Fenced`；匹配响应长度、描述符及 fence，不依赖旧完成水位。
- 只有绑定层确认后端在完成这些资源管理命令后才返回成功时，才能选 `SynchronousResponse`。
  例如 [QEMU v10.2 的 VirGL 处理路径](https://github.com/qemu/qemu/blob/v10.2.0/hw/display/virtio-gpu-virgl.c)
  会先完成资源操作（挂起的 UNMAP 不返回成功），再响应无 fence 命令。这个选项避免仓库
  `fc6537e3c8` 记录的 Venus-only 宿主 plain renderer fence 卡死；不能仅凭 `RESOURCE_BLOB`
  feature 推断这项保证。
- 错误、响应异常或超时终止提交，未证明停止时状态为 `DeviceLostRetained`。新服务路径每次只
  尝试一次 reset 读回；未读到状态 0 时运行时必须保留设备及未接受的 guard，在锁外安排后续
  读回。只有 `Reclaimable` 后才能通过 `take_reclaimed_resource` 领取一次并在锁外析构。

本入口不处理 MAP 或 CREATE 的未知结果。旧 `CREATE_BLOB` 不交付逐请求结果，不能用本入口推断
失败 CREATE 的 backing 已安全；后续迁移需要在 CREATE 发布前接受并持有 backing，公开真实
CREATE 结果，并以匹配清理或确认 reset 收回。不要用旧同步 reset 作为该迁移的回收入口。
