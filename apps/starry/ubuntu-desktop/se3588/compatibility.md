# SE3588 图形桌面的 Linux 接口验证

这份记录只覆盖 StarryOS 上本次启用的图形、设备发现和 Linkr 输入路径。基准固定在 Linux v6.16。对比同一用户态接口的可观察结果，Linux 驱动内部的锁、调度器和设备组织可以不同。Xorg 使用受信任的系统进程，Xfce 会话使用 UID 1000。当前配置适合独占实验，不适合把命令流交给不受信任的应用。

## 1. 验证条件

板上执行的是 AArch64 的 Ubuntu 22.04 用户态，采用[原生 HDMI0、Mesa 和 Xfce 的构建方式](README.md#12-mali-加速镜像)。所有表中编号默认对应 [AArch64 的系统调用表](https://github.com/torvalds/linux/blob/v6.16/scripts/syscall.tbl)。跨架构复用的显示和文件路径还列出 x86_64 编号，取自 [x86_64 的调用表](https://github.com/torvalds/linux/blob/v6.16/arch/x86/entry/syscalls/syscall_64.tbl)。形如 `ioctl/29/16` 的编号按 AArch64、x86_64 排列。本次没有为其他板型或架构启用 SE3588 硬件。

### 1.1 证据范围

真板验证先由 `mali-gles.c` 激活两个独立的 EGL 上下文，按 A、B、A 顺序各画 8 帧，每帧逐像素读回 256×192 区域。随后 `desktop.sh` 核实 Xorg 的 glamor 渲染器。`session.sh` 检查四个可见尺寸的窗口、合成器和 GTK 主题。`check-drag.c` 只在启用专用选项时模拟鼠标拖动，和现场使用 Linkr 的 USB 输入分开判断。

通用 DRM 基线通过 `cargo xtask starry test qemu --arch aarch64 -c qemu/system/<用例>` 运行。用例名为 `drm-test-drm-version`、`drm-test-drm-syncobj`、`drm-test-drm-modeset`、`drm-test-drm-atomic` 和 `test-drm-perbuf-dumb`。这些用例覆盖通用接口，无法模拟 Mali 的寄存器、DMA 和固件。宿主机 `simple-display` 的失败回滚与部分提交测试只证明状态机约束。

### 1.2 结果判定

`部分正确` 表示实现了部分行为，仍有具体差异或测试边界。`不正确` 标记已确认的缺失或差异。`无法确认` 表示相关入口缺少独立的系统级证据。表中指出的差异均对应当前实现位置。限于本实验的功能不能据此推断通用 Panthor、GLX、Vulkan、热插拔或多用户支持。链接以决定行为的函数为准。Starry 代码在 [内核源码目录](../../../../kernels/starry/src/) 下。调用链中的 `DRM` 表示 `sys_ioctl → Card0File::ioctl → compat::drm::ioctl::dispatch`，`P` 在此基础上再执行 `table::panthor → Request::permits → panthor::handle`。一个打开文件的 `Client` 持有 VM 和同步对象引用。`dup` 共享这一打开状态，独立打开则重新建立。

## 2. 设备发现和访问

`panthor::identity` 只在实际注册了渲染节点后发布设备标识。`pseudofs::sysfs` 使用完整设备树路径和 compatible 值构建用户态的发现信息。普通软件显示设备不会获得伪造的 Mali 身份。

### 2.1 文件与目录

SE3588 的 DRM 设备同时提供渲染与显示，和 Linux 上单独的 Panthor 渲染驱动、Rockchip 显示驱动有差别。以下先核对从查找设备到最后一个文件引用关闭的行为。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `openat/56/257 card0` | [v6.16 drm_file.c:357](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_file.c#L357) | 按次设备号打开，设备缺失时 ENODEV，文件持有 DRM 客户端。 | sys_openat → open_card0_file → Card0File::open → Client::open | 部分正确 | 板上 Xorg 打开 card0。显示和渲染共用设备。 |
| `openat/56 renderD128` | [v6.16 panthor_drv.c:1382](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1382) | 为每个新打开的文件建立私有状态和资源池。 | sys_openat → Card0File::open → Client::open → Session::new | 部分正确 | GLES 和 Xorg 先后获得 VM 1 和 2。每文件只容纳一个 VM。 |
| `openat2/437/437` | [v6.16 open.c:1471](https://github.com/torvalds/linux/blob/v6.16/fs/open.c#L1471) | 复制 open_how，检查标志和解析约束后才打开。 | sys_openat2 → 文件系统打开路径 → 对应设备的 open_file | 无法确认 | 未单测 resolve 限制下的设备发现。 |
| `getdents64/61/217` | [v6.16 readdir.c:396](https://github.com/torvalds/linux/blob/v6.16/fs/readdir.c#L396) | 按目录位置写出可容纳的完整项并前移位置。 | sys_getdents64 → 目录迭代 → sysfs 与 input_devices | 无法确认 | 桌面发现三个输入设备。小缓冲区续读未单测。 |
| `readlinkat/78/267` | [v6.16 stat.c:604](https://github.com/torvalds/linux/blob/v6.16/fs/stat.c#L604) | 按目录 fd 解析链接，返回实际复制字节数。 | sys_readlinkat → sysfs_link → 平台设备和 DRM 目录 | 无法确认 | Mesa 完成发现，未逐个比较链接与截断长度。 |
| `newfstatat/79/262` | [v6.16 stat.c:536](https://github.com/torvalds/linux/blob/v6.16/fs/stat.c#L536) | 按路径和跟随标志取属性。 | sys_fstatat → 伪文件系统节点元数据 | 无法确认 | 未单测链接的 AT_SYMLINK_NOFOLLOW。 |
| `statx/291/332` | [v6.16 stat.c:812](https://github.com/torvalds/linux/blob/v6.16/fs/stat.c#L812) | 检查掩码后返回有效字段。 | sys_statx → 伪文件系统节点元数据 | 无法确认 | 未逐项核对掩码与次设备号。 |
| `fstat/80/5` | [v6.16 stat.c:550](https://github.com/torvalds/linux/blob/v6.16/fs/stat.c#L550) | 按已打开的文件报告设备类型和设备号。 | sys_fstat → Card0File::stat 或 EventFile::stat | 无法确认 | 未独立比较文件与路径查询结果。 |
| `read/63/0 uevent` | [v6.16 device.c:215](https://github.com/torvalds/linux/blob/v6.16/drivers/of/device.c#L215) | 按固件节点生成名称、完整路径、兼容字符串及数量。 | sys_read → sysfs_file → PLATFORM_ATTRIBUTES → gpu_identity | 部分正确 | Mesa 识别平台 GPU。仅完整路径和单个 compatible，未实现 OF 别名列表。 |
| `pread64/67/17 uevent` | [v6.16 file.c:276](https://github.com/torvalds/linux/blob/v6.16/fs/kernfs/file.c#L276) | 按指定偏移读取，保持文件当前位置。 | sys_pread64 → sysfs_file → PLATFORM_ATTRIBUTES | 无法确认 | 未测试分段读与越过末尾。 |
| `readv/65/19 uevent` | [v6.16 read_write.c:1162](https://github.com/torvalds/linux/blob/v6.16/fs/read_write.c#L1162) | 按 iovec 顺序填充并返回已读总数。 | sys_readv → 文件读取路径 → PLATFORM_ATTRIBUTES | 无法确认 | 未验证跨向量边界。 |
| `dup/23/32` | [v6.16 file.c:1439](https://github.com/torvalds/linux/blob/v6.16/fs/file.c#L1439) | 共享原打开文件，选择空闲编号。 | sys_dup → 当前任务文件表 → Card0File 的 Client | 无法确认 | 未验证复制后共享 VM。 |
| `dup3/24/292` | [v6.16 file.c:1415](https://github.com/torvalds/linux/blob/v6.16/fs/file.c#L1415) | 验证 flags 和不同编号，替换目标，可设置 CLOEXEC。 | sys_dup3 → 当前任务文件表 → 同一 Client | 无法确认 | 未单测覆盖最后一个设备引用。 |
| `fcntl/25/72 F_DUPFD` | [v6.16 fcntl.c:576](https://github.com/torvalds/linux/blob/v6.16/fs/fcntl.c#L576) | 在下界以上复制打开文件。 | sys_fcntl → 文件表 → 共享 Client | 无法确认 | 未单测指定下界。 |
| `fcntl/25/72 F_DUPFD_CLOEXEC` | [v6.16 fcntl.c:576](https://github.com/torvalds/linux/blob/v6.16/fs/fcntl.c#L576) | 新 fd 独立设置关闭执行标志。 | sys_fcntl → 文件表的 CLOEXEC 位 → 共享 Client | 无法确认 | 未单测 exec 后 VM 存活期。 |
| `close/57/3 card0` | [v6.16 drm_file.c:415](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_file.c#L415) | 移除文件引用，最后一次释放时清理文件所有的 DRM 对象。 | sys_close → 文件表 → Card0File → Client 与 GEM 引用 | 部分正确 | 能注销再启动。并发关闭和遗留映射未独立验证。 |
| `close/57 renderD128` | [v6.16 panthor_drv.c:1422](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1422) | 最后引用释放后销毁命令组、VM 和驱动私有状态。 | sys_close → Client → Session → Vm → Group 与 ClientQueue | 部分正确 | GLES 结束后 Xorg 可复用队列。硬件停止未确认时保留内存至复位。 |
| `close_range/436/436` | [v6.16 file.c:775](https://github.com/torvalds/linux/blob/v6.16/fs/file.c#L775) | 按区间关闭，CLOEXEC 或 UNSHARE 改变执行方式。 | sys_close_range → 文件表 → 对应 Client 的最后引用 | 无法确认 | 未在持有设备上下文时单测此入口。 |

### 2.2 输入设备

`usbfs::linkr_interfaces` 同时检查 USB 设备和整个三接口配置描述符，按设备代次占有接口。每个接口由一个 `Reader` 处理。工作线程把事件送入输入层，每次打开的 `EventClient` 独立消费。拔出后没有重新枚举流程。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `openat/56 event` | [v6.16 evdev.c:461](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L461) | 每次打开创建独立客户端和队列，设备消失时返回 ENODEV。 | sys_openat → open_file → open_event_file → EventClient | 部分正确 | XInput 注册三接口。只在启动时匹配指定的复合设备配置。 |
| `ioctl/29 USBDEVFS_CLAIMINTERFACE` | [v6.16 devio.c:2296](https://github.com/torvalds/linux/blob/v6.16/drivers/usb/core/devio.c#L2296) | 检查接口存在和占用，其他驱动占用时应拒绝。 | sys_ioctl → usbfs 接口租约，与 linkr_interfaces 的 claim_interface 互斥 | 无法确认 | 已观察到枚举和输入。未从第二个客户端竞争接口。 |
| `ioctl/29 EVIOCGNAME` | [v6.16 evdev.c:1277](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L1277) | 按缓冲长度返回设备名。 | sys_ioctl → EventFile::ioctl → Input::name | 部分正确 | Xorg 识别键盘、绝对鼠标、相对鼠标。名称按接口固定。 |
| `ioctl/29 EVIOCGBIT` | [v6.16 evdev.c:1254](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L1254) | 按事件类型和空间返回能力位图。 | sys_ioctl → event::ioctl → get_event_bits → Input | 部分正确 | libinput 完成设备分类。仅实现键盘表与两种指针报告。 |
| `ioctl/29 EVIOCGABS` | [v6.16 evdev.c:1254](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L1254) | 查询受支持轴的范围和精度，非法轴返回错误。 | sys_ioctl → EventFile::ioctl → Input::get_abs_info | 部分正确 | 绝对坐标轴为 0 至 32767，未测额外轴和精度。 |
| `read/63 EV_KEY` | [v6.16 evdev.c:556](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L556) | 按事件记录读取，缓冲过小返回 EINVAL，无数据且非阻塞返回 EAGAIN。 | sys_read → EventFile::read → EventClient，Reader::run → decode → drain_irq_events | 部分正确 | Linkr 实际输入和按键释放可用。未验证所有键位和拔线。 |
| `read/63 EV_ABS` | [v6.16 evdev.c:556](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L556) | 返回坐标、按钮和同步报告，客户端按各自位置消费。 | sys_read → EventFile::read → EventClient，接口 1 的 decode | 部分正确 | Linkr 已能拖动窗口。当前仅适配这组 7 字节报告。 |
| `read/63 EV_REL` | [v6.16 evdev.c:556](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L556) | 按有符号增量返回相对位移和滚动。 | sys_read → EventFile::read → EventClient，接口 2 的 decode | 无法确认 | Xorg 能枚举，缺少真实相对移动与滚轮报告。 |
| `ppoll/73 event` | [v6.16 evdev.c:608](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L608) | 有完整输入包时就绪，撤销后报告错误或挂起。 | sys_ppoll → EventFile::poll → EventClient::readiness | 无法确认 | 未分别验证断开、超时和信号中断。 |
| `epoll_ctl/21 event` | [v6.16 eventpoll.c:2451](https://github.com/torvalds/linux/blob/v6.16/fs/eventpoll.c#L2451) | 按操作注册、修改或删除文件上的就绪监听。 | sys_epoll_ctl → EventFile 的 Pollable 注册 → EventClient | 无法确认 | 实际桌面收到了输入。未单测重复订阅与删除。 |
| `epoll_pwait/22 event` | [v6.16 eventpoll.c:2567](https://github.com/torvalds/linux/blob/v6.16/fs/eventpoll.c#L2567) | 临时应用信号掩码并等待已订阅事件。 | sys_epoll_pwait → 就绪队列 → EventFile::poll | 无法确认 | 未独立核对唤醒顺序。 |
| `epoll_pwait2/441 event` | [v6.16 eventpoll.c:2578](https://github.com/torvalds/linux/blob/v6.16/fs/eventpoll.c#L2578) | 按 timespec 截止时间等待就绪。 | sys_epoll_pwait2 → 就绪队列 → EventFile::poll | 无法确认 | 未逐入口验证超时。 |
| `close/57 event` | [v6.16 evdev.c:426](https://github.com/torvalds/linux/blob/v6.16/drivers/input/evdev.c#L426) | 关闭文件时脱离客户端，不能影响其他打开者。 | sys_close → EventFile → EventClient，Reader 按设备存活 | 无法确认 | 未验证多客户端关闭和设备移除交错。 |

## 3. 用户态 GPU

所有 Panthor 专用请求走 [ioctl 请求表](../../../../kernels/starry/src/compat/drm/ioctl/table.rs) 和 [Panthor 分发](../../../../kernels/starry/src/compat/drm/panthor.rs)。节点在 `mali::properties` 和 DRM 渲染次设备可用后对用户态可见。表中都以已经打开正确设备为前置条件。

### 3.1 查询与对象

`Session` 以每文件一把锁保护 VM、绑定关系、队列和分块堆。命令和用户态结构先做复制，不能在持有设备锁时访问嵌套的用户指针。专属对象和共享 GBM 对象的生命周期分别由 [Buffer 和 Resident](../../../../kernels/starry/src/compat/drm/panthor/memory.rs) 管理。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `ioctl/29 Panthor 文件权限` | [v6.16 panthor_drv.c:1433](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1433) | 渲染节点允许调用已注册的设备请求，个别操作另验权限。 | DRM → table::panthor → Request::permits | 部分正确 | 受信任的 Xorg 与 GLES 通过。Starry 专用命令统一要求 CAP_SYS_ADMIN，否则 EACCES。 |
| `ioctl/29 Panthor 对象数组` | [v6.16 panthor_drv.c:89](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L89) | 空数组合法。按最小步长、元素数和用户指针复制，兼容结构扩展。 | P → Array::read → UserConstPtr::read_slice | 部分正确 | 固定布局通过。只接受精确步长和最多 4096 项，坏指针返回 EFAULT。 |
| `ioctl/29 DEV_QUERY GPU_INFO` | [v6.16 panthor_drv.c:812](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L812) | 指针为空返回大小，否则按最小长度检查并复制，超长部分清零。 | P → query → mali::properties | 部分正确 | 板上 type 0 读到 104 字节。未覆盖所有长度和拷贝失败。 |
| `ioctl/29 DEV_QUERY CSIF_INFO` | [v6.16 panthor_drv.c:841](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L841) | 返回固件组、流、寄存器等能力。 | P → query → Properties | 部分正确 | 板上 type 1 读到 24 字节。硬件组数不等于当前允许使用的组数。 |
| `ioctl/29 DEV_QUERY TIMESTAMP_INFO` | [v6.16 panthor_drv.c:761](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L761) | 可查询设备时间戳和频率。 | P → query 的默认分支 | 不正确 | 未实现，当前为 EINVAL。 |
| `ioctl/29 DEV_QUERY GROUP_PRIORITIES_INFO` | [v6.16 panthor_drv.c:854](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L854) | 按调用者权限给出可用优先级。 | P → query 的默认分支 | 不正确 | 未实现，当前为 EINVAL。 |
| `ioctl/29 VM_CREATE` | [v6.16 panthor_mmu.c:1503](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L1503) | 核对范围与标志，分配文件局部编号并返回可用地址上界。 | P → Session::create → 当前文件的 Vm | 部分正确 | 两次打开分别成功。只容纳一个 VM，第二个返回 EBUSY。编号为全局递增，用户区上限固定为 47 位，零请求未回填实际范围。 |
| `ioctl/29 VM_DESTROY` | [v6.16 panthor_mmu.c:1566](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L1566) | 按编号移除 VM，找不到则 EINVAL。 | P → Session::destroy → 释放 Vm 引用 | 无法确认 | 未单测持有组或映射时的销毁。 |
| `ioctl/29 VM_GET_STATE` | [v6.16 panthor_drv.c:1321](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1321) | 查找对应 VM，将可用或不可用状态复制回调用者。 | P → Session::state → vm.failed | 无法确认 | 未独立触发并读取异常状态。 |
| `ioctl/29 BO_CREATE` | [v6.16 panthor_drv.c:904](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L904) | 拒绝零长度、非法标志、填充位或未知专属 VM。返回页对齐大小与句柄。 | P → create_bo → Buffer::allocate → gem::create_mali | 部分正确 | 真板 GLES 与 GBM 分配成功。需要低 4 GiB 内的连续内存。 |
| `ioctl/29 BO_CREATE NO_MMAP` | [v6.16 panthor_drv.c:955](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L955) | 可创建禁止 CPU 映射的对象，申请偏移时返回 EPERM。 | P → create_bo → Buffer::mappable → gem::map_offset | 无法确认 | 已检查权限路径。未单测禁止映射对象。 |
| `ioctl/29 BO_CREATE exclusive_vm_id` | [v6.16 panthor_drv.c:920](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L920) | 非零编号须属于当前文件，专有对象受 VM 约束。 | P → create_bo → Storage::Private → Change::prepare | 部分正确 | 提交同时使用专用和共享页。专用页长期持有 DMA 引用，未验证跨 VM 负例。 |
| `ioctl/29 BO_MMAP_OFFSET` | [v6.16 panthor_drv.c:939](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L939) | 检查填充位、对象存在性与 CPU 访问策略，缺失返回 ENOENT。 | P → offset → gem::map_offset → GemPin::lookup | 部分正确 | Mesa 路径成功。导入对象不提供这种映射。 |
| `ioctl/29 BO_SET_LABEL` | [v6.16 panthor_drv.c:1341](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1341) | 按句柄为对象设置可观察标签。 | DRM → table::panthor → request | 不正确 | 结构和分发表只实现到 TILER_HEAP_DESTROY，未实现标签。 |

### 3.2 映射与执行

`memory::bind` 维护 VM 内不重叠的有序区间。[队列提交](../../../../kernels/starry/src/compat/drm/panthor/group.rs)与[固件执行](../../../../drivers/gpu/mali-csf/src/firmware/client/submission.rs)分别负责文件内的提交约束和设备资源。在恢复空闲页表根之前，命令可访问的页面必须保持有效。事件同步不能代替 GPU 页表设置。[共享属性](../../../../drivers/gpu/mali-csf/src/firmware/client/memory.rs)决定多个核心能否看到同一批最新像素。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `ioctl/29 VM_BIND 同步` | [v6.16 panthor_drv.c:1268](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1268) | 先查 VM，再按顺序执行同步操作，不能为同步请求附同步对象。 | P → memory::bind → Change::prepare 和 apply → vm.mappings | 部分正确 | Mesa 绑定后可渲染。先准备整批再替换映射，多个无效参数的报错顺序和部分成功不同。 |
| `ioctl/29 VM_BIND ASYNC` | [v6.16 panthor_drv.c:1199](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1199) | 建立异步作业，依赖和完成由调度器管理。 | P → memory::bind → Syncs::wait → 替换映射 → signal | 部分正确 | 仅同步执行后发信号，不能复现异步返回和故障传播。 |
| `ioctl/29 VM_BIND MAP` | [v6.16 panthor_mmu.c:2427](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L2427) | 先检查页对齐，再检查句柄、标志、范围和专属 VM。 | P → Change::prepare → gem::mali_buffer → Change::apply | 部分正确 | GLES 和桌面实际使用。先查对象后验地址，错误顺序有差异。 |
| `ioctl/29 VM_BIND MAP_READONLY` | [v6.16 panthor_drm.h:466](https://github.com/torvalds/linux/blob/v6.16/include/uapi/drm/panthor_drm.h#L466) | GPU 映射缺少写权限。 | P → Binding::region → Access::descriptor 的只读分支 | 无法确认 | 未对只读页做独立写保护验证。 |
| `ioctl/29 VM_BIND MAP_NOEXEC` | [v6.16 panthor_drm.h:473](https://github.com/torvalds/linux/blob/v6.16/include/uapi/drm/panthor_drm.h#L473) | GPU 映射禁止指令执行。 | P → Binding::region → Access::descriptor 的 XN 位 | 无法确认 | 未独立验证不可执行页。 |
| `ioctl/29 VM_BIND 可缓存页` | [v6.16 io-pgtable-arm.c:541](https://github.com/torvalds/linux/blob/v6.16/drivers/iommu/io-pgtable-arm.c#L541) | 可缓存页在对应页表格式下使用 GPU 内部共享域。 | P → Binding::region → ClientMap → Access::descriptor → SH_INNER | 部分正确 | 同镜像对照，旧映射 38/42 次横截面异常，修正后 692/692 次完整。只覆盖 G610。 |
| `ioctl/29 VM_BIND MAP_UNCACHED` | [v6.16 panthor_mmu.c:1996](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L1996) | 选择非缓存内存属性，页表使用外部共享域。 | P → Binding::region → Access::descriptor → SH_OUTER | 无法确认 | 与可缓存页共同验证，未单独切换此标志。 |
| `ioctl/29 VM_BIND UNMAP` | [v6.16 panthor_mmu.c:2452](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L2452) | 取消指定区间，操作不得含无关标志、句柄或对象偏移。 | P → Change::prepare → Change::apply → Binding::cut | 无法确认 | 未单测同时覆盖多段、部分取消和越界。 |
| `ioctl/29 VM_BIND SYNC_ONLY` | [v6.16 panthor_mmu.c:2461](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_mmu.c#L2461) | 要求有同步项，句柄、偏移、地址和长度均为零。 | P → Change::prepare 的 SYNC_ONLY 分支 → Syncs::read | 不正确 | 当前 ASYNC 分支没有拒绝同步项数为零。 |
| `ioctl/29 GROUP_CREATE` | [v6.16 panthor_drv.c:1088](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1088) | 检查参数和优先级权限，绑定 VM 并创建队列组。 | P → group::create → Vm::groups → Renderer::acquire_client | 部分正确 | 两个独立上下文可切换。仅支持已探测的 64 KiB 单队列与固定优先级，其他配置返回 EOPNOTSUPP。 |
| `ioctl/29 GROUP_DESTROY` | [v6.16 panthor_drv.c:1076](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1076) | 移除组句柄，后续请求不得再找到该组。 | P → group::destroy → Vm::groups → ClientQueue | 无法确认 | 测过上下文退出和通道复用，未单独断言旧句柄。 |
| `ioctl/29 GROUP_GET_STATE` | [v6.16 panthor_drv.c:1117](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1117) | 返回组级故障标志和出错队列掩码。 | P → group::state → vm.failed | 部分正确 | 当前从整个 VM 的失败位派生，无法区分独立组、超时和连带失败。未测故障。 |
| `ioctl/29 GROUP_SUBMIT 命令流` | [v6.16 panthor_sched.c:3741](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_sched.c#L3741) | 检查保留位、地址与长度配对、64 字节地址及 8 字节指令对齐。 | P → group::submit → execute → Renderer::submit_client | 部分正确 | 真板 64 个对齐写入、24 批着色器与应用提交正常。仅接受组内第 0 条队列，同步返回。 |
| `ioctl/29 GROUP_SUBMIT 空命令流` | [v6.16 panthor_drm.h:822](https://github.com/torvalds/linux/blob/v6.16/include/uapi/drm/panthor_drm.h#L822) | 地址和长度同时为零时只作同步。 | P → group::submit → execute 的零长度分支 | 无法确认 | 未单测只有栅栏的提交。 |
| `ioctl/29 GROUP_SUBMIT WAIT` | [v6.16 panthor_drv.c:597](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L597) | 将输入同步点作为任务依赖，检查句柄与类型。 | P → Syncs::read → Syncs::wait → DrmSyncobj::wait_input | 部分正确 | 使用 CPU 等待，不支持完整的调度器依赖图。 |
| `ioctl/29 GROUP_SUBMIT SIGNAL` | [v6.16 panthor_drv.c:573](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L573) | 输出栅栏关联提交，完成时通知等待方。 | P → execute → Syncs::signal → DrmSyncobj::submit | 部分正确 | 硬件完成后才发布已触发的栅栏。未覆盖提前观察和中途出错。 |
| `ioctl/29 TILER_HEAP_CREATE` | [v6.16 panthor_heap.c:273](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_heap.c#L273) | 按 VM 分配分块堆，返回上下文与首块地址。 | P → group::create_heap → TilerHeap::new → Vm::heaps | 部分正确 | 实测每堆 5 块，每块 2 MiB。只使用初始分配，不动态扩容。 |
| `ioctl/29 TILER_HEAP_DESTROY` | [v6.16 panthor_drv.c:1169](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_drv.c#L1169) | 按组合的 VM 与堆编号解除资源。 | P → group::destroy_heap → 槽位移除 → 最后一个 Arc 释放 | 无法确认 | 未单测重复销毁或跨 VM 使用。 |

### 3.3 进程地址空间

`Card0File::shared_mapping` 区分普通对象和固定偏移的刷新编号页。后者通过 `SharedMapping::readonly_registers` 引用设备。`LinearBackend::clone_map` 复制访问上界和持有者，后续权限变化不能超过该上界。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `mmap/222 BO` | [v6.16 drm_gem.c:1176](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_gem.c#L1176) | 核对偏移权限和长度后映射，并持有对象。 | sys_mmap → Card0File::shared_mapping → drm::mmap → gem::cpu_mapping → Buffer::mapping | 部分正确 | GLES 可写入并读回。当前为连续非缓存页，不支持任意导入。 |
| `mmap/222 LATEST_FLUSH_ID` | [v6.16 panthor_device.c:411](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_device.c#L411) | 只允许共享、单页、无写无执行的指定寄存器页，参数不符返回 EINVAL。 | sys_mmap → Card0File::shared_mapping → panthor::registers → SharedMapping::readonly_registers | 部分正确 | Mesa 正常使用刷新编号。另需管理权限，未测 32 位兼容映射。 |
| `mprotect/226 PROT_WRITE` | [v6.16 panthor_device.c:423](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/panthor/panthor_device.c#L423) | 移除 VM_MAYWRITE，不能追加写权限。 | sys_mprotect → LinearBackend::check_mprotect_flags → maximum_mapping_flags | 无法确认 | 代码限制为只读，缺少提权失败的板上断言。 |
| `mprotect/226 PROT_EXEC` | [v6.16 mprotect.c:850](https://github.com/torvalds/linux/blob/v6.16/mm/mprotect.c#L850) | 新增执行权限须满足映射权限上界。 | sys_mprotect → LinearBackend::check_mprotect_flags | 无法确认 | 设备策略阻止可执行权限，未逐项对照平台默认权限。 |
| `clone/220 独立地址空间` | [v6.16 mmap.c:1723](https://github.com/torvalds/linux/blob/v6.16/mm/mmap.c#L1723) | 复制 VMA 与对象引用，保留权限限制。 | sys_clone → 地址空间复制 → LinearBackend::clone_map | 无法确认 | 未单测子进程保留寄存器页权限。 |
| `clone3/435 独立地址空间` | [v6.16 mmap.c:1723](https://github.com/torvalds/linux/blob/v6.16/mm/mmap.c#L1723) | 解析参数后复制地址空间和 VMA。 | sys_clone3 → 任务克隆 → LinearBackend::clone_map | 无法确认 | 未单测 clone3 入口。 |
| `munmap/215 BO` | [v6.16 mmap.c:1081](https://github.com/torvalds/linux/blob/v6.16/mm/mmap.c#L1081) | 移除映射，最后一个引用释放后才能回收对象。 | sys_munmap → 地址空间 → MmapLease 与映射持有者 | 无法确认 | GLES 正常退出。未单测先关 fd 再部分解除映射。 |
| `munmap/215 寄存器` | [v6.16 mmap.c:1081](https://github.com/torvalds/linux/blob/v6.16/mm/mmap.c#L1081) | 解除用户映射，仍存活的别名保持有效。 | sys_munmap → LinearBackend::anchor → DeviceOwner | 无法确认 | 未单测跨进程别名与最后引用。 |

## 4. 显示和同步

Xorg 使用 `/dev/dri/card0` 建立主平面和指针平面。合成缓冲区由 GPU 加速绘制，显示控制器保持对独立扫描缓冲区的所有权。细节见 [Mali 队列与显示设计](../../../../drivers/gpu/mali-csf/README.md)。

### 4.1 能力与缓冲区

`device::display_kms` 根据实际显示拓扑构建可见对象。`Storage::from_framebuffer` 先核对行距和大小，再决定如何引用图像。CPU 创建的简单缓冲区与原生 GBM 对象共用该边界。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `ioctl/29/16 VERSION` | [v6.16 drm_ioctl.c:521](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L521) | 返回驱动版本和实际字符串长度，按用户容量复制。 | DRM → Handler::Version → panthor::VERSION | 部分正确 | 通用 version 用例通过。板端报告 panthor 1.0.0，只公布已选择的接口版本。 |
| `ioctl/29/16 GET_CAP PRIME` | [v6.16 drm_ioctl.c:246](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L246) | 基准返回导入和导出能力。 | DRM → capabilities::query → device::is_panthor | 部分正确 | Panthor 仅公布导出，未安装通用导入回调。 |
| `ioctl/29/16 GET_CAP CURSOR_WIDTH` | [v6.16 drm_ioctl.c:285](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L285) | 返回设备所支持的指针宽度。 | DRM → capabilities::query → mode_config.cursor_width | 部分正确 | 板上实际启用宽度 64。没有独立读取 ioctl 返回值。 |
| `ioctl/29/16 GET_CAP CURSOR_HEIGHT` | [v6.16 drm_ioctl.c:291](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L291) | 返回设备所支持的指针高度。 | DRM → capabilities::query → mode_config.cursor_height | 部分正确 | 板上实际启用高度 64。没有独立读取 ioctl 返回值。 |
| `ioctl/29/16 SET_CLIENT_CAP UNIVERSAL_PLANES` | [v6.16 drm_ioctl.c:333](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L333) | 按文件切换通用平面可见性，拒绝非法值。 | DRM → capabilities::set → ClientCapability | 部分正确 | modeset 枚举并定位指针平面。原生 HDMI 只提供固定布局。 |
| `ioctl/29/16 SET_CLIENT_CAP ATOMIC` | [v6.16 drm_ioctl.c:338](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L338) | 驱动支持原子提交时按文件启用相关能力。 | DRM → capabilities::set → 当前 OpenFile | 部分正确 | atomic 和 modeset 通过。未在板上单测所有拒绝路径。 |
| `ioctl/29/16 SET_CLIENT_CAP CURSOR_PLANE_HOTSPOT` | [v6.16 drm_ioctl.c:367](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_ioctl.c#L367) | 要求已启用原子接口并具备热点能力。 | DRM → capabilities::set → driver_features | 部分正确 | modeset 覆盖虚拟设备与错误次序。原生设备未声明虚拟指针热点。 |
| `ioctl/29/16 MODE_GETCONNECTOR` | [v6.16 drm_connector.c:3268](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_connector.c#L3268) | 按 connector ID 查询状态、接口类型和模式，检查用户容量。 | DRM → drm_mode_getconnector → display_kms 的连接器 | 部分正确 | 真板 HDMI-1 和 1920×1080 通过。未提供运行时热插拔。 |
| `ioctl/29/16 MODE_GETPLANERESOURCES` | [v6.16 drm_plane.c:801](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L801) | 按当前客户端能力枚举平面。 | DRM → drm_mode_getplane_res → 设备的 mode_config | 部分正确 | modeset 找到主平面和指针。仅验证单输出。 |
| `ioctl/29/16 MODE_GETPLANE` | [v6.16 drm_plane.c:852](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L852) | 返回当前绑定、可用 CRTC 和像素格式。 | DRM → drm_mode_getplane → backend::kms 的 plane 状态 | 部分正确 | modeset 查询移动前后和隐藏状态通过。板上仅 ARGB8888 指针。 |
| `ioctl/29/16 MODE_CREATE_DUMB` | [v6.16 drm_dumb_buffers.c:60](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_dumb_buffers.c#L60) | 检查几何和大小后分配对象，返回句柄、行距与大小。 | DRM → ioctl::gem::handle → dumb_create → allocate_for_file | 部分正确 | perbuf-dumb 验证两个独立对象和非整页大小。未覆盖所有格式。 |
| `ioctl/29/16 MODE_MAP_DUMB` | [v6.16 drm_dumb_buffers.c:119](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_dumb_buffers.c#L119) | 按现存句柄返回对象映射偏移。 | DRM → ioctl::gem::handle → map_offset → GemPin | 部分正确 | perbuf-dumb 通过。禁止映射的本地对象或导入对象返回 EINVAL。 |
| `ioctl/29/16 MODE_DESTROY_DUMB` | [v6.16 drm_dumb_buffers.c:145](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_dumb_buffers.c#L145) | 删除当前文件的句柄，其他引用继续有效。 | DRM → ioctl::gem::handle → 文件句柄表 | 部分正确 | modeset 释放指针对象，perbuf-dumb 释放独立缓冲。未测硬件错误时销毁。 |
| `ioctl/29/16 GEM_CLOSE` | [v6.16 drm_gem.c:881](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_gem.c#L881) | 关闭对应句柄，映射与在用对象独立持有引用。 | DRM → ioctl::gem::handle → OpenFile 的句柄表 → Buffer | 无法确认 | 未独立测试关闭句柄后仍使用原 VM 绑定的情形。 |
| `ioctl/29/16 PRIME_HANDLE_TO_FD` | [v6.16 drm_prime.c:536](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_prime.c#L536) | 按句柄和标志创建可共享 fd，检查导出资格。 | DRM → OpenFile::export_prime → gem_export → GEM 图像 | 部分正确 | perbuf-dumb 的通用导出通过。专属 VM 对象拒绝导出。 |
| `ioctl/29/16 PRIME_FD_TO_HANDLE` | [v6.16 drm_prime.c:365](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_prime.c#L365) | 将可导入的 DMA-BUF 解析为打开文件中的句柄。 | DRM → OpenFile::import_prime → 设备回调 | 部分正确 | 通用 perbuf-dumb 路径通过。Panthor 未实现跨设备导入。 |

### 4.2 平面提交

[指针状态解析](../../../../kernels/starry/src/compat/drm/backend/kms/cursor.rs)区分设置、移动和隐藏。`simple-display` 处理事务的验证、接收和完成。硬件实现将图像上传与位置提交分开，防止每一次移动都重建桌面。真板用已知指针图案验证边缘裁剪，另用桌面抽样检查拖动时的连续性。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `ioctl/29/16 MODE_ADDFB` | [v6.16 drm_framebuffer.c:118](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_framebuffer.c#L118) | 旧参数转换为平面格式，再建立文件所属 framebuffer。 | DRM → drm_mode_addfb → drm_mode_addfb2 | 无法确认 | 未单独验证传统深度转换在 Mali 上的结果。 |
| `ioctl/29/16 MODE_ADDFB2` | [v6.16 drm_framebuffer.c:329](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_framebuffer.c#L329) | 按格式、行距、偏移、尺寸和 GEM 大小校验，成功才登记编号。 | DRM → drm_mode_addfb2 → backend::gem → Storage::from_framebuffer | 部分正确 | dumb 与 GBM 画面都已运行。显示路径仅处理指定线性格式。 |
| `ioctl/29/16 MODE_SETCRTC` | [v6.16 drm_crtc.c:692](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_crtc.c#L692) | 按主控权限、CRTC 和连接器建立主平面绑定。 | DRM → drm_mode_setcrtc → kms::resolve → DisplaySession | 部分正确 | modeset 回读一致，板上仅 1080p60。 |
| `ioctl/29/16 MODE_SETPLANE` | [v6.16 drm_plane.c:1134](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L1134) | 核对租约、几何和格式后更新指定平面。 | DRM → drm_mode_setplane → kms::resolve → prepare_planes | 部分正确 | 通用模式检查通过。原生指针不提供任意缩放。 |
| `ioctl/29/16 MODE_CURSOR BO` | [v6.16 drm_plane.c:1275](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L1275) | 非零句柄设置指针图像，零句柄隐藏。 | DRM → drm_mode_cursor_ioctl → cursor::resolve → Set 或 Hide → Display::cursor | 部分正确 | modeset 显示和隐藏通过。真板仅 64×64 ARGB8888。 |
| `ioctl/29/16 MODE_CURSOR MOVE` | [v6.16 drm_plane.c:1186](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L1186) | 仅改变位置，保留图像和已绑定对象。 | DRM → cursor::resolve → Update::Move → Primary::move_cursor | 部分正确 | modeset 回读和真板九个裁剪位置通过。只覆盖独立 VP0 图层。 |
| `ioctl/29/16 MODE_CURSOR2` | [v6.16 drm_plane.c:1372](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L1372) | 请求可携带热点，可同时改变形状和位置。 | DRM → drm_mode_cursor2_ioctl → cursor::resolve → CursorState | 无法确认 | 未单测真板热点变化，不能由位置测试推断。 |
| `ioctl/29/16 MODE_ATOMIC TEST_ONLY` | [v6.16 drm_atomic_uapi.c:1382](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_atomic_uapi.c#L1382) | 检查所有对象和属性，不能发布新状态。 | DRM → drm_mode_atomic_ioctl → kms::atomic_check → DisplaySession | 部分正确 | atomic 在 QEMU 验证。未在真板注入失败切换。 |
| `ioctl/29/16 MODE_ATOMIC 主平面与指针` | [v6.16 drm_atomic_uapi.c:1382](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_atomic_uapi.c#L1382) | 完整校验同一事务，更新相关平面。 | DRM → kms::atomic_commit → prepare_planes → submit_display → simple-display | 部分正确 | Xfce 拖窗与单元测试通过。主平面与指针的硬件锁存可能跨帧。 |
| `ioctl/29/16 MODE_ATOMIC FB_DAMAGE_CLIPS` | [v6.16 drm_atomic_uapi.c:1382](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_atomic_uapi.c#L1382) | 损坏区域提示哪些内容可跳过，切换图像仍须保持完整。 | DRM → OutputObjects → kms::resolve → Display::present | 部分正确 | 全帧和局部写入通过。原生后端按行扩大区域。 |
| `ioctl/29/16 MODE_ATOMIC NONBLOCK` | [v6.16 drm_atomic_uapi.c:1382](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_atomic_uapi.c#L1382) | 排入提交，返回时显示可能尚未完成。 | DRM → kms::atomic_commit → finish_commit → 完成通知 | 无法确认 | QEMU 验证输出栅栏与事件，未直接验证真板非阻塞时序。 |
| `ioctl/29/16 MODE_PAGE_FLIP` | [v6.16 drm_plane.c:1380](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_plane.c#L1380) | 校验目标缓冲、标志和显示状态后排队翻转。 | DRM → drm_mode_page_flip_ioctl → kms::atomic_commit → Display::present | 部分正确 | QEMU 验证翻转后绑定，板上重用两个缓冲。未验证所有翻转目标。 |
| `ioctl/29/16 MODE_PAGE_FLIP EVENT` | [v6.16 drm_vblank.c:1124](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_vblank.c#L1124) | 按显示完成时间发布事件，用户可读。 | DRM → drm_mode_page_flip_ioctl → kms::finish_commit → 事件队列 | 无法确认 | QEMU 验证栅栏与事件时间戳。未逐帧比较 VP0 信号。 |
| `ioctl/29/16 MODE_DIRTYFB` | [v6.16 drm_framebuffer.c:710](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_framebuffer.c#L710) | 确认对象与裁剪列表有效后调用脏区更新回调。 | DRM → drm_mode_dirtyfb_ioctl → framebuffer 回调 | 无法确认 | 原生测试观察到局部行更新，未证明由 DIRTYFB 触发。 |
| `ioctl/29/16 MODE_RMFB` | [v6.16 drm_framebuffer.c:436](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_framebuffer.c#L436) | 移除当前文件的 framebuffer 并处理还在显示的平面。 | DRM → drm_mode_rmfb → 平面释放与提交路径 | 部分正确 | modeset 清理通过。硬件锁存无法确认时保留引用。 |
| `ioctl/29/16 MODE_CLOSEFB` | [v6.16 drm_framebuffer.c:485](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_framebuffer.c#L485) | 撤销文件引用，不强制立即停止扫描。 | DRM → drm_mode_closefb_ioctl → drm_mode_closefb | 无法确认 | 未单测关闭后继续显示的生命周期。 |

### 4.3 完成通知

`Client::syncobjs` 保存进程打开文件所引用的同步对象。通用 DRM 测试可以核验事件、时间戳与句柄行为。真板命令组当前同步执行，不能据此证明 Linux 异步调度行为一致。

| 系统调用/编号 | Linux 基准与稳定链接 | Linux 可观察语义 | Starry 入口与调用链 | 实现结论 | 测试与证据 |
| --- | --- | --- | --- | --- | --- |
| `ioctl/29/16 SYNCOBJ_CREATE` | [v6.16 drm_syncobj.c:846](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L846) | 验证标志并返回文件内同步对象句柄。 | DRM → ioctl::syncobj::handle → Client::syncobjs | 部分正确 | syncobj 测试创建成功，未验证所有 Mesa 错误路径。 |
| `ioctl/29/16 SYNCOBJ_WAIT` | [v6.16 drm_syncobj.c:1345](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L1345) | 检查句柄与等待选项，按栅栏和超时返回。 | DRM → ioctl::syncobj::Session::wait → DrmSyncobj | 部分正确 | QEMU 覆盖空对象和等待超时，真板仅验证正常绘制。 |
| `ioctl/29/16 SYNCOBJ_TIMELINE_WAIT` | [v6.16 drm_syncobj.c:1388](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L1388) | 按时间线点等待。 | DRM → ioctl::syncobj::Session::wait → 时间线对象 | 无法确认 | 未单测未完成的 Panthor 作业。 |
| `ioctl/29/16 SYNCOBJ_SIGNAL` | [v6.16 drm_syncobj.c:1568](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L1568) | 按句柄发出信号，唤醒等待者。 | DRM → ioctl::syncobj::handle → DrmSyncobj | 部分正确 | QEMU 渲染节点发信号后等待成功。未验证所有跨文件交错。 |
| `ioctl/29/16 SYNCOBJ_TIMELINE_SIGNAL` | [v6.16 drm_syncobj.c:1604](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L1604) | 为指定时间线点发信号。 | DRM → ioctl::syncobj::handle → DrmSyncobj | 无法确认 | 未独立对照 Mali 合并多个点的行为。 |
| `ioctl/29/16 SYNCOBJ_DESTROY` | [v6.16 drm_syncobj.c:863](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_syncobj.c#L863) | 销毁句柄，已持有的栅栏引用可独立存活。 | DRM → ioctl::syncobj::handle → 文件句柄表 | 部分正确 | QEMU 销毁成功。未测真板提交与销毁交错。 |
| `read/63/0 card0` | [v6.16 drm_file.c:528](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_file.c#L528) | 一次只取完整事件，空队列按阻塞属性处理。 | sys_read → Card0File::read → read_events → 打开的 DRM 事件队列 | 部分正确 | QEMU atomic 验证翻转事件。未测真板短读。 |
| `ppoll/73/271 card0` | [v6.16 drm_file.c:612](https://github.com/torvalds/linux/blob/v6.16/drivers/gpu/drm/drm_file.c#L612) | 文件有待读事件时报告可读。 | sys_ppoll → Card0File::poll → poll_events | 无法确认 | 回归中事件可读，未分别覆盖 ppoll 屏蔽字。 |
| `mmap/222/9 PRIME fd` | [v6.16 dma-buf.c:205](https://github.com/torvalds/linux/blob/v6.16/drivers/dma-buf/dma-buf.c#L205) | 检查范围和导出者映射回调，禁止越过对象。 | sys_mmap → DMA-BUF 的 shared_mapping → 已导出 GEM 对象 | 无法确认 | perbuf-dumb 只覆盖通用导出，未单测真板 PRIME 别名。 |
| `ioctl/29/16 DMA_BUF_IOCTL_SYNC` | [v6.16 dma-buf.c:515](https://github.com/torvalds/linux/blob/v6.16/drivers/dma-buf/dma-buf.c#L515) | 检查方向和阶段，开始或结束 CPU 存取。 | sys_ioctl → DMA-BUF 存取回调 → GEM 对象 | 无法确认 | 未在真板验证导出后显式 CPU 同步。 |
