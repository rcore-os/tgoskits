# ax-driver

## VirtIO GPU 光标探测

现有 `ax-driver/virtio-gpu` 默认包含 `virtio-gpu-cursor`。只需主画面的配置可改选
`ax-driver/virtio-gpu-base`。Cargo 会合并依赖的功能，精简构建还需确认其他依赖
没有启用完整驱动。原有的编译期 PCI 地址配置已移除。

PCI 和设备树 MMIO 沿用已有设备枚举。驱动检查一致性 DMA、中断、现代 VirtIO
布局、输出数量与 queue 1，PCI 还要校验通知地址。缺少光标队列或通知条件时
只公布主平面。没有可靠 DMA 的设备仍按原规则拒绝初始化。固件无需声明宿主的
光标复制行为，资源隔离由 [VirtIO GPU 显示事务](../gpu/virtio-gpu/README.md) 保证。

QEMU 可加 `-trace enable=virtio_gpu_*,file=gpu.trace`。在静止桌面内移动鼠标，
检查 `virtio_gpu_update_cursor` 的 move 记录，并分别统计同一段内的
`res_xfer_toh_2d`、`set_scanout` 和 `res_flush`。切换指针形状会上传新的
64×64 图像，需按资源编号与主画面区分。
