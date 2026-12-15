# virtio-gpu

Focused, `no_std` VirtIO GPU protocol core for TGOSKits.

This crate carries only the virtio-gpu control protocol that the current display stack drives: the
2D display/framebuffer path and the virgl 3D path (capset, context, `RESOURCE_CREATE_3D`,
`TRANSFER_*_HOST_3D`, `SUBMIT_3D` and `RESOURCE_CREATE_BLOB`). Upstream `virtio-drivers` ships a
fuller GPU driver; this crate also provides an optional independent cursor queue. Transactional
display exposes cursor planes only for a backend with proven cursor completion semantics.

Transport access, the control queue and DMA allocation use the published `virtio-drivers = 0.13.0`
surface (`Hal`, `Transport`, `VirtQueue`, the config-space macros and `Error`). Cursor commands use
a separate split ring with one read-only descriptor each. The base protocol has no dependency on
`rdif-display`; the optional `render` feature adds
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

ArceOS 启动画面和 StarryOS 的 DRM 都通过 `rdif_display::transaction` 提交显示请求。
`DisplaySession::check_candidate` 用尚未注册的图像检查布局，试算不占用图像槽位。
正式提交前，KMS 为旧画面保留引用和完成记录。设备拒绝提交时，同一条记录负责释放新视图。
设备接受后，命令完成才允许投递事件，旧视图释放或设备确认停止之后才能解除旧画面的读依赖。

`VirtIoGpu::initialize` 在发布队列前检查
[VirtIO 1.2 第 6.1 节](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html)定义的
`VIRTIO_F_ACCESS_PLATFORM`。当前队列使用客户机物理地址，因此拒绝提供该位的设备。
平台从启动内存图中取出可用 RAM，并逐段核对物理范围。StarryOS 的
`SharedFramebuffer::allocate` 在这些范围内分配连续页，`/dev/fb0` 映射与设备附件共享同一个
`SharedBuffer`，用户映射持有的页不会随画面切换而释放。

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

## 事务光标（`render`，#3170）

- `VirtIoGpu::new(transport, monotonic_ns, true, bind_dma)` 只建立队列。PCI 接线需要现代 VirtIO、
  非空 queue 1、有效的 queue 1 doorbell、coherent DMA、至少一个 scanout 和可用完成中断；任务侧
  在接受工作后以及共享 IRQ/截止时间触发时调用事务显示 `service`。
- 只有探测层能把经核实的后端语义绑定到当前 transport 实例时，才在 `enable_transaction_display`
  前对同一个 `VirtIoGpuDevice` 调用 `bind_cursor_copy_completion`。该实例必须先实际处理命令，再
  归还描述符；Set 的读取须已完成，替换和 Hide 后旧光标不得再访问原图。普通 PCI 探测不作此
  承诺，因此即使 queue 1 可用，也不公布事务光标层。不能用 PCI ID、VirtIO feature 或 BDF 单独
  推断后端；部署方需要把经审计的宿主构建与设备模型绑定到该实例，并排除迁移/替换导致的语义漂移。
- KMS 在启用事务显示后，使用同一 owner 的 `display_image_from_resource(BufferHandle, &ImageLayout)`
  创建光标视图。支持已附 backing 的 64×64 线性 `ARGB8888` 2D 资源（单平面、offset 0、stride
  256）；不接受 Blob、纹理或主平面的 `ImageMapping` 导入。Set 在活动输出的本地坐标指定图像
  左上角、同时指定图内热点。坐标按有符号 32 位小端编码；Set 等本次 fenced 上传成功才发
  UPDATE，Move 只发 cursorq 命令且沿用原图像 use，Hide 使用 resource ID 0。
- 匹配的替换或 Hide 完成后发布 `Retired`；不发布 `Presented`。`Retired` 仅结束该光标 use，
  不等于释放图像视图、销毁资源或结束其他显示/渲染用途。fenced `RESOURCE_UNREF` 确认销毁对应
  资源，不是 cursorq 的屏障；即使资源 ID 不复用，也不能靠它确认延后处理的 cursor 命令，
  更不能替换或隐藏时销毁 KMS 仍拥有的资源。
- 可审计的实例候选是 [`QEMU v10.2.0` 的内置 2D 设备](https://github.com/qemu/qemu/blob/v10.2.0/hw/display/virtio-gpu.c)：
  `virtio_gpu_update_cursor_data` 拷贝像素到 `current_cursor`，`update_cursor` 更新状态，
  `virtio_gpu_handle_cursor` 此后才 `virtqueue_push`，且迁移恢复使用的是当前光标的资源 ID。
  这不是 VirtIO 通用保证，也不涵盖同 PCI ID 的其他实现。超时、队列异常或停止请求均不构成退休
  证据；未读回 reset 状态 0 时须保留 owner 和资源，并在锁外安排后续 `service`。
