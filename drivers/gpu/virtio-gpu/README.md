# virtio-gpu

Focused, `no_std` VirtIO GPU protocol core for TGOSKits.

This crate carries only the virtio-gpu control protocol that the current display stack drives: the
2D display/framebuffer path and the virgl 3D path (capset, context, `RESOURCE_CREATE_3D`,
`TRANSFER_*_HOST_3D`, `SUBMIT_3D` and `RESOURCE_CREATE_BLOB`). Upstream `virtio-drivers` ships a
fuller GPU driver; this crate also provides an optional independent cursor queue. Transactional
display exposes cursor planes only for a backend with proven cursor completion semantics.

设备控制使用 `ax-virtio-transport::Device`。控制队列通过 `ax-virtio-queue` 持有自己的
通知端点；光标队列也独占通知端点，两者都用该设备的 `DeviceDma` 分配内存。同步命令占用固定的
发送页和接收页。异步命令的请求、响应、间接描述符共用一个预分配槽，大载荷单独分配。
设备归还描述符后才能复用该槽，超时后必须等复位确认。光标命令使用独立的一页队列。
`render` 功能增加原生显示事务和资源管理，协议层不依赖操作系统或 Linux DRM 接口。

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

硬中断端点 `GpuInterrupt` 独占设备中断状态的确认权，只报告队列提示并记录配置变化待处理位。
任务侧 `VirtIoGpu::take_display_change` 检查该标志，再按 `events_read`、`events_clear` 处理
`VIRTIO_GPU_EVENT_DISPLAY`，不重读全局中断状态。事件寄存器不可读时按显示变化处理，
清除失败也不会吞掉变化。控制和光标完成仍以各自队列的结果为准。

The code derives from `rcore-os/virtio-drivers` and keeps its MIT license (see `LICENSE`).

## 显式资源退休（`render`，#3170）

ArceOS 启动画面和 Starry 的 DRM 都通过 `rdif_display::transaction` 提交显示请求。
`DisplaySession::check` 按图层同时检查主画面和光标的候选图像，试算不占用图像槽位。
正式提交前，KMS 为旧画面保留引用和完成记录。设备拒绝提交时，同一条记录负责释放新视图。
设备接受后，命令完成才允许投递事件，旧视图释放或设备确认停止之后才能解除旧画面的读依赖。

`VirtIoGpu::new` 通过 `Device::negotiate` 在发布队列前检查
[VirtIO 1.2 第 6.1 节](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html)定义的
`VIRTIO_F_ACCESS_PLATFORM`。当前队列使用客户机物理地址，因此拒绝提供该位的设备。
平台从启动内存图中取出可用 RAM，并逐段核对物理范围。Starry 的
`SharedFramebuffer::allocate` 在这些范围内分配连续页，`/dev/fb0` 映射与设备附件共享同一个
`SharedBuffer`，用户映射持有的页不会随画面切换而释放。

Starry 的 GEM 和 framebuffer 释放时把资源句柄交给 `ax_graphics::retire_buffer`。已映射的 blob
还移交原来的 BAR 槽位。驱动通过 `RenderDevice::release_buffer` 接收这些所有权，拒绝时归还完整
请求。调用方在设备锁外等待重试，只有确认停机后才能直接释放尚未移交的槽位。

接受后原 handle 从资源表移除，同一 owner 持有 backing 和 BAR guard。事务最多保留 32 条记录，
含已完成未领取的记录。任务上下文推进 `UNMAP_BLOB`（有 BAR 映射）→ `DETACH_BACKING`
（有显式 backing attachment）→ `UNREF`；`CREATE_BLOB` 内联的 guest backing 不单独 detach，
仍保留到 UNREF。每一步只在该命令自己的成功响应后推进；队列满只重试尚未发送的步骤，
不会重发已接受的命令。提交后在 IRQ/进度通知和截止时间调用事务显示 `service`，或在未启用事务
显示时调用 `RenderDevice::service_retirements`。即使没有中断，工作线程也会按定时器推进未完成的请求。

每条命令检查描述符、响应长度、状态和 fence。出错或超时后停止提交，保留设备和所有未确认的
资源，直到复位读回状态为零。工作线程通过 `take_reclaimed_resource` 取出已经确认的所有者，
释放设备锁后再析构，避免 dma-buf 回调在持锁时重入。仅当后端能证明同步处理时才可以使用
无 fence 的响应，当前运行时默认要求 fence。

本入口不处理 MAP 或 CREATE 的未知结果。旧 `CREATE_BLOB` 不交付逐请求结果，不能用本入口推断
失败 CREATE 的 backing 已安全；后续迁移需要在 CREATE 发布前接受并持有 backing，公开真实
CREATE 结果，并以匹配清理或确认 reset 收回。

驱动停止和析构只执行有界复位检查。复位未确认时，仍存活的 owner 保留队列和资源并允许任务重查；
必须析构时则隔离队列内存、资源 backing 和已移交的 BAR 保留令牌，不让它们重新被分配。
渲染层 `GpuError::DeviceLost` 只表示已确认停止，未确认时返回不含停机证明的 `GpuError::Io`，
异步 fence 继续报告未完成。仍由调用方持有的 BAR 保留令牌或借给裸协议层的 DMA 地址，不能仅凭
错误或析构就释放，必须等独立的停机或资源退休证明。

## 事务光标（`render`，#3170）

- `VirtIoGpu::new(device, monotonic_ns, true, bind_dma)` 只建立队列。PCI 接线需要现代 VirtIO、
  非空 queue 1、有效的 queue 1 doorbell、coherent DMA、至少一个 scanout 和可用完成中断；任务侧
  在接受工作后以及共享 IRQ/截止时间触发时调用事务显示 `service`。
- 事务显示选定时，若队列可用，从设备的单调 ID 分配器为每个输出保留一个私有资源 ID。
  第一次 Set 才创建 64×64 的宿主 2D 图像，每个用过的输出占用 16 KiB 像素数据。
  资源没有用户句柄，替换和隐藏都保留它，直到设备复位。无需绑定特定宿主或地址。
- KMS 在启用事务显示后，使用同一 owner 的 `display_image_from_resource(BufferHandle, &ImageLayout)`
  创建光标视图。支持已附 backing 的 64×64 线性 `ARGB8888` 2D 资源（单平面、offset 0、stride
  256）；不接受 Blob、纹理或主平面的 `ImageMapping` 导入。Set 在活动输出的本地坐标指定图像
  左上角、同时指定图内热点。坐标按有符号 32 位小端编码；Set 等本次 fenced 上传成功才发
  UPDATE，Move 只发 cursorq 命令且沿用原图像 use，Hide 使用 resource ID 0。
- 匹配的替换或 Hide 完成后发布 `Retired`；不发布 `Presented`。`Retired` 仅结束该光标 use，
  不等于释放图像视图、销毁资源或结束其他显示/渲染用途。fenced `RESOURCE_UNREF` 确认销毁对应
  资源，不是 cursorq 的屏障；即使资源 ID 不复用，也不能靠它确认延后处理的 cursor 命令，
  更不能替换或隐藏时销毁 KMS 仍拥有的资源。
- 对照 Linux 7.1 的 `virtio_gpu_cursor_plane_update`，换图等待上传，移动独立提交。
  这里复用异步控制队列，依次确认 ATTACH、TRANSFER 和 DETACH 的 fence 才发布 UPDATE。
  每个临时 DMA 租约按目标资源编号匹配。主画面与光标同时提交也不能提前归还对方的租约。
  cursorq 仅引用私有宿主资源，描述符归还只表示命令被消费。即使宿主延迟读取，也不接触
  原图的客体内存。连续换图可能只显示最新图像，接口不保证每帧都已呈现。
- 同一输出上的光标操作串行。超时、队列异常或停止请求均不构成退休证据。
  失败后沿用设备丢失与复位路径，未确认停止前保留未解除的 DMA 租约和设备所有者。
