# 三系统早期显示与启动画面

ArceOS、StarryOS 和 Axvisor 共享启动画面。主核在能安全写屏时绘制系统图标、名称和 `Powered by TGOSKITS`。正式驱动接管后，旋转光点表示系统还在准备。应用、用户空间或客户机即将接管时，启动任务清除光点并退出。串口始终保留。系统不会为了播放动画延迟启动。

下表来自 x86_64 QEMU 的实际屏幕。StarryOS 动图把有变化的采样帧按每秒 10 帧循环播放，方便查看光点及退出效果，不代表实际启动耗时。

| ArceOS | StarryOS | Axvisor |
| --- | --- | --- |
| ![ArceOS 启动画面](early-display/arceos.png) | ![StarryOS 准备动画](early-display/starry.gif) | ![Axvisor 宿主画面](early-display/axvisor.png) |

## 1. 启动和配置

产品通过 axbuild 选择。三种目标分别写入 `AX_BOOT_PRODUCT=ArceOS`、`StarryOS` 和 `Axvisor`，缺少有效身份时跳过绘制。各产品使用独立几何图标和字标。新增配置只在支持宿主显示的机器上启用。

| 目标 | 在已有构建配置中增加的功能 | 停止写屏的边界 |
| --- | --- | --- |
| ArceOS Hello World | `boot-splash`，示例同时启用 VirtIO GPU | 应用构造器之前 |
| StarryOS | `boot-splash` 和 `ax-driver/virtio-gpu` | [注册 DRM](../../os/StarryOS/kernel/src/entry.rs) 之前，早于 devfs 发布 fb0 |
| Axvisor | `boot-splash` 和 `ax-driver/virtio-gpu`，仅限显卡归宿主且没有内置客户机的配置 | [启动虚拟机](../../os/axvisor/src/main.rs) 之前 |

其他 ArceOS 应用可以只转发 `ax-std/boot-splash` 使用固件静态画面。使用原生显示时另外启用 `ax-std/display` 和对应驱动。不要把底层 `ax-runtime/boot-splash-handoff` 单独用于应用，该功能要求系统入口负责调用 `finish_boot_display`。

内核命令行在 `--` 之前接受 `splash=auto`、`splash=logo`、`splash=off`，缺省为 auto。logo 只绘制静态帧，off 或未知值跳过绘制，已保留的扫描内存仍受保护。StarryOS 消费该选项，不转交 init。

### 1.1 主核时序

按照 [Stepdown Rule](../../.agents/skills/studio/references/development.md) 组织 [rust_main](../../os/arceos/modules/axruntime/src/bootstrap.rs)，入口只编排阶段。以下省略条件编译和未启用画面时的原生显示分支。

```rust
initialize_primary(cpu_id, arg);
let scene = crate::splash::start();
log_boot(cpu_id, arg);
initialize_memory();
initialize_kernel_services(cpu_id, arg);
discover_devices(cpu_id);
let animation = crate::splash::activate_display(scene);
initialize_system_services(cpu_id);
crate::splash::finish(animation);
enter_system(cpu_id)
```

早期 HAL 可用后先尝试固件帧，写入借用结束后才能切换页表。内核服务保持调度器、平台后期初始化、中断、时钟和延迟任务的顺序。进入设备探测前撤销可能被原生控制器复位的固件输出。显示登记、驱动首帧和完成服务移到文件系统前。输入、网络、vsock、次核、构造器与 CPU 就绪屏障维持原有顺序。

### 1.2 输出选择

| 可写固件映射 | 宿主原生显示 | 结果 |
| --- | --- | --- |
| 有 | 有 | 先画固件帧，驱动首次绑定前重画，随后可动画 |
| 有 | 无 | 保留静态画面，不跨页表持有写入权 |
| 无 | 有 | 首个原生绑定即含品牌 |
| 无 | 无 | 仅串口，跳过动画任务 |

[已有 VirtIO 探测](../../drivers/ax-driver/src/virtio/display.rs) 会重置控制器，因此两个画面之间可能短暂黑屏。单个原生 GPU 只有一个已连接输出时才绘制。普通显示的默认设备选择规则保持不变。Axvisor 跳过固件写屏，axbuild 拒绝启用启动画面且带内置客户机配置的组合。动态客户机不得直通已归宿主的 GPU，本功能没有增加设备隔离机制。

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
    Runtime --> Graphics[ax-graphics 原生显示]
    HAL --> Boot[someboot 启动资源]
    Graphics --> RDIF[rdif-display / rdif-image]
    Scene --> Adapter[Pixels 线性像素适配器]
    Scene --> EG[embedded-graphics]
    Adapter --> Core[embedded-graphics-core]
    Adapter --> Layout[rdif-image-core]
    Boot --> Layout
    RDIF --> Layout
    EG --> Core
```

## 3. 标准绘制与像素存储

[ax-boot-splash](../../components/ax-boot-splash/src/lib.rs) 使用 [embedded-graphics DrawTarget](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/draw_target/trait.DrawTarget.html)、Triangle、Circle 和 MonoFont。标准接口足够表达图标、字标和旋转光点，不需要额外的绘图协议。内置 Framebuffer 使用常量宽高，固件却在启动时才提供分辨率和行距，因此 `Pixels` 在 `draw_iter` 裁剪负坐标和越界点，再将逻辑 RGB 交给受控写入回调。

[rdif-image-core](../../drivers/interface/rdif-image-core/src/lib.rs) 提供无堆的 FourCC、矩形和 Scanout，原 rdif-image 继续导出同一组类型。Scanout 校验尺寸、行距、对齐、乘法溢出与容量。小端 XRGB8888 按 B、G、R、0 写入，XBGR8888 按 R、G、B、0 写入，RGB565 使用 16 位。行尾填充保持原值。场景不依赖文件系统、分配器、时钟或设备锁。

## 4. 固件交接

[平台层](../../platforms/someboot/src/display.rs) 在退出 EFI 启动服务前读取 GOP 当前模式，关闭协议句柄并释放枚举缓冲。控制台和设备指向同一模式时允许合并。不同线性输出、仅支持 Blt 的输出及未确认的位掩码模式不用于绘制。DT 只解析启用的 `/chosen` 下的 simple-framebuffer，要求地址直接对应物理资源。

每次候选内存规划重新检查页范围，在分配器取得空闲页之前保留扫描区。禁止写入 no-map 和未知归属区间。静态预留区仅凭 DT 地址重合不足以授权写入。只有最终接受的映射计划覆盖完整区间且属性匹配才发布。主核在原页表下通过限定范围的 volatile 写入绘制，RAM 路径随后清理缓存。无法证明有效映射时等待原生驱动。

[HandoffRecord](../../platforms/someboot/src/handoff/protocol.rs) 升到 v5。全零字段表示无显示，其他记录携带物理起点、长度、宽高、行距和 FourCC，内存图必须证明该区间已保留或属于 MMIO。LoongArch 退出启动服务后的交接使用此记录，已撤销的输出不再转交。旧版与新版映像不能混装，回滚时需成套恢复。

## 5. 原生首帧和动画

[NativeBoot::create](../../os/arceos/modules/axgraphics/src/native_boot.rs) 在导入图像、首次绑定前调用绘制回调。独占 DMA 使用 CPU 访问窗口。StarryOS 的共享页在建立 DMA 映射前绘制，后续只通过逐像素写入更新，避免把设备可能读取的内存暴露为可变切片。

[BootWriter](../../os/arceos/modules/axgraphics/src/boot_framebuffer.rs) 持有写入权。此时共享页取得、独占绘制、外部刷新和显示会话都拒绝接管。GPU 完成服务启动后，[动画任务](../../os/arceos/modules/axruntime/src/splash.rs) 每 75 毫秒按单调时间选择光点位置，只写 41 × 41 像素并提交 RDIF 区域更新。实际传输量由后端决定。没有刷新服务或创建任务失败时保留静态画面。

停止方发出通知并在锁外等待任务结束。短启动可产生零帧动画。刷新失败停止绘制，超时无法确认完成时保持资源封闭直到重启。普通结束清除光点并释放写入权，后续客户可取得显示。ArceOS 直接等待，StarryOS 和 Axvisor 只暂存任务句柄，到表中边界取出并等待。

## 6. 验证

使用 `cargo xtask test --since <基线>` 验证行尾哨兵、颜色、裁剪、动画跳帧与清除、DT 状态和行距、页面保留及协议版本。用 `cargo xtask clippy --since <基线>` 展开受影响配置。两条命令只选择已提交差异。

Studio 使用 x86_64 UEFI 预设。关闭默认 VGA，添加单个 `virtio-gpu-pci,xres=1024,yres=768`，用独立 QMP 套接字采集 screendump。对照组改成标准 VGA 检查 GOP。串口分别观察 `firmware frame`、`native frame committed`、`animation frames` 和系统入口。首帧日志说明 CPU 写入或事务完成，屏幕实际内容另用连续截图确认。Axvisor 使用宿主配置，清空示例客户机占位路径。实体板、客户机直通、跨映像回滚、设备超时和晚到完成需单独验证。
