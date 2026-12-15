# Starry DRM 兼容层与共享缓冲

本设计以 [#3170](https://github.com/rcore-os/tgoskits/issues/3170) 和
[#3325 的最终实施意见](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7607050921)、
[补充契约](https://github.com/rcore-os/tgoskits/pull/3325#issuecomment-7607088027) 为准。
Linux 7.1（`8cd9520d35a6c38db6567e97dd93b1f11f185dc6`）用于核对用户可观察语义，
不照搬 Linux 私有对象布局。

## 1. 状态归属

应用在每次打开设备时获得独立的句柄空间。一次打开可以通过 `dup` 派生多个文件描述符，
它们共享同一个 `Client`。区分文件、设备和缓冲区的生命周期，才能在关闭文件后继续完成已经提交的工作。

### 1.1 设备和文件

硬件状态由驱动和原生图形服务维护。Starry 负责把用户传入的对象编号转换为相应的设备资源，
在提交前核对权限和资源归属。

- `linux-drm-uapi` 只保存 ABI 编码、常量和布局；Starry `compat/drm` 拥有
  文件级句柄、权限、路由兼容视图、属性和事件，使用真实 VFS、用户内存和 VMA。
- `ax-graphics` 拥有设备会话、资源身份、原生 Fence/Timeline 和操作派发。
  Display、Blit 与 VirtIO 渲染分别使用其原生接口，同一 VirtIO 设备只注册一次，
  协议资源表在设备侧只有一份。驱动不依赖 Linux UAPI。

`Client::open` 创建 `session::file::OpenFile` 和同步对象表。最后一个文件引用释放时，
先清理可能触发回调的同步对象，再关闭设备会话。渲染节点和显示节点共用这条资源回收路径。

### 1.2 文件描述符发布

PRIME 或同步文件导出时，`pseudofs::dev::drm_file::reserve_fd` 从调用进程的文件表预留编号。
`PendingFd` 持有预留槽位，只有 `ReservedFd::install` 才会发布可查找的文件。
中途失败会随预留对象的释放归还编号，后续导入通过 `fget` 取得独立引用。
内核直接访问 Starry 的文件表和当前地址空间。用于宿主单元测试的文件表只在宿主测试中编译。

## 2. 缓冲区访问

GEM、PRIME、dma-heap、VMA、RGA/JPU/NPU 的共享系统页引用同一真实 owner；
设备私有存储和 BAR 不冒充系统页。CPU 映射继承 backing 固有属性，设备只使用
所属 attachment 的映射段。实际消费者需要连续低地址时由 ABI 策略表达，
不提升为分配器分区。fd、VMA（包括复制和拆分）、持续 scanout 和在途操作各自
持有必要引用；最后一个 fd 关闭不使仍存活的映射或设备租约失效。

`DMA_BUF_IOCTL_SYNC` 按 Linux 可观察语义维护 CPU 缓存，不撤销其他合法 mmap、
不取得独占 Rust 引用，也不替代设备依赖。正常共享数据为 WB；非一致设备通过
真实缓存维护交接。显式 NC 来源为 ax-mm 管理的动态转换 owner，不设板级固定池。
具体映射、转换和回收规则见[共享 DMA 设计](dma-coherent-remap.md)。

共享 backing 的 owner 与属性同样适用于 Axvisor ivshmem，但 Guest BAR 权限与
Stage-2 退休由 VM control owner 管理。Host/Guest 均继承同一 backing 的真实属性，
不接受独立 cache flag；退出或 fd/设备注册表清空不能代替实际映射退休。见
[Stage-2 资源授权与退休](axvisor-stage2-ownership.md)和 [ivshmem](ivshmem.md)。

`buffer::dma_resv::DmaResv` 在互斥锁内取得所需栅栏的引用快照。
`wait` 在锁外等待这些引用，其他提交仍可更新依赖。等待结束后释放快照，
后续使用者重新查询当前依赖。

## 3. 显示与同步

Legacy 和 Atomic 统一译成原生显示事务。纯检查不发布硬件操作或事件；提交时
重新验证，分别处理软件状态交换、设备应用、呈现与旧图像退役。原生光标使用
cursorq，移动不应引发主画面上传、刷新或新的每次移动分配。完成、真实停止、
兼容 vblank 事件与物理扫描精度分别判断；现有 vblank 测试的序列与时间戳规则
见 [vblank 等待验证契约](drm-vblank-wait.md)。超时不构成停止证明。

### 3.1 异步提交

`display::commit::Commit` 让提交者和工作线程分别持有事务存储。非阻塞提交在状态发布后
由工作线程等待输入栅栏并完成设备操作。每次提交的硬件更新、翻页和清理分别使用一个
`Completion`，完成后所有观察者都能看到结果，先返回的等待者不会消耗其他等待者的通知。

### 3.2 回调重排

`runtime::init` 在设备对外可见前启动唤醒线程、显示定时器和工作队列。
同一条时间线的下一个栅栏可能在上一次回调返回前就绪。`WorkList::take` 跳过仍在执行的
同一项，允许其他项目先执行。回调可能释放包含工作项的对象，`WorkList::finish`
只核对执行槽中的地址并清空槽位，不再读取已释放的对象。

## 4. 验收

保留并迁移 DRM/GEM/PRIME/mmap、权限、Legacy/Atomic、syncobj/sync_file、
VirtGPU ABI 回归；验证 ArceOS 原生显示，以及 Starry 上 Mesa Virgl/Venus 的
实际 renderer 和 Ubuntu GNOME Wayland 的硬件光标。RK3588 上的真实设备 DMA、
缓存和停机证据不能用 QEMU 或 mock 替代。
