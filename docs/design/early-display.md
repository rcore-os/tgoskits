# 三系统早期显示与启动画面

ArceOS、StarryOS 和 Axvisor 共享启动画面。主核在能安全写屏时绘制系统图标、名称和 `Powered by TGOSKITS`。运行期显示就绪后，旋转光点表示系统还在准备。应用、用户空间或客户机即将接管时，启动任务清除光点并退出。保留串口输出。系统不会为了播放动画延迟启动。

下表来自 x86_64 QEMU 的实际屏幕。StarryOS 动图把有变化的采样帧按每秒 10 帧循环播放，方便查看光点及退出效果，不代表实际启动耗时。

| ArceOS | StarryOS | Axvisor |
| --- | --- | --- |
| ![ArceOS 启动画面](early-display/arceos.png) | ![StarryOS 准备动画](early-display/starry.gif) | ![Axvisor 宿主画面](early-display/axvisor.png) |

## 1. 启动和配置

产品通过 axbuild 选择。三种目标分别写入 `AX_BOOT_PRODUCT=ArceOS`、`StarryOS` 和 `Axvisor`，缺少有效身份时跳过绘制。各产品使用独立几何图标和字标。新增配置只在支持宿主显示的机器上启用。

| 目标 | 在已有构建配置中增加的功能 | 停止写屏的边界 |
| --- | --- | --- |
| ArceOS Hello World | `boot-splash`，示例同时启用 VirtIO GPU | 应用构造器之前 |
| StarryOS | `boot-splash`，原生路径另加 `ax-driver/virtio-gpu` | [注册 DRM](../../os/StarryOS/kernel/src/entry.rs) 之前，早于 devfs 发布 fb0 |
| Axvisor | `host-firmware` 或 `boot-splash` 配合原生驱动，仅限显卡归宿主且没有内置客户机的配置 | [启动虚拟机](../../os/axvisor/src/main.rs) 之前 |

其他 ArceOS 应用可以只转发 `ax-std/boot-splash` 使用固件静态画面。使用原生显示时另外启用 `ax-std/display` 和对应驱动。不要把底层 `ax-runtime/boot-splash-handoff` 单独用于应用，该功能要求系统入口负责调用 `finish_boot_display`。

内核命令行在 `--` 之前接受 `splash=auto`、`splash=logo`、`splash=off`，缺省为 auto。logo 只绘制静态帧，off 或未知值跳过绘制，已保留的扫描内存仍受保护。StarryOS 消费该选项，不转交 init。

### 1.1 主核时序

按照 [Stepdown Rule](../../.agents/skills/studio/references/development.md) 组织 [rust_main](../../os/arceos/modules/axruntime/src/bootstrap.rs)，入口只编排阶段。以下省略条件编译和未启用画面时的原生显示分支。

```rust
initialize_primary(cpu_id, arg);
let archive = ax_hal::boot::take_initramfs_range();
let (scene, skip) = crate::splash::start(archive.as_ref());
log_boot(cpu_id, arg);
initialize_memory();
initialize_kernel_services(cpu_id, arg);
crate::local_terminal::load_font(archive.as_ref());
discover_devices(cpu_id);
let animation = crate::splash::activate_display(scene, archive.as_ref());
initialize_system_services(cpu_id, archive, skip);
crate::splash::finish(animation);
enter_system(cpu_id)
```

早期 HAL 可用后先尝试固件帧，写入借用结束后才能切换页表。内核服务保持调度器、平台后期初始化、中断、时钟和延迟任务的顺序。进入设备探测前结束早期借用，记录受保护的物理区间。显示登记、驱动首帧和完成服务移到文件系统前。输入、网络、vsock、次核、构造器与 CPU 就绪屏障维持原有顺序。

### 1.2 输出选择

| 可写固件映射 | 宿主原生显示 | 结果 |
| --- | --- | --- |
| 有 | 有 | 先画固件帧，驱动首次绑定前重画，随后可动画 |
| 有 | 无 | 启用 display 且新映射校验通过时继续动画、终端和图形输出，否则只保留原画面 |
| 无 | 有 | 首个原生绑定即含品牌 |
| 无 | 无 | 仅串口，跳过动画任务 |

[已有 VirtIO 探测](../../drivers/ax-driver/src/virtio/display.rs) 会重置控制器，因此两个画面之间可能短暂黑屏。单个原生 GPU 只有一个已连接输出时才绘制。普通显示的默认设备选择规则保持不变。Axvisor 默认跳过固件写屏。宿主显式启用 `host-firmware` 后，axbuild 拒绝带内置客户机启动，动态配置也拒绝直通型客户机和设备直通。该开关适合宿主独占屏幕的场景。

### 1.3 从固件帧到运行期显示

参考 Linux 的 [aperture 交接](https://github.com/torvalds/linux/blob/v7.1/drivers/video/aperture.c) 和 [simpledrm](https://github.com/torvalds/linux/blob/v7.1/drivers/gpu/drm/sysfb/simpledrm.c)。这里把选择点限定在启动探测期。

1. 固件留下已经点亮的屏幕和线性像素内存。旧页表下的指针只用于首帧。切换页表后，运行时逐页核对物理地址、可写权限和缓存属性。
2. 原生探测要复位控制器时，先向[设备层](../../drivers/ax-driver/src/display/mod.rs)声明物理区间。重叠或归属未知会撤销固件候选。复位后即使驱动初始化失败也不能再写旧地址。已证明不相交的设备不撤销候选。VirtIO 探测时物理范围未知，且测量 BAR 大小会写配置空间，因此在测量前按未知区间处理。
3. 没有原生设备且候选仍有效时，[运行时](../../os/arceos/modules/axruntime/src/devices.rs)锁定该区间，拒绝后续冲突复位，将 [FixedOutput](../../drivers/display/simple-display/src/controller.rs) 注册到同一显示框架。启动后不支持热替换。需要切回原生路径时启用对应驱动并重启。
4. 固定输出只有一个模式和一个主平面。CPU 从保留的 XRGB8888 图像读像素，按目标格式和行距写入，普通缓存内存写完后清理缓存。新图像首次显示时完整复制，同一存储的后续提交可只复制脏矩形。先检查全部矩形，避免无效请求只改了一半屏幕。完成事件表示复制结束，不能据此推断真实垂直同步或无撕裂。

## 2. 架构选择

### 2.1 方案取舍

选择标准绘制接口、受控早期映射和原生显示事务三个边界。延续 [共享显示设计](shared-drm.md) 的设备身份和单一登记原则，避免为启动画面再注册一套设备。历史提交 `0d971f5601` 已经完成共享显示栈迁移，本次沿用其设备会话、共享页和完成机制。

| 路径 | 最早可见时机 | 代价与限制 | 决策 |
| --- | --- | --- | --- |
| 沿用现状，在应用内画 | 应用入口后 | 改动最小，跨系统重复，早期不可见 | 仅作基线 |
| 只前移 GPU 初始化 | 设备探测后 | 能缩短等待，不能保护探测前的固件输出 | 用于无固件路径 |
| 为早期启动另写 GPU 驱动 | 各驱动自行建立队列后 | 重复 DMA、复位和设备登记，交接困难 | 排除 |
| 继承固件画面并复用原生事务 | 安全映射就绪时 | 需验证内存、固件协议及接管顺序，可分层验证 | 采用 |

Linux 7.1 的 [EFI Stub](https://github.com/torvalds/linux/blob/v7.1/drivers/firmware/efi/libstub/gop.c) 采集显示模式，[EFI earlycon](https://github.com/torvalds/linux/blob/v7.1/drivers/firmware/efi/earlycon.c) 早期写屏，[simpledrm](https://github.com/torvalds/linux/blob/v7.1/drivers/gpu/drm/sysfb/simpledrm.c) 随驱动体系接入。Zephyr 的 [Multiboot 显示](https://github.com/zephyrproject-rtos/zephyr/blob/32229d0b6cc60a1906307311b8e79ec483ad1e88/drivers/display/display_intel_multibootfb.c) 在 PRE_KERNEL_1 接收现有缓冲区，[STM32 LTDC](https://github.com/zephyrproject-rtos/zephyr/blob/32229d0b6cc60a1906307311b8e79ec483ad1e88/drivers/display/display_stm32_ltdc.c) 在 POST_KERNEL 初始化硬件。这里借鉴按依赖划分阶段的做法。TGOSKits 不需要为启动图片引入完整的 Linux 控制台或第二个 DRM 设备。

### 2.2 依赖方向

遵循[分层共同性上提](../../.agents/skills/multi-arch-layering/SKILL.md)，把像素写入规则和场景绘制分别提取，保留平台映射、DMA 和用户共享内存的差异。图中箭头表示使用关系，固件交接数据由平台传给运行时。

```mermaid
flowchart TD
    Product[三系统构建目标与品牌资源] --> Runtime[ax-runtime 启动编排]
    Runtime --> Scene[ax-boot-splash 场景]
    Runtime --> HAL[ax-hal / somehal 早期映射]
    Runtime --> Graphics[ax-graphics 显示会话]
    HAL --> Boot[someboot 启动资源]
    Graphics --> RDIF[rdif-display / rdif-image]
    Graphics --> Fixed[simple-display 固定模式输出]
    Fixed --> RDIF
    Fixed --> Adapter
    Scene --> Adapter[ax-raster 像素适配器]
    Scene --> EG[embedded-graphics]
    Adapter --> Core[embedded-graphics-core]
    Adapter --> Layout[rdif-image-core]
    Boot --> Layout
    RDIF --> Layout
    EG --> Core
```

## 3. 标准绘制与像素存储

[ax-boot-splash](../../components/ax-boot-splash/src/lib.rs) 使用 [embedded-graphics DrawTarget](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/draw_target/trait.DrawTarget.html)、Triangle、Circle 和 MonoFont。标准接口足够表达图标、字标和旋转光点，不需要额外的绘图协议。内置 Framebuffer 使用常量宽高，固件却在启动时才提供分辨率和行距，因此 [ax-raster](../../components/ax-raster/src/lib.rs) 的 `Pixels` 在 `draw_iter` 裁剪负坐标和越界点，再将逻辑 RGB 交给受控写入回调。

[rdif-image-core](../../drivers/interface/rdif-image-core/src/lib.rs) 提供无堆的 FourCC、矩形和 Scanout，原 rdif-image 继续导出同一组类型。Scanout 校验尺寸、行距、对齐、乘法溢出与容量。小端 XRGB8888 按 B、G、R、0 写入，XBGR8888 按 R、G、B、0 写入，RGB565 使用 16 位。行尾填充保持原值。场景不依赖文件系统、分配器、时钟或设备锁。

场景负责画什么，显示事务负责何时切换画面。CPU 路径复用 `embedded-graphics` 的图元、字体和填充接口，用 `rdif_blit::Surface` 表示复制窗口。原生 GPU 继续使用自己的图像导入和完成机制。硬件 2D 驱动可沿用 `rdif-blit` 的设备映射接口，当前没有把固件地址当作 DMA 地址，也没有自动调度硬件加速。

## 4. 固件交接

[平台层](../../platforms/someboot/src/display.rs) 在退出 EFI 启动服务前读取 GOP 当前模式，关闭协议句柄并释放枚举缓冲。控制台和设备指向同一模式时允许合并。不同线性输出、仅支持 Blt 的输出及未确认的位掩码模式不用于绘制。DT 只解析启用的 `/chosen` 下的 simple-framebuffer，要求地址直接对应物理资源。

每次候选内存规划重新检查页范围，在分配器取得空闲页之前保留扫描区。禁止写入 no-map 和未知归属区间。静态预留区仅凭 DT 地址重合不足以授权写入。只有最终接受的映射计划覆盖完整区间且属性匹配才发布。主核在原页表下通过限定范围的 volatile 写入绘制，RAM 路径随后清理缓存。无法证明有效映射时等待原生驱动。

[HandoffRecord](../../platforms/someboot/src/handoff/protocol.rs) 升到 v5。全零字段表示无显示，其他记录携带物理起点、长度、宽高、行距和 FourCC，内存图必须证明该区间已保留或属于 MMIO。LoongArch 退出启动服务后的交接使用此记录，已撤销的输出不再转交。旧版与新版映像不能混装，回滚时需成套恢复。

## 5. 原生首帧和动画

[NativeBoot::create](../../os/arceos/modules/axgraphics/src/native_boot.rs) 在导入图像、首次绑定前调用绘制回调。独占 DMA 使用 CPU 访问窗口。StarryOS 的共享页在建立 DMA 映射前绘制，后续只通过逐像素写入更新，避免把设备可能读取的内存暴露为可变切片。

[BootWriter](../../os/arceos/modules/axgraphics/src/boot_framebuffer.rs) 持有写入权。此时共享页取得、独占绘制、外部刷新和显示会话都拒绝接管。显示完成服务就绪后，[动画任务](../../os/arceos/modules/axruntime/src/splash.rs) 每 75 毫秒按单调时间选择光点位置，只写 41 × 41 像素并提交 RDIF 区域更新。实际传输量由后端决定。没有刷新服务或创建任务失败时保留静态画面。

停止方发出通知并在锁外等待任务结束。短启动可产生零帧动画。刷新失败停止绘制，超时无法确认完成时保持资源封闭直到重启。普通结束清除光点并释放写入权，后续客户可取得显示。ArceOS 直接等待，StarryOS 和 Axvisor 只暂存任务句柄，到表中边界取出并等待。

## 6. 更换图标和字体

建议把主题和内核分开发。参考 [U-Boot 的启动图加载](https://github.com/u-boot/u-boot/blob/master/doc/README.splashprepare) 和 [Linux 的 initramfs 多段布局](https://docs.kernel.org/driver-api/early-userspace/buffer-format.html)，打包工具在宿主机完成缩放和透明度合成。固件和早期内核只读一个有界的、未压缩的 newc 包。这样首帧不用等待文件系统挂载，也不用在早期启动阶段解析 SVG 或解压整个根文件系统。

以下命令可直接生成一套主题。只改颜色也能使用内置图标。自定义图标放到对应产品目录，文件名为 `logo.png`、`logo.svg` 或 `logo.bmp`，每个产品只选一个。还可放入 `common/powered-by.png` 或同名 SVG、BMP，以及 PSF2 格式的 `common/font.psf`。

```sh
mkdir -p theme/arceos theme/starryos theme/axvisor theme/common
cat > theme/theme.toml <<'TOML'
background = "080e1b"
accent = "45c6fb"
interval_ms = 75
footer = true
TOML
cargo xtask image pack-boot-assets theme boot-assets.cpio
```

图标和页脚分别缩到 320 × 160 和 160 × 32 的范围内。去掉 accent 可用各自的产品色。动画间隔接受 30 到 500 毫秒。包上限为 4 MiB、16 条记录。主题只能指定资源和显示参数，不能添加启动命令。发布方负责验证资源来源和启动链签名。

- 引导器已提供 initramfs 时，执行 `cargo xtask image compose-initramfs boot-assets.cpio root.cpio.gz combined.img`，改为加载 combined.img。每次从原始根包重新组合，后段字节不变。根包的压缩格式仍由原有文件系统路径决定。早期只借用首段，运行期显示重画、字体复制完成后，再将余下部分交给文件系统。
- 直接从 EFI 启动且没有通过 LoadFile2 提供 initrd 时，可在启动参数加入 `splash.assets=esp`，把同一文件放在 ESP 的 `/EFI/BOOT/boot-assets.cpio`。以后替换这一个文件即可。若同目录还有 `initramfs.cpio`，加载器在内存中将资源放在根包之前。已有 LoadFile2 提供的 initrd 优先。读取旁路文件失败时保留默认画面。
- 关闭 `splash` 只控制启动绘制。需要完整回滚资源时，移除 ESP 选项或重新使用原始根包。无法识别的 initramfs 前段不会被擅自截去，损坏的根包仍会报错。

同一份 ArceOS EFI 在两次启动中只替换 ESP 资源包。EFI 的 SHA-256 均为 `908844ff8eecd547ac922cf2980fc43808b2b698eaebe81927f6c47287acd5e3`。

| 主题 A | 主题 B |
| --- | --- |
| ![外部主题 A](early-display/theme-a.png) | ![外部主题 B](early-display/theme-b.png) |

## 7. 从启动画面到可操作的终端

`boot-splash` 和是否启动本地 Shell 分开选择。默认应用继续使用原有输入输出。启用 `local-terminal` 的示例需要运行期显示和键盘。ArceOS Shell 使用 `local-terminal` 配合 UEFI GOP 和 `virtio-keyboard-pci` 即可，使用 VirtIO GPU 时再加 `native-gpu`。Axvisor 使用固件显示时同时选择 `host-firmware`。

| 产品 | 谁决定交接 | 输入和退出行为 |
| --- | --- | --- |
| [ArceOS Shell](../../apps/arceos/shell/src/main.rs) | 应用可显式打开 LocalConsole，也可直接画 GUI | 示例增加本地命令循环，串口独立收发。两个循环仍共享应用进程和工作目录 |
| [Axvisor](../../os/axvisor/src/guest_console/host.rs) | 宿主应用选择独占键盘或继续用串口 | 选用本地控制台时保留串口输出，宿主命令只读本地键盘。获取失败沿用串口。客户机不得同时直通该设备 |
| [StarryOS](../../os/StarryOS/kernel/src/pseudofs/dev/tty/local.rs) | 内核提供终端设备，根文件系统决定启动哪些会话 | 随附 Alpine 通过 setsid 为 tty1 到 tty6 分别启动 Shell。串口保留独立会话。自定义根文件系统可用自己的登录程序和显示管理器 |

| ArceOS 执行 echo | Axvisor 执行 help | StarryOS 本地 Shell |
| --- | --- | --- |
| ![ArceOS Shell](early-display/arceos-shell.png) | ![Axvisor Shell](early-display/axvisor-shell.png) | ![StarryOS Shell](early-display/starry-shell.png) |

### 7.1 输入和显示所有权

[运行时](../../os/arceos/modules/axruntime/src/local_terminal.rs)把每个终端的字符、颜色和光标单独保存，写入只更新字符和脏行。绘制线程使用一份独立的扫描图像，不向 fb0 映射这份内存。按变化行范围重画和提交。1280 × 800 的 XRGB8888 图像每份占 4,096,000 字节，启动图、终端和用户缓冲同时存在时需分别计入，另有字符网格和字体开销。旧应用通过 `with_framebuffer` 请求可变切片时，CPU 后端临时多分配一帧，回调前后复制像素。启动画面、终端和 KMS 均不经过这个兼容入口。单应用释放 LocalConsole 后归还输入设备，并通知绘制线程退出。直接使用 Seat 的调用者负责结束时调用 stop。

StarryOS 复用 evdev 事件和 TTY 行规程。按 Ctrl+Alt+F1 到 F6 切换，打开 /dev/tty0 时绑定当时的前台终端。已有文件描述符仍通向原终端。图形模式、键盘关闭或文本图像尚未显示时，普通按键不会输入后台 Shell。内置 Shell 使用受信任的开发镜像，部署前应按产品要求配置登录认证。

| 切回 tty1，保留原内容 | tty2 的独立命令 |
| --- | --- |
| ![tty1](early-display/tty1.png) | ![tty2](early-display/tty2.png) |

### 7.2 图形程序交接

参考 Linux v7.1 的 [VT 切换](https://github.com/torvalds/linux/blob/v7.1/drivers/tty/vt/vt_ioctl.c) 和 [DRM 主控权](https://github.com/torvalds/linux/blob/v7.1/drivers/gpu/drm/drm_auth.c)。终端会话和显示设备分别维护状态。

1. 通过 VT_GETSTATE、VT_OPENQRY 查询终端，用 VT_ACTIVATE 请求切换，VT_WAITACTIVE 等待前台编号。改变终端配置需要控制终端或 CAP_SYS_TTY_CONFIG。
2. 图形会话用 VT_SETMODE 注册 VT_PROCESS 及释放、获取信号。切出时可用 VT_RELDISP 拒绝或同意，重新获得前台后用 VT_ACKACQ 确认。KD_GRAPHICS 和 K_OFF 可阻止 Shell 接收图形程序的输入。
3. 图形程序通过 KMS 提交替换主平面。文本网格可继续更新。DRM 主控释放、关闭或前台切回文本时请求恢复，绘制线程重新提交文本画面。后到的图形主平面提交会取消旧的恢复请求。
4. 图形程序直接关闭文件或先执行 `DROP_MASTER` 再关闭时，[帧缓冲清理](../../os/StarryOS/kernel/src/compat/drm/buffer/framebuffer.rs)在显示模式锁内只记录仍引用旧帧的平面。若继任者已提交另一帧，旧文件关闭不会替换它。
5. 如果旧主平面仍在使用且同一启动管线有本地终端租约，[KMS 提交](../../os/StarryOS/kernel/src/compat/drm/backend/kms.rs)直接绑定[终端图像](../../os/arceos/modules/axgraphics/src/session.rs)，同时隐藏图形光标。旧图像按原有完成通知回收。这样不需要先关屏再等绘制线程唤醒。[主控释放](../../os/StarryOS/kernel/src/compat/drm/session/auth.rs)仍在没有继任者时请求刷新，补上后台更新的文字。

Linux DRM 在[文件关闭](https://github.com/torvalds/linux/blob/master/drivers/gpu/drm/drm_file.c)时先清理帧缓冲，再释放主控权。[帧缓冲接口](https://github.com/torvalds/linux/blob/master/drivers/gpu/drm/drm_framebuffer.c)区分只放弃文件引用的 `CLOSEFB` 和可能停止当前显示的 `RMFB`。StarryOS 沿用这一区分，在文件清理路径增加终端替换。显式 `RMFB`、主动关屏和没有终端租约的场景保留原有行为。

[BusyBox](https://github.com/mirror/busybox/blob/master/libbb/get_console.c) 通过 KDGKBTYPE 查找可用的虚拟终端。本地 tty 按 Linux 语义向用户缓冲写入一个字节 KB_101，串口继续使用原有语义。

当前提供六个固定终端和 K_XLATE、K_UNICODE、K_OFF。原始扫描码模式没有实现。完整桌面登录管理、seatd、复杂文字排版和历史滚屏不在已验证范围。图形接管与退出需要用实际合成器另做验收。Studio 当前设备服务不能从浏览器发送所有功能键，切换截图通过 QEMU 键盘完成。在 Alpine 的本地 Shell 中还可执行 `chvt 2`，输入 `tty` 检查设备名，再执行 `chvt 1` 返回。

### 7.3 没有原生 GPU 时运行图形程序

StarryOS 的软件输出使用 `/dev/dri/card0`。应用通过 KMS 查询固定模式，以 CREATE_DUMB、MAP_DUMB 和 mmap 取得普通内存，按返回行距绘制，再通过 ADDFB2 和原子提交显示。也可使用 SETCRTC 和 PAGE_FLIP。局部变化可通过 FB_DAMAGE_CLIPS 或 DIRTYFB 提交。驱动持有源页到显示使用结束，用户空间不直接映射固件物理地址。此设备没有 renderD128、PRIME 或 GPU 命令提交能力。软件合成器可自行选择 CPU 绘图库。

![StarryOS 用户态在 1280 × 800 的 GOP 输出上绘制并逐段更新进度条](early-display/cpu-kms.png)

## 8. 验证

```sh
cargo xtask experiment create starry-terminal --os starry --preset local-terminal
cargo xtask experiment run starry-terminal
cargo xtask starry test qemu --arch x86_64 -c qemu/x86_64/virtual-terminal
```

前两步在包含新预设的 Studio 上运行，使用 Alpine 快照盘。在显示器中输入 `tty` 和 `echo hello`，再从串口检查各自的提示符。第三步独立检查设备打开、窗口大小、坏地址、无效编号、进程拒绝及同意释放、重新激活和关闭。

复现软件输出时，创建另一个 `local-terminal` 实验，运行前在编辑器的 build.toml 中移除 `ax-driver/virtio-gpu`，在 qemu.toml 中把 `virtio-gpu-pci,xres=1024,yres=768` 换成 `VGA`。保留 UEFI、键盘和系统盘。进入 Shell 后执行 `ls /dev/dri` 应只有 card0。执行 `tty`、`chvt 2`、`tty`，应依次看到 tty1 和 tty2。再执行 `chvt 1` 回到原会话。串口上的 Shell 仍可独立运行。

使用 `cargo xtask test --since <基线>` 验证行尾哨兵、颜色、裁剪、动画跳帧与清除、DT 状态和行距、页面保留及协议版本。用 `cargo xtask clippy --since <基线>` 展开受影响配置。两条命令只选择已提交差异。

Studio 使用 x86_64 UEFI 预设。关闭默认 VGA，添加单个 `virtio-gpu-pci,xres=1024,yres=768`，用独立 QMP 套接字采集 screendump。无原生驱动组使用 `-vga none -device VGA -device virtio-keyboard-pci` 并关闭 VirtIO GPU 功能，核对 `Firmware framebuffer active`、本地键盘、Shell 和 DRM 主控退出后的恢复。原生交接组使用 `virtio-vga`，串口组移除所有显示设备。串口分别观察 `firmware frame`、`native frame committed`、`animation frames` 和系统入口。首帧日志说明 CPU 写入或事务完成，屏幕实际内容另用连续截图确认。Axvisor 使用宿主配置，清空示例客户机占位路径。实体板、客户机直通、跨映像回滚、设备超时和晚到完成需单独验证。

### 8.1 显示交接复测

在单独的 Alpine 快照上，用户态探针打开 /dev/dri/card0，按连接器模式创建 32 位 dumb buffer，用 ADDFB2 和 SETCRTC 提交全黑画面。在 Studio 抓取提交前、提交期间和释放后的实际帧。用黑色图像可以检测旧文字是否错误覆盖主平面。最终输入命令确认终端仍可操作。

| 动作 | 需要观察的结果 |
| --- | --- |
| 直接关闭主控文件 | 黑色图像消失，恢复命令历史和提示符 |
| DROP_MASTER 后等待六秒再关闭 | 释放后文字立即恢复，最终关闭后仍可输入。旧文件关闭时不能再提交关屏事务 |
| 旧主控释放，新进程打开并提交，旧文件随后关闭 | 新进程持有主控期间仍显示其黑色图像，等新进程关闭才恢复文字 |

另用带色块的图形画面检查退出瞬间。连续采样色块位置，确认它直接回到终端底色。采样有时间间隔，短于间隔的黑帧仍可能漏检，因此用 `primary_cleanup_replaces_scanout_without_an_intermediate_disable` 对比整个显示事务，检查其中没有多余的关屏操作。

![三种交接结束后回到同一终端](early-display/kms-handoff.png)

这是独立的图形交接实测。仓库的 virtual-terminal 用例通过串口运行，检查 VT 和 KD 接口，不能代替主平面截图。
