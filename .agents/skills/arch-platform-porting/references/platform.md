当前 Axvisor LoongArch QEMU 使用动态统一可扩展固件接口平台路径。宿主 Axvisor 通过 LoongArch 开放虚拟机固件启动；Linux 客户机通过客户机统一可扩展固件接口启动，内核与根文件系统来自 Axvisor 运行时根文件系统，构建时保存本地开放虚拟机固件。

## 平台工程与内核边界

迁移前先确定最终二进制的所有者。三个官方动态入口位于 `platforms/axplat-dyn/bin/{arceos,starry,axvisor}`，依赖内核库和 `axplat-dyn`。新增板卡可直接使用内核重新导出的平台契约。先阅读[平台契约](../../../../docs/docs/architecture/platform/contract.md)，检查 `PrimaryBoot`、`SecondaryBoot` 的唯一交接条件，以及每个 `trait-ffi` 符号只有一个提供者。

先核对最终程序 `#[platform::export] impl platform::Platform for Machine` 选择的各项实现，再核对 `Kernel::<Machine>` 消费的启动凭证。实现板级接口的普通 `impl` 不能同时再导出同一份 `trait-ffi` 符号。`platforms/axplat-dyn/src/boot/mod.rs` 绑定处理器入口并向内核交接，`boot/resources.rs` 实现 `BootIf`，负责发布启动参数、设备树和初始内存文件系统资源。最终程序从各自的 `bin` 目录构建，板卡运行配置在 `platforms/axplat-dyn/boards/`，ArceOS 的 C 静态库适配在 `platforms/axplat-dyn/adapters/arceos-c/`。

`platforms/axplat-dyn/bin/arceos` 仅装配 Hello World，不在这里添加其他应用的选择逻辑。其他内置 Rust 应用共用 `apps/arceos/runner`。排查构建或独立导出时，核对 `--package` 指定的应用、实际链接的入口和按应用名保存的镜像，不能用 Hello World 的输出证明其他应用已启动。

仓库外的 Axvisor 后端通过 `axvisor` 的 `runtime` 功能使用 `axvisor::Kernel::<Machine>::new(boot).run(application)`，并在运行时入口初始化 `GuestBackend` 后调用 `backend::boot_guests`。客户机目录和启动筛选由 Axvisor 负责，设备和虚拟处理器由后端负责。多核平台启用 `smp` 并调用 `Kernel::<Machine>::start_secondary(boot)`。目标支持仓库的标准库兼容层时，可启用 `std-compat` 并调用 `Kernel::<Machine>::new(boot).run_rust_main()`。内置后端由官方平台选择 `axvm` 功能。

- 处理器指令放在 `ax-cpu` 或外部后端。官方 `axplat-arch` 实现公共硬件契约。固定板卡不得被迫链接设备树、ACPI、驱动发现或虚拟化后端。
- 公共中断与处理器间调用归 `ax-irq`，时间换算归 `ax-time`，地址转换缓存同步归 `ax-mm`。平台提供底层操作，内核选择启动策略，公共运行时在调度器建立后才开始设备发现。
- 验证应先看最终镜像的功能和实际链接，再核对早期控制台、任务切换、定时器唤醒和从核上线。外部接口的编译验证不能替代用户进程或客户机启动。独立导出方法见[验证与调试](../../../../docs/docs/architecture/platform/testing.md)。

## 初步检查

Starry 四架构 PID 1 测试由 `host-initramfs.toml` 的 `init_project` 安装静态 `/init`，AArch64、RISC-V 使用直接启动，x86_64、LoongArch64 使用 UEFI。RISC-V 的标准和串口配置共享带 VirtIO 块驱动的内核，启动阶段保留 Info 级设备注册日志。Starry 进入用户态前处理 `--` 之前的 `quiet`，将后续日志上限降至 Warn，不能以该选项替代串口注册和中断断言。


Starry AArch64 的 PID 1 批次使用 GICv3、四核和 `ax.exclusive_cpu=2`。标准内核通过 `starry/boot-cpu-partition` 启用启动参数解析，`initialize_primary` 在设置中断路由和创建调度器前合并保留掩码。其他启动未指定该参数，不能把独占池写进标准构建的 `[runtime]`。排查时核对 `AFFINITY_PASSED` 和 `STARRY_PID1_PASSED` 两个标记。

Starry AArch64 Linux perf 的 `perf-*` 子用例通过 `grouped_qemu_profiles` 使用独立的 `perf-aarch64.toml`；该配置与 `apps/starry/linux-perf` 使用 `-icount shift=auto,align=off,sleep=on`，避免 QEMU PMU 定时器插入异常返回前后计数基线转换的空窗。不得把 icount 加到整个 system suite：普通时间与设备测试保留默认 MTTCG 配置。保留 guest SMP4，但不把 icount 结果解释成 MTTCG 宿主并行或真实 PMU 性能证明；计数跳变时检查 `docs/design/starry-aarch64-linux-perf.md` 的模拟器边界，不放宽组计数断言。

Starry perf 使用 `ax_cpu::pmu::Pmu` 的有作用域会话；Linux event/cache 与 cluster 策略保留在 `perf::event_map`，不恢复已删除的 `ax_cpu::pmu::counter/cycles/overflow` 自由函数。IRQ 现场由 `ax_cpu::trap::InterruptedContext` 经 HAL 按值保留，AArch64 LR 必须来自入口保存的 x30，不能另建 PMU 专属逐核现场。计数器停止后先结算 pending wrap，再调用会清除标志的 `disable_overflow_irq()`。Starry 的 32 位软件扩展要求首次 reset 后、发布任何事件前选择短计数模式；其他 PMU 消费者继续使用自己的宽度策略。

1. 确定变化层：目标规格、axbuild、测试套件配置、someboot、axcpu、axplat-dyn 或 somehal、设备驱动或操作系统配置。
2. 先检查最接近且已工作的体系结构。动态统一可扩展固件接口路径优先与 x86_64 比较，不要直接创造新行为。
3. 从 QEMU 参数一直追踪到内核入口的完整启动契约。固件、目标二进制接口、加载器和运行时平台不一致时，只改 QEMU 配置不能解决问题。
4. ArceOS、Starry 和 Axvisor 优先使用 `cargo xtask`。特殊 QEMU 或容器环境必须用原生命令时，先检查 `xtask` 路径并保持参数一致。
5. 最终补丁不得留下临时调试标记，除非用户明确要求保留。
6. 修改 axloader UEFI 网络发现、HTTP 启动或 QEMU smoke 时，按 `references/boot-debugging.md` 的“axloader UEFI 网络启动”检查唯一 v7 门禁、设备本地 `TargetSpec` 的 EFI 入口、同网卡协议束、串口边界、公告注入和交接前资源释放。主机不选择架构或入口，传输 ELF 必须保留符号表；`202` 不能代替目标内核输出。

## Axvisor 客户机设备树身份

AArch64 客户机请求固件服务时，PSCI 生命周期由虚拟机处理。除了 PSCI 和 SMCCC 版本查询，仅允许宿主设备树声明、且对应单通道共享内存已按原地址完整分配给该客户机的 SCMI 调用。检查 `arm,smc-id`、`shmem` 和实际设备授权，禁止依据客户机提供的调用号直接转发。遇到固件返回未授权的物理地址时，检查调用来源和服务归属，不能扩大二阶段映射。

修改 DTB 继承或设备替换时遵循[设备树身份设计](../../../../docs/design/axvisor-fdt-identity.md)。宿主 profile 中的 phandle 仅是来源树身份，不能覆盖已有客户机节点编号；新设备的引用必须从最终客户机树取得。跨树复制通过 `FdtTree::copy_subtree_from()` 的来源节点到目标节点对应表转换已知绑定，子树外依赖、未知属性绑定或歧义对应必须报错。显式 AArch64 客户机的 CPU 投影只继承执行属性，保留按硬件身份或唯一单 CPU 角色对应的客户机编号，不复制宿主调频、供电、idle-state 依赖或整机 `cpu-map`。ITS 多实例按 profile 路径或唯一寄存器区间对应，不按遍历顺序配对。 显式 CPU 投影后，`prune_cpu_references()` 按替换前客户机树的绑定布局删除失去 CPU cooling 能力的引用，保留非 CPU 条目与参数，删除空 cooling-map；保留 phandle 不代表保留调频能力。显式禁用检查通过 `is_architectural_timer_node()` 按完整 compatible 保护 ARM 架构定时器，不能用普通 `timer@...` 节点名扩大禁止范围；原有机器定时器安装与物理资源保护策略保持独立。

`/reserved-memory` 只描述客户机内存，不能据 DTB 自动追加宿主身份映射。预检只检查格式，最终输出时以实际分配的 GPA 区间并集为准。静态节点的任意一段未被完整覆盖就移除整个节点，仍有启用设备引用时拒绝启动。动态保留区由客户机自行分配。格式错误和地址溢出继续报错。引用导入、依赖发现和禁用检查共用 `references::reference_offsets()`；specifier 参数不参与设备匹配，有 MMIO 的依赖需要显式选择。`devices.disabled` 同时约束提供与派生 DTB、物理资源和最终输出，启用消费者引用显式禁用 provider 或设备模型重建禁用路径时应失败。固件已有的 inactive graph endpoint 可保留身份，但不分配其 MMIO/IRQ。 机器中断 provider 由 `interrupt::is_machine_interrupt_provider()` 按受支持的完整 compatible 判断，不能按节点名前缀或子串扩大机器豁免。依赖闭包按绑定保留 regulator 状态和 OPP 条目，并解析 `required-opps`；不能盲目保留所有后代，描述性子节点涉及 MMIO/IRQ 时仍需显式授权。

RISC-V 直通由 `GuestFdtPolicy` 要求宿主设备树确认物理资源。`resolve_projected_passthrough()` 使用相同的设备选择结果核对中断源、寄存器和 PCI 窗口，拒绝部分重叠的总线翻译。APLIC 的触发方式来自宿主，客户机 PLIC 只声明来源号。先用 `cargo xtask axvisor test qemu --arch riscv64 --test-case qemu/riscv64/aplic-passthrough,qemu/riscv64/plic-passthrough` 核对磁盘读写、中断计数和关机后的资源保留，再按 [K3 板测说明](../../../../tests/system/axvisor/board/bananapi-k3/README.md) 核对 GMAC、UFS 和跨 VM 占用冲突。客户机停止不能证明设备 DMA 已停稳，缺少回收证明时必须保留内存和设备租约。

RISC-V 虚拟 AIA 使用显式客户机 DTB 根属性 `axvisor,virtual-aia`。按[设备树身份设计](../../../../docs/design/axvisor-fdt-identity.md#risc-v-虚拟-aia)核对单 vCPU 绑核、目标核的 IMSIC 和客户机 phandle。运行 `cargo xtask axvisor test qemu --arch riscv64 --test-case qemu/riscv64/aia`，核对 VM1 的虚拟 PLIC、VM2 的 APLIC MSI 转发和 IMSIC 探测，并分别检查两台客户机的 VirtIO 读盘中断增量。仅有宿主 AIA 探测日志不能证明客户机使用了 AIA。 在 BananaPi-K3 上按[K3 板测说明](../../../../tests/system/axvisor/board/bananapi-k3/README.md#23-虚拟-aia)检查 `riscv,num-guest-ids` 和客户机串口中断增量。确认客户机使用 63 个 ID，宿主的 `riscv,num-ids` 为 511。

## 对称多处理前的运行时控制台

派生客户机设备树过滤 CPU 依赖节点时，同时移除失效的 `cpu-idle-states` 与 `next-level-cache` 引用。客户机已有有效 `stdout-path` 时，不根据 runtime 自动分配的 ttyS 编号硬编码 `console=ttyS<n>`；显式 ttyS 编号必须匹配运行时注册表，解析失败不应由操作系统侧单串口兜底掩盖。

RISC-V 上的动态非缓存映射只支持单核 T-Head MAE。启动阶段确认唯一执行核已切换到最终页表，运行时验证缓存维护能力、非缓存属性编码和当前 satp 覆盖目标范围的所有根目录项都指向内核的同一批下级页表。整叶替换前清理并失效旧缓存，断开和发布阶段分别执行覆盖所有 ASID 的本地地址翻译刷新。多核在具备远端完成证明前拒绝转换。用 SG2002 的 SD 卡、ION、推理、视频和 USB 套件验证。

AArch64 的宿主驱动可能在应用入口前申请非缓存描述符。核对 `ax_runtime::bootstrap::initialize_primary_platform` 在初始宽映射退出后、设备探测前安装唯一的非缓存分配器。新增客户机映射必须持有分配所有者直到 CPU 和设备访问退休，禁止把分配器内存作为固件或设备直映范围。Orange Pi 的 eMMC 启动需确认 ADMA2 初始化、磁盘根挂载、宿主卸载与块设备中断释放均成功，再验证客户机接管。

带直通设备的客户机撤销映射时，先核对驱动或 IOMMU 提供的 DMA 停稳证明。缺少安全回收能力时保留映射和 backing，通过板级复位重跑。停止、重置和删除必须在关闭运行入口或拆除设备前校验 DMA 保护条件。

- 中断处理和多任务调度是强制运行时能力。先初始化调度器与中断框架，探测串口，创建按所有者处理器亲和的串口工作任务，尝试完成公共运行时控制台移交，再释放任何次处理器。不得增加独立 `serial` 或 `runtime-console` 功能。探测后全部运行时保持休眠；可以注册禁用的控制器中断，但选中或显式打开串口前不得屏蔽、复位或重新配置硬件。
- 没有匹配的运行时串口时，底层硬件抽象层控制台继续独占，并通过同一任务控制台能力输出。只有底层控制台具备中断时才能提供任务输入：公共层在硬中断中把接收数据排入有界队列并唤醒 `WaitQueue`。没有控制台中断时，`take_input` 返回不支持，消费者关闭交互入口；禁止通过 `yield_now` 轮询伪造可休眠能力，也禁止用亲和性保留一个处理器。底层任务写入先取得可休眠任务锁，再取得中断安全硬件锁；早期次处理器和硬中断日志没有有效当前任务，只能非阻塞尝试硬件锁。一旦选中运行时进入 `Preparing`，任何失败都进入封闭状态；成功提交后，对称多处理代码不得退回早期串口。
- 固件选中的硬件 `DeviceId` 必须精确匹配。只有 `NotSpecified` 可以退回通用 Linux `ttyS0` 编号。`Preparing` 前找不到匹配项时保留底层所有者，不得猜测其他运行时串口；移交已经开始后才采用失败封闭。
- `begin -> adopt -> commit` 和失败封闭策略归 `ax-runtime::console` 所有。固件选中的控制台已经运行，应接管线路、波特率、先进先出缓冲区和启用状态，不调用普通串口 `startup()`。只屏蔽设备本地来源，启用预注册中断动作，再发布路由。这样可避免以循环次数计数的忙等待在 QEMU 与高速实体处理器上产生不同实际时长。非控制台串口仍按显式打开生命周期正常启动和配置。ArceOS、Starry 与 Axvisor 适配层不得保存第二套控制台选择或移交状态。
- x86 固定 COM1 回退属于 `ax-driver` 的 NS16550 ACPI 探测：先匹配 `PNP0500` 或 `PNP0501` 命名空间设备，成功后由 rdrive 的同模型去重阻止后续根回调；没有 AML 命名空间设备时，再由空标识列表的 ACPI 根回调注册固定 PIO `0x3f8`、时钟 `1_843_200 Hz` 和实例 0，并把该资源关联到生成的 `DeviceId`，使 SPCR 仍能精确选择。`ax-driver` 不得依赖 someboot，`axplat-dyn` 不登记串口模型。不得通过 IIR 等带设备语义的寄存器重新猜测硬件是否存在；ISA IRQ4 无 MADT Interrupt Source Override 时使用 GSI4、高电平、边沿触发，存在 override 时采用其完整路由，并要求最终 GSI 由 IOAPIC 覆盖。
- 次处理器安装逐处理器区域后、发布当前任务前，可以发布完整启动日志记录。此时只入队，不唤醒所有者工作任务；只有该处理器的调度器、中断和处理器间中断路径就绪后，才发布明确日志唤醒就绪状态。后续调度器就绪记录发送合并门铃通知，把早期记录作为同一流排空。
- 每个串口驱动的有界中断处理自行决定接收端是否需要延后重新使能。批次未完成、溢出、耗尽中断预算或运行时环溢出时保留明确重新使能；来源已完全排空时保持接收中断使能，不能在任务上下文运行前无条件屏蔽小型先进先出缓冲区。延后重新使能立即发现硬件可读而中断样本为空时，通过直接端口路径排空。
- 只有软件仍有待发送字节时才重新使能 `TX_SPACE`。先进先出缓冲区或移位寄存器完成状态只能在工作任务拥有的 `DrainTx` 控制事务内查询。没有完成中断的串口让该事务让出执行并重查，不得保留虚假发送就绪状态，也不得创建超时任务事后修复。
- 致命输出只执行一次终结性串口所有权转移。使用有界且不休眠的声明，避免内核恐慌死锁于被中断的普通事务。声明成功后，紧急所有权保持到关机，排除工作任务和中断寄存器访问，并在返回任何可写紧急能力前屏蔽设备本地来源。接口不得表达“可写但未屏蔽”状态。同步输出完整格式化记录，不得截断到固定软件缓冲区。
- Axvisor 在启动虚拟处理器前取得唯一输入；运行时后端支持时，还要取得完整记录日志订阅。启动横幅和普通宿主日志前配置所有者。取得订阅后，宿主日志和带来源代数的原始客户机字节通过同一有界队列发布；唯一消费者按入队顺序完成日志和客户机行格式化，再交给物理输出任务。移交时先转移早期日志，不能依赖启动等待、日志文字匹配或扩容保证顺序。宿主日志在启动期是独立行，在管理模式中采用清除、输出、重绘事务，客户机占用前台时采用有界完整记录积压。启动虚拟处理器前，把 `TaskConsoleOutput` 移入一个专用任务。虚拟串口或设备回调可能运行在虚拟处理器固定且禁用抢占的区域，只能在非休眠锁下向固定容量、无分配队列提交，并发出中断安全通知。只有输出任务可以等待可休眠运行时锁或串口背压。由该任务报告有界队列丢失；禁止用监视任务、超时任务、处理器保留或平台轮询修补原子上下文休眠。客户机输入队列第一次溢出时输出完整宿主记录，客户机排空前抑制重复报告，绝不把报告注入客户机串口字节。设备回调运行前预分配客户机输出环，性能敏感路径保持有界，并在重放前报告被逐出字节数。
- 对称多处理后出现交错失败时，先确认 `runtime console active` 早于次处理器启动消息，并确认后续日志进入所有者工作任务或 Axvisor 多路复用器；不得放宽冒烟测试失败匹配规则，也不得保留轮询处理器绕过问题。
