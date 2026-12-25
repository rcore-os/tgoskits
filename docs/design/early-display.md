# 三系统早期显示与启动画面设计

本文是基于 TGOSKits `dev` 提交 `b726ff398a33` 的重构提案，供平台、内存、显示和虚拟化维护者在实现前独立审查。文中的新接口、启动顺序和验收条件均为设计目标。现有实现以链接中的源码为准。

## 1. 启动体验

ArceOS、StarryOS 和 Axvisor 共用一次启动画面的绘制流程。固件已点亮屏幕时，主核在能安全写入的第一个阶段画出本系统 Logo 和 `Powered by TGOSKITS`。正式显示可用后，光点随单调时间旋转。下一位使用者接管时停止绘制，串口日志全程保留。启动快到只能看到静态画面也算正常，不为动画增加等待。

### 1.1 启动入口

按项目的 [Stepdown Rule](../../.agents/skills/studio/references/development.md) 组织 [rust_main](../../os/arceos/modules/axruntime/src/bootstrap.rs)。入口的每一步描述一个启动结果，具体校验、像素换算、设备操作留给下层函数。下面是拟议调用顺序，省略现有错误传播和条件编译。

```rust
let platform = initialize_primary(cpu_id, arg);
let splash = start_boot_scene(&platform, product);
initialize_kernel_services(&platform);
let (scene, transition) = splash.prepare_probe(&platform);
let devices = discover_devices(&platform);
let display = activate_display(devices, transition);
let session = resume_boot_scene(display, scene);
initialize_system_services(&session);
enter_system(session);
```

`initialize_primary` 完成当前主核、早期 HAL 和启动参数准备。若此时没有安全映射，保留场景参数，在最终页表可用后再尝试首画。`initialize_kernel_services` 保留分配器、页表、调度器、平台后期初始化、中断、时钟、解除启动抢占限制和延迟任务服务的既有先后关系。禁止跨页表切换持有像素引用。首版由运行时绘制，someboot 只负责采集和保留。

`discover_devices` 保持一次 rdrive 探测及串口激活。`activate_display` 在文件系统之前完成显示注册、首帧和完成服务安装。`initialize_system_services` 维持文件系统、输入、网络、vsock、次核、构造器及 CPU 就绪屏障的顺序。这里沿用显式调用，不引入按数字优先级排序的全局初始化表。

### 1.2 可见结果

启动时分别判断固件是否留下可写的扫描缓冲区、内核能否驱动宿主显示。扫描缓冲区指显示控制器正在读取以输出画面的内存。设备存在、能写像素、具备显示控制权是三个独立条件。

| 有效固件画面 | 可用宿主显示驱动 | 预期行为 |
| --- | --- | --- |
| 有 | 有 | 先显示静态品牌，正式首帧重绘同一场景，继续动画 |
| 有 | 无 | 保留静态画面。平台证明探测后映射和输出仍有效时，才允许继续软件动画 |
| 无 | 有 | 在驱动首次绑定前预绘品牌，不先提交黑帧 |
| 无 | 无 | 只输出串口，不创建动画任务，不改变设备选择 |

Axvisor 还要先判断设备归属。客户机独占或宿主授权不明时，禁止为启动画面绑定、重置或映射该设备。多屏时只选能够确认身份的启动输出，不把第一块 GPU 当成固件所用 GPU。

## 2. 架构选择

当前 [设备初始化](../../os/arceos/modules/axruntime/src/devices.rs) 通过 `probe_all_devices` 发现设备。[VirtIO 探测](../../drivers/ax-driver/src/virtio/display.rs) 在 `register_transport_prepared` 内调用 [VirtIoGpu::new](../../drivers/gpu/virtio-gpu/src/device.rs) 重置设备。随后运行时执行 `fs::init`，再由 [NativeBoot::create](../../os/arceos/modules/axgraphics/src/native_boot.rs) 分配、导入和绑定新的图像。这个间隔同时解释了首帧偏晚以及固件画面可能中断的原因。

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
    Runtime --> Adapter[线性像素适配器]
    Scene --> EG[embedded-graphics]
    Adapter --> Core[embedded-graphics-core]
    EG --> Core
```

场景与适配器通过标准泛型组合。平台和驱动均不调用场景代码。首版把适配器放在运行时显示模块私有目录，按映射、独占 DMA、共享页三种写入能力装配。独立的 `components/ax-boot-splash` 只承担可在固件应用和内核共同使用的无堆场景，含布局、资源解码和时间采样。首版绘制入口放在运行时，若引导映像也要绘制，必须先获得相同的产品身份和合法写入能力，不能让通用 someboot 依赖三个 OS 的资源。

产品目标在构建期选入唯一品牌包，包含 Logo、底部字标和可选提示字形。由最终目标通过已有构建配置生成静态资源引用，缺少或重复选择在构建期报错。禁止从 `starry-init`、`deferred-rootfs` 或 Cargo feature 合并结果猜测品牌。资产编入本包或最终目标，不读取其他包的私有目录。无图形构建不引入字体、图片、动画任务或 GPU 依赖。

## 3. 标准绘制接口

采用 [embedded-graphics 0.8.2](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/) 和 [embedded-graphics-core 0.4.1](https://docs.rs/embedded-graphics-core/0.4.1/embedded_graphics_core/) 作为设计基线。用工作区统一依赖，禁用无关特性。实现时检查锁文件中的 core 类型身份、许可证和各目标的无标准库构建。当前基线尚未引入这两个包。

### 3.1 能力判断

绘制场景只依赖 [DrawTarget](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/draw_target/trait.DrawTarget.html) 和 `Drawable`。它们已覆盖启动画面所需的绘制语义。显存生命周期和硬件提交继续由现有资源所有者负责。

| 需求 | 直接复用 | 需要项目提供 |
| --- | --- | --- |
| 背景、光点、静态字标 | Rectangle、Circle、ImageRaw、Image | 品牌素材、布局和时间函数 |
| 状态文字 | Text、MonoFont 或预生成图片 | 中文限定字形或整句位图，缺字退到字标 |
| 输出目标 | DrawTarget、OriginDimensions、Rgb888 | 实现 draw_iter，按实测优化 fill_solid 和 fill_contiguous |
| 运行时行距与显存格式 | RDIF FourCC、线性布局 | 受检行寻址、通道编码和写入权限 |
| 图像刷新与完成 | RDIF Damage、DisplayTransaction、OperationId | 将已绘制区域提交给当前显示所有者 |

内置 [Framebuffer](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/framebuffer/struct.Framebuffer.html) 的宽、高和长度为常量泛型，适合固定画布。[embedded-graphics-framebuf 0.5.0](https://docs.rs/embedded-graphics-framebuf/0.5.0/embedded_graphics_framebuf/struct.FrameBuf.html) 支持运行时宽高，但仍需自行适配外来行距、访问权限和设备写入。直接实现标准目标能省去中间像素缓冲和后端索引转换。不自定义 `DrawSurface`、`Canvas`、颜色 trait 或通用 `flush`。

### 3.2 一帧的调用路径

以 `Scene` 保存不可变品牌和布局规则。运行时传入阶段及单调时间差，场景用相同参数在任一目标重画。下列拟议接口以逻辑颜色绘制，颜色与内存字节顺序解耦。

```rust
pub fn draw_initial<D>(target: &mut D, scene: &Scene) -> Result<(), D::Error>
where
    D: DrawTarget<Color = Rgb888>,
{
    let layout = scene.layout(target.bounding_box());
    scene.draw_background(target, &layout)?;
    scene.draw_brand(target, &layout)?;
    scene.draw_status(target, &layout)
}
```

模块入口先列出 `draw_initial` 与 `draw_update`，再按调用顺序放布局、品牌、状态和光点函数。将公共签名使用的 `DrawTarget`、`Rgb888` 和更新返回的 `Rectangle` 从场景模块精确重导出。使用泛型单态化，运行时在目标边界匹配具体类型，避免依赖无法动态派发的 `dyn DrawTarget`。

首帧使用深色底、居中 Logo、下方光点和底部字标。构建时准备有限尺寸的 [ImageRaw](https://docs.rs/embedded-graphics/0.8.2/embedded_graphics/image/struct.ImageRaw.html) 数据，按可用区域选择最大合适尺寸。过小时依次隐藏提示和动画，保留可容纳的标识。光点用整数相位表及预混背景色绘制，无浮点、无回读。相同时间和阶段得到相同画面，切换分辨率时重新布局。

`draw_update` 返回 `Result<Option<Rectangle>, D::Error>`。无变化就跳过提交，否则清除新旧光点和文字的外接区域并重绘，避免短文字覆盖长文字时留下残影。按实际时间跳帧，最多一个在途刷新。动画帧率由实验确定。现有 [VirtIO 事务规划](../../drivers/gpu/virtio-gpu/src/render/device/transaction/plan.rs) 对有效更新仍可能传整幅图，局部绘制不等于局部传输。先测量，再决定是否优化驱动。

### 3.3 像素存储

[rdif-image](../../drivers/interface/rdif-image/src/lib.rs) 已定义 `FourCc`、`Modifier`、`Size` 和 `Rect`，也同时依赖 alloc 与 DMA。把纯值类型及线性单平面检查下沉到无堆的 `rdif-image-core`，原包重导出同一类型并保留多平面、向量和 DMA 映射。只有早期平台和原生显示两个调用方接入时一起拆分。跨映像记录使用定宽数值，禁止传 Rust 布局或地址引用。

首批支持线性 XRGB8888、XBGR8888 和 RGB565。按实际字节顺序核对 GOP 模式，RGB 保留字节模式在小端内存中对应 XBGR8888，BGR 对应 XRGB8888。拒绝未经验证的位掩码、仅 BLT 模式、多平面、非线性布局和未知端序。宽高必须非零且可表示为绘图坐标。受检计算每行有效字节、行距乘高度、物理区间终点和页对齐覆盖范围，写入不碰行尾填充。越界像素按 DrawTarget 规则忽略，裁剪连续色流时同步跳过源像素。

平台映射以受控写入方法封装 MMIO 宽度、缓存属性和屏障。独占 DMA 仅在合法 CPU 访问期借用。共享页在发布前通过专用写入操作更新，不能把正在扫描或可被其他主体访问的内存强转为普通独占切片。由具体后端结束 CPU 访问、同步缓存并决定是否提交事务，绘制函数不持有映射地址。

## 4. 固件和内核的交接

显示信息分为可复制的模式描述和不可复制的写入权。读取到一个物理地址只说明可能存在显示资源。平台完成内存保留、映射验证和宿主归属检查后，才可签发作用域受限的写入权。以下新类型都把字段保持私有。

### 4.1 采集与保留

EFI 路径在 [prepare_firmware_boot](../../platforms/someboot/src/source/efi/entry.rs) 中读取当前 GOP 模式，及时关闭协议句柄。最终内存图获取及退出重试期间不再访问 GOP。设备树路径解析 [chosen 下的 simple-framebuffer](https://github.com/torvalds/linux/blob/v7.1/Documentation/devicetree/bindings/display/simple-framebuffer.yaml)，沿父总线转换地址，并保留 display 引用。优先使用启动路径显式选定的输出。两个来源相互冲突或设备身份无法判定时禁用写入并报告原因。

[exit_boot_services](../../platforms/someboot/src/source/efi/exit.rs) 的每次候选规划都要重新校验显示区间，只有退出成功的那份规划可以发布。RAM 在分配器接收 FREE 区之前排除，MMIO 保持原资源类型。显示区不能覆盖内核、栈、归档、其他设备或客户机私有区。若固件报告的活动扫描可能触及可分配 RAM，即使格式不支持也要先隔离可信区间。无法保证内存安全时走现有平台启动错误路径。关闭动画不能解除保留。

`EarlyDisplay` 由平台持有保留记录和模式。每次调用 `with_target` 只借出当前页表下的临时写入能力，旧映射撤销前结束所有借用。最终页表按平台缓存策略重新验证，禁止并存属性冲突的别名。无可靠缓存同步、时钟保持或屏幕供电保证时只保留已有画面。CPU 停笔与控制器停止读取内存分别确认。

### 4.2 跨映像协议

[HandoffRecord](../../platforms/someboot/src/handoff/protocol.rs) 当前使用严格版本 4。单映像路径可先在内部启动计划携带描述。已经退出 Boot Services 的继承路径不能重新查询 GOP。要跨映像传递时，将生产者、消费者和引导制品成套升级到 v5，沿用严格匹配，禁止把 v4 的应用 metadata 当显示描述。

v5 增加有明确存在标记的定宽记录。包含物理起点、长度、宽高、字节行距、FourCC、资源类别和可核验的输出关联信息。按已有协议规定字节序和保留位，校验长度、未知标志和重复记录。接收方对照继承内存图和本机设备归属重新验证。只有明确声明无显示且没有活动扫描风险时可走无显示分支。跨版本混用在既有头部校验处拒绝，回滚必须同时恢复加载器、内核和启动镜像。

### 4.3 设备探测和首帧

先以主核独占方式绘制固件静态帧，不在探测前创建动画线程。进入 `prepare_probe` 时关闭旧写入口并完成缓存同步，撤销可能与驱动冲突的临时映射。只有平台能证明探测未影响该输出时才可重新借用。若无法识别冲突范围，对所有早期目标停笔。设备归属过滤必须在驱动取得 transport 之前生效。

```mermaid
sequenceDiagram
    participant R as ax-runtime
    participant F as 平台早期显示
    participant D as rdrive 与显示驱动
    participant G as ax-graphics
    R->>F: 借用目标并画品牌
    R->>F: 停笔并归还临时映射
    R->>D: 探测获授权的设备
    D-->>R: 交还探测结果和 DMA 能力
    R->>G: 登记设备并准备原生启动图像
    G-->>R: 借出未发布的写入能力
    R->>G: 预绘同一场景并归还
    G->>D: 导入并提交首次绑定
    D-->>G: 确认完成或失败
    R->>G: 安装完成服务后申请动画
```

将 `NativeBoot::create` 拆成准备、填充、提交三个内部步骤。`ax-graphics` 在登记过程中提供一个受限的首帧初始化闭包，运行时在闭包内把写入口适配成标准绘制目标。闭包不得重入设备、睡眠或持有设备锁调用任意外部代码。独占内存在 CPU 访问结束后移交设备。StarryOS 将 [SharedFramebuffer](../../os/arceos/modules/axgraphics/src/shared_framebuffer.rs) 的填充分到新页初始化之后、DMA 附着及用户发布之前。未启用启动画面时保持既有清零行为。

导入和绑定沿用 `wait_exclusive` 的完成路径，不能在 [GPU 任务](../../os/arceos/modules/axruntime/src/gpu_irq_work.rs) 安装前调用依赖通知的 `update_boot_scanout`。任务启动需明确返回可用、无设备或失败结果。正式提交失败后保持串口，未确认复位的旧资源继续保留。新帧成功也不能单独证明另一控制器已经停止扫描。按 [GraphicsOwner 的停止契约](../../drivers/ax-driver/src/display/binding.rs) 和平台停扫证据决定是否回收。允许复位期间发生硬件黑屏，禁止软件主动多交一帧空白。

## 5. 动画与退出

运行时负责启动画面何时结束。显示服务负责判断每次写入是否合法，驱动负责确认事务和设备停止。三者分别维护自己的事实，场景对象只存绘制参数。延续 [ax-graphics](../../os/arceos/modules/axgraphics/src/lib.rs) 的单一设备登记和会话，不给动画暴露全局显存指针。

### 5.1 会话状态

拟议的 `BootSession` 让单个低优先级任务持有动画写入权，启动线程只保留控制端。控制端发布最新阶段并唤醒任务，旧状态可合并。没有调度进展保证、刷新服务不可用或 CPU 访问冲突时保留静态帧。IRQ 只投递现有设备事件。

```mermaid
stateDiagram-v2
    [*] --> Static
    Static --> Animating: 可调度且允许刷新
    Static --> Closing: 请求移交
    Animating --> Closing: 移交或输出丢失
    Closing --> Released: 无写者且在途操作已退休
    Closing --> Retained: 无法确认设备停止
    Retained --> Released: 后续取得退休证明
    Released --> [*]
```

`finish(self)` 消费控制端。按同一同步边界拒绝新借用、登记等待、通知任务退出，锁外等待正在绘制的借用结束和事务完成。完成者先发布终态再唤醒，晚到事件按设备和操作身份匹配。不得持有显示锁等待依赖该锁的 GPU worker。任务派生失败归还写权。输出丢失、取消或超时后不调用强制恢复扫描接口。超时保留对象与映射，禁止向新主体发布相同资源，允许其余系统服务继续启动。

静态首帧失败尚未发布时，回滚未交给设备的资源，保留既有正常显示初始化。动画刷新遇忙跳帧，失去输出停止任务。沿用现有 DisplayError 和操作错误，启动诊断额外记录来源、阶段与设备身份，不把绘图失败升级为设备探测成功，也不掩盖既有必需设备错误。

### 5.2 三系统交接点

保持 [ax_app_entry](../../os/arceos/modules/axruntime/src/lib.rs) 的现有主入口 ABI。默认在调用应用前结束会话。需要延长的系统通过显式构建装配将控制端一次性移交给系统入口，运行时持有待领取槽位，取走后清空。只有控制端可以进入槽位，设备登记和写入权仍由原所有者管理。

| 系统 | 启动提示取自 | 最迟停笔位置 |
| --- | --- | --- |
| ArceOS | 运行时设备、文件系统及应用准备 | 默认在应用入口前，构造器可访问显示时提前到构造器前 |
| StarryOS | 根文件系统选择和用户空间准备 | 在 [devfs](../../os/StarryOS/kernel/src/pseudofs/dev/mod.rs) 创建 fb0 或开放 DRM 显示访问两者中较早者之前 |
| Axvisor | [prepare_root、管理器和启动选择](../../os/axvisor/src/main.rs) | 宿主独占时到启动选择完成，涉及直通时在任何客户机映射或启动前完成授权交接 |

所有对外可写路径还必须在显示所有者处检查会话是否已退出，包括 [共享页取得](../../os/arceos/modules/axgraphics/src/boot_framebuffer.rs)、独占绘制及模式切换。不能仅依赖调用顺序。若系统入口可能晚于首个外部访问，沿用提前关闭策略。StarryOS 的 [fb-refresh](../../os/StarryOS/kernel/src/pseudofs/dev/fb.rs) 启动后内核动画不得重新取回画面。Axvisor 现有 VM 启动选择发生在设备探测之后，不能用它事后判定宿主归属，须由平台预先声明宿主可用输出。默认无图形的配置继续保持无图形。

## 6. 迁移与验收

这是涉及内存、平台协议和设备并发所有权的高风险重构。实现合入前由相关领域维护者确认资源边界和回滚方案。下列顺序让每一步有独立可观察结果，前置契约合入后再接入下游。

### 6.1 交付顺序

先把现有显示路径上的首次绑定和用户发布约束固定下来，再扩展启动映射和动画。所有阶段复用同一个场景入口，旧公开接口保留其原有安全前提，内部一次性迁移并删除重复的绑定路径。

| 顺序 | 改动与依赖 | 完成证据 |
| --- | --- | --- |
| 1 | 在现有原生路径引入场景与标准绘制适配，拆开首次绑定，暂不改启动顺序 | 独占和共享两条路径首次提交已含品牌，关闭功能时行为不变 |
| 2 | 提取共用格式检查，接入单映像 GOP 和 DT 预留、映射及探测前停笔 | 首张可见画面早于设备探测，地址冲突、填充行和页表切换可验证 |
| 3 | 接入跨映像 v5 与启动制品，更新平台移植说明 | EFI 直接进入与退出后继承均通过，旧新混装被拒绝，整套回滚通过 |
| 4 | 按入口顺序拆分运行时，将显示激活前移，保留现有调度和根挂载策略 | 在普通根、Starry init 和 Axvisor deferred-rootfs 三条路径验证时序和启动结果 |
| 5 | 完成动画、接管保护、三系统品牌和 Studio 图形实验 | 接管后零写入，客户机设备未被宿主探测，失败路径不重复回收 |

产品功能开关 `boot-splash` 控制绘制代码，独立于是否编入 GPU。运行时用已有启动参数解析入口消费 `splash=off|logo|auto`，默认由产品配置决定，未知值告警并保守关闭。StarryOS 同步更新 [known_kernel_option](../../os/StarryOS/starryos/src/main.rs)，避免传给 init。回滚绘制使用 off，回滚时序恢复原调用位置，涉及协议版本则成套恢复。屏幕保护和设备归属不依赖绘制开关。

### 6.2 最小验证集

复用 [ArceOS 显示测试](../../test-suit/arceos/rust/src/display/basic.rs)、StarryOS GPU 缺失及现有 DRM 用例和 VirtIO 事务测试。按项目入口执行受影响包的格式、Clippy、标准库和定向系统验证。文档阶段不运行这些构建。新增验证只补已有用例无法证明的行为。

| 受检行为 | 可判定标准 |
| --- | --- |
| 像素和品牌 | 固定时刻用标准 MockDisplay 验布局，带行尾哨兵的真实适配器验色序、负坐标裁剪和越界拒绝 |
| 启动保留 | 强制候选内存图重试，确认最终区间从未进入空闲页，切页表后旧借用不再可用 |
| 首帧和重置 | 在模拟 transport 记录探测、重置、首次上传内容和绑定顺序，首个可见提交含品牌 |
| 关闭竞争 | 用屏障暂停绘制、延迟提交完成、触发移交，再解除屏障。完成前不可发布，完成后旧写者不能修改新画面 |
| 异常退出 | 注入无屏、无通知服务、丢失输出、未确认复位与晚到完成，核对串口进展和资源只释放一次 |
| 系统交接 | ArceOS 应用覆盖画面，StarryOS 写 fb0 并切换 DRM，Axvisor 分宿主独占和客户机直通核对访问记录 |

Studio 分别运行 x86_64 UEFI、AArch64 无固件显示的 VirtIO GPU 和能提供有效 SimpleFB 的实体板。保留串口和同一显示输出的连续画面，对比同一配置下关闭、静态、动画三组的首个可见帧、最长黑屏、进入应用时间分布、CPU 时间、传输字节、镜像和峰值内存。时间戳区分 CPU 写完、事务完成与观察到屏幕变化。性能数据放入独立实验，主 CI 只保留确定性功能检查。若无法取得板卡或确认固件输出，应标注该路径尚未验收。
