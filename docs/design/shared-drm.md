# Starry DRM 兼容层与共享缓冲

本设计以 [#3170](https://github.com/rcore-os/tgoskits/issues/3170) 和
[#3325 的最终实施意见](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7607050921)、
[补充契约](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7607088027) 为准。
Linux 7.1（\`8cd9520d35a6c38db6567e97dd93b1f11f185dc6\`）用于核对用户可观察语义，
不照搬 Linux 私有对象布局。

## 分层和状态所有者

- \`linux-drm-uapi\` 只保存 ABI 编码、常量和布局；Starry \`compat/drm\` 拥有
  文件级句柄、权限、路由兼容视图、属性和事件，使用真实 VFS、用户内存和 VMA。
- \`ax-graphics\` 拥有设备会话、资源身份、原生 Fence/Timeline 和操作派发。
  Display、Blit 与 VirtIO 渲染分别使用其原生接口，同一 VirtIO 设备只注册一次，
  协议资源表在设备侧只有一份。驱动不依赖 Linux UAPI。
- 仅保留最终路径；已有算法及其独特测试迁到最终责任层，不保留
  \`rdif-gpu\`、\`ax-gpu\`、\`ax-drm\`、\`kdrm-core\`、\`drm-kapi\` 或迁移桥。

## 存储、映射和访问

GEM、PRIME、dma-heap、VMA、RGA/JPU/NPU 的共享系统页引用同一真实 owner；
设备私有存储和 BAR 不冒充系统页。CPU 映射继承 backing 固有属性，设备只使用
所属 attachment 的映射段。实际消费者需要连续低地址时由 ABI 策略表达，
不提升为分配器分区。fd、VMA（包括复制和拆分）、持续 scanout 和在途操作各自
持有必要引用；最后一个 fd 关闭不使仍存活的映射或设备租约失效。

\`DMA_BUF_IOCTL_SYNC\` 按 Linux 可观察语义维护 CPU 缓存，不撤销其他合法 mmap、
不取得独占 Rust 引用，也不替代设备依赖。正常共享数据为 WB；非一致设备通过
真实缓存维护交接。显式 NC 来源为 ax-mm 管理的动态转换 owner，不设板级固定池。
具体映射、转换和回收规则见[共享 DMA 设计](dma-coherent-remap.md)。

共享 backing 的 owner 与属性同样适用于 Axvisor ivshmem，但 Guest BAR 权限与
Stage-2 退休由 VM control owner 管理。Host/Guest 均继承同一 backing 的真实属性，
不接受独立 cache flag；退出或 fd/设备注册表清空不能代替实际映射退休。见
[Stage-2 资源授权与退休](axvisor-stage2-ownership.md)和 [ivshmem](ivshmem.md)。

## 显示与同步

Legacy 和 Atomic 统一译成原生显示事务。纯检查不发布硬件操作或事件；提交时
重新验证，分别处理软件状态交换、设备应用、呈现与旧图像退役。原生光标使用
cursorq，移动不应引发主画面上传、刷新或新的每次移动分配。完成、真实停止、
兼容 vblank 事件与物理扫描精度分别判断；现有 vblank 测试的序列与时间戳规则
见 [vblank 等待验证契约](drm-vblank-wait.md)。超时不构成停止证明。

## 验收

保留并迁移 DRM/GEM/PRIME/mmap、权限、Legacy/Atomic、syncobj/sync_file、
VirtGPU ABI 回归；验证 ArceOS 原生显示，以及 Starry 上 Mesa Virgl/Venus 的
实际 renderer 和 Ubuntu GNOME Wayland 的硬件光标。RK3588 上的真实设备 DMA、
缓存和停机证据不能用 QEMU 或 mock 替代。
